# SpamBayes Outlook Add-in (Rust)

A native Rust implementation of the SpamBayes Outlook COM add-in. This is a ground-up rewrite of the original Python SpamBayes Outlook2000 plugin, compiled to standalone 64-bit and 32-bit DLLs that load directly into Microsoft Outlook 365 (desktop) without requiring a Python runtime.

**Version:** 0.3.0-alpha.17

## Overview

SpamBayes uses a Bayesian statistical classifier to sort email into ham (good), spam, or unsure. This Rust version provides:

- **Native 64-bit and 32-bit COM add-in** — loads as an in-process DLL, no Python or runtime dependencies. The installer registers the DLL that matches your Outlook bitness
- **Real-time folder monitoring** — watches configured folders via Outlook's `Items.ItemAdd` COM events
- **Timer-based batching** — configurable start delay + interval to batch rapid message arrivals
- **Automatic scoring and filtering** — classifies messages and moves them to configured spam/unsure folders
- **Bounce-back detection** — detects and re-moves pre-scored messages that return to watched folders
- **Calendar spam filtering** — detects meeting/appointment spam with Prompt/Trash/Move actions
- **Ribbon UI** — Spam, Not Spam, Show Clues, and Manager buttons in Outlook's ribbon
- **GTK4 Manager GUI** — standalone configuration and training interface (`spambayes_manager.exe`)
- **Show Clues viewer** — displays token evidence for a selected message's score (`spambayes_clues.exe`)
- **Notification sounds** — WAV playback with priority logic (Ham > Unsure > Spam)
- **Session and lifetime statistics** — counters persisted to JSON across restarts
- **Configuration wizard** — 6-page first-run setup for folder selection and thresholds
- **Training data export** — export to Ham/Spam bucket directories
- **Spam auto-cleanup** — delete old spam based on configurable retention period; runs on a background MAPI worker thread so Outlook's UI stays responsive
- **Training from the Manager** — batch training runs inside Outlook through a file-based handoff (`train_request.json` / `train_status.json`), so the live classifier stays current and 32-bit Outlook is supported
- **Move from Python SpamBayes** — `spambayes_migrate.exe` imports Python settings and the classifier database, unregisters the Python add-in, and can roll back
- **Update check** — periodically compares the installed version with a published manifest and tells you when a newer release exists
- **Single-file installer** — InnoSetup-based, with Outlook-running detection and optional Python migration

## Architecture

The project is organized as a Cargo workspace with five crates:

```
Outlook365/
├── Cargo.toml                  # Workspace manifest (5 member crates)
├── Cargo.lock                  # Locked dependency versions
├── build_all.bat               # Build (x64 + x86) + deploy + GTK4 bundle + installer
├── .cargo/config.toml          # Static CRT linking, default x86_64 target
│
├── crates/
│   ├── spambayes-core/         # Classifier + tokenizer (pure Rust, no Windows deps)
│   ├── spambayes-config/       # INI parsing, config chain, migration, profiles
│   ├── spambayes-storage/      # Database persistence (mmap-backed dbm)
│   ├── spambayes-mapi/         # MAPI session, message store, folder access
│   └── spambayes-addin/        # COM DLL + Manager GUI + Clues viewer + migration tool
│
├── gtk4-bundle/                # GTK4 runtime DLLs bundled for installer
├── installer/
│   ├── spambayes_outlook.iss   # InnoSetup script (x64 + x86 DLLs)
│   ├── install.bat, uninstall.bat  # Manual (non-Inno) install and removal
│   ├── version_manifest.json   # Update-check manifest
│   ├── README.md               # Installer documentation
│   └── output/                 # Built installer EXE
├── scripts/                    # bundle_gtk4.ps1, bump_version.ps1
└── tests/                      # Integration tests
```

### Crate Dependency Hierarchy

```
spambayes-core       (pure Bayesian logic, no Windows deps)
    ↑
spambayes-config     (INI config, folder IDs, profiles, migration)
    ↑
spambayes-storage    (mmap dbm, pickle import, message DB)
    ↑
spambayes-mapi       (MAPI session, store, folder, message)
    ↑
spambayes-addin      (COM DLL — the final artifact Outlook loads)
```

### Crate Responsibilities

| Crate | Purpose |
|-------|---------|
| `spambayes-core` | Bayesian classifier (Robinson-method, chi-squared combining), RFC 2822 MIME tokenizer. Platform-independent. |
| `spambayes-config` | INI file parsing, `AppConfig` structs, `FolderId` types, layered config chain, Python config migration. |
| `spambayes-storage` | Mmap-backed token database, message metadata DB, Python pickle and dumbdbm import, atomic file writes. |
| `spambayes-mapi` | Windows MAPI session management, message store operations, folder enumeration, retry logic, restricted contents-table queries used by spam cleanup. |
| `spambayes-addin` | COM add-in entry point, ribbon UI, toolbar, folder event sinks, filter engine, training engine, timer state machine, notification manager, statistics, cleanup worker, sync detection, update checker, training IPC, GTK4 Manager GUI, Show Clues viewer, `spambayes_migrate` tool. |

## Building

### Prerequisites

- Rust toolchain (stable, latest) with both MSVC targets (`build_all.bat` always builds the x86 DLL):
  ```
  rustup target add x86_64-pc-windows-msvc i686-pc-windows-msvc
  ```
- Visual Studio Build Tools 2019+ (MSVC linker + Windows SDK)
- MSYS2 with GTK4 dev libraries (ucrt64 — for Manager GUI)
- InnoSetup 6 (for installer, optional)

### Build Commands

```cmd
# From the Outlook365/ directory:

# Full pipeline: build x64 + x86 DLLs, Manager, Clues, migrate; deploy; bundle GTK4; build installer
build_all.bat

# Build without deploying to install directory
build_all.bat --no-deploy

# Build the DLLs only (no GUI features)
cargo build --release --target x86_64-pc-windows-msvc --lib
cargo build --release --target i686-pc-windows-msvc --lib

# Build Manager GUI + Clues viewer + migration tool (64-bit only)
cargo build --release --target x86_64-pc-windows-msvc --bin spambayes_manager --bin spambayes_clues --bin spambayes_migrate --features gui

# Run unit tests
cargo test --target x86_64-pc-windows-msvc

# Build installer (requires Inno Setup 6)
"C:\Program Files (x86)\Inno Setup 6\ISCC.exe" installer\spambayes_outlook.iss
```

### Build Output

```
target/x86_64-pc-windows-msvc/release/spambayes_addin.dll     # COM DLL for 64-bit Outlook
target/i686-pc-windows-msvc/release/spambayes_addin.dll       # COM DLL for 32-bit Outlook
target/x86_64-pc-windows-msvc/release/spambayes_manager.exe   # GTK4 Manager GUI
target/x86_64-pc-windows-msvc/release/spambayes_clues.exe     # Show Clues viewer
target/x86_64-pc-windows-msvc/release/spambayes_migrate.exe   # Python migration / rollback
installer/output/SpamBayes_Outlook_Setup_0.3.0a17.exe           # Installer
```

### Key Dependencies

| Crate | Version | Purpose |
|-------|---------|---------|
| `windows` | 0.58 | Win32 API bindings (COM, Registry, MAPI, UI) |
| `thiserror` | 1 | Error type derivation |
| `mailparse` | 0.15 | Email/MIME parsing for tokenizer |
| `memmap2` | 0.9 | Memory-mapped file I/O for storage |
| `indexmap` | 2 | Ordered hash maps for config |
| `gtk4` | 0.9 | GTK4 Rust bindings (Manager GUI, feature-gated) |
| `serde` + `serde_json` | 1 | JSON serialization for statistics |
| `ureq` | 2 | HTTP client for the update check |
| `crossbeam-channel` | 0.5 | Thread-safe message passing |
| `proptest` | 1 | Property-based testing (dev only) |
| `criterion` | 0.5 | Benchmarking (dev only) |

## Installation

### Via Installer (Recommended)

Run `SpamBayes_Outlook_Setup_0.3.0a17.exe` as Administrator. The installer will:
1. Require Outlook to be closed (checks the Outlook mutex and the `OUTLOOK.EXE` process)
2. Detect Outlook bitness, then install and register the matching DLL (`spambayes_addin.dll` for 64-bit, `spambayes_addin_x86.dll` for 32-bit). If bitness cannot be detected, both are registered
3. Install the Manager, Clues viewer, migration tool, and GTK4 runtime to `C:\Program Files\SpamBayes\`
4. If Python SpamBayes is found, offer to import its settings and training data
5. Create Start Menu shortcuts (Manager, Uninstall, and Roll back to Python SpamBayes when applicable)
6. Outlook will load SpamBayes on next startup

The installer requires Windows 10 or later (64-bit) and 32-bit or 64-bit Outlook. The Manager and Clues viewer are always 64-bit. See `Outlook365/installer/README.md` for details.

### Manual Registration

```cmd
REM 64-bit Outlook
regsvr32 "C:\Program Files\SpamBayes\spambayes_addin.dll"
REM 32-bit Outlook
C:\Windows\SysWOW64\regsvr32.exe "C:\Program Files\SpamBayes\spambayes_addin_x86.dll"
```

To unregister, add `/u` to the same command.

## Configuration

Configuration uses a layered INI system stored in `%LOCALAPPDATA%\SpamBayes\`:

| File | Purpose |
|------|---------|
| `default.ini` | Profile-specific settings (`<profile>.ini`; `default.ini` is the fallback) |
| `default_bayes_customize.ini` | Optional hand-edited overrides for all profiles |
| `<profile>_bayes_customize.ini` | Optional hand-edited overrides for one profile |
| `spambayes.db` | Classifier token database |
| `spambayes_msg.db` | Per-message metadata |
| `spambayes_stats.json` | Lifetime statistics |
| `addin_debug.log` | Debug log |

The config chain applies settings in order: **defaults -> default_bayes_customize.ini -> <profile>_bayes_customize.ini -> <profile>.ini** (falls back to `default.ini` if the profile file is missing) (sparse save — only non-default values are written).

### Key Settings

| Section | Key | Description |
|---------|-----|-------------|
| `[Filter]` | `enabled` | Enable/disable real-time filtering |
| `[Filter]` | `watch_folder_ids` | Folders to monitor for new messages |
| `[Filter]` | `spam_folder_id` | Destination for classified spam |
| `[Filter]` | `unsure_folder_id` | Destination for unsure messages |
| `[Filter]` | `spam_threshold` | Score at/above which = spam (default: 90%) |
| `[Filter]` | `unsure_threshold` | Score at/above which = unsure (default: 15%) |
| `[Filter]` | `timer_enabled` | Background timer-based filtering |
| `[Filter]` | `timer_start_delay` | Seconds before first timer fires (minimum 0.4) |
| `[Filter]` | `timer_interval` | Seconds between timer ticks (minimum 0.4) |
| `[Filter]` | `timer_wait_for_sync` | Hold processing until Send/Receive finishes (default: on) |
| `[Filter]` | `startup_scan_max_items` | Newest existing items the startup scan checks per folder (0 = all) |
| `[Filter]` | `startup_settle_seconds` | After sync, wait until watched folders are unchanged this long (default: 30, 0 = off) |
| `[Filter]` | `startup_settle_max_minutes` | Upper limit on the settle wait (default: 15) |
| `[Filter]` | `fast_batch_enabled` | Fast batch mode for very large folders (default: on) |
| `[Filter]` | `fast_batch_threshold` | Folder item count that starts fast batch mode (default: 10000) |
| `[Filter]` | `fast_batch_size` | Items per fast batch (default: 500) |
| `[Filter]` | `fast_batch_pause` | Seconds between fast batches (default: 5.0) |
| `[General]` | `cleanup_enabled` | Auto-delete old spam |
| `[General]` | `cleanup_days` | Retention period for spam folder |
| `[Calendar]` | `calendar_action` | Action for calendar spam (Prompt/Trash/Move) |
| `[Notification]` | `sound_enabled` | Enable notification sounds |

The Manager GUI (launched from the ribbon or Start Menu) provides a visual interface for all settings.

## How It Works

### Startup Sequence

1. Outlook loads `spambayes_addin.dll` via COM (`DllGetClassObject` -> `IClassFactory` -> `AddinCore`)
2. `OnConnection` — stores Application pointer, initializes logger, MAPI session, loads config chain and classifier database
3. `OnStartupComplete` — defers UI and folder hook setup via Windows timers (avoids COM reentrancy)
4. Toolbar timer (1.5s) — creates CommandBar buttons via Outlook Object Model
5. Folder hook timer (2.5s) — resolves watch folders, connects `ItemAdd` event sinks
6. First-run detection — if no config file exists, launches the configuration wizard

### Message Processing Flow

```
New message arrives in watched folder
        |
        v
ItemAdd event fires on Items collection
        |
        v
Timer batching (start delay + interval processing)
        |
        v
Extract message content (MIME or Headers+Body via PropertyAccessor)
        |
        v
Tokenize (headers, body, HTML, URLs, skip-bigrams)
        |
        v
Score with Bayesian classifier (Robinson-method, chi-squared combining)
        |
        v
Classify: Score >= spam_threshold -> Spam
          Score >= unsure_threshold -> Unsure
          Otherwise -> Ham
        |
        v
Perform action: Move to spam/unsure folder, update statistics, play notification
```

### Startup Scan of Existing Items

On startup the add-in also checks items already in the watched folders. This runs on a timer so Outlook stays responsive:

1. **Wait for Send/Receive.** With `timer_wait_for_sync` on, new mail is held until Outlook reports sync complete (or a timeout passes).
2. **Settle wait.** Exchange cached mode can keep downloading a large folder after Send/Receive reports done. The scan waits until every watched folder's item count is unchanged for `startup_settle_seconds`. New mail restarts the wait. `startup_settle_max_minutes` starts the scan regardless.
3. **Paced scan.** After `timer_start_delay`, the scan processes one item per `timer_interval`, newest first. Already-scored ham is skipped without using an interval.
4. **Fast batch mode.** If a folder holds at least `fast_batch_threshold` items, the scan processes `fast_batch_size` items back to back (in short slices that yield to Outlook), then pauses `fast_batch_pause` seconds. Requires background filtering to be enabled.

The delays are clamped to 0.4-60 seconds. A value of 0 used to turn pacing off, which could freeze Outlook on large folders. These settings are on the Manager's Advanced tab.
### Bounce-Back Handling

When watching Exchange-managed folders like "Junk Email", Exchange may move messages back after SpamBayes moves them. The add-in detects these bounced messages by checking for existing score metadata and re-moves them to the correct destination without re-scoring.

### COM Registration

The DLL registers under:
- **CLSID**: `{A3B9E8D1-4F2C-4A6E-B8D7-1234567890AB}`
- **ProgID**: `SpamBayes.OutlookAddin`
- **Outlook Addins**: `HKCU\Software\Microsoft\Office\Outlook\Addins\SpamBayes.OutlookAddin`
- **LoadBehavior**: 3 (load at startup)
- **Threading Model**: Apartment (STA)

## User Interface

### Ribbon Buttons
- **Spam** — mark selected message(s) as spam, train classifier, move to spam folder
- **Not Spam** — mark selected message(s) as ham, train classifier, move back to inbox
- **Show Clues** — launch Clues viewer showing token evidence for the selected message's score
- **Manager** — launch the GTK4 Manager GUI for configuration and training

### Context Menu
- Right-click any message for Spam/Not Spam options

### Manager GUI (spambayes_manager.exe)
- View session and lifetime statistics
- Configure thresholds, folders, and notification settings
- Browse MAPI folder tree for folder selection
- Trigger batch training from configured ham/spam folders
- View classifier database health (token counts, training totals)

## Logging

The add-in writes timestamped diagnostic logs to `%LOCALAPPDATA%\SpamBayes\`:

| Log File | Content |
|----------|---------|
| `addin_debug.log` | COM lifecycle, toolbar, timer events, configuration, errors |
| `folder_monitor.log` | Per-message filtering trail: pickup, classification, action, move result. Started fresh at every Outlook launch. |
| `folder_monitor.prev.log` | The previous launch's `folder_monitor.log`. Replaced at each launch, so only two launches are kept. |

### Log verbosity

The `verbose` setting (`[General] verbose`, or **Advanced > Diagnostics** in the Manager) controls how much `folder_monitor.log` records. Failures and warnings are written at every level.

| Level | Name | What is written |
|-------|------|-----------------|
| 0 | Quiet | One `OUTCOME` line per message that was acted on, written after the move result is known. Also the startup summary and anything that needs attention: `WARNING`, `HOOK FAILED`, `MOVE FAILED`, `CLASSIFY FAILED`, `ACTION SKIPPED`, `BOUNCE`, `CACHED`, `RECOVERY`, `MANUAL SPAM`, `SHOW CLUES`, and an `OUTCOME MANUAL` line per Spam/Not Spam button click. |
| 1 | Normal | Level 0, plus the per-message trail: `PICKUP`, `CLASSIFY`, `ACTION`, `MOVE OK` or `MOVE FAILED`, `DONE`, `SKIP` reasons, `CONFIG`, `PACED`, `SETTLE`. Button clicks write `BUTTON SPAM` or `BUTTON NOT SPAM`, `TRAINED`, `MOVE OK` or `MOVE FAILED`, `DONE`. The `OUTCOME` line is not written, since the trail already says the same thing. |
| 2 | Verbose | Everything: every `ItemAdd` event, subject and sender, scoring details, thresholds, content source, paced-scan steps, timer and sync state. |

Level 0 example (a failed move reads `MOVE FAILED, left in place`):
```
[15:30:45] [PIPE] OUTCOME Spam 87.34% -> moved: 'Win a free iPhone!!!' from 'spammer@evil.com' (Junk Email)
```

Level 1 example:
```
[15:30:45] [PIPE] PICKUP folder='Junk Email' class=IPM.Note sender='spammer@evil.com' subject='Win a free iPhone!!!'
[15:30:45] [PIPE] CLASSIFY Spam score=87.34% (spam>=18.9, unsure>=13.4, 2560 bytes scored)
[15:30:45] [PIPE] ACTION configured for Spam: Move (destination set)
[15:30:45] [PIPE] MOVE OK MailItem.Move succeeded
[15:30:45] [PIPE] DONE 'Win a free iPhone!!!' -> Spam (87.34%)
```

Manual actions (the **Spam**, **Not Spam** and **Show Clues** buttons) are logged in `folder_monitor.log` too. At level 0, each button click writes one `OUTCOME MANUAL` line, and Show Clues writes a `SHOW CLUES` line:
```
[15:31:02] [PIPE] OUTCOME MANUAL Spam button -> trained as spam, moved: 'Cheap meds' from 'Bob'
[15:31:10] [PIPE] SHOW CLUES 'Cheap meds' from 'Bob' -> Spam 99.12%
```

At level 1 and up, a button click writes the full trail instead of the `OUTCOME` line:
```
[15:31:02] [PIPE] BUTTON SPAM 'Cheap meds' from 'Bob'
[15:31:02] [PIPE] TRAINED as spam (73 tokens)
[15:31:02] [PIPE] MOVE OK MailItem.Move succeeded
[15:31:02] [PIPE] DONE 'Cheap meds' -> Spam button, moved
```

Level 2 adds lines such as `ItemAdd FIRED`, `Subject:`, `Sender:`, `Content source:`, `Spam threshold:` and `Processing COMPLETE`.

### Outlook "A program is trying to access email address information" prompt
Outlook shows this prompt when something reads protected properties (message body, sender, recipients) through an object that Outlook does not trust, and Security Center reports the antivirus as missing, off, snoozed or out of date. SpamBayes reads these properties through the `Application` object Outlook hands to the add-in at startup, which Outlook trusts. To find out whether SpamBayes is involved, check these lines:
| Log | Line | Meaning |
|-----|------|---------|
| `addin_debug.log` | `OnConnection: trusted Application stored=true` | The trusted object is in use. `false` means the add-in fell back to an untrusted one. |
| `addin_debug.log` and `folder_monitor.log` | `AV status: overall=GOOD ...` | Windows Security Center health for the antivirus, plus each registered product with its state and signature status. Anything other than `GOOD`, or a product that is `OFF`, `SNOOZED`, `EXPIRED` or `OUT-OF-DATE`, lets Outlook show the prompt for any add-in. |
| `folder_monitor.log` | `[PIPE] COM GUARDED read of 'Body' at file.rs:123 (n=1, trusted_app_set=true)` | A protected property was read. The first 25 reads are logged, then every 200th. Written at every verbosity level. |
| `folder_monitor.log` | `[PIPE] COM GUARDED SLOW read of ... took N ms at file.rs:123` | A protected read took 1 second or more, which means a prompt was probably waiting for an answer. This is the call that raised it. |
If the antivirus status is not `GOOD`, update or re-enable the antivirus (for Defender: Windows Security > Virus & threat protection > Protection updates). The add-in only reports the status and does not change it. You can also check **File > Options > Trust Center > Trust Center Settings > Programmatic Access** in Outlook. Choosing "Never warn me" there hides the prompt but is not recommended.
## Security

- **Snyk SAST**: 0 issues found in Rust code
- **Static CRT linking**: No runtime DLL dependencies (self-contained binary)
- **Memory safety**: Rust ownership model prevents buffer overflows and use-after-free
- **COM safety**: Unsafe blocks are confined to COM vtable implementations with documented invariants
- **Local processing**: Email is classified locally and never sent anywhere. The only network request is the update check, which downloads a small version manifest and sends no mail data

## Migration from Python SpamBayes

The installer detects Python SpamBayes and offers to run `spambayes_migrate.exe`:
- **Configuration** — copies the Python INI from `%APPDATA%\SpamBayes\` (or `C:\spambayes`) to `%LOCALAPPDATA%\SpamBayes\default.ini`
- **Classifier database** — converts the Python dumbdbm (`.db.dir/.dat`) or pickle (`.pck`) database to `spambayes.db`
- **Python add-in** — unregistered so only one SpamBayes filters mail
- **Backup and rollback** — everything replaced is saved under `%LOCALAPPDATA%\SpamBayes\migration_backup\`. Use the Start Menu shortcut or `spambayes_migrate rollback` to undo

Per-message history is not imported. The tool can also be run by hand: `spambayes_migrate detect | migrate | list | rollback`.

## Compatibility

- **Outlook**: Microsoft 365, 2021, 2019, 2016 (64-bit and 32-bit)
- **Windows**: 10, 11 (64-bit)
- **Account types**: Exchange, Outlook.com/Hotmail, IMAP

## Project Status

This is an active development project (alpha). Current stats:
- 5 workspace crates, 80+ Rust source files
- 750+ unit and property tests across all crates
- 64 implemented features (see `Outlook365/docs/RUST_ADDIN_STATS.md`)

## Author

**cyberblob/Doug Farrell** — Complete ground-up rewrite in Rust. No code from the original Python SpamBayes project is present in this implementation.

## License

**GNU Affero General Public License v3.0 (AGPL-3.0)**

Copyright (C) 2026 Douglas Farrell

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU Affero General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version.

This program is distributed in the hope that it will be useful, but WITHOUT ANY
WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
PARTICULAR PURPOSE. See the GNU Affero General Public License for more details.

The AGPL is a strong copyleft license. Any distributed or network-deployed
derivative work must also be released under the AGPL with complete corresponding
source code. See [`LICENSE`](./LICENSE) for the full legal text and
[`LICENSE.md`](./LICENSE.md) for a plain-language summary.

For use under different terms, a separate commercial license is required from
the copyright holder.

---

*This project implements the same Bayesian spam classification algorithm described in Paul Graham's "A Plan for Spam" (2002) and the subsequent SpamBayes research. The implementation is entirely original Rust code with no source derived from the Python SpamBayes project.*
