//! `spambayes_migrate` - move from the Python `SpamBayes` Outlook add-in to the
//! Rust add-in, with rollback.
//!
//! ```text
//! spambayes_migrate detect   [--source DIR]...
//! spambayes_migrate migrate  [--source DIR]... [--data-dir DIR] [--dry-run] [--keep-python-registered]
//! spambayes_migrate rollback [--data-dir DIR] [--backup NAME]
//! spambayes_migrate list     [--data-dir DIR]
//! ```
//!
//! Common options: `--pause` waits for Enter before exiting.
//!
//! `migrate` copies (never moves or edits) the Python settings and classifier
//! database into the Rust data directory, then unregisters the Python COM
//! add-in. Everything it replaces or removes is saved first under
//! `<data-dir>\migration_backup\<id>\`, and `rollback` puts it back.
//!
//! Exit codes: 0 success / data found, 1 nothing found, 2 error.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use spambayes_config::{AppConfig, IniFile};
use spambayes_storage::{MmapDbmBackend, StorageBackend, WordChange};

/// CLSID the Python add-in registers (see `Outlook2000/addin.py`).
const PY_CLSID: &str = "{3556EDEE-FC91-4cf2-A0E4-7489747BAB10}";
/// `ProgID` shared by the Python and Rust add-ins.
const PROGID: &str = "SpamBayes.OutlookAddin";
/// Profile the Rust add-in uses (`default.ini`).
const PROFILE: &str = "default";
/// Files in the Rust data directory that `migrate` may overwrite.
const TARGET_FILES: &[&str] = &["default.ini", "spambayes.db"];

const EXIT_OK: i32 = 0;
const EXIT_NOTHING: i32 = 1;
const EXIT_ERROR: i32 = 2;

// --- Command line -----------------------------------------------------------

#[derive(Default)]
struct Opts {
    command: String,
    sources: Vec<PathBuf>,
    data_dir: Option<PathBuf>,
    backup: Option<String>,
    dry_run: bool,
    keep_python_registered: bool,
    pause: bool,
}

fn parse_args() -> Result<Opts, String> {
    let mut args = std::env::args().skip(1);
    let mut o = Opts {
        command: args.next().ok_or_else(usage)?,
        ..Opts::default()
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--source" => o.sources.push(PathBuf::from(args.next().ok_or("--source needs a folder")?)),
            "--data-dir" => o.data_dir = Some(PathBuf::from(args.next().ok_or("--data-dir needs a folder")?)),
            "--backup" => o.backup = Some(args.next().ok_or("--backup needs a name")?),
            "--dry-run" => o.dry_run = true,
            "--keep-python-registered" => o.keep_python_registered = true,
            "--pause" => o.pause = true,
            other => return Err(format!("unknown option '{other}'\n{}", usage())),
        }
    }
    Ok(o)
}

fn usage() -> String {
    "usage: spambayes_migrate <detect|migrate|rollback|list> [--source DIR]... [--data-dir DIR] \
     [--backup NAME] [--dry-run] [--keep-python-registered] [--pause]"
        .to_string()
}

fn default_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
        .join("SpamBayes")
}

fn default_sources() -> Vec<PathBuf> {
    std::env::var_os("APPDATA")
        .map(|a| vec![PathBuf::from(a).join("SpamBayes")])
        .unwrap_or_default()
}

/// Source folders to search, minus the Rust data directory itself.
fn effective_sources(o: &Opts, data_dir: &Path) -> Vec<PathBuf> {
    let mut v = if o.sources.is_empty() { default_sources() } else { o.sources.clone() };
    v.retain(|d| d != data_dir && d.is_dir());
    v
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(EXIT_ERROR);
        }
    };
    let data_dir = opts.data_dir.clone().unwrap_or_else(default_data_dir);
    let code = match opts.command.as_str() {
        "detect" => cmd_detect(&opts, &data_dir),
        "migrate" => cmd_migrate(&opts, &data_dir),
        "rollback" => cmd_rollback(&opts, &data_dir),
        "list" => cmd_list(&data_dir),
        _ => {
            eprintln!("{}", usage());
            EXIT_ERROR
        }
    };
    if opts.pause {
        print!("\nPress Enter to close...");
        let _ = io::stdout().flush();
        let _ = io::stdin().lock().read_line(&mut String::new());
    }
    std::process::exit(code);
}

// --- Registry (via reg.exe) -------------------------------------------------

/// One place the Python add-in can be registered.
#[derive(Clone, Copy)]
struct RegLoc {
    classes: &'static str,
    addins: &'static str,
    view: u8,
}

impl RegLoc {
    fn clsid_key(&self) -> String {
        format!("{}\\CLSID\\{PY_CLSID}", self.classes)
    }
    fn progid_key(&self) -> String {
        format!("{}\\{PROGID}", self.classes)
    }
    fn addins_key(&self) -> String {
        format!("{}\\{PROGID}", self.addins)
    }
    fn label(&self) -> String {
        format!("{} ({}-bit view)", self.classes, self.view)
    }
}

fn reg_locations() -> Vec<RegLoc> {
    let mut v = Vec::new();
    for (classes, addins) in [
        ("HKLM\\SOFTWARE\\Classes", "HKLM\\SOFTWARE\\Microsoft\\Office\\Outlook\\Addins"),
        ("HKCU\\SOFTWARE\\Classes", "HKCU\\SOFTWARE\\Microsoft\\Office\\Outlook\\Addins"),
    ] {
        for view in [64u8, 32] {
            v.push(RegLoc { classes, addins, view });
        }
    }
    v
}

/// Run `reg.exe`; returns (success, combined output).
fn reg(args: &[&str], view: u8) -> (bool, String) {
    let flag = format!("/reg:{view}");
    match Command::new("reg").args(args).arg(&flag).output() {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), text)
        }
        Err(e) => (false, e.to_string()),
    }
}

fn key_exists(key: &str, view: u8) -> bool {
    reg(&["query", key], view).0
}

/// Default (unnamed) value of a key, if it has one.
fn default_value(key: &str, view: u8) -> Option<String> {
    let (ok, out) = reg(&["query", key, "/ve"], view);
    if !ok {
        return None;
    }
    out.lines().find_map(|l| {
        let (_, rest) = l.split_once("REG_SZ")?;
        let v = rest.trim();
        (!v.is_empty()).then(|| v.to_string())
    })
}

fn python_registrations() -> Vec<RegLoc> {
    reg_locations()
        .into_iter()
        .filter(|l| key_exists(&l.clsid_key(), l.view))
        .collect()
}

fn is_elevated() -> bool {
    // SAFETY: IsUserAnAdmin takes no arguments and has no preconditions.
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

/// Start this program again with the "runas" verb (UAC prompt).
fn relaunch_elevated(args: &[&str]) -> i32 {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let Ok(exe) = std::env::current_exe() else {
        return EXIT_ERROR;
    };
    let params = args
        .iter()
        .map(|a| format!("\"{}\"", a.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" ");
    // SAFETY: all string arguments are valid, NUL-terminated HSTRINGs that
    // outlive the call.
    let h = unsafe {
        ShellExecuteW(
            None,
            &HSTRING::from("runas"),
            &HSTRING::from(exe.as_os_str()),
            &HSTRING::from(params),
            None,
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns a value greater than 32 on success.
    if h.0 as isize > 32 {
        EXIT_OK
    } else {
        eprintln!("Elevation was cancelled or failed.");
        EXIT_ERROR
    }
}

// --- detect -----------------------------------------------------------------

fn cmd_detect(o: &Opts, data_dir: &Path) -> i32 {
    let sources = effective_sources(o, data_dir);
    let found = scan(&sources);
    let regs = python_registrations();

    println!("Rust data folder : {}", data_dir.display());
    for s in &sources {
        println!("Searched         : {}", s.display());
    }
    match &found.config {
        Some(p) => println!("Python settings  : {}", p.display()),
        None => println!("Python settings  : not found"),
    }
    match &found.classifier {
        Some(p) => println!("Python database  : {}", p.display()),
        None => println!("Python database  : not found"),
    }
    if regs.is_empty() {
        println!("Python add-in    : not registered");
    }
    for r in &regs {
        println!("Python add-in    : registered in {}", r.label());
    }
    if found.config.is_some() || found.classifier.is_some() || !regs.is_empty() {
        EXIT_OK
    } else {
        EXIT_NOTHING
    }
}

struct Found {
    config: Option<PathBuf>,
    classifier: Option<PathBuf>,
}

fn scan(sources: &[PathBuf]) -> Found {
    Found {
        config: spambayes_config::detect_python_config_in(sources, PROFILE),
        classifier: spambayes_storage::detect_python_classifier_db_in(sources),
    }
}

// --- migrate ----------------------------------------------------------------

fn cmd_migrate(o: &Opts, data_dir: &Path) -> i32 {
    let sources = effective_sources(o, data_dir);
    let found = scan(&sources);
    let regs = if o.keep_python_registered { Vec::new() } else { python_registrations() };

    if found.config.is_none() && found.classifier.is_none() && regs.is_empty() {
        println!("Nothing to migrate: no Python SpamBayes settings, database or add-in registration found.");
        for s in &sources {
            println!("  searched {}", s.display());
        }
        return EXIT_NOTHING;
    }

    // Read everything before touching anything.
    let config = match &found.config {
        Some(p) => match spambayes_config::migrate_python_config(p) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("Cannot read Python settings '{}': {e}", p.display());
                return EXIT_ERROR;
            }
        },
        None => None,
    };
    let db = spambayes_storage::migrate_databases_from_dirs(&sources).filter(|r| r.token_count > 0);
    if found.classifier.is_some() && db.is_none() {
        eprintln!("Found a Python database but could not import any tokens from it; leaving the Rust database alone.");
    }

    if let Some(p) = &found.config {
        println!("Settings : {} -> {}", p.display(), data_dir.join(format!("{PROFILE}.ini")).display());
    }
    if let Some(r) = &db {
        println!(
            "Database : {} tokens, {} spam, {} ham -> {}",
            r.token_count,
            r.classifier_state.nspam,
            r.classifier_state.nham,
            data_dir.join("spambayes.db").display()
        );
    }
    for r in &regs {
        println!("Unregister Python add-in: {}", r.label());
    }
    println!("Per-message history from the Python database is not imported.");
    if o.dry_run {
        println!("Dry run: no changes made.");
        return EXIT_OK;
    }

    // Backup.
    let id = format!("migration-{}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()));
    let backup_dir = data_dir.join("migration_backup").join(&id);
    if let Err(e) = fs::create_dir_all(&backup_dir).and_then(|()| fs::create_dir_all(data_dir)) {
        eprintln!("Cannot create backup folder '{}': {e}", backup_dir.display());
        return EXIT_ERROR;
    }
    let mut backed_up = Vec::new();
    let mut created = Vec::new();
    let will_write: Vec<&str> = TARGET_FILES
        .iter()
        .copied()
        .filter(|f| (*f == "default.ini" && config.is_some()) || (*f == "spambayes.db" && db.is_some()))
        .collect();
    for f in &will_write {
        let src = data_dir.join(f);
        if src.is_file() {
            if let Err(e) = fs::copy(&src, backup_dir.join(f)) {
                eprintln!("Backup of '{}' failed: {e}; nothing was changed.", src.display());
                return EXIT_ERROR;
            }
            backed_up.push((*f).to_string());
        } else {
            created.push((*f).to_string());
        }
    }
    let mut reg_backups = Vec::new();
    for (i, loc) in regs.iter().enumerate() {
        for (n, key) in [loc.clsid_key(), loc.progid_key(), loc.addins_key()].iter().enumerate() {
            if !key_exists(key, loc.view) {
                continue;
            }
            let file = format!("reg{i}_{n}.reg");
            let (ok, out) = reg(&["export", key, &backup_dir.join(&file).to_string_lossy(), "/y"], loc.view);
            if !ok {
                eprintln!("Registry backup of {key} failed: {}\nNothing was changed.", out.trim());
                return EXIT_ERROR;
            }
            reg_backups.push(json!({ "file": file, "view": loc.view }));
        }
    }
    write_manifest(&backup_dir, &json!({
        "id": id,
        "data_dir": data_dir,
        "backed_up": backed_up,
        "created": created,
        "reg_files": reg_backups,
        "python_clsid_locations": regs.iter().map(|l| json!({
            "classes": l.classes, "addins": l.addins, "view": l.view })).collect::<Vec<_>>(),
        "state": "backed-up",
    }));

    // Write. The database goes first: it is the larger, atomic write.
    if let Some(r) = &db {
        if let Err(e) = write_database(&data_dir.join("spambayes.db"), r) {
            eprintln!("Writing the database failed: {e}\nRun 'spambayes_migrate rollback' to restore the previous state.");
            return EXIT_ERROR;
        }
    }
    if let Some(c) = &config {
        if let Err(e) = write_config(data_dir, c) {
            eprintln!("Writing settings failed: {e}\nRun 'spambayes_migrate rollback' to restore the previous state.");
            return EXIT_ERROR;
        }
    }

    // Unregister the Python add-in.
    let mut failures = 0;
    for loc in &regs {
        failures += unregister_python(loc);
    }

    let state = if failures == 0 { "complete" } else { "complete-with-registry-errors" };
    update_manifest_state(&backup_dir, state);
    println!("\nMigration saved as {id}. Roll back with: spambayes_migrate rollback");
    if failures > 0 {
        eprintln!("{failures} registry key(s) could not be removed (administrator rights are usually needed for HKLM).");
        return EXIT_ERROR;
    }
    EXIT_OK
}

fn write_database(path: &Path, r: &spambayes_storage::MigrationResult) -> Result<(), String> {
    let changes: HashMap<Vec<u8>, WordChange> = r
        .tokens
        .iter()
        .map(|(k, v)| (k.clone(), WordChange::Updated(*v)))
        .collect();
    let mut backend = MmapDbmBackend::new(path);
    backend.store(&r.classifier_state, &changes).map_err(|e| e.to_string())
}

fn write_config(data_dir: &Path, c: &AppConfig) -> Result<(), String> {
    let path = data_dir.join(format!("{PROFILE}.ini"));
    let mut data = c.to_sparse_ini_data();
    // Keep the installer-stamped [Update] section from the file being replaced.
    if let Ok(old) = IniFile::read(&path) {
        if let Some(update) = old.get("Update") {
            data.entry("Update".to_string()).or_insert_with(|| update.clone());
        }
    }
    IniFile::write(&path, &data).map_err(|e| e.to_string())
}

/// Remove the Python add-in registration at `loc`. Returns the number of failures.
fn unregister_python(loc: &RegLoc) -> u32 {
    let mut failures = 0;
    // ProgID and Addins entries are shared with the Rust add-in. Remove them
    // only when they still point at the Python CLSID.
    let progid_is_python = default_value(&format!("{}\\CLSID", loc.progid_key()), loc.view)
        .is_some_and(|v| v.eq_ignore_ascii_case(PY_CLSID));
    let mut keys = vec![loc.clsid_key()];
    if progid_is_python {
        keys.push(loc.progid_key());
        keys.push(loc.addins_key());
    }
    for key in keys {
        if !key_exists(&key, loc.view) {
            continue;
        }
        let (ok, out) = reg(&["delete", &key, "/f"], loc.view);
        if ok {
            println!("Removed {key} ({}-bit view)", loc.view);
        } else {
            eprintln!("Could not remove {key}: {}", out.trim());
            failures += 1;
        }
    }
    failures
}

// --- manifest ---------------------------------------------------------------

fn write_manifest(dir: &Path, v: &Value) {
    if let Err(e) = fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(v).unwrap_or_default()) {
        eprintln!("Warning: could not write manifest: {e}");
    }
}

fn read_manifest(dir: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(dir.join("manifest.json")).ok()?).ok()
}

fn update_manifest_state(dir: &Path, state: &str) {
    if let Some(mut m) = read_manifest(dir) {
        m["state"] = json!(state);
        write_manifest(dir, &m);
    }
}

fn list_backups(data_dir: &Path) -> Vec<PathBuf> {
    let root = data_dir.join("migration_backup");
    let mut v: Vec<PathBuf> = fs::read_dir(root)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.join("manifest.json").is_file()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn cmd_list(data_dir: &Path) -> i32 {
    let all = list_backups(data_dir);
    if all.is_empty() {
        println!("No migrations recorded in {}", data_dir.display());
        return EXIT_NOTHING;
    }
    for p in all {
        let state = read_manifest(&p).and_then(|m| m["state"].as_str().map(str::to_string)).unwrap_or_default();
        println!("{}  [{state}]", p.file_name().unwrap_or_default().to_string_lossy());
    }
    EXIT_OK
}

// --- rollback ---------------------------------------------------------------

fn cmd_rollback(o: &Opts, data_dir: &Path) -> i32 {
    let all = list_backups(data_dir);
    let dir = match &o.backup {
        Some(name) => all.into_iter().find(|p| p.file_name().is_some_and(|n| n.to_string_lossy() == name.as_str())),
        None => all.into_iter().rev().find(|p| {
            read_manifest(p).is_some_and(|m| m["state"].as_str() != Some("rolled-back"))
        }),
    };
    let Some(dir) = dir else {
        println!("No migration to roll back in {}", data_dir.display());
        return EXIT_NOTHING;
    };
    let Some(m) = read_manifest(&dir) else {
        eprintln!("Manifest in {} is unreadable.", dir.display());
        return EXIT_ERROR;
    };
    let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();

    // HKLM keys need administrator rights. Relaunch elevated for this one
    // backup, passing the data folder explicitly so it stays this user's.
    let needs_admin = m["python_clsid_locations"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|l| l["classes"].as_str().is_some_and(|c| c.starts_with("HKLM")));
    if needs_admin && !is_elevated() {
        println!("Restoring machine-wide registry entries needs administrator rights; requesting elevation...");
        return relaunch_elevated(&[
            "rollback",
            "--data-dir",
            &data_dir.to_string_lossy(),
            "--backup",
            &name,
            "--pause",
        ]);
    }

    println!("Rolling back {name}");

    let mut failures = 0;
    // Files that existed before: put them back. Files the migration created: remove.
    for f in m["backed_up"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        match fs::copy(dir.join(f), data_dir.join(f)) {
            Ok(_) => println!("Restored {f}"),
            Err(e) => {
                eprintln!("Could not restore {f}: {e}");
                failures += 1;
            }
        }
    }
    for f in m["created"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        match fs::remove_file(data_dir.join(f)) {
            Ok(()) => println!("Removed {f}"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("Could not remove {f}: {e}");
                failures += 1;
            }
        }
    }

    // Registry: re-import the exported keys, then point the shared ProgID back
    // at the Python CLSID, because the Rust add-in claims the same ProgID.
    for rf in m["reg_files"].as_array().into_iter().flatten() {
        let (Some(file), Some(view)) = (rf["file"].as_str(), rf["view"].as_u64()) else { continue };
        let view = u8::try_from(view).unwrap_or(64);
        let (ok, out) = reg(&["import", &dir.join(file).to_string_lossy()], view);
        if ok {
            println!("Restored registry file {file} ({view}-bit view)");
        } else {
            eprintln!("Could not import {file}: {}", out.trim());
            failures += 1;
        }
    }
    for l in m["python_clsid_locations"].as_array().into_iter().flatten() {
        let (Some(classes), Some(view)) = (l["classes"].as_str(), l["view"].as_u64()) else { continue };
        let view = u8::try_from(view).unwrap_or(64);
        let key = format!("{classes}\\{PROGID}\\CLSID");
        let (ok, out) = reg(&["add", &key, "/ve", "/d", PY_CLSID, "/f"], view);
        if ok {
            println!("Pointed {PROGID} at the Python add-in in {classes} ({view}-bit view)");
        } else {
            eprintln!("Could not update {key}: {}", out.trim());
            failures += 1;
        }
    }

    if failures == 0 {
        update_manifest_state(&dir, "rolled-back");
        println!("\nRolled back. Restart Outlook. Re-run the SpamBayes installer to switch to the Rust add-in again.");
        EXIT_OK
    } else {
        eprintln!("\n{failures} step(s) failed; the backup was kept so you can retry (registry steps need administrator rights).");
        EXIT_ERROR
    }
}
