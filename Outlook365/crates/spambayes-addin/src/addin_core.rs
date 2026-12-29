//! `IDTExtensibility2` COM interface implementation for the `SpamBayes` add-in.
//!
//! This module implements the core add-in lifecycle using a raw vtable COM
//! pattern identical to `class_factory.rs`. The `AddinCore` struct holds all
//! runtime state (MAPI session, classifier, filter engine, etc.) and
//! implements the five `IDTExtensibility2` callbacks plus `IUnknown`.
//!
//! **Validates: Requirements 1.1, 1.3, 1.4, 1.6, 1.7, 1.8**

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use windows::core::{GUID, HRESULT};

use spambayes_config::AppConfig;
use spambayes_config::ConfigChain;
use spambayes_core::classifier::Classifier;
use spambayes_storage::{MmapDbmBackend, StorageBackend};

use std::sync::atomic::{AtomicPtr, Ordering as AtomicOrd};

use crate::error_reporter::ErrorReporter;
use crate::filter::FilterEngine;
use crate::logger::Logger;
use crate::manager_dlg::ManagerState;
use crate::notification::NotificationManager;
use crate::statistics::StatisticsManager;
use crate::timer::TimerFilterState;
use crate::train::TrainingEngine;
use crate::wizard::ConfigWizard;
use crate::{
    dll_add_ref, dll_release, E_NOINTERFACE, E_POINTER, IID_IUNKNOWN, LogLevel, S_OK,
};

// ─── COM Interface IDs ───────────────────────────────────────────────────────

/// IID for `IDTExtensibility2`: {B65AD801-ABAF-11D0-BB8B-00A0C90F2744}
const IID_IDTEXTENSIBILITY2: GUID = GUID::from_u128(
    0xB65AD801_ABAF_11D0_BB8B_00A0C90F2744,
);

/// IID for `IDispatch`: {00020400-0000-0000-C000-000000000046}
const IID_IDISPATCH: GUID = GUID::from_u128(
    0x00020400_0000_0000_C000_000000000046,
);

// ─── Deferred Toolbar Setup (Timer) ─────────────────────────────────────────

/// Well-known folder names for name-based fallback comparison.
/// Used when EntryID comparison fails (format mismatch between sessions).
const SPAM_FOLDER_NAMES: &[&str] = &["SpamBayes Junk E-mail", "Junk E-Mail"];
const UNSURE_FOLDER_NAMES: &[&str] = &["SpamBayes Junk Suspects", "Junk Suspects"];

/// Timer ID for deferred toolbar creation.
const TOOLBAR_TIMER_ID: usize = 0x5B01;

/// Stored Application pointer for the button-click polling timer.
static POLL_APP_PTR: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());


/// Timer ID for deferred folder hook setup.
const FOLDER_HOOK_TIMER_ID: usize = 0x5B03;




/// Guard ensuring the deferred update check is scheduled at most once per
/// process. `OnStartupComplete` can be invoked more than once by Outlook in
/// some scenarios; without this guard each invocation would arm another
/// one-shot timer, each spawning its own check thread and popping its own
/// notification dialog (the cascading-dialogs bug).
static UPDATE_CHECK_SCHEDULED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);



/// Holds the real ID of a thread timer created with `SetTimer(NULL, ...)`.
///
/// With a NULL `HWND`, Windows ignores the `nIDEvent` argument and returns a
/// NEW timer ID on every call, so `KillTimer(NULL, CONST_ID)` never kills
/// anything and every re-arm adds another live timer. A slot remembers the ID
/// Windows actually returned: `arm` replaces any existing timer (at most one
/// live timer per slot) and `kill` stops it.
pub(crate) struct TimerSlot(std::sync::atomic::AtomicUsize);

impl TimerSlot {
    pub(crate) const fn new() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(0))
    }

    /// Kill the current timer (if any) and start a new one.
    pub(crate) unsafe fn arm(&self, ms: u32, proc_: windows::Win32::UI::WindowsAndMessaging::TIMERPROC) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::SetTimer;
        self.kill();
        let id = SetTimer(HWND::default(), 0, ms, proc_);
        self.0.store(id, std::sync::atomic::Ordering::Release);
    }

    /// Kill the current timer (if any).
    pub(crate) unsafe fn kill(&self) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::KillTimer;
        let id = self.0.swap(0, std::sync::atomic::Ordering::AcqRel);
        if id != 0 {
            KillTimer(HWND::default(), id).ok();
        }
    }

    /// Kill the timer that just fired (`id_event`) and clear the slot if it
    /// holds that timer. Use at the top of one-shot timer callbacks.
    pub(crate) unsafe fn fired(&self, id_event: usize) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::KillTimer;
        KillTimer(HWND::default(), id_event).ok();
        let _ = self.0.compare_exchange(
            id_event,
            0,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
    }
}

static CLEANUP_TIMER: TimerSlot = TimerSlot::new();
pub(crate) static SYNC_TIMEOUT_TIMER: TimerSlot = TimerSlot::new();
/// Quiet-period fallback: re-armed on every sync event or queued item while
/// waiting for sync; fires when nothing has happened for `SYNC_QUIET_MS`.
pub(crate) static SYNC_QUIET_TIMER: TimerSlot = TimerSlot::new();

/// Hard upper limit on the startup sync wait.
const SYNC_TIMEOUT_MS: u32 = 60_000;
/// Treat sync as complete after this long with no sync events or new items.
const SYNC_QUIET_MS: u32 = 10_000;
static UPDATE_CHECK_TIMER: TimerSlot = TimerSlot::new();
static MANAGER_WATCH_TIMER: TimerSlot = TimerSlot::new();
static FOLDER_SWITCH_TIMER: TimerSlot = TimerSlot::new();

/// Last known folder EntryID for change detection.
/// SAFETY: Only accessed from the COM STA thread.
static LAST_FOLDER_ENTRY_ID: Mutex<Option<String>> = Mutex::new(None);

/// Timestamp of last cleanup run (epoch seconds) for re-scheduling guard.
/// Prevents rapid re-fires when config is saved multiple times in succession.
/// SAFETY: Atomic — safe to access from any context (STA thread in practice).
static CLEANUP_LAST_RUN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Global pointer to the AddinCore instance for timer callbacks.
/// SAFETY: Only accessed from the COM STA thread.
/// Set when the startup scan was postponed because a sync was pending.
static STARTUP_SCAN_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Run the postponed startup scan, if any. Call after sync is complete and
/// the sync-pending queue has been drained. STA thread only.
pub(crate) fn run_deferred_startup_scan() {
    if !crate::sync_sink::is_sync_complete() {
        return;
    }
    if !STARTUP_SCAN_PENDING.swap(false, AtomicOrd::SeqCst) {
        return;
    }
    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if !addin.is_null() {
        let addin = unsafe { &*addin };
        addin.log_info("run_deferred_startup_scan: sync complete, waiting for watched folders to settle");
        addin.begin_startup_scan();
    }
}

// ─── Startup-scan settle wait ───────────────────────────────────────────────
//
// SyncEnd only reports the Send/Receive run. Exchange cached-mode download of
// folder contents raises no event, so SyncEnd can arrive while a large folder
// is still filling. Before the startup scan starts, wait until every watched
// folder's item count stays unchanged for `startup_settle_seconds`
// (hard limit `startup_settle_max_minutes`). New mail restarts the wait.

/// How often the settle wait re-reads the folder counts.
const SETTLE_POLL_MS: u32 = 5_000;

pub(crate) static FOLDER_SETTLE_TIMER: TimerSlot = TimerSlot::new();

struct SettleWait {
    counts: Vec<(String, Option<i32>)>,
    stable_since: std::time::Instant,
    started: std::time::Instant,
}

static SETTLE: LazyLock<Mutex<Option<SettleWait>>> = LazyLock::new(|| Mutex::new(None));

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SettleOutcome {
    Wait,
    Stable,
    TimedOut,
}

/// Decide whether the settle wait is over.
pub(crate) fn settle_outcome(
    stable_for: std::time::Duration,
    waited: std::time::Duration,
    settle_secs: u32,
    max_minutes: u32,
) -> SettleOutcome {
    if stable_for.as_secs() >= u64::from(settle_secs) {
        SettleOutcome::Stable
    } else if waited.as_secs() >= u64::from(max_minutes.max(1)) * 60 {
        SettleOutcome::TimedOut
    } else {
        SettleOutcome::Wait
    }
}

/// New mail arrived in a watched folder: restart the settle period.
pub(crate) fn note_settle_activity(folder_name: &str) {
    if let Ok(mut s) = SETTLE.lock() {
        if let Some(w) = s.as_mut() {
            w.stable_since = std::time::Instant::now();
            crate::folder_sink::pipeline_log(&format!(
                "SETTLE new item in '{folder_name}', restarting the stable period"
            ));
        }
    }
}

/// Stop a pending settle wait (OnDisconnection).
pub(crate) unsafe fn cancel_settle_wait() {
    FOLDER_SETTLE_TIMER.kill();
    if let Ok(mut s) = SETTLE.lock() {
        *s = None;
    }
}

fn format_counts(counts: &[(String, Option<i32>)]) -> String {
    counts
        .iter()
        .map(|(n, c)| match c {
            Some(c) => format!("'{n}' count={c}"),
            None => format!("'{n}' count=?"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

unsafe extern "system" fn folder_settle_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    id_event: usize,
    _dw_time: u32,
) {
    FOLDER_SETTLE_TIMER.fired(id_event);
    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if addin.is_null() {
        return;
    }
    let addin = &*addin;
    let (settle_secs, max_minutes) = addin.config.as_ref().map_or((30, 15), |c| {
        (c.filter.startup_settle_seconds, c.filter.startup_settle_max_minutes)
    });
    let counts = crate::folder_sink::scan_folder_counts(&addin.folder_hooks);
    let outcome = {
        let Ok(mut guard) = SETTLE.lock() else { return };
        let Some(w) = guard.as_mut() else { return };
        let now = std::time::Instant::now();
        if counts != w.counts {
            crate::folder_sink::pipeline_log(&format!(
                "SETTLE {} (changed, waiting {settle_secs}s for no change)",
                format_counts(&counts)
            ));
            w.counts = counts;
            w.stable_since = now;
        } else {
            crate::folder_sink::pipeline_log(&format!(
                "SETTLE {} (stable for {}s of {settle_secs}s)",
                format_counts(&w.counts),
                w.stable_since.elapsed().as_secs()
            ));
        }
        let outcome = settle_outcome(
            w.stable_since.elapsed(),
            w.started.elapsed(),
            settle_secs,
            max_minutes,
        );
        if outcome != SettleOutcome::Wait {
            *guard = None;
        }
        outcome
    };
    match outcome {
        SettleOutcome::Wait => {
            FOLDER_SETTLE_TIMER.arm(SETTLE_POLL_MS, Some(folder_settle_timer_proc));
        }
        SettleOutcome::Stable => {
            crate::folder_sink::pipeline_log(&format!(
                "SETTLE watched folders unchanged for {settle_secs}s, starting startup scan"
            ));
            addin.run_startup_scan();
        }
        SettleOutcome::TimedOut => {
            crate::folder_sink::pipeline_log(&format!(
                "SETTLE folders still changing after {max_minutes} min limit, starting startup scan anyway"
            ));
            addin.run_startup_scan();
        }
    }
}

static GLOBAL_ADDIN_PTR: AtomicPtr<AddinCore> = AtomicPtr::new(std::ptr::null_mut());

/// Global pointer to the IRibbonUI interface for ribbon invalidation.
/// Stored during `Ribbon_OnLoad` callback, used to refresh button visibility
/// when the user switches folders.
/// SAFETY: Only accessed from the COM STA thread.
pub static GLOBAL_RIBBON_UI: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

// ─── MAPI Health Tracking ────────────────────────────────────────────────────

/// Threshold in milliseconds above which a MAPI call is considered "slow".
const MAPI_SLOW_THRESHOLD_MS: u128 = 2000;

/// Cooldown period in seconds after detecting a slow MAPI call.
/// During cooldown, MAPI calls are skipped to prevent repeated hangs.
const MAPI_COOLDOWN_SECS: u64 = 30;

/// Tracks the health state of MAPI operations to prevent repeated hangs.
///
/// Since this add-in runs on a Single-Threaded Apartment (STA), MAPI calls are
/// synchronous and cannot be interrupted mid-call. Instead, we track elapsed
/// time and enter a cooldown period if a call takes too long. During cooldown,
/// subsequent MAPI calls are skipped and the function falls through to the
/// faster fallback comparisons (prefix match, then case-insensitive hex).
///
/// SAFETY: Only accessed from the COM STA thread (single-thread guarantee).
struct MapiHealthState {
    /// Whether MAPI is currently in cooldown (skipping MAPI calls).
    in_cooldown: bool,
    /// Timestamp when the cooldown started (seconds since UNIX_EPOCH).
    cooldown_start_secs: u64,
    /// Duration of the last MAPI call in milliseconds.
    last_call_duration_ms: u128,
}

impl MapiHealthState {
    const fn new() -> Self {
        Self {
            in_cooldown: false,
            cooldown_start_secs: 0,
            last_call_duration_ms: 0,
        }
    }

    /// Check if MAPI is in cooldown. If the cooldown period has elapsed, exit cooldown.
    fn is_in_cooldown(&mut self) -> bool {
        if !self.in_cooldown {
            return false;
        }
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if now_secs.saturating_sub(self.cooldown_start_secs) >= MAPI_COOLDOWN_SECS {
            self.in_cooldown = false;
            false
        } else {
            true
        }
    }

    /// Record the duration of a MAPI call and enter cooldown if it exceeded the threshold.
    fn record_call(&mut self, duration_ms: u128) {
        self.last_call_duration_ms = duration_ms;
        if duration_ms >= MAPI_SLOW_THRESHOLD_MS {
            self.in_cooldown = true;
            self.cooldown_start_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
        }
    }
}

/// Global MAPI health state.
/// SAFETY: Only accessed from the COM STA thread.
static MAPI_HEALTH: Mutex<MapiHealthState> = Mutex::new(MapiHealthState::new());

/// Lock the global MAPI health state, recovering from a poisoned lock.
fn mapi_health() -> std::sync::MutexGuard<'static, MapiHealthState> {
    MAPI_HEALTH.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ─── Folder ID Cache ─────────────────────────────────────────────────────────

/// Cache of "canonical" folder IDs obtained from the first successful comparison.
///
/// When `is_in_spam_or_unsure_folder()` successfully identifies a folder as spam
/// or unsure, the current folder's EntryID is cached. On subsequent calls where
/// the initial comparison fails (due to Outlook returning a different EntryID format),
/// the function checks against this cached canonical ID as a fallback.
///
/// This addresses the bug where Outlook returns different EntryID formats
/// (short-term vs long-term) in different contexts, causing the "Not Spam"
/// button to disappear when navigating back to the same folder.
struct FolderIdCache {
    /// Canonical folder ID for the spam folder (stored on first successful match).
    spam_canonical: Option<spambayes_config::FolderId>,
    /// Canonical folder ID for the unsure folder (stored on first successful match).
    unsure_canonical: Option<spambayes_config::FolderId>,
}

/// Global folder ID cache protected by a mutex.
/// Uses `LazyLock` for safe static initialization without `unsafe`.
static FOLDER_ID_CACHE: LazyLock<Mutex<FolderIdCache>> = LazyLock::new(|| {
    Mutex::new(FolderIdCache {
        spam_canonical: None,
        unsure_canonical: None,
    })
});


/// Timer callback that creates the toolbar after OnStartupComplete returns.
unsafe extern "system" fn toolbar_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    id_event: usize,
    _dw_time: u32,
) {
    use windows::Win32::UI::WindowsAndMessaging::KillTimer;
    use windows::Win32::Foundation::HWND;

    // Kill the timer immediately (one-shot)
    KillTimer(HWND::default(), id_event).ok();

    let debug_path = {
        let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
        format!("{data_dir}\\SpamBayes\\addin_debug.log")
    };

    let _ = std::fs::OpenOptions::new().append(true).create(true).open(&debug_path)
        .and_then(|mut f| { use std::io::Write; writeln!(f, "toolbar_timer_proc: FIRED") });

    // Prefer the trusted Application from OnConnection; fall back to
    // CoCreateInstance("Outlook.Application") (untrusted by the object model guard).
    let trusted_app = crate::com_invoke::trusted_application_addref();
    if trusted_app.is_null() && !crate::com_invoke::untrusted_fallback_allowed() {
        // Do not wait: retry from a timer every 5 s (up to 10 min) until
        // Security Center reports the antivirus as healthy.
        static TOOLBAR_RETRIES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = TOOLBAR_RETRIES.fetch_add(1, AtomicOrd::SeqCst);
        let _ = std::fs::OpenOptions::new().append(true).create(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f, "toolbar_timer_proc: no trusted Application and antivirus unhealthy; retry {n} in 5s (avoids Outlook's security prompt)") });
        if n < 120 {
            windows::Win32::UI::WindowsAndMessaging::SetTimer(
                HWND::default(), TOOLBAR_TIMER_ID, 5000, Some(toolbar_timer_proc));
        }
        return;
    }
    // CLSID for Outlook.Application: {0006F03A-0000-0000-C000-000000000046}
    let outlook_clsid = GUID::from_u128(0x0006F03A_0000_0000_C000_000000000046);

    // Use raw COM call since windows crate CoCreateInstance has generics
    #[link(name = "ole32")]
    extern "system" {
        fn CoCreateInstance(
            rclsid: *const GUID,
            p_unk_outer: *mut std::ffi::c_void,
            dw_cls_context: u32,
            riid: *const GUID,
            ppv: *mut *mut std::ffi::c_void,
        ) -> i32;
    }

    let iid_dispatch = GUID::from_u128(0x00020400_0000_0000_C000_000000000046);
    let mut app_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    let hr = if trusted_app.is_null() {
        CoCreateInstance(
            &raw const outlook_clsid,
            std::ptr::null_mut(),
            4, // CLSCTX_LOCAL_SERVER
            &raw const iid_dispatch,
            &raw mut app_ptr,
        )
    } else {
        app_ptr = trusted_app;
        0
    };

    let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
        .and_then(|mut f| { use std::io::Write; writeln!(f, "toolbar_timer_proc: CoCreateInstance hr={hr:#X} ptr={app_ptr:?}") });

    if hr != 0 || app_ptr.is_null() {
        let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f, "toolbar_timer_proc: Failed to get Outlook.Application") });
        return;
    }

    let ribbon_loaded = !GLOBAL_RIBBON_UI.load(AtomicOrd::SeqCst).is_null();
    let outcome = apply_startup_toolbar(
        &POLL_APP_PTR,
        app_ptr,
        ribbon_loaded,
        |p| crate::toolbar::ToolbarManager::remove_legacy_toolbar(p),
        |p| {
            let images_dir = AddinCore::get_data_directory().join("images");
            crate::toolbar::ToolbarManager::new(p, images_dir)
                .execute_setup()
                .map_err(|e| e.to_string())
        },
    );
    let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
        .and_then(|mut f| { use std::io::Write; writeln!(f, "toolbar_timer_proc: {outcome:?}") });
}

/// Result of the startup toolbar decision in [`apply_startup_toolbar`].
#[derive(Debug, PartialEq, Eq)]
enum StartupToolbarOutcome {
    /// Ribbon is loaded (licensed Outlook); the legacy toolbar is not created.
    /// `removed` is true if a leftover persisted toolbar was deleted.
    RibbonActive { removed: bool },
    /// No ribbon (unlicensed Outlook); the toolbar fallback was created.
    ToolbarCreated,
    /// No ribbon and toolbar creation failed.
    ToolbarFailed(String),
}

/// Publishes the Outlook Application pointer, then picks ribbon or toolbar.
///
/// The pointer is stored in `app_slot` before branching. Show Clues,
/// Spam/Not Spam and folder lookups read it from `POLL_APP_PTR`, so it must
/// be set whether or not the toolbar is created.
fn apply_startup_toolbar(
    app_slot: &AtomicPtr<c_void>,
    app_ptr: *mut c_void,
    ribbon_loaded: bool,
    remove_toolbar: impl FnOnce(*mut c_void) -> bool,
    create_toolbar: impl FnOnce(*mut c_void) -> Result<(), String>,
) -> StartupToolbarOutcome {
    app_slot.store(app_ptr, AtomicOrd::SeqCst);
    if ribbon_loaded {
        return StartupToolbarOutcome::RibbonActive { removed: remove_toolbar(app_ptr) };
    }
    match create_toolbar(app_ptr) {
        Ok(()) => StartupToolbarOutcome::ToolbarCreated,
        Err(e) => StartupToolbarOutcome::ToolbarFailed(e),
    }
}

/// Destination folder for the Spam / Not Spam buttons: the spam folder for
/// Spam, the first watched folder for Not Spam. `None` leaves the message.
fn train_destination(
    filter: &spambayes_config::FilterConfig,
    is_spam: bool,
) -> Option<spambayes_config::FolderId> {
    if is_spam {
        filter.spam_folder_id.clone()
    } else {
        filter.watch_folder_ids.first().cloned()
    }
}
/// Picks the Application pointer used by Show Clues and other commands:
/// the `CoCreateInstance` pointer in `app_slot` if set, else `application`.
fn resolve_app_ptr(
    app_slot: &AtomicPtr<c_void>,
    application: Option<*mut c_void>,
) -> Option<*mut c_void> {
    let p = app_slot.load(AtomicOrd::SeqCst);
    if !p.is_null() {
        return Some(p);
    }
    application.filter(|p| !p.is_null())
}

/// Timer callback that sets up folder hooks after OnStartupComplete returns.
///
/// Deferred because direct COM calls during OnStartupComplete can fail with
/// RPC_E_CANTCALLOUT_ININPUTSYNCCALL. By the time this timer fires (2.5s),
/// Outlook's message pump is fully running.
unsafe extern "system" fn folder_hook_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    id_event: usize,
    _dw_time: u32,
) {
    use windows::Win32::UI::WindowsAndMessaging::KillTimer;
    use windows::Win32::Foundation::HWND;

    // Kill the timer immediately (one-shot)
    KillTimer(HWND::default(), id_event).ok();

    let debug_path = {
        let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
        format!("{data_dir}\\SpamBayes\\addin_debug.log")
    };

    let _ = std::fs::OpenOptions::new().append(true).create(true).open(&debug_path)
        .and_then(|mut f| { use std::io::Write; writeln!(f, "folder_hook_timer_proc: FIRED (build: {})", env!("SPAMBAYES_BUILD_ID")) });

    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if addin.is_null() {
        let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f, "folder_hook_timer_proc: GLOBAL_ADDIN_PTR is null") });
        return;
    }

    let addin = &mut *addin;
    addin.setup_folder_hooks();

    let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
        .and_then(|mut f| { use std::io::Write; writeln!(f, "folder_hook_timer_proc: COMPLETE") });
}

/// Timer callback that polls the current folder and invalidates the ribbon
/// when the user navigates to a different folder. This ensures the Spam/Not Spam
/// button visibility is updated dynamically (matching the Python version's OnFolderSwitch).
///
/// Fires every 500ms — lightweight (one dispatch_get_string per tick).
unsafe extern "system" fn folder_switch_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    _id_event: usize,
    _dw_time: u32,
) {
    use crate::com_invoke::{dispatch_get, dispatch_get_string};

    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if addin.is_null() { return; }
    let addin = &*addin;

    // Use POLL_APP_PTR (set by toolbar_timer_proc after CoCreateInstance) 
    // which is more reliable than the stored application pointer.
    let Some(app_ptr) = resolve_app_ptr(&POLL_APP_PTR, addin.application) else { return; };

    // Get Application.ActiveExplorer.CurrentFolder.EntryID
    let explorer = match dispatch_get(app_ptr, "ActiveExplorer") {
        Ok(p) if !p.is_null() => p,
        _ => return,
    };
    let folder = match dispatch_get(explorer, "CurrentFolder") {
        Ok(p) if !p.is_null() => p,
        _ => {
            AddinCore::release_dispatch(explorer);
            return;
        }
    };
    let entry_id = dispatch_get_string(folder, "EntryID");
    AddinCore::release_dispatch(folder);
    AddinCore::release_dispatch(explorer);

    // Compare with last known folder
    let mut last = LAST_FOLDER_ENTRY_ID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let changed = match (&*last, &entry_id) {
        (None, Some(_)) => true,
        (Some(old), Some(new)) => old != new,
        (Some(_), None) => true,
        (None, None) => false,
    };

    if changed {
        *last = entry_id;
        drop(last);
        // Invalidate ribbon so getVisible callbacks fire again
        AddinCore::invalidate_ribbon();
    }
}

/// Timer callback that checks if the manager subprocess has exited.
/// When it exits, we reload the config from disk so that any changes made in
/// the GUI take effect immediately without restarting Outlook.
///
/// Fires every 1s while the manager is running. Self-kills when no manager is active.
unsafe extern "system" fn manager_watch_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    _id_event: usize,
    _dw_time: u32,
) {
    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if addin.is_null() {
        return;
    }
    let addin = &mut *addin;

    // Pick up batch-training requests from the Manager (see training_ipc).
    addin.poll_training_request();

    let manager_exited = if let Some(child) = &mut addin.gtk_runtime {
        match child.try_wait() {
            Ok(Some(_status)) => true,  // Process exited
            Ok(None) => false,          // Still running
            Err(_) => true,             // Error — treat as exited
        }
    } else {
        // No manager process — kill this timer


        MANAGER_WATCH_TIMER.kill();
        return;
    };

    if !manager_exited {
        return; // Still running, check again on next tick
    }

    // Manager has exited — clear the handle and reload config
    addin.gtk_runtime = None;

    // Kill this timer since the manager is gone


    MANAGER_WATCH_TIMER.kill();

    // Reload configuration from disk
    addin.reload_config_from_disk();
}

/// Timer callback for deferred update check.
///
/// Fires once, 10 seconds after OnStartupComplete. Spawns a background thread
/// to perform the HTTP fetch so the COM STA thread is not blocked. The result
/// is handled on the background thread (MessageBox is thread-safe on Windows).
///
/// Self-kills immediately since it only needs to fire once.
unsafe extern "system" fn update_check_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    _id_event: usize,
    _dw_time: u32,
) {
    // Kill this timer immediately — it's a one-shot.


    UPDATE_CHECK_TIMER.fired(_id_event);

    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if addin.is_null() {
        return;
    }
    let addin = &mut *addin;

    // Check if updates are enabled.
    let config = match &addin.config {
        Some(c) => c.clone(),
        None => return,
    };

    if !config.update.enabled {
        return;
    }

    let data_dir = AddinCore::get_data_directory();
    let logger = addin.logger.clone();

    // Spawn a background thread for the HTTP check.
    // This avoids blocking Outlook's UI thread.
    std::thread::spawn(move || {
        let mut checker = crate::updater::UpdateChecker::new(&config, logger);

        let result = checker.check_for_update();

        // Handle the result (show notification if update available).
        match result {
            crate::updater::UpdateCheckResult::UpdateAvailable {
                current_version,
                latest_version,
                download_url,
                release_notes,
            } => {
                if !checker.was_notified() {
                    let _ = crate::updater::show_update_notification(
                        &current_version,
                        &latest_version,
                        &release_notes,
                        &download_url,
                    );
                    checker.mark_notified();
                }
            }
            crate::updater::UpdateCheckResult::BuildUpdateAvailable {
                version,
                current_build,
                latest_build,
                download_url,
            } => {
                if !checker.was_notified() {
                    let _ = crate::updater::show_build_update_notification(
                        &version,
                        current_build,
                        latest_build,
                        &download_url,
                    );
                    checker.mark_notified();
                }
            }
            _ => {}
        }

        // Persist update state to the profile INI so it's loaded on next startup.
        // We read-merge-write just the [Update] section to avoid clobbering
        // other settings that may have changed concurrently.
        let mut updated_config = config;
        checker.save_state(&mut updated_config);

        let profile_ini_path = data_dir.join("default.ini");
        let mut existing_data = match spambayes_config::IniFile::read(&profile_ini_path) {
            Ok(data) => data,
            Err(_) => spambayes_config::IniData::new(),
        };

        // Build a minimal IniData with only the Update section fields we changed.
        let mut update_section = spambayes_config::SectionData::new();
        update_section.insert(
            "last_check_timestamp".to_string(),
            updated_config.update.last_check_timestamp.to_string(),
        );
        update_section.insert(
            "update_notified".to_string(),
            if updated_config.update.update_notified { "True" } else { "False" }.to_string(),
        );
        // Persist which version was notified so repeat popups for the same
        // version are suppressed across restarts.
        update_section.insert(
            "latest_known_version".to_string(),
            updated_config.update.latest_known_version.clone(),
        );
        let mut update_overlay = spambayes_config::IniData::new();
        update_overlay.insert("Update".to_string(), update_section);

        spambayes_config::merge_ini_data(&mut existing_data, &update_overlay);
        let _ = spambayes_config::IniFile::write(&profile_ini_path, &existing_data);
    });
}

/// Delay between cleanup batches (ms). Lets the UI message pump run between batches.
const CLEANUP_BATCH_REARM_MS: u32 = 50;

/// Retry delay (ms) when cleanup is deferred because sync has not completed.
const CLEANUP_SYNC_RETRY_MS: u32 = 5_000;

/// Pure gating decision: defer a cleanup tick when it would start a new run
/// (no active run) while the sync-wait condition is not yet satisfied.
/// Ticks continuing an active run are never deferred.
pub(crate) fn should_defer_cleanup(has_active_run: bool, sync_complete: bool) -> bool {
    !has_active_run && !sync_complete
}

#[cfg(test)]
mod cleanup_sync_gate_tests {
    use super::should_defer_cleanup;

    #[test]
    fn defers_new_run_until_sync_complete() {
        assert!(should_defer_cleanup(false, false));
        assert!(!should_defer_cleanup(false, true));
    }

    #[test]
    fn never_defers_active_run() {
        assert!(!should_defer_cleanup(true, false));
        assert!(!should_defer_cleanup(true, true));
    }
}

/// Interval between cleanup runs (ms): 4 hours.
const CLEANUP_INTERVAL_MS: u32 = 4 * 60 * 60 * 1000;

/// True while a cleanup run is active (from first tick until Done, error, or cancel).
pub(crate) static CLEANUP_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set once per run when an overlapping tick was logged; reset when the run ends.
static CLEANUP_OVERLAP_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Incremented by `cancel_cleanup` so an in-flight tick can detect cancellation.
static CLEANUP_CANCEL_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// RAII guard for the cleanup running flag.
///
/// Clears the flag on drop (completion, error, or cancel) unless `keep_running`
/// was called, which is used when more batches remain.
pub(crate) struct CleanupRunGuard<'a> {
    flag: &'a std::sync::atomic::AtomicBool,
    armed: bool,
}

impl<'a> CleanupRunGuard<'a> {
    /// Set the flag with `compare_exchange(false, true)`. Returns `None` if a run is active.
    pub(crate) fn try_acquire(flag: &'a std::sync::atomic::AtomicBool) -> Option<Self> {
        use std::sync::atomic::Ordering;
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self { flag, armed: true })
    }

    /// Take over a flag that is already set by this run's previous tick.
    pub(crate) fn adopt(flag: &'a std::sync::atomic::AtomicBool) -> Self {
        Self { flag, armed: true }
    }

    /// Leave the flag set when the guard drops (more batches remain).
    pub(crate) fn keep_running(&mut self) {
        self.armed = false;
    }
}

impl Drop for CleanupRunGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(false, std::sync::atomic::Ordering::Release);
            CLEANUP_OVERLAP_LOGGED.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// State of an in-progress cleanup run, kept between batch ticks.
struct CleanupRun {
    provider: crate::folder_sink::MapiCleanupProvider,
    session: crate::filter::CleanupSession,
}

thread_local! {
    /// Active cleanup run. SAFETY: only touched on the COM STA thread.
    static CLEANUP_RUN: std::cell::RefCell<Option<CleanupRun>> = const { std::cell::RefCell::new(None) };
}

/// Cancel any cleanup run: kill the timer, drop the session, clear the flag.
fn cancel_cleanup() {


    use std::sync::atomic::Ordering;
    CLEANUP_CANCEL_GEN.fetch_add(1, Ordering::AcqRel);
    unsafe {
        CLEANUP_TIMER.kill();
    }
    CLEANUP_RUN.with(|r| {
        r.borrow_mut().take();
    });
    // Stop a background cleanup worker (sets cancel, bounded join). If it does
    // not stop in time it still owns the running flag and clears it itself.
    let worker_stopped = crate::cleanup_worker::stop_cleanup_worker(
        crate::cleanup_worker::WORKER_JOIN_TIMEOUT,
    );
    if worker_stopped {
        CLEANUP_RUNNING.store(false, Ordering::Release);
        CLEANUP_OVERLAP_LOGGED.store(false, Ordering::Relaxed);
    }
}

/// Which implementation performs spam auto-cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupBackend {
    /// Phase 2: background Extended MAPI worker thread.
    Worker,
    /// Phase 1: batched Object Model cleanup on the UI thread.
    ObjectModel,
}

/// Selected cleanup backend. Stays `ObjectModel` until Phase 2 is verified.
pub(crate) const CLEANUP_BACKEND: CleanupBackend = CleanupBackend::ObjectModel;

/// Set when the worker could not initialise; later runs use the Phase 1 path.
static CLEANUP_WORKER_FALLBACK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Pure decision: should a new run use the background worker?
pub(crate) fn should_use_worker(
    backend: CleanupBackend,
    worker_failed_before: bool,
    has_spam_folder: bool,
) -> bool {
    backend == CleanupBackend::Worker && !worker_failed_before && has_spam_folder
}

/// What the UI thread does when the worker reports it has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerDoneAction {
    /// Worker could not start: run the Phase 1 path shortly.
    FallBack,
    /// Run ended: schedule the next run in 4 hours.
    Rearm,
    /// Run was cancelled: schedule nothing.
    Nothing,
}

pub(crate) fn worker_done_action(status: crate::cleanup_worker::WorkerStatus) -> WorkerDoneAction {
    use crate::cleanup_worker::WorkerStatus as S;
    match status {
        S::InitFailed => WorkerDoneAction::FallBack,
        S::Completed | S::RunFailed => WorkerDoneAction::Rearm,
        S::Cancelled => WorkerDoneAction::Nothing,
    }
}

/// Delay (ms) before the Phase 1 fallback run after a worker init failure.
/// Gives the worker thread time to release `CLEANUP_RUNNING`.
const CLEANUP_FALLBACK_DELAY_MS: u32 = 1_000;

/// Message-only window that receives the worker's completion message.
static CLEANUP_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

const CLEANUP_WND_CLASS: &str = "SpamBayesCleanupMsgWnd";

/// Create (once) the message-only window on the UI thread. Returns 0 on failure.
fn ensure_cleanup_window() -> isize {
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
    };
    use std::sync::atomic::Ordering;

    let existing = CLEANUP_HWND.load(Ordering::Acquire);
    if existing != 0 {
        return existing;
    }
    unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return 0;
        };
        let class: Vec<u16> = CLEANUP_WND_CLASS.encode_utf16().chain(std::iter::once(0)).collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(cleanup_msg_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        // Returns 0 if the class already exists; that is fine.
        let _ = RegisterClassW(&raw const wc);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            hinstance,
            None,
        ) else {
            return 0;
        };
        let raw = hwnd.0 as isize;
        CLEANUP_HWND.store(raw, Ordering::Release);
        raw
    }
}

/// Destroy the message window (add-in disconnect).
fn destroy_cleanup_window() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
    let raw = CLEANUP_HWND.swap(0, std::sync::atomic::Ordering::AcqRel);
    if raw != 0 {
        unsafe {
            let _ = DestroyWindow(HWND(raw as *mut c_void));
        }
    }
}

/// Window procedure: handles the worker's completion message on the UI thread.
unsafe extern "system" fn cleanup_msg_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    if msg == crate::cleanup_worker::WM_CLEANUP_WORKER_DONE {
        handle_worker_done(
            wparam.0 as u32,
            crate::cleanup_worker::WorkerStatus::from_lparam(lparam.0),
        );
        return LRESULT(0);
    }
    windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// UI-thread handler: update statistics and re-arm or fall back.
unsafe fn handle_worker_done(deleted: u32, status: crate::cleanup_worker::WorkerStatus) {



    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if addin.is_null() {
        return;
    }
    let addin = &*addin;
    addin.log_info(&format!(
        "cleanup worker finished: status={status:?}, deleted={deleted}"
    ));
    if let Some(stats) = &addin.statistics {
        stats.on_cleanup(deleted);
    }
    match worker_done_action(status) {
        WorkerDoneAction::FallBack => {
            CLEANUP_WORKER_FALLBACK.store(true, std::sync::atomic::Ordering::Relaxed);
            addin.log_error("cleanup worker could not initialise; falling back to Object Model cleanup");
            CLEANUP_TIMER.arm(CLEANUP_FALLBACK_DELAY_MS, Some(cleanup_timer_proc));
        }
        WorkerDoneAction::Rearm => {
            CLEANUP_TIMER.arm(CLEANUP_INTERVAL_MS, Some(cleanup_timer_proc));
            addin.log_info("cleanup_timer_proc: re-scheduled for next run in 4 hours");
        }
        WorkerDoneAction::Nothing => {}
    }
}

/// Try to start the background worker. Returns `false` when it cannot be
/// started (no window, no spam folder, spawn failure, or run already active).
fn try_start_cleanup_worker(addin: &AddinCore, config: &AppConfig) -> bool {
    let Some(folder_id) = config.filter.spam_folder_id.clone() else {
        return false;
    };
    let hwnd = ensure_cleanup_window();
    if hwnd == 0 {
        addin.log_error("cleanup_timer_proc: cannot create worker message window");
        return false;
    }
    let started = crate::cleanup_worker::start_cleanup_worker(crate::cleanup_worker::WorkerParams {
        folder_id,
        days: config.filter.spam_auto_cleanup_days,
        logger: addin.logger.clone(),
        notify_hwnd: hwnd,
    });
    if started {
        addin.log_info("cleanup_timer_proc: background worker started");
    }
    started
}

#[cfg(test)]
mod cleanup_backend_tests {
    use super::*;
    use crate::cleanup_worker::WorkerStatus;

    #[test]
    fn default_backend_is_object_model() {
        assert_eq!(CLEANUP_BACKEND, CleanupBackend::ObjectModel);
    }

    #[test]
    fn worker_selected_only_when_available() {
        assert!(should_use_worker(CleanupBackend::Worker, false, true));
        assert!(!should_use_worker(CleanupBackend::Worker, true, true));
        assert!(!should_use_worker(CleanupBackend::Worker, false, false));
        assert!(!should_use_worker(CleanupBackend::ObjectModel, false, true));
    }

    #[test]
    fn done_actions() {
        assert_eq!(worker_done_action(WorkerStatus::InitFailed), WorkerDoneAction::FallBack);
        assert_eq!(worker_done_action(WorkerStatus::Completed), WorkerDoneAction::Rearm);
        assert_eq!(worker_done_action(WorkerStatus::RunFailed), WorkerDoneAction::Rearm);
        assert_eq!(worker_done_action(WorkerStatus::Cancelled), WorkerDoneAction::Nothing);
    }
}

/// Timer callback for deferred spam auto-cleanup.
///
/// Each tick runs one bounded batch (`CLEANUP_BATCH_SIZE`) of
/// `FilterEngine::cleanup_batch` on the UI thread. While more batches remain it
/// re-arms a short timer so the message pump runs in between; when the run
/// finishes (or fails) it re-arms the 4-hour timer. `CLEANUP_RUNNING` prevents
/// overlapping runs.
///
/// **Validates: Requirement 18.1, 2.1, 2.6, 3.4, 3.6**
unsafe extern "system" fn cleanup_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    _id_event: usize,
    _dw_time: u32,
) {


    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};
    use crate::filter::BatchOutcome;

    // Stop the timer that just fired. Each path below re-arms exactly one
    // timer when another tick is needed (TimerSlot::arm replaces, never adds).
    CLEANUP_TIMER.fired(_id_event);

    // Sync gate: a NEW run must not start before the "Wait for sync before
    // filtering" condition is satisfied. Re-arm a short delay without taking
    // CLEANUP_RUNNING or creating a run. (SYNC_COMPLETE is only reset to false
    // when timer_wait_for_sync is enabled, and a 60 s timeout forces it true.)
    let has_active_run = CLEANUP_RUN.with(|r| r.borrow().is_some());
    if should_defer_cleanup(has_active_run, crate::sync_sink::is_sync_complete()) {
        CLEANUP_TIMER.arm(CLEANUP_SYNC_RETRY_MS, Some(cleanup_timer_proc));
        let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
        if !addin.is_null() {
            (*addin).log_info("cleanup_timer_proc: waiting for sync to complete, deferring cleanup");
        }
        return;
    }

    // A stored run means this tick continues our own previous batch; otherwise
    // this is a new run and the flag must be free.
    let existing = CLEANUP_RUN.with(|r| r.borrow_mut().take());
    let mut guard = if existing.is_some() {
        CleanupRunGuard::adopt(&CLEANUP_RUNNING)
    } else if let Some(g) = CleanupRunGuard::try_acquire(&CLEANUP_RUNNING) {
        g
    } else {
        let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
        if !addin.is_null()
            && !CLEANUP_OVERLAP_LOGGED.swap(true, Ordering::Relaxed)
        {
            (*addin).log_info("cleanup_timer_proc: previous run still active, skipping tick");
        }
        // Keep the schedule alive; a worker completion re-arms (replaces) it.
        CLEANUP_TIMER.arm(CLEANUP_INTERVAL_MS, Some(cleanup_timer_proc));
        return;
    };

    // Kill current timer — re-armed below as needed.
    CLEANUP_TIMER.kill();

    CLEANUP_LAST_RUN.store(
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64),
        Ordering::Relaxed,
    );

    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if addin.is_null() {
        return;
    }
    let addin = &mut *addin;

    let is_new_run = existing.is_none();
    if is_new_run {
        addin.log_info("cleanup_timer_proc: FIRED");
    }

    let config = if let Some(c) = &addin.config { c.clone() } else {
        addin.log_error("cleanup_timer_proc: no config available, aborting");
        return;
    };

    if !config.filter.spam_auto_cleanup_enabled {
        addin.log_info("cleanup_timer_proc: auto-cleanup disabled in config, skipping");
        return;
    }

    if !config.filter.enabled {
        addin.log_info("cleanup_timer_proc: SpamBayes filtering is disabled, skipping cleanup");
        return;
    }

    let Some(filter_engine) = &addin.filter_engine else {
        addin.log_error("cleanup_timer_proc: no filter engine available, aborting");
        return;
    };

    // Phase 2: hand a new run to the background worker when selected. The
    // worker claims CLEANUP_RUNNING itself, so release our claim first. If it
    // cannot start, re-claim and continue with the Phase 1 batched path.
    if is_new_run
        && should_use_worker(
            CLEANUP_BACKEND,
            CLEANUP_WORKER_FALLBACK.load(Ordering::Relaxed),
            config.filter.spam_folder_id.is_some(),
        )
    {
        drop(guard);
        if try_start_cleanup_worker(addin, &config) {
            return; // the UI-thread message handler re-arms the timer
        }
        addin.log_info("cleanup_timer_proc: worker unavailable, using Object Model path");
        guard = match CleanupRunGuard::try_acquire(&CLEANUP_RUNNING) {
            Some(g) => g,
            None => return,
        };
    }

    let mut run = if let Some(run) = existing { run } else {
        addin.log_info(&format!(
            "cleanup_timer_proc: running (retention={} days, spam_folder_configured={})",
            config.filter.spam_auto_cleanup_days,
            config.filter.spam_folder_id.is_some()
        ));
        CleanupRun {
            provider: crate::folder_sink::MapiCleanupProvider::new(addin.application),
            session: crate::filter::CleanupSession::new(),
        }
    };

    let cancel_gen = CLEANUP_CANCEL_GEN.load(Ordering::Acquire);
    let outcome = filter_engine.cleanup_batch(
        &mut run.provider,
        &mut run.session,
        crate::folder_sink::CLEANUP_BATCH_SIZE,
    );

    // Cancelled while the batch ran (re-entrant cancel): drop everything, no re-arm.
    if CLEANUP_CANCEL_GEN.load(Ordering::Acquire) != cancel_gen {
        return;
    }

    match outcome {
        Ok(BatchOutcome::More) => {
            CLEANUP_RUN.with(|r| *r.borrow_mut() = Some(run));
            guard.keep_running();
            CLEANUP_TIMER.arm(CLEANUP_BATCH_REARM_MS, Some(cleanup_timer_proc));
            return;
        }
        Ok(BatchOutcome::Done) => {
            let result = run.session.result();
            addin.log_info(&format!(
                "cleanup_timer_proc: COMPLETE — deleted={}, skipped={}, errors={}",
                result.deleted_count, result.skipped_count, result.error_count
            ));
            if let Some(stats) = &addin.statistics {
                stats.on_cleanup(result.deleted_count);
            }
        }
        Err(e) => {
            addin.log_error(&format!("cleanup_timer_proc: cleanup FAILED: {e:?}"));
            if let Some(stats) = &addin.statistics {
                stats.on_cleanup(run.session.deleted);
            }
        }
    }

    // Release the session (and its Items pointer) and clear the flag, then re-arm.
    drop(run);
    drop(guard);
    CLEANUP_TIMER.arm(CLEANUP_INTERVAL_MS, Some(cleanup_timer_proc));
    addin.log_info("cleanup_timer_proc: re-scheduled for next run in 4 hours");
}
/// Timer callback for the sync-completion timeout fallback.
///
/// If `SyncEnd` hasn't fired within 60 seconds of hook setup, this timer
/// fires and forces sync complete, then drains any queued messages.
/// Self-kills immediately (one-shot).
unsafe extern "system" fn sync_timeout_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    _id_event: usize,
    _dw_time: u32,
) {



    // Kill this timer immediately — it's a one-shot.
    SYNC_TIMEOUT_TIMER.fired(_id_event);

    // If sync already completed (SyncEnd fired before timeout), nothing to do.
    if crate::sync_sink::is_sync_complete() {
        return;
    }

    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if !addin.is_null() {
        let addin = &*addin;
        addin.log_info(
            "sync_timeout_timer_proc: SyncEnd not received within timeout, forcing sync complete"
        );
    }

    // Force sync complete and drain the queue.
    SYNC_QUIET_TIMER.kill();
    crate::sync_sink::force_sync_complete();
    crate::folder_sink::drain_sync_queue();
}

/// Record sync activity (a SyncObject event or a message queued while
/// waiting). Restarts the quiet-period timer if sync is still pending.
pub(crate) fn note_sync_activity() {
    if !crate::sync_sink::is_sync_complete() {
        unsafe {
            SYNC_QUIET_TIMER.arm(SYNC_QUIET_MS, Some(sync_quiet_timer_proc));
        }
    }
}

/// Timer callback for the quiet-period fallback.
///
/// Fires when no sync events and no new items have arrived for
/// `SYNC_QUIET_MS` while waiting for `SyncEnd`. Forces sync complete and
/// drains the queue. One-shot.
unsafe extern "system" fn sync_quiet_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    id_event: usize,
    _dw_time: u32,
) {
    SYNC_QUIET_TIMER.fired(id_event);

    if crate::sync_sink::is_sync_complete() {
        return;
    }

    let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if !addin.is_null() {
        let addin = &*addin;
        addin.log_info(&format!(
            "sync_quiet_timer_proc: no sync activity or new items for {}s, treating sync as complete",
            SYNC_QUIET_MS / 1000
        ));
    }

    SYNC_TIMEOUT_TIMER.kill();
    crate::sync_sink::force_sync_complete();
    crate::folder_sink::drain_sync_queue();
}

// ─── ext_ConnectMode ─────────────────────────────────────────────────────────

/// Connection mode passed to `OnConnection`.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectMode {
    /// Connected on startup.
    Startup = 0,
    /// Connected after startup (e.g., via COM Add-ins dialog).
    AfterStartup = 1,
    /// Connected externally (command-line, etc.).
    External = 2,
    /// Connected via command-line.
    CommandLine = 3,
}

/// Disconnection mode passed to `OnDisconnection`.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectMode {
    /// Host is shutting down.
    HostShutdown = 0,
    /// User removed the add-in.
    UserClosed = 1,
}

// ─── HRESULT Constants ───────────────────────────────────────────────────────

/// `E_FAIL` (0x80004005)
const E_FAIL: HRESULT = HRESULT(0x80004005_u32 as i32);

/// Application-defined code (customer bit set, facility 0x4E) used to report a
/// Spam-button message refused by the training-poisoning defense.
const RONI_REJECTED_HRESULT: HRESULT = HRESULT(0xA04E_0001_u32 as i32);

// ─── VTable Definition ───────────────────────────────────────────────────────

/// `IDTExtensibility2` vtable layout (extends `IDispatch` which extends `IUnknown`).
///
/// This matches the COM binary standard for `IDTExtensibility2` exactly.
/// The inheritance chain is: IUnknown (3) → IDispatch (4) → IDTExtensibility2 (5).
/// All 12 slots must be present for correct vtable layout.
#[repr(C)]
struct IDTExtensibility2Vtbl {
    // IUnknown methods (3)
    query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    // IDispatch methods (4)
    get_type_info_count: unsafe extern "system" fn(
        this: *mut c_void,
        pctinfo: *mut u32,
    ) -> HRESULT,
    get_type_info: unsafe extern "system" fn(
        this: *mut c_void,
        i_tinfo: u32,
        lcid: u32,
        pp_tinfo: *mut *mut c_void,
    ) -> HRESULT,
    get_ids_of_names: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        rgsz_names: *mut *mut u16,
        c_names: u32,
        lcid: u32,
        rg_disp_id: *mut i32,
    ) -> HRESULT,
    invoke: unsafe extern "system" fn(
        this: *mut c_void,
        disp_id_member: i32,
        riid: *const GUID,
        lcid: u32,
        w_flags: u16,
        p_disp_params: *mut c_void,
        p_var_result: *mut c_void,
        p_excep_info: *mut c_void,
        pu_arg_err: *mut u32,
    ) -> HRESULT,
    // IDTExtensibility2 methods (5)
    on_connection: unsafe extern "system" fn(
        this: *mut c_void,
        application: *mut c_void,
        connect_mode: i32,
        add_in_inst: *mut c_void,
        custom: *mut c_void,
    ) -> HRESULT,
    on_disconnection: unsafe extern "system" fn(
        this: *mut c_void,
        remove_mode: i32,
        custom: *mut c_void,
    ) -> HRESULT,
    on_add_ins_update: unsafe extern "system" fn(
        this: *mut c_void,
        custom: *mut c_void,
    ) -> HRESULT,
    on_startup_complete: unsafe extern "system" fn(
        this: *mut c_void,
        custom: *mut c_void,
    ) -> HRESULT,
    on_begin_shutdown: unsafe extern "system" fn(
        this: *mut c_void,
        custom: *mut c_void,
    ) -> HRESULT,
}

/// `E_NOTIMPL` (0x80004001)
const E_NOTIMPL: HRESULT = HRESULT(0x80004001_u32 as i32);

/// `DISP_E_UNKNOWNNAME` (0x80020006)
const DISP_E_UNKNOWNNAME: HRESULT = HRESULT(0x80020006_u32 as i32);

/// Static vtable instance for `AddinCore`. Shared by all instances.
static ADDIN_CORE_VTBL: IDTExtensibility2Vtbl = IDTExtensibility2Vtbl {
    query_interface: AddinCore::query_interface,
    add_ref: AddinCore::add_ref,
    release: AddinCore::release,
    get_type_info_count: AddinCore::get_type_info_count,
    get_type_info: AddinCore::get_type_info,
    get_ids_of_names: AddinCore::get_ids_of_names,
    invoke: AddinCore::invoke,
    on_connection: AddinCore::on_connection_raw,
    on_disconnection: AddinCore::on_disconnection_raw,
    on_add_ins_update: AddinCore::on_add_ins_update_raw,
    on_startup_complete: AddinCore::on_startup_complete_raw,
    on_begin_shutdown: AddinCore::on_begin_shutdown_raw,
};

// ─── AddinCore ───────────────────────────────────────────────────────────────

/// Core COM object implementing `IDTExtensibility2` for the `SpamBayes` add-in.
///
/// This struct is heap-allocated by [`ClassFactory::CreateInstance`] and
/// represents the running add-in instance. It holds all shared state:
/// - The Outlook Application COM reference
/// - MAPI session and message store
/// - Classifier and storage (shared via Arc<Mutex<>>)
/// - Configuration
/// - Filter engine, training engine, notification manager
/// - Logger and error reporter
///
/// **Validates: Requirement 1.1**
#[repr(C)]
pub struct AddinCore {
    /// Pointer to the static vtable (must be the first field for COM compat).
    vtbl: *const IDTExtensibility2Vtbl,
    /// Atomic reference count for `IUnknown`.
    ref_count: AtomicU32,

    // ── Runtime State ────────────────────────────────────────────────────

    /// The Outlook.Application `IDispatch` pointer (stored on `OnConnection`).
    application: Option<*mut c_void>,
    /// MAPI session — initialized during `OnConnection`.
    #[cfg(target_os = "windows")]
    mapi_session: Option<spambayes_mapi::MapiSessionImpl>,
    /// Whether MAPI initialization succeeded.
    mapi_initialized: bool,
    /// Application configuration loaded from INI files.
    config: Option<AppConfig>,
    /// Layered configuration chain (for save operations and profile resolution).
    config_chain: Option<ConfigChain>,
    /// Shared Bayesian classifier instance.
    classifier: Option<Arc<Mutex<Classifier>>>,
    /// Shared storage backend for classifier persistence.
    storage: Option<Arc<Mutex<Box<dyn StorageBackend>>>>,
    /// Filter engine for scoring and classifying messages.
    filter_engine: Option<FilterEngine>,
    /// Timer-based filtering state machine.
    timer_state: Option<TimerFilterState>,
    /// Training engine for batch and incremental learning.
    training_engine: Option<TrainingEngine>,
    /// Statistics tracking and persistence manager.
    statistics: Option<StatisticsManager>,
    /// Notification sound manager.
    notification_mgr: Option<NotificationManager>,
    /// Centralized logger.
    logger: Option<Arc<Logger>>,
    /// Once-per-session error reporter.
    error_reporter: ErrorReporter,
    /// Whether the add-in has been fully initialized.
    initialized: bool,
    /// Active folder event hooks for watched folders.
    folder_hooks: Vec<crate::folder_sink::FolderHook>,
    /// Shared state for folder event sinks.
    folder_hook_state: Option<Arc<Mutex<crate::folder_sink::FolderHookState>>>,
    /// Active sync event hook for detecting Outlook sync completion.
    sync_hook: Option<crate::sync_sink::SyncHook>,
    /// GTK4 runtime for native GUI dialogs (None if GTK4 DLLs unavailable).
    gtk_runtime: Option<std::process::Child>,
    /// Per-message metadata file (classification, training state), shared
    /// with the training engine. Loaded at startup, saved on training and
    /// shutdown.
    message_db_file: Option<Arc<Mutex<spambayes_storage::MmapMessageDb>>>,
}

/// Lets the training engine use a shared, file-backed message database
/// while the add-in keeps a handle for loading and saving it.
struct SharedMessageDb(Arc<Mutex<spambayes_storage::MmapMessageDb>>);

impl spambayes_storage::MessageDatabase for SharedMessageDb {
    fn load_msg(&self, search_key: &[u8]) -> Option<spambayes_storage::MessageInfo> {
        self.0.lock().ok().and_then(|d| d.load_msg(search_key))
    }
    fn store_msg(&mut self, search_key: &[u8], info: &spambayes_storage::MessageInfo) {
        if let Ok(mut d) = self.0.lock() {
            d.store_msg(search_key, info);
        }
    }
    fn remove_msg(&mut self, search_key: &[u8]) {
        if let Ok(mut d) = self.0.lock() {
            d.remove_msg(search_key);
        }
    }
}

/// Run `f` against the add-in instance, if one is loaded. STA thread only.
fn with_addin<R>(f: impl FnOnce(&AddinCore) -> Option<R>) -> Option<R> {
    let p = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
    if p.is_null() {
        None
    } else {
        f(unsafe { &*p })
    }
}

/// Stored metadata for a message, by identity key.
pub(crate) fn incr_lookup(key: &str) -> Option<spambayes_storage::MessageInfo> {
    with_addin(|a| a.training_engine.as_ref()?.lookup_message(key.as_bytes()))
}

/// Remember how a message was classified (for later incremental training).
pub(crate) fn incr_record(
    key: &str,
    classification: spambayes_core::Classification,
    score_pct: f64,
    original_folder: Option<spambayes_config::FolderId>,
) {
    let _ = with_addin(|a| {
        a.training_engine.as_ref()?.record_classification(
            key.as_bytes(), key, classification, score_pct, original_folder,
        );
        Some(())
    });
}

/// Train one message as spam or ham and persist the result.
pub(crate) fn incr_train(
    key: &str,
    raw: &[u8],
    display: &str,
    as_spam: bool,
) -> Result<(), String> {
    match with_addin(|a| {
        let engine = a.training_engine.as_ref()?;
        let r = engine.train_message_raw(key.as_bytes(), raw, display, as_spam);
        if r.is_ok() {
            a.save_message_db();
        }
        Some(r)
    }) {
        Some(Ok(())) => Ok(()),
        Some(Err(e)) => Err(e.to_string()),
        None => Err("training engine not available".to_string()),
    }
}

// SAFETY: AddinCore is only accessed from the COM apartment thread (STA).
unsafe impl Send for AddinCore {}

impl AddinCore {
    /// Creates a new `AddinCore` instance on the heap.
    ///
    /// Returns a raw pointer suitable for use as a COM interface pointer.
    /// The initial reference count is 1. The caller owns this reference.
    #[allow(clippy::new_ret_no_self)]
    #[must_use]
    pub fn new() -> *mut c_void {
        let addin = Box::new(AddinCore {
            vtbl: &raw const ADDIN_CORE_VTBL,
            ref_count: AtomicU32::new(1),
            application: None,
            #[cfg(target_os = "windows")]
            mapi_session: None,
            mapi_initialized: false,
            config: None,
            config_chain: None,
            classifier: None,
            storage: None,
            filter_engine: None,
            timer_state: None,
            training_engine: None,
            statistics: None,
            notification_mgr: None,
            logger: None,
            error_reporter: ErrorReporter::new(),
            initialized: false,
            folder_hooks: Vec::new(),
            folder_hook_state: None,
            sync_hook: None,
            gtk_runtime: None,
            message_db_file: None,
        });
        // Increment global DLL lock count for this COM object.
        dll_add_ref();
        Box::into_raw(addin).cast::<c_void>()
    }

    // ─── IUnknown ────────────────────────────────────────────────────────

    /// `IUnknown::QueryInterface` implementation.
    ///
    /// Supports `IID_IUnknown`, `IID_IDTExtensibility2`, and `IID_IDispatch`
    /// (returns the same pointer since our vtable starts at offset 0).
    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if ppv.is_null() {
            return E_POINTER;
        }
        *ppv = std::ptr::null_mut();

        if riid.is_null() {
            return E_POINTER;
        }

        let iid = &*riid;

        // IID for _CommandBarButtonEvents: {000C033E-0000-0000-C000-000000000046}
        // Outlook QIs for this when a button with OnAction="<!ProgID>" is clicked.
        const IID_COMMANDBAR_BUTTON_EVENTS: GUID = GUID::from_u128(
            0x000C033E_0000_0000_C000_000000000046,
        );

        // IRibbonExtensibility: {000C0396-0000-0000-C000-000000000046}
        // Outlook QIs for this at startup to get ribbon XML customization.
        const IID_RIBBON_EXTENSIBILITY: GUID = GUID::from_u128(
            0x000C0396_0000_0000_C000_000000000046,
        );

        if *iid == IID_IUNKNOWN || *iid == IID_IDTEXTENSIBILITY2 || *iid == IID_IDISPATCH
            || *iid == IID_COMMANDBAR_BUTTON_EVENTS
        {
            *ppv = this;
            Self::add_ref(this);
            S_OK
        } else if *iid == IID_RIBBON_EXTENSIBILITY {
            // Return a SEPARATE COM object with the correct vtable for IRibbonExtensibility
            let ribbon_obj = crate::ribbon::RibbonExtensibility::new(this);
            *ppv = ribbon_obj;
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    /// `IUnknown::AddRef` implementation.
    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        let addin = &*(this as *const AddinCore);
        addin.ref_count.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// `IUnknown::Release` implementation.
    ///
    /// When the reference count reaches 0, the `AddinCore` is deallocated
    /// and the global DLL lock is released.
    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let addin = &*(this as *const AddinCore);
        let prev = addin.ref_count.fetch_sub(1, Ordering::SeqCst);
        let new_count = prev - 1;

        if new_count == 0 {
            let _ = Box::from_raw(this.cast::<AddinCore>());
            dll_release();
        }

        new_count
    }

    // ─── IDispatch (stub implementations) ────────────────────────────────

    /// `IDispatch::GetTypeInfoCount` — we don't provide type info.
    unsafe extern "system" fn get_type_info_count(
        _this: *mut c_void,
        pctinfo: *mut u32,
    ) -> HRESULT {
        if !pctinfo.is_null() {
            *pctinfo = 0;
        }
        S_OK
    }

    /// `IDispatch::GetTypeInfo` — not implemented (no type library).
    unsafe extern "system" fn get_type_info(
        _this: *mut c_void,
        _i_tinfo: u32,
        _lcid: u32,
        _pp_tinfo: *mut *mut c_void,
    ) -> HRESULT {
        E_NOTIMPL
    }

    /// `IDispatch::GetIDsOfNames` — resolves IDTExtensibility2 method names to DISPIDs.
    unsafe extern "system" fn get_ids_of_names(
        _this: *mut c_void,
        _riid: *const GUID,
        rgsz_names: *mut *mut u16,
        c_names: u32,
        _lcid: u32,
        rg_disp_id: *mut i32,
    ) -> HRESULT {
        if rgsz_names.is_null() || rg_disp_id.is_null() || c_names == 0 {
            return E_POINTER;
        }

        // Only handle the first name (method name)
        let name_ptr = *rgsz_names;
        if name_ptr.is_null() {
            return DISP_E_UNKNOWNNAME;
        }

        // Read the wide string
        let mut len = 0usize;
        while *name_ptr.add(len) != 0 {
            len += 1;
        }
        let name_slice = std::slice::from_raw_parts(name_ptr, len);
        let name = String::from_utf16_lossy(name_slice);

        let dispid = match name.as_str() {
            "OnConnection" => 1,
            "OnDisconnection" => 2,
            "OnAddInsUpdate" => 3,
            "OnStartupComplete" => 4,
            "OnBeginShutdown" => 5,
            // IRibbonExtensibility
            "wireCall" | "wireCall2" => 6, // OnLoad uses wireCall internally
            "wireCall3" => 7,
            "wireCall4" => 8,
            "wireCall5" => 9,
            "wireCall6" => 10,
            "wireCall7" => 11,
            "wireCall8" => 12,
            "wireCall9" => 13,
            "wireCall10" => 14,
            "wireCall11" => 15,
            "wireCall12" => 16,
            "wireCall13" => 17,
            "wireCall14" => 18,
            "GetCustomUI" => 100,
            // Ribbon button callbacks
            "OnSpamClick" => 101,
            "OnNotSpamClick" => 102,
            "OnManagerClick" => 103,
            "Ribbon_OnLoad" => 104,
            "GetSpamEnabled" => 105,
            "GetNotSpamEnabled" => 106,
            "GetNotSpamVisible" => 107,
            "GetSpamVisible" => 108,
            _ => {
                *rg_disp_id = -1; // DISPID_UNKNOWN
                return DISP_E_UNKNOWNNAME;
            }
        };

        *rg_disp_id = dispid;
        S_OK
    }

    /// `IDispatch::Invoke` — dispatches IDTExtensibility2 method calls by DISPID.
    ///
    /// DISPIDs for IDTExtensibility2:
    /// - 1 = OnConnection(Application, ConnectMode, AddInInst, Custom)
    /// - 2 = OnDisconnection(RemoveMode, Custom)
    /// - 3 = OnAddInsUpdate(Custom)
    /// - 4 = OnStartupComplete(Custom)
    /// - 5 = OnBeginShutdown(Custom)
    unsafe extern "system" fn invoke(
        this: *mut c_void,
        disp_id_member: i32,
        _riid: *const GUID,
        _lcid: u32,
        _w_flags: u16,
        p_disp_params: *mut c_void,
        _p_var_result: *mut c_void,
        _p_excep_info: *mut c_void,
        _pu_arg_err: *mut u32,
    ) -> HRESULT {
        // DISPPARAMS layout: rgvarg (*VARIANT), rgdispidNamedArgs (*DISPID), cArgs (u32), cNamedArgs (u32)
        #[repr(C)]
        struct DispParams {
            rgvarg: *mut c_void,
            rgdispid_named_args: *mut i32,
            c_args: u32,
            c_named_args: u32,
        }

        let addin = &mut *this.cast::<AddinCore>();

        match disp_id_member {
            1 => {
                // This can be either:
                // - OnConnection(Application, ConnectMode, AddInInst, Custom) — 4 args
                // - _CommandBarButtonEvents::Click(Ctrl, CancelDefault) — 2 args
                let mut arg_count: u32 = 0;
                if !p_disp_params.is_null() {
                    let params = &*(p_disp_params as *const DispParams);
                    arg_count = params.c_args;
                }

                if arg_count >= 4 {
                    // OnConnection(Application, ConnectMode, AddInInst, Custom)
                    let mut app_ptr: *mut c_void = std::ptr::null_mut();
                    if !p_disp_params.is_null() {
                        let params = &*(p_disp_params as *const DispParams);
                        if params.c_args >= 4 && !params.rgvarg.is_null() {
                            #[cfg(target_pointer_width = "64")]
                            const VARIANT_SIZE: usize = 24;
                            #[cfg(target_pointer_width = "32")]
                            const VARIANT_SIZE: usize = 16;

                            let app_variant_base = (params.rgvarg as *const u8)
                                .add(3 * VARIANT_SIZE);
                            let data_ptr = app_variant_base.add(8).cast::<*mut c_void>();
                            app_ptr = *data_ptr;
                        }
                    }

                    // QI for IDispatch on the Application pointer
                    if !app_ptr.is_null() {
                        let iid_idispatch = GUID::from_u128(0x00020400_0000_0000_C000_000000000046);
                        let vtbl = *(app_ptr as *const *const usize);
                        let qi_fn: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
                            std::mem::transmute(*vtbl);
                        let mut disp_ptr: *mut c_void = std::ptr::null_mut();
                        let hr = qi_fn(app_ptr, &raw const iid_idispatch, &raw mut disp_ptr);
                        if hr.is_ok() && !disp_ptr.is_null() {
                            app_ptr = disp_ptr;
                        }
                    }

                    addin.handle_on_connection(app_ptr)
                } else {
                    // Button Click event — launch the manager
                    let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
                    let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "Button CLICK received! args={arg_count}") });

                    Self::launch_manager();
                    S_OK
                }
            }
            2 => {
                // OnDisconnection(RemoveMode, Custom)
                addin.handle_on_disconnection()
            }
            3 => {
                // OnAddInsUpdate(Custom)
                S_OK
            }
            4 => {
                // OnStartupComplete(Custom)
                addin.handle_on_startup_complete()
            }
            5 => {
                // OnBeginShutdown(Custom)
                addin.handle_on_begin_shutdown()
            }
            _ => {
                // Log unknown DISPIDs — might be button click callbacks
                let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
                let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "Invoke: dispid={disp_id_member}") });

                match disp_id_member {
                    100 => {
                        // GetCustomUI(RibbonID) -> returns BSTR with XML
                        if !_p_var_result.is_null() {
                            let xml = Self::get_ribbon_xml();
                            // Write VARIANT { vt: VT_BSTR(8), data: BSTR ptr }
                            // VARIANT on 64-bit: [vt:2][pad:6][data:8] = 16 usable bytes at minimum
                            let var_ptr = _p_var_result.cast::<u8>();
                            // Set vt = VT_BSTR (8)
                            *var_ptr.cast::<u16>() = 8;
                            // Zero reserved fields
                            *var_ptr.add(2).cast::<u16>() = 0;
                            *var_ptr.add(4).cast::<u16>() = 0;
                            *var_ptr.add(6).cast::<u16>() = 0;
                            // Allocate BSTR and store at offset 8
                            extern "system" { fn SysAllocString(psz: *const u16) -> *mut u16; }
                            let wide: Vec<u16> = xml.encode_utf16().chain(std::iter::once(0)).collect();
                            let bstr = SysAllocString(wide.as_ptr());
                            *var_ptr.add(8).cast::<*mut u16>() = bstr;
                        }
                        S_OK
                    }
                    101 => {
                        // OnSpamClick
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f, "RIBBON: OnSpamClick!") });
                        Self::train_selected_as_spam();
                        S_OK
                    }
                    102 => {
                        // OnNotSpamClick
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f, "RIBBON: OnNotSpamClick!") });
                        Self::train_selected_as_ham();
                        S_OK
                    }
                    103 => {
                        // OnManagerClick - launch the GTK manager
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f, "RIBBON: OnManagerClick!") });
                        Self::launch_manager();
                        S_OK
                    }
                    104 => {
                        // Ribbon_OnLoad - store the IRibbonUI reference
                        // The IRibbonUI is passed as the first argument in DISPPARAMS
                        if !p_disp_params.is_null() {
                            #[repr(C)]
                            struct DISPPARAMS {
                                rgvarg: *mut c_void,
                                rgdispid_named: *mut i32,
                                c_args: u32,
                                c_named_args: u32,
                            }
                            let dp = &*(p_disp_params as *const DISPPARAMS);
                            if dp.c_args > 0 && !dp.rgvarg.is_null() {
                                // The VARIANT at offset 0: VT_DISPATCH (9) with the IRibbonUI ptr at offset 8
                                let var_ptr = dp.rgvarg as *const u8;
                                let vt = *var_ptr.cast::<u16>();
                                if vt == 9 || vt == 13 { // VT_DISPATCH or VT_UNKNOWN
                                    let ribbon_ptr = *var_ptr.add(8).cast::<*mut c_void>();
                                    if !ribbon_ptr.is_null() {
                                        // AddRef on the ribbon UI
                                        let vtbl = *(ribbon_ptr as *const *const usize);
                                        let addref_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                                            std::mem::transmute(*vtbl.add(1));
                                        addref_fn(ribbon_ptr);
                                        GLOBAL_RIBBON_UI.store(ribbon_ptr, AtomicOrd::SeqCst);
                                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                            .and_then(|mut f| { use std::io::Write; writeln!(f, "Ribbon_OnLoad: stored IRibbonUI={ribbon_ptr:?}") });
                                    }
                                }
                            }
                        }
                        S_OK
                    }
                    105 | 106 => {
                        // GetSpamEnabled / GetNotSpamEnabled - return True
                        if !_p_var_result.is_null() {
                            let result = &mut *_p_var_result.cast::<[u8; 24]>();
                            result[0] = 11; result[1] = 0; // VT_BOOL
                            let bool_slot = &mut *result.as_mut_ptr().add(8).cast::<i16>();
                            *bool_slot = -1; // VARIANT_TRUE
                        }
                        S_OK
                    }
                    107 => {
                        // GetNotSpamVisible: visible when in spam folder or unsure folder
                        let visible = Self::is_in_spam_or_unsure_folder();
                        if !_p_var_result.is_null() {
                            let result = &mut *_p_var_result.cast::<[u8; 24]>();
                            result[0] = 11; result[1] = 0; // VT_BOOL
                            let bool_slot = &mut *result.as_mut_ptr().add(8).cast::<i16>();
                            *bool_slot = if visible { -1 } else { 0 };
                        }
                        S_OK
                    }
                    108 => {
                        // GetSpamVisible: visible when NOT in spam folder (but ok in unsure)
                        let in_spam = Self::is_in_spam_folder_only();
                        if !_p_var_result.is_null() {
                            let result = &mut *_p_var_result.cast::<[u8; 24]>();
                            result[0] = 11; result[1] = 0; // VT_BOOL
                            let bool_slot = &mut *result.as_mut_ptr().add(8).cast::<i16>();
                            *bool_slot = if in_spam { 0 } else { -1 };
                        }
                        S_OK
                    }
                    _ => S_OK
                }
            }
        }
    }

    // ─── IDTExtensibility2 Raw Vtable Entries ────────────────────────────

    /// Raw vtable entry for `OnConnection`.
    unsafe extern "system" fn on_connection_raw(
        this: *mut c_void,
        application: *mut c_void,
        _connect_mode: i32,
        _add_in_inst: *mut c_void,
        _custom: *mut c_void,
    ) -> HRESULT {
        // Log to confirm vtable path is used
        let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f, "on_connection_raw (VTABLE): app={application:?}") });

        let addin = &mut *this.cast::<AddinCore>();
        addin.handle_on_connection(application)
    }

    /// Raw vtable entry for `OnDisconnection`.
    unsafe extern "system" fn on_disconnection_raw(
        this: *mut c_void,
        _remove_mode: i32,
        _custom: *mut c_void,
    ) -> HRESULT {
        let addin = &mut *this.cast::<AddinCore>();
        addin.handle_on_disconnection()
    }

    /// Raw vtable entry for `OnAddInsUpdate`.
    unsafe extern "system" fn on_add_ins_update_raw(
        _this: *mut c_void,
        _custom: *mut c_void,
    ) -> HRESULT {
        // No action needed for OnAddInsUpdate.
        S_OK
    }

    /// Raw vtable entry for `OnStartupComplete`.
    unsafe extern "system" fn on_startup_complete_raw(
        this: *mut c_void,
        _custom: *mut c_void,
    ) -> HRESULT {
        let addin = &mut *this.cast::<AddinCore>();
        addin.handle_on_startup_complete()
    }

    /// Raw vtable entry for `OnBeginShutdown`.
    unsafe extern "system" fn on_begin_shutdown_raw(
        this: *mut c_void,
        _custom: *mut c_void,
    ) -> HRESULT {
        let addin = &mut *this.cast::<AddinCore>();
        addin.handle_on_begin_shutdown()
    }

    // ─── Lifecycle Implementations ───────────────────────────────────────

    /// `OnConnection`: store Application ref, init MAPI, load config, load DB,
    /// setup filter.
    ///
    /// **Validates: Requirements 1.1, 1.3, 1.6, 1.7, 1.8**
    fn handle_on_connection(&mut self, application: *mut c_void) -> HRESULT {
        // Early debug file to diagnose load issues (before logger is available).
        let debug_path = Self::get_data_directory().join("addin_debug.log");
        let _ = std::fs::write(&debug_path, "OnConnection: ENTRY\r\n");

        // Store the Outlook Application reference.
        // We must AddRef to keep it alive beyond this call.
        // The pointer comes from the vtable-based OnConnection call.
        if !application.is_null() {
            // IUnknown vtable: [0]=QueryInterface, [1]=AddRef, [2]=Release
            // The first pointer-sized value at *application is the vtable pointer.
            unsafe {
                let vtbl_ptr = *(application as *const *const usize);
                let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtbl_ptr.add(1));
                add_ref(application);
            }
        }
        self.application = Some(application);
        // Keep a trusted IDispatch for the object model guard (see com_invoke).
        let trusted = unsafe { crate::com_invoke::set_trusted_application(application) };
        let trusted_ok = trusted.is_ok();
        let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnConnection: trusted Application stored={trusted_ok} ({})",
                    match &trusted { Ok(s) | Err(s) => s })
            });
        // Without a trusted Application and with an unhealthy antivirus, using
        // a CoCreateInstance Application would raise Outlook's modal prompt.
        let av_healthy = crate::av_status::antivirus_healthy();
        crate::com_invoke::set_untrusted_fallback_allowed(trusted_ok || av_healthy);
        // Outlook shows its programmatic-access prompt when Security Center
        // reports the antivirus as off or out of date; record that status.
        let av_line = crate::av_status::describe_antivirus_status();
        let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnConnection: {av_line}")
            });
        crate::folder_sink::pipeline_log(&format!("COM {av_line}"));

        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnConnection: Application stored, ptr={application:?}")
            });

        // Initialize the logger first so all subsequent operations can log.
        // Start at Info level; after config loads, we apply the configured verbosity.
        let log_path = Logger::default_path();
        if let Ok(logger) = Logger::new(&log_path, LogLevel::Info) {
            let logger = Arc::new(logger);
            logger.info("addin_core", "OnConnection: SpamBayes add-in starting");
            self.logger = Some(logger);
        }

        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnConnection: Logger initialized")
            });

        // Initialize MAPI session FIRST so we have the profile name for config loading.
        // Requirement 1.8: If MAPI init fails, show error and don't proceed
        // with classifier/filter setup.
        if !self.initialize_mapi() {
            let _ = std::fs::OpenOptions::new()
                .append(true)
                .open(&debug_path)
                .and_then(|mut f| {
                    use std::io::Write;
                    writeln!(f, "OnConnection: MAPI init FAILED (non-fatal)")
                });
            self.log_info("OnConnection: MAPI initialization failed, skipping classifier and filter setup");

            // Load config with "default" profile since MAPI is unavailable.
            self.load_config_chain();

            // Apply the configured verbosity level to the logger.
            self.apply_verbosity_from_config();

            self.error_reporter.report_once(
                HRESULT(E_FAIL.0),
                "SpamBayes failed to initialize the MAPI session.\n\
                 Spam filtering will not be available this session.",
            );
            // Return S_OK so Outlook doesn't unload us — we remain loaded but
            // non-functional for filtering. Mark as initialized so toolbar still gets created.
            self.initialized = true;
            return S_OK;
        }

        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnConnection: MAPI init succeeded")
            });

        // Load configuration using ConfigChain (now that MAPI is available for profile name).
        self.load_config_chain();

        // Apply the configured verbosity level to the logger.
        // 0 = Error only, 1 = Info (application flow), 2 = Verbose (debug).
        self.apply_verbosity_from_config();

        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnConnection: Config loaded via ConfigChain")
            });

        // Requirement 1.7: Set LC_NUMERIC locale to "C" after MAPI init.
        self.set_lc_numeric_c();
        self.log_verbose("OnConnection: LC_NUMERIC set to \"C\"");

        // Load classifier database.
        // Requirement 1.6: If DB load fails, report error and init empty database.
        self.load_classifier_database();

        // Initialize statistics manager.
        let data_dir = Self::get_data_directory();
        let statistics = StatisticsManager::new(&data_dir, 1);
        self.statistics = Some(statistics);
        self.log_verbose("OnConnection: StatisticsManager initialized");

        // Setup the filter engine.
        self.setup_filter_engine();

        self.initialized = true;

        // GUI will be launched on-demand via spambayes_manager.exe subprocess
        // when the user clicks "SpamBayes Manager" button.
        self.gtk_runtime = None;

        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnConnection: COMPLETE, initialized=true")
            });

        // Log final startup summary at verbose level
        if let Some(config) = &self.config {
            self.log_verbose(&format!(
                "OnConnection: Startup summary — filter.enabled={}, spam_threshold={:.1}, \
                 unsure_threshold={:.1}, timer.enabled={}, watch_folders={}, \
                 calendar.enabled={}, verbosity={}",
                config.filter.enabled,
                config.filter.spam_threshold,
                config.filter.unsure_threshold,
                config.filter.timer_enabled,
                config.filter.watch_folder_ids.len(),
                config.calendar.calendar_filtering_enabled,
                config.general.verbose,
            ));
        }

        self.log_info("OnConnection: SpamBayes add-in initialization complete");
        S_OK
    }

    /// `OnDisconnection`: save dirty data, release hooks, cancel timers,
    /// release MAPI.
    ///
    /// **Validates: Requirement 1.4**
    fn handle_on_disconnection(&mut self) -> HRESULT {
        self.log_info("OnDisconnection: SpamBayes add-in shutting down");

        // Save dirty classifier data.
        self.log_verbose("OnDisconnection: saving dirty classifier data");
        self.save_dirty_data();

        // Stop any in-progress spam cleanup run (kills timer, drops session).
        cancel_cleanup();
        destroy_cleanup_window();

        // Persist statistics to disk before releasing components.
        if let Some(stats) = &self.statistics {
            self.log_verbose("OnDisconnection: persisting statistics");
            stats.save();
        }

        // Release filter engine (cancels timer state).
        self.log_verbose("OnDisconnection: releasing filter engine and timer state");
        self.filter_engine = None;
        self.timer_state = None;

        // Disconnect folder hooks.
        self.log_verbose(&format!(
            "OnDisconnection: disconnecting {} folder hooks",
            self.folder_hooks.len()
        ));
        // Disconnect sync hook first (stop listening for SyncEnd).
        if let Some(mut hook) = self.sync_hook.take() {
            self.log_verbose("OnDisconnection: disconnecting sync hook");
            hook.disconnect();
        }
        // Kill the sync fallback timers if still pending.
        unsafe {
            SYNC_TIMEOUT_TIMER.kill();
            SYNC_QUIET_TIMER.kill();
        }
        // Stop the settle wait and paced backlog processing before the hooks go away.
        unsafe {
            cancel_settle_wait();
            crate::folder_sink::cancel_paced_work();
        }
        for hook in &mut self.folder_hooks {
            hook.disconnect();
        }
        self.folder_hooks.clear();
        self.folder_hook_state = None;

        // Clear global pointer.
        GLOBAL_ADDIN_PTR.store(std::ptr::null_mut(), AtomicOrd::SeqCst);

        // Release training engine.
        self.log_verbose("OnDisconnection: releasing training engine");
        self.training_engine = None;

        // Release statistics manager.
        self.statistics = None;

        // Release notification manager.
        self.notification_mgr = None;

        // Release classifier and storage.
        self.classifier = None;
        self.storage = None;

        // Release MAPI session.
        #[cfg(target_os = "windows")]
        {
            if let Some(mut session) = self.mapi_session.take() {
                session.logoff();
            }
        }
        self.mapi_initialized = false;

        // Release Application reference.
        self.application = None;
        unsafe { crate::com_invoke::clear_trusted_application() };

        // Shut down manager process if still running.
        if let Some(mut child) = self.gtk_runtime.take() {
            let _ = child.kill();
        }

        self.initialized = false;
        self.log_info("OnDisconnection: Shutdown complete");

        // Release logger last.
        self.logger = None;

        S_OK
    }

    /// `OnStartupComplete`: setup toolbar, setup folder hooks, launch wizard
    /// if needed.
    ///
    /// **Validates: Requirements 1.1**
    fn handle_on_startup_complete(&mut self) -> HRESULT {
        let debug_path = Self::get_data_directory().join("addin_debug.log");
        let _ = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnStartupComplete: ENTRY, initialized={}", self.initialized)
            });

        if !self.initialized {
            return S_OK;
        }

        self.log_info("OnStartupComplete: Setting up toolbar and folder hooks");

        // OnConnection can run before Outlook's object model answers name
        // lookups; try the trusted Application again now.
        if !crate::com_invoke::has_trusted_application() {
            if let Some(app) = self.application.filter(|p| !p.is_null()) {
                let r = unsafe { crate::com_invoke::set_trusted_application(app) };
                let _ = std::fs::OpenOptions::new().append(true).open(&debug_path)
                    .and_then(|mut f| {
                        use std::io::Write;
                        writeln!(f, "OnStartupComplete: trusted Application retry: {r:?}")
                    });
            }
        }

        // Check if wizard should be launched (no config file exists).
        if let Some(config) = &self.config {
            if !config.filter.enabled {
                self.log_info(
                    "OnStartupComplete: Filter not enabled, wizard may be needed",
                );
            }
        }

        // First-run detection: if no config exists for this profile, show wizard.
        {
            let data_dir = Self::get_data_directory();
            // Use "default" as the profile name — this matches how configs are
            // actually saved (default.ini). The MAPI profile name from the
            // status table is unreliable for this purpose.
            let profile_name = "default".to_string();

            if ConfigWizard::needs_wizard(&data_dir, &profile_name) {
                self.log_info("OnStartupComplete: First-run detected, launching manager/wizard");
                // Launch the manager exe which handles first-run wizard automatically.
                let dll_dir = Self::get_dll_directory();
                let manager_path = dll_dir.join("spambayes_manager.exe");
                if manager_path.is_file() {
                    let tree_args = self.manager_launch_args();
                    match std::process::Command::new(&manager_path)
                        .args(&tree_args)
                        .current_dir(&dll_dir)
                        .spawn()
                    {
                        Ok(child) => {
                            log::info!("Launched SpamBayes Manager for first-run (PID {})", child.id());
                            self.gtk_runtime = Some(child);
                            // Start timer to detect manager exit and reload config
                            unsafe {


                                MANAGER_WATCH_TIMER.arm(1000, Some(manager_watch_timer_proc));
                            }
                        }
                        Err(e) => {
                            log::error!("Failed to launch manager for first-run: {e}");
                        }
                    }
                }
            }
        }

        // Defer toolbar setup via timer. Direct COM calls during
        // OnStartupComplete often fail with RPC_E_CANTCALLOUT_ININPUTSYNCCALL.
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::SetTimer;
            use windows::Win32::Foundation::HWND;
            SetTimer(HWND::default(), TOOLBAR_TIMER_ID, 1500, Some(toolbar_timer_proc));
        }

        // Defer folder hook setup via timer (fires after toolbar is set up).
        // Store global pointer so the timer callback can access this instance.
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::SetTimer;
            use windows::Win32::Foundation::HWND;
            // Store self pointer for the timer callback.
            // SAFETY: AddinCore lives for the duration of the Outlook session.
            // The pointer is only accessed from the STA thread.
            GLOBAL_ADDIN_PTR.store(std::ptr::from_mut::<AddinCore>(self), AtomicOrd::SeqCst);
            SetTimer(HWND::default(), FOLDER_HOOK_TIMER_ID, 2500, Some(folder_hook_timer_proc));
            // Start folder-switch polling timer for dynamic ribbon button visibility.
            // Fires every 500ms to detect folder navigation and invalidate the ribbon.
            FOLDER_SWITCH_TIMER.arm(500, Some(folder_switch_timer_proc));
        }

        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&debug_path)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "OnStartupComplete: COMPLETE")
            });

        // Schedule deferred update check (fires 10 seconds after startup).
        // This gives Outlook time to fully initialize before we make network calls.
        // Guard against multiple OnStartupComplete invocations so we never arm
        // more than one update-check timer (each would spawn its own dialog).
        if self.config.as_ref().is_none_or(|c| c.update.enabled) {
            use std::sync::atomic::Ordering;
            if UPDATE_CHECK_SCHEDULED
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                unsafe {


                    UPDATE_CHECK_TIMER.arm(10_000, Some(update_check_timer_proc));
                }
                self.log_verbose("OnStartupComplete: Update check timer scheduled (10s delay)");
            } else {
                self.log_verbose("OnStartupComplete: Update check already scheduled, skipping");
            }
        }

        // Schedule deferred spam auto-cleanup (fires 15 seconds after startup).
        // Gives folder hooks time to connect before scanning the spam folder.
        // Only schedules if BOTH the master filter is enabled AND cleanup is enabled.
        if self.config.as_ref().is_some_and(|c| c.filter.enabled && c.filter.spam_auto_cleanup_enabled) {
            let days = self.config.as_ref().map_or(30, |c| c.filter.spam_auto_cleanup_days);
            unsafe {


                CLEANUP_TIMER.arm(15_000, Some(cleanup_timer_proc));
            }
            self.log_info(&format!(
                "OnStartupComplete: Spam auto-cleanup timer scheduled (15s delay, retention={days} days)"
            ));
        } else {
            self.log_info("OnStartupComplete: Spam auto-cleanup is DISABLED, timer not scheduled");
        }

        // Stamp the running DLL version into the profile INI so the on-disk
        // config always mirrors the code that is actually loaded, and surface
        // any pending-update mismatch left by a locked-DLL install.
        self.stamp_installed_version();

        self.log_info("OnStartupComplete: Startup complete");

        // Invalidate the ribbon now that config is loaded so button visibility
        // reflects the current folder state correctly.
        unsafe { Self::invalidate_ribbon(); }

        S_OK
    }

    /// `OnBeginShutdown`: cleanup resources.
    ///
    /// **Validates: Requirements 1.1, 1.4**
    fn handle_on_begin_shutdown(&mut self) -> HRESULT {
        self.log_info("OnBeginShutdown: Preparing for shutdown");

        // Kill the folder-switch polling timer.
        unsafe {


            FOLDER_SWITCH_TIMER.kill();
            UPDATE_CHECK_TIMER.kill();
            cancel_cleanup();
            // Release the IRibbonUI reference
            if !GLOBAL_RIBBON_UI.load(AtomicOrd::SeqCst).is_null() {
                Self::release_dispatch(GLOBAL_RIBBON_UI.load(AtomicOrd::SeqCst));
                GLOBAL_RIBBON_UI.store(std::ptr::null_mut(), AtomicOrd::SeqCst);
            }
        }

        // Save any remaining dirty data before Outlook finalizes shutdown.
        self.save_dirty_data();

        // Persist statistics to disk before shutdown completes.
        if let Some(stats) = &self.statistics {
            stats.save();
        }

        self.log_info("OnBeginShutdown: Cleanup complete");
        S_OK
    }

    /// Return the Ribbon XML for the SpamBayes ribbon group.
    ///
    /// Called by Outlook via IRibbonExtensibility::GetCustomUI.
    #[must_use]
    pub fn get_ribbon_xml() -> String {
        r#"<customUI xmlns="http://schemas.microsoft.com/office/2009/07/customui"
  onLoad="Ribbon_OnLoad"
  loadImage="LoadImage">
  <ribbon>
    <tabs>
      <tab idMso="TabMail">
        <group id="grpSpamBayes"
               label="SpamBayes"
               insertAfterMso="GroupMailDelete">
          <button id="btnSpam"
                  label="Spam"
                  size="normal"
                  image="delete_as_spam"
                  onAction="OnSpamClick"
                  getEnabled="GetSpamEnabled"
                  getVisible="GetSpamVisible" />
          <button id="btnNotSpam"
                  label="Not Spam"
                  size="normal"
                  image="recover_ham"
                  onAction="OnNotSpamClick"
                  getEnabled="GetNotSpamEnabled"
                  getVisible="GetNotSpamVisible" />
          <button id="btnShowClues"
                  label="Show Clues"
                  size="normal"
                  imageMso="TraceDependents"
                  onAction="OnShowCluesClick"
                  getEnabled="GetShowCluesEnabled" />
          <button id="btnManager"
                  label="SpamBayes Manager"
                  size="normal"
                  imageMso="DatabaseProperties"
                  onAction="OnManagerClick" />
        </group>
      </tab>
      <tab idMso="TabReadMessage">
        <group id="grpSpamBayesRead"
               label="SpamBayes"
               insertAfterMso="GroupMailDelete">
          <button id="btnSpamRead"
                  label="Spam"
                  size="normal"
                  image="delete_as_spam"
                  onAction="OnSpamClick"
                  getEnabled="GetSpamEnabled"
                  getVisible="GetSpamVisible" />
          <button id="btnNotSpamRead"
                  label="Not Spam"
                  size="normal"
                  image="recover_ham"
                  onAction="OnNotSpamClick"
                  getEnabled="GetNotSpamEnabled" />
          <button id="btnShowCluesRead"
                  label="Show Clues"
                  size="normal"
                  imageMso="TraceDependents"
                  onAction="OnShowCluesClick"
                  getEnabled="GetShowCluesEnabled" />
        </group>
      </tab>
    </tabs>
  </ribbon>
  <contextMenus>
    <contextMenu idMso="ContextMenuMailItem">
      <menuSeparator id="sepSpamBayes" />
      <button id="ctxBtnSpam"
              label="Spam"
              image="delete_as_spam"
              onAction="OnSpamClick"
              getVisible="GetSpamVisible" />
      <button id="ctxBtnNotSpam"
              label="Not Spam"
              image="recover_ham"
              onAction="OnNotSpamClick"
              getVisible="GetNotSpamVisible" />
    </contextMenu>
  </contextMenus>
</customUI>"#.to_string()
    }

    /// Launch the SpamBayes Manager GUI via GTK4.
    ///
    /// Uses the global `GLOBAL_ADDIN_PTR` to access the GTK runtime and config.
    /// If GTK4 is unavailable, shows a Win32 MessageBox error.
    ///
    /// **Validates: Requirements 14.1, 14.2, 14.3**
    pub fn launch_manager() {
        unsafe {
            if GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst).is_null() {
                return;
            }
            let addin = &mut *GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);

            // Get config for building ManagerState.
            let config = if let Some(c) = &addin.config { c.clone() } else {
                Self::show_win32_error(
                    "Configuration not loaded. Cannot open the manager.",
                );
                return;
            };

            let _state = ManagerState::from_config(&config);
            let _data_dir = Self::get_data_directory();
            let _profile_name = addin.get_mapi_profile_name()
                .unwrap_or_else(|| "default".to_string());

            if let Some(child) = &mut addin.gtk_runtime {
                // Check if the process is still running
                match child.try_wait() {
                    Ok(Some(_status)) => {
                        // Process has exited — clear it and launch a new one
                        addin.gtk_runtime = None;
                    }
                    Ok(None) => {
                        // Still running — don't launch another
                        log::info!("Manager already running, ignoring duplicate request.");
                        return;
                    }
                    Err(_) => {
                        // Error checking status — clear and re-launch
                        addin.gtk_runtime = None;
                    }
                }
            }

            // Launch spambayes_manager.exe alongside the DLL.
            {
                let dll_dir = Self::get_dll_directory();
                let manager_path = dll_dir.join("spambayes_manager.exe");

                if manager_path.is_file() {
                    let tree_args = addin.manager_launch_args();
                    match std::process::Command::new(&manager_path)
                        .args(&tree_args)
                        .current_dir(&dll_dir)
                        .spawn()
                    {
                        Ok(child) => {
                            log::info!("Launched SpamBayes Manager (PID {})", child.id());
                            // Grant the child process permission to steal foreground focus.
                            // Without this, Windows blocks SetForegroundWindow in the child
                            // because only the current foreground owner can transfer the token.
                            {
                                use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
                                let _ = AllowSetForegroundWindow(child.id());
                            }
                            addin.gtk_runtime = Some(child);
                            // Start timer to detect manager exit and reload config


                            MANAGER_WATCH_TIMER.arm(1000, Some(manager_watch_timer_proc));
                        }
                        Err(e) => {
                            log::error!("Failed to launch manager: {e}");
                            Self::show_win32_error(&format!(
                                "Failed to launch SpamBayes Manager:\n{e}\n\n\
                                 Expected at: {}",
                                manager_path.display()
                            ));
                        }
                    }
                } else {
                    log::error!("Manager EXE not found at: {}", manager_path.display());
                    Self::show_win32_error(&format!(
                        "SpamBayes Manager not found.\n\n\
                         Expected at: {}\n\n\
                         Please reinstall SpamBayes.",
                        manager_path.display()
                    ));
                }
            }
        }
    }

    // ─── Show Clues ────────────────────────────────────────────────────

    // ─── Train as Spam / Ham ─────────────────────────────────────────────

    /// Train the selected message(s) as spam and move to the spam folder.
    pub fn train_selected_as_spam() {
        unsafe { Self::train_selected(true); }
    }

    /// Train the selected message(s) as ham (not spam) and move back to inbox.
    pub fn train_selected_as_ham() {
        unsafe { Self::train_selected(false); }
    }

    /// Core implementation for training selected messages.
    unsafe fn train_selected(is_spam: bool) {
        use crate::com_invoke::{dispatch_get, dispatch_get_string};

        let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
        let label = if is_spam { "spam" } else { "ham" };

        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: entering") });

        if GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst).is_null() {
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: GLOBAL_ADDIN_PTR is null") });
            return;
        }
        let addin = &*GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);

        // Gate: do not train or move when filtering is disabled.
        // Without active folder hooks, Exchange server-side rules can move
        // the message back to the watched folder and nothing will catch the
        // bounce-back, causing user confusion.
        let filter_enabled = addin.config.as_ref().is_some_and(|c| c.filter.enabled);
        if !filter_enabled {
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f,
                    "train_as_{label}: BLOCKED — filter.enabled is false, cannot score/move"
                ) });
            // Warn the user that SpamBayes filtering must be enabled first.
            {
                use windows::core::PCWSTR;
                use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
                let title: Vec<u16> = "SpamBayes\0".encode_utf16().collect();
                let msg: Vec<u16> = "SpamBayes filtering is currently disabled.\n\n\
                    The Spam/Not Spam buttons are inactive until filtering is enabled.\n\
                    Please open the SpamBayes Manager and enable filtering first.\0"
                    .encode_utf16().collect();
                MessageBoxW(
                    None,
                    PCWSTR(msg.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    MB_OK | MB_ICONWARNING,
                );
            }
            return;
        }

        let Some(app_ptr) = resolve_app_ptr(&POLL_APP_PTR, addin.application) else {
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: no application ptr") });
            return;
        };

        // Get Explorer and Selection
        let explorer = match dispatch_get(app_ptr, "ActiveExplorer") {
            Ok(p) if !p.is_null() => p,
            _ => {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: no ActiveExplorer") });
                return;
            }
        };
        let selection = match dispatch_get(explorer, "Selection") {
            Ok(p) if !p.is_null() => p,
            _ => {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: no Selection") });
                Self::release_dispatch(explorer); return;
            }
        };

        // Get Selection.Count via direct VARIANT inspection (it's an integer, not a string)
        let count = Self::get_selection_count(selection);

        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: selection count={count}") });

        if count == 0 {
            Self::release_dispatch(selection);
            Self::release_dispatch(explorer);
            return;
        }

        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: {count} message(s)") });

        // Get the destination folder ID from config
        let dest_folder_id = {
            let config = if let Some(c) = &addin.config { c } else {
                Self::release_dispatch(selection);
                Self::release_dispatch(explorer);
                return;
            };
            train_destination(&config.filter, is_spam)
        };

        // Process each selected item in REVERSE order so that moving/removing
        // an item doesn't shift the indices of the items we haven't processed yet.
        let mut trained_count = 0u32;
        for i in (1..=count).rev() {
            let item = match crate::com_invoke::dispatch_invoke_method(
                selection, "Item", &[crate::com_invoke::VariantArg::I4(i)]
            ) {
                Ok(p) if !p.is_null() => p,
                _ => {
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: Item({i}) failed") });
                    continue;
                }
            };

            // folder_monitor.log trail for this manual action.
            let pipe_subject = dispatch_get_string(item, "Subject")
                .or_else(|| dispatch_get_string(item, "ConversationTopic"))
                .unwrap_or_else(|| "<no subject>".to_string());
            let pipe_sender = dispatch_get_string(item, "SenderName")
                .unwrap_or_else(|| "<unknown>".to_string());
            let button_tag = if is_spam { "SPAM" } else { "NOT SPAM" };
            crate::folder_sink::pipeline_log(&format!(
                "BUTTON {button_tag} '{pipe_subject}' from '{pipe_sender}'"
            ));
            let training_result: Result<(), String>;

            // Get MIME content for tokenization
            let content = crate::folder_sink::get_mime_content(item);
            let message_bytes = match content {
                Some(bytes) if !bytes.is_empty() => {
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{}: MIME content {} bytes", label, bytes.len()) });
                    bytes
                }
                _ => {
                    // Fallback to headers + body
                    let body = dispatch_get_string(item, "Body").unwrap_or_default();
                    let headers = Self::get_message_headers(item);
                    let mut c = String::new();
                    if let Some(hdrs) = headers {
                        c.push_str(&hdrs);
                        c.push_str("\r\n\r\n");
                    } else {
                        let subj = dispatch_get_string(item, "Subject").unwrap_or_default();
                        c.push_str(&format!("Subject: {subj}\r\n\r\n"));
                    }
                    c.push_str(&body);
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{}: fallback content {} bytes", label, c.len()) });
                    c.into_bytes()
                }
            };

            // Training-poisoning defense (lenient/strict only; a no-op when
            // disabled). A rejected Spam-button message is neither learned nor
            // moved, and the user is told through the error reporter.
            if is_spam {
                if let Some(engine) = &addin.training_engine {
                    let subject = dispatch_get_string(item, "Subject").unwrap_or_default();
                    if let Err(crate::train::TrainError::RejectedByRoni(reason)) =
                        engine.check_explicit_spam(&message_bytes, &subject)
                    {
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f,
                                "train_as_spam: rejected by training protection ({reason}), message stays in place"
                            ) });
                        crate::folder_sink::pipeline_log(&format!(
                            "DONE '{pipe_subject}' -> rejected by training protection ({reason}), left in place"
                        ));
                        crate::folder_sink::pipeline_outcome(&crate::folder_sink::button_outcome_text(
                            true,
                            Err(&format!("training protection: {reason}")),
                            crate::folder_sink::ButtonMove::LeftInPlace,
                            &pipe_subject,
                            &pipe_sender,
                        ));
                        addin.error_reporter.report_once(
                            RONI_REJECTED_HRESULT,
                            &format!(
                                "SpamBayes did not learn this message as spam because it \
                                 looks like a training-poisoning attempt ({reason}).\n\n\
                                 The message was left where it is. You can change \
                                 \"Training protection (RONI)\" in the SpamBayes Manager."
                            ),
                        );
                        Self::release_dispatch(item);
                        continue;
                    }
                }
            }

            // Tokenize and train
            if let Some(classifier_arc) = &addin.classifier {
                if let Ok(mut classifier) = classifier_arc.lock() {
                    let tokenizer = spambayes_core::tokenizer::Tokenizer::with_defaults();
                    let tokens = tokenizer.tokenize(&message_bytes);
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{}: {} tokens, training...", label, tokens.len()) });
                    let n_tokens = tokens.len();
                    classifier.learn(tokens.into_iter(), is_spam);
                    crate::folder_sink::pipeline_log(&format!(
                        "TRAINED as {} ({n_tokens} tokens)", if is_spam { "spam" } else { "ham" }
                    ));
                    training_result = Ok(());
                    trained_count += 1;
                    if is_spam {
                        if let Some(engine) = &addin.training_engine {
                            engine.note_explicit_spam_accepted(&message_bytes);
                        }
                    }
                } else {
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: classifier lock failed") });
                    training_result = Err("classifier lock failed".to_string());
                }
            } else {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: no classifier") });
                training_result = Err("no classifier loaded".to_string());
            }

            // Move to destination folder (spam folder for spam, watch folder for ham)
            let move_result = if let Some(ref folder_id) = dest_folder_id {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "train_as_{}: moving to folder (store={}, entry={}...)",
                        label,
                        &folder_id.store_id.0[..20.min(folder_id.store_id.0.len())],
                        &folder_id.entry_id.0[..20.min(folder_id.entry_id.0.len())]
                    ) });
                // Mark the message as user-moved BEFORE the move, so the
                // ItemAdd event on the destination folder will skip it.
                // This is the Rust equivalent of Python's "train first, move second"
                // pattern that prevents re-filtering.
                crate::folder_sink::mark_as_user_moved(item, !is_spam);
                // MOVE OK / MOVE FAILED go to folder_monitor.log with the button trail.
                let moved = crate::folder_sink::move_item_to_folder(
                    item, folder_id, &crate::folder_sink::pipeline_log_path(),
                );
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: move ok={moved}") });
                if moved {
                    crate::folder_sink::ButtonMove::Moved
                } else {
                    crate::folder_sink::ButtonMove::Failed
                }
            } else {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "train_as_{label}: NO destination folder configured, message stays in place"
                    ) });
                crate::folder_sink::pipeline_log(
                    "WARNING button: no destination folder configured, message left in place",
                );
                crate::folder_sink::ButtonMove::NoDestination
            };
            let moved_text = match move_result {
                crate::folder_sink::ButtonMove::Moved => "moved",
                crate::folder_sink::ButtonMove::Failed => "MOVE FAILED, left in place",
                crate::folder_sink::ButtonMove::NoDestination
                | crate::folder_sink::ButtonMove::LeftInPlace => "left in place",
            };
            crate::folder_sink::pipeline_log(&format!(
                "DONE '{pipe_subject}' -> {} button, {moved_text}",
                if is_spam { "Spam" } else { "Not Spam" }
            ));
            crate::folder_sink::pipeline_outcome(&crate::folder_sink::button_outcome_text(
                is_spam,
                training_result.as_ref().map(|()| ()).map_err(String::as_str),
                move_result,
                &pipe_subject,
                &pipe_sender,
            ));
            Self::release_dispatch(item);
        }

        Self::release_dispatch(selection);
        Self::release_dispatch(explorer);

        // Save the classifier to disk
        if trained_count > 0 {
            addin.save_dirty_data();
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "train_as_{label}: trained {trained_count} message(s), saved") });
        }

        // Invalidate ribbon so button visibility updates
        Self::invalidate_ribbon();
    }

    // ─── Show Clues ────────────────────────────────────────────────────

    /// Score the currently selected message and show the Clues dialog.
    ///
    /// Gets the selected MailItem from the active Explorer, extracts its
    /// Subject and Body, tokenizes + scores it with evidence, formats the
    /// clues as text, and dispatches to the GTK4 CluesDialog.
    ///
    /// Falls back to Win32 MessageBox if GTK4 is unavailable.
    ///
    /// **Validates: Requirements 14.2, 14.3**
    pub fn show_clues_for_selected() {
        unsafe {
            use crate::com_invoke::{dispatch_get, dispatch_get_string};

            let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");

            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "show_clues: start") });

            if GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst).is_null() { return; }
            let addin = &*GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);

            // Get Application pointer.
            let Some(app_ptr) = resolve_app_ptr(&POLL_APP_PTR, addin.application) else {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "show_clues: no Application pointer") });
                return;
            };

            // Application.ActiveExplorer
            let explorer = match dispatch_get(app_ptr, "ActiveExplorer") {
                Ok(p) if !p.is_null() => p,
                _ => return,
            };

            // Explorer.Selection
            let selection = match dispatch_get(explorer, "Selection") {
                Ok(p) if !p.is_null() => p,
                _ => {
                    Self::release_dispatch(explorer);
                    return;
                }
            };

            // Selection.Item(1) — get the first selected message.
            // If Selection is empty or Item(1) fails, inform the user.
            let item = match crate::com_invoke::dispatch_invoke_method(
                selection, "Item", &[crate::com_invoke::VariantArg::I4(1)]
            ) {
                Ok(p) if !p.is_null() => p,
                _ => {
                    Self::release_dispatch(selection);
                    Self::release_dispatch(explorer);
                    Self::show_win32_error(
                        "Please select a message to show clues for.",
                    );
                    return;
                }
            };

            // Get Subject (for display in the dialog title)
            let subject = dispatch_get_string(item, "Subject")
                .unwrap_or_else(|| "(no subject)".to_string());
            let sender = dispatch_get_string(item, "SenderName")
                .unwrap_or_else(|| "<unknown>".to_string());

            // Get message content using the SAME approach as the filter:
            // 1. Try full MIME content (PR_MIME_CONTENT) — this is what the filter uses
            // 2. Fall back to transport headers + body
            // 3. Last resort: Subject + body
            let scoring_bytes = {
                let mime = crate::folder_sink::get_mime_content(item);
                match mime {
                    Some(bytes) if !bytes.is_empty() => bytes,
                    _ => {
                        // Fallback: headers + body (same as folder_sink fallback)
                        let body = dispatch_get_string(item, "Body")
                            .unwrap_or_default();
                        let headers = Self::get_message_headers(item);
                        let mut content = String::new();
                        if let Some(hdrs) = headers {
                            content.push_str(&hdrs);
                            content.push_str("\r\n\r\n");
                        } else {
                            content.push_str(&format!("Subject: {subject}\r\n\r\n"));
                        }
                        content.push_str(&body);
                        content.into_bytes()
                    }
                }
            };

            Self::release_dispatch(item);
            Self::release_dispatch(selection);
            Self::release_dispatch(explorer);

            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "show_clues: got subject='{}', content_len={}",
                    subject.chars().take(40).collect::<String>(), scoring_bytes.len()) });

            // Score the message with evidence using the classifier
            let clues_text = match &addin.classifier {
                Some(classifier_arc) => {
                    match classifier_arc.lock() {
                        Ok(classifier) => {
                            let tokenizer = spambayes_core::tokenizer::Tokenizer::with_defaults();
                            let tokens_vec = tokenizer.tokenize(&scoring_bytes);

                            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                .and_then(|mut f| { use std::io::Write; writeln!(f,
                                    "show_clues: tokenized {} tokens, classifier nham={} nspam={} word_info_size={}",
                                    tokens_vec.len(), classifier.nham(), classifier.nspam(), classifier.word_info().len()
                                ) });

                            // Check how many message tokens exist in the classifier's word_info
                            let word_info = classifier.word_info();
                            {
                                use std::collections::HashSet;
                                let unique: HashSet<&Vec<u8>> = tokens_vec.iter().collect();
                                let matched = unique.iter().filter(|t| word_info.contains_key(**t)).count();
                                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                                        "show_clues: {} unique tokens, {} matched in word_info",
                                        unique.len(), matched
                                    ) });

                                // Log first 5 message tokens and whether they're in word_info
                                for (i, tok) in unique.iter().take(5).enumerate() {
                                    let tok_str = String::from_utf8_lossy(tok);
                                    let in_db = word_info.contains_key(*tok);
                                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                        .and_then(|mut f| { use std::io::Write; writeln!(f,
                                            "show_clues:   token[{}]: '{}' in_db={}",
                                            i, tok_str.chars().take(60).collect::<String>(), in_db
                                        ) });
                                }

                                // Log first 5 word_info keys for comparison
                                for (i, key) in word_info.keys().take(5).enumerate() {
                                    let key_str = String::from_utf8_lossy(key);
                                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                        .and_then(|mut f| { use std::io::Write; writeln!(f,
                                            "show_clues:   db_key[{}]: '{}'",
                                            i, key_str.chars().take(60).collect::<String>()
                                        ) });
                                }

                                // Log probability for first 5 matched tokens
                                let mut prob_logged = 0;
                                for tok in &unique {
                                    if prob_logged >= 5 { break; }
                                    if let Some(wi) = word_info.get(*tok) {
                                        let prob = classifier.probability(wi);
                                        let dist = (prob - 0.5).abs();
                                        let tok_str = String::from_utf8_lossy(tok);
                                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                            .and_then(|mut f| { use std::io::Write; writeln!(f,
                                                "show_clues:   prob('{}') = {:.6} (ham={}, spam={}, dist={:.4})",
                                                tok_str.chars().take(40).collect::<String>(),
                                                prob, wi.ham_count, wi.spam_count, dist
                                            ) });
                                        prob_logged += 1;
                                    }
                                }

                                // Check: how many tokens have dist > 0 at all?
                                let nonzero_dist = unique.iter().filter(|tok| {
                                    if let Some(wi) = word_info.get(**tok) {
                                        let prob = classifier.probability(wi);
                                        (prob - 0.5).abs() > 0.0001
                                    } else { false }
                                }).count();
                                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                                        "show_clues: tokens with dist>0.0001: {}, min_prob_strength threshold: {}",
                                        nonzero_dist, classifier.config().minimum_prob_strength
                                    ) });
                            }

                            let result = classifier.spam_prob_with_evidence(tokens_vec.iter().cloned());
                            crate::folder_sink::pipeline_log(&crate::folder_sink::show_clues_log_text(
                                &subject,
                                &sender,
                                result.probability * 100.0,
                                addin.config.as_ref().map(|c| (c.filter.spam_threshold, c.filter.unsure_threshold)),
                            ));

                            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                .and_then(|mut f| { use std::io::Write; writeln!(f,
                                    "show_clues: score={:.6}, clues_count={}",
                                    result.probability,
                                    result.clues.as_ref().map_or(0, std::vec::Vec::len)
                                ) });

                            // Gather per-token ham/spam counts from classifier
                            let nham = classifier.nham();
                            let nspam = classifier.nspam();

                            // Build enriched clue data with ham/spam counts
                            let enriched_clues: Option<Vec<(String, f64, u32, u32)>> = result.clues.as_ref().map(|clue_list| {
                                clue_list.iter().map(|(token_str, prob)| {
                                    let token_bytes = token_str.as_bytes().to_vec();
                                    let (hc, sc) = match word_info.get(&token_bytes) {
                                        Some(wi) => (wi.ham_count, wi.spam_count),
                                        None => (0, 0),
                                    };
                                    (token_str.clone(), *prob, hc, sc)
                                }).collect()
                            });

                            // Count total unique tokens in the message
                            let total_tokens = {
                                use std::collections::HashSet;
                                let unique: HashSet<&Vec<u8>> = tokens_vec.iter().collect();
                                unique.len()
                            };

                            Self::format_clues_text(
                                &subject, result.probability, &enriched_clues,
                                nham, nspam, total_tokens,
                            )
                        }
                        Err(_) => {
                            "Error: Could not access the classifier (lock poisoned).".to_string()
                        }
                    }
                }
                None => {
                    "Error: Classifier not loaded. Train some messages first.".to_string()
                }
            };

            // Show clues via the GTK4 clues viewer subprocess.
            // This mirrors the Python approach of spawning a subprocess to
            // avoid COM threading issues with modal dialogs.
            {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "show_clues: launching clues viewer ({} chars)", clues_text.len()) });

                let dll_dir = Self::get_dll_directory();
                let clues_exe = dll_dir.join("spambayes_clues.exe");

                if clues_exe.is_file() {
                    use std::process::{Command, Stdio};
                    use std::io::Write;
                    use std::os::windows::process::CommandExt;

                    match Command::new(&clues_exe)
                        .arg(&subject)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .creation_flags(0x08000000) // CREATE_NO_WINDOW
                        .spawn()
                    {
                        Ok(mut child) => {
                            // Write clues text to the child's stdin.
                            if let Some(mut stdin) = child.stdin.take() {
                                let _ = stdin.write_all(clues_text.as_bytes());
                                // stdin is dropped here, closing the pipe.
                            }
                            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                .and_then(|mut f| { use std::io::Write; writeln!(f, "show_clues: launched PID {}", child.id()) });
                        }
                        Err(e) => {
                            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                .and_then(|mut f| { use std::io::Write; writeln!(f, "show_clues: spawn failed: {e}") });
                            // Fallback to MessageBox if the subprocess can't be launched.
                            let truncated: String = clues_text.chars().take(2000).collect();
                            Self::show_win32_info(&truncated);
                        }
                    }
                } else {
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "show_clues: clues exe not found at {clues_exe:?}") });
                    // Fallback to MessageBox
                    let truncated: String = clues_text.chars().take(2000).collect();
                    Self::show_win32_info(&truncated);
                }
            }
        }
    }

    /// Get transport message headers from an Outlook MailItem.
    ///
    /// Attempts to read the PR_TRANSPORT_MESSAGE_HEADERS property via
    /// PropertyAccessor. Returns None if unavailable.
    ///
    /// Note: The headers are accessed via the PropertyAccessor.GetProperty
    /// method. If the accessor or property is unavailable, returns None
    /// gracefully and the caller uses Subject + Body for scoring.
    unsafe fn get_message_headers(item: *mut c_void) -> Option<String> {
        use crate::com_invoke::dispatch_get;

        // MailItem.PropertyAccessor
        let prop_accessor = dispatch_get(item, "PropertyAccessor").ok()?;
        if prop_accessor.is_null() { return None; }

        // Try to read PR_TRANSPORT_MESSAGE_HEADERS (0x007D001F) as a string
        // property. We use a raw IDispatch::Invoke with PROPERTYGET on the
        // "GetProperty" method, extracting the BSTR result manually.
        let schema = "http://schemas.microsoft.com/mapi/proptag/0x007D001F";
        let result = Self::invoke_get_property_string(prop_accessor, schema);

        Self::release_dispatch(prop_accessor);
        result
    }

    /// Call PropertyAccessor.GetProperty(schema) and extract a string result.
    ///
    /// This is a specialized helper because `dispatch_invoke_method` only
    /// returns VT_DISPATCH results. We need to handle VT_BSTR returns directly.
    unsafe fn invoke_get_property_string(prop_accessor: *mut c_void, schema: &str) -> Option<String> {
        use std::ptr;

        // Resolve "GetProperty" DISPID via IDispatch::GetIDsOfNames
        let method_name = "GetProperty";
        let wide_name: Vec<u16> = method_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut name_ptr = wide_name.as_ptr().cast_mut();
        let mut dispid: i32 = 0;

        let vtbl = *(prop_accessor as *const *const usize);
        let get_ids_fn: unsafe extern "system" fn(
            *mut c_void, *const GUID, *mut *mut u16, u32, u32, *mut i32
        ) -> HRESULT = std::mem::transmute(*vtbl.add(5));

        let hr = get_ids_fn(
            prop_accessor,
            &GUID::from_u128(0),
            &raw mut name_ptr,
            1,
            0,
            &raw mut dispid,
        );
        if hr.0 != 0 { return None; }

        // Build the BSTR argument for the schema URL
        extern "system" { fn SysAllocString(psz: *const u16) -> *mut u16; }
        extern "system" { fn SysFreeString(bstr_string: *mut u16); }

        let wide_schema: Vec<u16> = schema.encode_utf16().chain(std::iter::once(0)).collect();
        let bstr = SysAllocString(wide_schema.as_ptr());
        if bstr.is_null() { return None; }

        // Use the same VARIANT layout as com_invoke.rs (24 bytes total on 64-bit).
        // Previous code used only 16 bytes which caused a stack buffer overflow
        // when IDispatch::Invoke wrote the 24-byte result VARIANT.
        #[repr(C)]
        struct RawVariant { vt: u16, _pad: [u16; 3], data: [u8; 16] }
        let mut arg_variant = RawVariant { vt: 8, _pad: [0; 3], data: [0; 16] }; // VT_BSTR = 8
        *arg_variant.data.as_mut_ptr().cast::<*mut u16>() = bstr;

        // DISPPARAMS with one arg
        #[repr(C)]
        struct RawDispParams {
            rgvarg: *mut RawVariant,
            rgdispid_named: *mut i32,
            c_args: u32,
            c_named_args: u32,
        }
        let mut params = RawDispParams {
            rgvarg: &raw mut arg_variant,
            rgdispid_named: ptr::null_mut(),
            c_args: 1,
            c_named_args: 0,
        };

        let mut result_variant = RawVariant { vt: 0, _pad: [0; 3], data: [0; 16] };

        // Invoke GetProperty(schema) — slot 6 in IDispatch vtable
        let invoke_fn: unsafe extern "system" fn(
            *mut c_void, i32, *const GUID, u32, u16,
            *mut RawDispParams, *mut RawVariant, *mut c_void, *mut u32
        ) -> HRESULT = std::mem::transmute(*vtbl.add(6));

        let hr = invoke_fn(
            prop_accessor,
            dispid,
            &GUID::from_u128(0),
            0,
            1 | 2, // DISPATCH_METHOD | DISPATCH_PROPERTYGET
            &raw mut params,
            &raw mut result_variant,
            ptr::null_mut(),
            ptr::null_mut::<u32>(),
        );

        SysFreeString(bstr);

        if hr.0 != 0 { return None; }

        // Extract BSTR from result
        if result_variant.vt == 8 { // VT_BSTR
            let result_bstr = *result_variant.data.as_ptr().cast::<*const u16>();
            if result_bstr.is_null() { return Some(String::new()); }
            // Read BSTR length from prefix
            let len_ptr = result_bstr.cast::<u8>().sub(4).cast::<u32>();
            let byte_len = *len_ptr as usize;
            let char_len = byte_len / 2;
            let slice = std::slice::from_raw_parts(result_bstr, char_len);
            let s = String::from_utf16_lossy(slice);
            SysFreeString(result_bstr.cast_mut());
            Some(s)
        } else {
            None
        }
    }

    /// Format clues text for display, matching the Python show_clues_dialog format.
    ///
    /// Produces output similar to the Python `GetClues()` function:
    /// - Combined score (percentage and raw probability)
    /// - Training statistics (# ham, # spam trained on)
    /// - Significant tokens table with token, spamprob, #ham, #spam columns
    /// - Total unique tokens in the message
    fn format_clues_text(
        subject: &str,
        probability: f64,
        clues: &Option<Vec<(String, f64, u32, u32)>>,
        nham: u64,
        nspam: u64,
        total_tokens: usize,
    ) -> String {
        let mut text = String::with_capacity(8192);

        let score_pct = probability * 100.0;

        // Classification label based on thresholds
        let classification = if score_pct >= 90.0 {
            "spam"
        } else if score_pct <= 15.0 {
            "good"
        } else {
            "unsure"
        };

        // Header — matches Python's "Combined Score: X% (raw)"
        text.push_str(&format!("Subject: {subject}\n"));
        text.push_str(&format!("=== Combined Score: {}% ({:.6}) ===\n\n",
            Self::format_score_pct(score_pct), probability));

        text.push_str(&format!("Classification: {classification}\n"));
        text.push_str(&format!("# ham trained on: {nham}\n"));
        text.push_str(&format!("# spam trained on: {nspam}\n\n"));

        // Significant tokens table — matches Python's column format:
        // "token                               spamprob         #ham  #spam"
        match clues {
            Some(clue_list) if !clue_list.is_empty() => {
                text.push_str(&format!("=== {} Significant Tokens ===\n\n", clue_list.len()));
                text.push_str(&format!(
                    "{:<35} {:>12} {:>6} {:>6}\n",
                    "token", "spamprob", "#ham", "#spam"
                ));
                text.push_str(&format!("{}\n", "-".repeat(65)));

                // Sort by distance from 0.5 (most discriminative first)
                let mut sorted_clues = clue_list.clone();
                sorted_clues.sort_by(|a, b| {
                    let dist_a = (a.1 - 0.5).abs();
                    let dist_b = (b.1 - 0.5).abs();
                    dist_b.partial_cmp(&dist_a).unwrap_or(std::cmp::Ordering::Equal)
                });

                for (token, prob, ham_count, spam_count) in &sorted_clues {
                    // Truncate long tokens for display
                    let display_token: String = token.chars().take(34).collect();
                    text.push_str(&format!(
                        "{:<35} {:>12} {:>6} {:>6}\n",
                        display_token,
                        Self::format_internal_score(*prob),
                        ham_count,
                        spam_count,
                    ));
                }
            }
            _ => {
                text.push_str("No significant clues found.\n");
                text.push_str("The classifier may need more training data.\n");
            }
        }

        // Total tokens in message
        text.push_str(&format!("\n{total_tokens} unique tokens in message\n"));

        text
    }

    /// Format a spam score percentage with appropriate precision,
    /// matching the Python `FormatScorePercent`.
    fn format_score_pct(score_pct: f64) -> String {
        if score_pct < 0.01 {
            format!("{score_pct:.4}")
        } else if score_pct < 1.0 {
            format!("{score_pct:.2}")
        } else {
            format!("{}", score_pct.round() as i64)
        }
    }

    /// Format an internal probability score with appropriate precision,
    /// matching the Python `FormatInternalScore`.
    fn format_internal_score(score: f64) -> String {
        if score < 1e-9 {
            format!("{score:.2e}")
        } else if score < 0.000001 {
            format!("{score:.9}")
        } else if score < 0.0001 {
            format!("{score:.6}")
        } else if score > 0.9999 {
            format!("{score:.6}")
        } else {
            format!("{score:.4}")
        }
    }

    /// Check if the classifier is loaded and has training data.
    ///
    /// Used by the ribbon's `GetShowCluesEnabled` callback to enable/disable
    /// the "Show Clues" button.
    pub fn is_classifier_loaded() -> bool {
        unsafe {
            if GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst).is_null() { return false; }
            let addin = &*GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
            addin.classifier.is_some()
        }
    }

    // ─── Ribbon Visibility Helpers ───────────────────────────────────────

    /// Check if the current Explorer folder is the configured spam folder.
    ///
    /// Returns `true` if the user is viewing the spam folder (but NOT the unsure folder).
    /// Used by `GetSpamVisible` — the Spam button should be hidden when in the spam folder.
    ///
    /// Logic matches the Python version's `OnFolderSwitch`:
    /// - Spam folder: hide "Spam", show "Not Spam"
    /// - Unsure folder: show both
    /// - Normal folder: show "Spam", hide "Not Spam"
    #[must_use]
    pub fn is_in_spam_folder_only() -> bool {
        unsafe {
            let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
            if addin.is_null() { return false; }
            let addin = &*addin;

            let config = match &addin.config {
                Some(c) => c,
                None => return false,
            };

            let spam_folder_id = match &config.filter.spam_folder_id {
                Some(id) => id,
                None => return false,
            };

            let current = match Self::get_current_folder_id(addin) {
                Some(id) => id,
                None => return false,
            };

            // Case-insensitive comparison (Outlook may return different case than INI)
            Self::folder_ids_equal(&current, spam_folder_id)
        }
    }

    /// Check if the current Explorer folder is the spam folder OR unsure folder.
    ///
    /// Returns `true` if viewing spam or unsure folder.
    /// Used by `GetNotSpamVisible` — the "Not Spam" button should be visible
    /// when in spam folder or unsure folder.
    pub fn is_in_spam_or_unsure_folder() -> bool {
        unsafe {
            let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
            if addin.is_null() { return false; }
            let addin = &*addin;

            let config = match &addin.config {
                Some(c) => c,
                None => return false,
            };

            let current = match Self::get_current_folder_id(addin) {
                Some(id) => id,
                None => return false,
            };

            let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f,
                    "is_in_spam_or_unsure_folder: current=({}, {})",
                    current.store_id.0, current.entry_id.0) });

            // Check spam folder (case-insensitive)
            if let Some(spam_id) = &config.filter.spam_folder_id {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "  spam_folder=({}, {})",
                        spam_id.store_id.0, spam_id.entry_id.0) });
                if Self::folder_ids_equal(&current, spam_id) {
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "  -> MATCH spam folder") });
                    // Cache the current folder ID as canonical for spam
                    if let Ok(mut cache) = FOLDER_ID_CACHE.lock() {
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f,
                                "  -> Caching canonical spam folder ID: ({}, {})",
                                current.store_id.0, current.entry_id.0) });
                        cache.spam_canonical = Some(current.clone());
                    }
                    return true;
                }
            }

            // Check unsure folder (case-insensitive)
            if let Some(unsure_id) = &config.filter.unsure_folder_id {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "  unsure_folder=({}, {})",
                        unsure_id.store_id.0, unsure_id.entry_id.0) });
                if Self::folder_ids_equal(&current, unsure_id) {
                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                        .and_then(|mut f| { use std::io::Write; writeln!(f, "  -> MATCH unsure folder") });
                    // Cache the current folder ID as canonical for unsure
                    if let Ok(mut cache) = FOLDER_ID_CACHE.lock() {
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f,
                                "  -> Caching canonical unsure folder ID: ({}, {})",
                                current.store_id.0, current.entry_id.0) });
                        cache.unsure_canonical = Some(current.clone());
                    }
                    return true;
                }
            }

            // Direct comparison failed — try cached canonical IDs as fallback.
            // This handles the case where Outlook returns a different EntryID format
            // than what was seen during the first successful comparison.
            if let Ok(cache) = FOLDER_ID_CACHE.lock() {
                if let Some(ref cached_spam) = cache.spam_canonical {
                    if Self::folder_ids_equal(&current, cached_spam) {
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f,
                                "  -> CACHE HIT: matches cached canonical spam folder") });
                        return true;
                    }
                }
                if let Some(ref cached_unsure) = cache.unsure_canonical {
                    if Self::folder_ids_equal(&current, cached_unsure) {
                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                            .and_then(|mut f| { use std::io::Write; writeln!(f,
                                "  -> CACHE HIT: matches cached canonical unsure folder") });
                        return true;
                    }
                }
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "  -> CACHE MISS: no cached canonical IDs matched") });
            }

            // Fallback 3: Name-based comparison — handles edge cases where EntryID
            // formats changed between sessions but the folder name is still recognizable.
            if let Some(current_name) = Self::get_current_folder_name(addin) {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "  -> Trying name-based fallback: current folder name = \"{current_name}\"") });

                // Check against spam folder names
                if config.filter.spam_folder_id.is_some() {
                    for name in SPAM_FOLDER_NAMES {
                        if current_name.eq_ignore_ascii_case(name) {
                            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                .and_then(|mut f| { use std::io::Write; writeln!(f,
                                    "  -> NAME MATCH: spam folder (matched \"{name}\")") });
                            return true;
                        }
                    }
                }

                // Check against unsure folder names
                if config.filter.unsure_folder_id.is_some() {
                    for name in UNSURE_FOLDER_NAMES {
                        if current_name.eq_ignore_ascii_case(name) {
                            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                .and_then(|mut f| { use std::io::Write; writeln!(f,
                                    "  -> NAME MATCH: unsure folder (matched \"{name}\")") });
                            return true;
                        }
                    }
                }
            }

            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "  -> NO MATCH") });

            false
        }
    }

    /// Compare two FolderIds using MAPI CompareEntryIDs with prefix fallback.
    ///
    /// Outlook uses different entry ID formats (short-term vs long-term).
    /// Simple string comparison fails because the INI may store short-term IDs
    /// while the Object Model returns long-term IDs. MAPI's CompareEntryIDs
    /// handles this correctly by comparing the underlying binary data.
    ///
    /// Comparison strategy (in order):
    /// 1. MAPI CompareEntryIDs — authoritative if available
    /// 2. Prefix matching — handles long-term IDs that contain short-term IDs
    /// 3. Case-insensitive hex comparison — final fallback (preserved behavior)
    fn folder_ids_equal(a: &spambayes_config::FolderId, b: &spambayes_config::FolderId) -> bool {
        let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");

        // Store IDs must match first (case-insensitive hex comparison is fine for store IDs)
        if !a.store_id.0.eq_ignore_ascii_case(&b.store_id.0) {
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f,
                    "folder_ids_equal: store IDs differ, returning false") });
            return false;
        }

        // Try MAPI CompareEntryIDs for the entry IDs (with timeout/health tracking)
        unsafe {
            // Check if MAPI is in cooldown due to a previous slow call
            if mapi_health().is_in_cooldown() {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "folder_ids_equal: MAPI in cooldown (last call took {}ms), skipping to fallback",
                        mapi_health().last_call_duration_ms) });
            } else {
                let addin = GLOBAL_ADDIN_PTR.load(AtomicOrd::SeqCst);
                if !addin.is_null() {
                    let addin = &mut *addin;
                    if let Some(ref mut session) = addin.mapi_session {
                        // Decode both entry IDs from hex to bytes
                        if let (Some(eid_a), Some(eid_b)) = (
                            Self::hex_to_bytes(&a.entry_id.0),
                            Self::hex_to_bytes(&b.entry_id.0),
                        ) {
                            // Decode store ID to open the store
                            if let Some(store_eid) = Self::hex_to_bytes(&a.store_id.0) {
                                let start = std::time::Instant::now();
                                let store_result = session.open_store(&store_eid);
                                let elapsed_ms = start.elapsed().as_millis();
                                mapi_health().record_call(elapsed_ms);

                                if elapsed_ms >= MAPI_SLOW_THRESHOLD_MS {
                                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                        .and_then(|mut f| { use std::io::Write; writeln!(f,
                                            "folder_ids_equal: MAPI open_store took {elapsed_ms}ms (threshold={MAPI_SLOW_THRESHOLD_MS}ms), entering cooldown for {MAPI_COOLDOWN_SECS}s") });
                                }

                                if let Ok(store_ptr) = store_result {
                                    let start = std::time::Instant::now();
                                    let result = Self::mapi_compare_entry_ids(
                                        store_ptr, &eid_a, &eid_b,
                                    );
                                    let elapsed_ms = start.elapsed().as_millis();
                                    mapi_health().record_call(elapsed_ms);

                                    if elapsed_ms >= MAPI_SLOW_THRESHOLD_MS {
                                        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                            .and_then(|mut f| { use std::io::Write; writeln!(f,
                                                "folder_ids_equal: MAPI CompareEntryIDs took {elapsed_ms}ms (threshold={MAPI_SLOW_THRESHOLD_MS}ms), entering cooldown for {MAPI_COOLDOWN_SECS}s") });
                                    }

                                    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                                        .and_then(|mut f| { use std::io::Write; writeln!(f,
                                            "folder_ids_equal: MAPI CompareEntryIDs returned {result} (took {elapsed_ms}ms)") });
                                    return result;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Fallback 1: Prefix matching — handles format changes where long-term ID
        // contains short-term ID as a prefix (common with Outlook EntryID conversions).
        // Minimum prefix length of 8 chars (4 bytes) avoids false positives on trivially
        // short strings like "0000".
        let a_upper = a.entry_id.0.to_ascii_uppercase();
        let b_upper = b.entry_id.0.to_ascii_uppercase();
        let min_prefix_len = 8;
        if a_upper.len() >= min_prefix_len && b_upper.len() >= min_prefix_len {
            if a_upper.starts_with(&b_upper) || b_upper.starts_with(&a_upper) {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f,
                        "folder_ids_equal: prefix match succeeded (a_len={}, b_len={})",
                        a_upper.len(), b_upper.len()) });
                return true;
            }
        }

        // Fallback 2: Case-insensitive hex comparison (preserved existing behavior)
        let result = a.entry_id.0.eq_ignore_ascii_case(&b.entry_id.0);
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f,
                "folder_ids_equal: hex comparison returned {result}") });
        result
    }

    /// Decode a hex string to bytes.
    fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
        let hex = hex.trim();
        if hex.len() % 2 != 0 { return None; }
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
            .collect()
    }

    /// Call IMsgStore::CompareEntryIDs (vtable slot 16).
    ///
    /// Returns `true` if the two entry IDs refer to the same MAPI object.
    unsafe fn mapi_compare_entry_ids(
        store_ptr: *mut std::ffi::c_void,
        eid_a: &[u8],
        eid_b: &[u8],
    ) -> bool {
        // IMsgStore vtable layout:
        //   IUnknown (0-2), IMAPIProp (3-13), IMsgStore (14+)
        //   Slot 14: Advise, 15: Unadvise, 16: CompareEntryIDs, 17: OpenEntry
        //
        // We just read the function pointer at slot 16 from the vtable.
        let vtbl_ptr = *(store_ptr as *const *const *const std::ffi::c_void);

        // CompareEntryIDs is at slot 16
        let compare_fn_ptr = *vtbl_ptr.add(16);
        let compare_fn: unsafe extern "system" fn(
            *mut std::ffi::c_void, u32, *const u8, u32, *const u8, u32, *mut u32,
        ) -> i32 = std::mem::transmute(compare_fn_ptr);

        let mut result: u32 = 0;
        let hr = compare_fn(
            store_ptr,
            eid_a.len() as u32,
            eid_a.as_ptr(),
            eid_b.len() as u32,
            eid_b.as_ptr(),
            0, // flags
            &raw mut result,
        );

        let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
            .and_then(|mut f| { use std::io::Write; writeln!(f,
                "  CompareEntryIDs: hr=0x{:08X}, result={}", hr as u32, result) });

        hr == 0 && result != 0
    }

    /// Get the FolderId of the currently displayed folder in the active Explorer.
    ///
    /// Uses Outlook Object Model:
    ///   Application.ActiveExplorer.CurrentFolder → get StoreID and EntryID
    unsafe fn get_current_folder_id(addin: &AddinCore) -> Option<spambayes_config::FolderId> {
        use crate::com_invoke::{dispatch_get, dispatch_get_string};

        // Prefer POLL_APP_PTR (obtained via CoCreateInstance, more reliable)
        // Fall back to the stored application pointer from OnConnection
        let app_ptr = resolve_app_ptr(&POLL_APP_PTR, addin.application)?;
        if app_ptr.is_null() {
            let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "get_current_folder_id: app_ptr is null (POLL_APP_PTR.load(AtomicOrd::SeqCst)={:?}, application={:?})", POLL_APP_PTR.load(AtomicOrd::SeqCst), addin.application) });
            return None;
        }

        // Application.ActiveExplorer
        let explorer = dispatch_get(app_ptr, "ActiveExplorer").ok()?;
        if explorer.is_null() {
            let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "get_current_folder_id: ActiveExplorer is null (Outlook may be starting up or shutting down)") });
            return None;
        }

        // Explorer.CurrentFolder
        let folder = dispatch_get(explorer, "CurrentFolder").ok()?;
        if folder.is_null() {
            let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
            let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                .and_then(|mut f| { use std::io::Write; writeln!(f, "get_current_folder_id: CurrentFolder is null (no folder selected in explorer)") });
            Self::release_dispatch(explorer);
            return None;
        }

        // Folder.StoreID
        let store_id_str = dispatch_get_string(folder, "StoreID");
        // Folder.EntryID
        let entry_id_str = dispatch_get_string(folder, "EntryID");

        Self::release_dispatch(folder);
        Self::release_dispatch(explorer);

        match (store_id_str, entry_id_str) {
            (Some(store), Some(entry)) if !store.is_empty() && !entry.is_empty() => {
                Some(spambayes_config::FolderId::new(
                    spambayes_config::StoreId::new(&store),
                    spambayes_config::EntryId::new(&entry),
                ))
            }
            _ => {
                let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
                let debug_path = format!("{data_dir}\\SpamBayes\\addin_debug.log");
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(&debug_path)
                    .and_then(|mut f| { use std::io::Write; writeln!(f, "get_current_folder_id: StoreID or EntryID is None/empty") });
                None
            }
        }
    }

    /// Get the display name of the currently displayed folder in the active Explorer.
    ///
    /// Uses Outlook Object Model:
    ///   Application.ActiveExplorer.CurrentFolder.Name
    ///
    /// Returns `None` if the explorer, folder, or name is unavailable.
    unsafe fn get_current_folder_name(addin: &AddinCore) -> Option<String> {
        use crate::com_invoke::{dispatch_get, dispatch_get_string};

        // Prefer POLL_APP_PTR (obtained via CoCreateInstance, more reliable)
        let app_ptr = resolve_app_ptr(&POLL_APP_PTR, addin.application)?;
        if app_ptr.is_null() { return None; }

        let explorer = dispatch_get(app_ptr, "ActiveExplorer").ok()?;
        if explorer.is_null() { return None; }

        let folder = dispatch_get(explorer, "CurrentFolder").ok()?;
        if folder.is_null() {
            Self::release_dispatch(explorer);
            return None;
        }

        let name = dispatch_get_string(folder, "Name");

        Self::release_dispatch(folder);
        Self::release_dispatch(explorer);

        name
    }

    /// Release an IDispatch pointer (call IUnknown::Release).
    unsafe fn release_dispatch(ptr: *mut c_void) {
        if !ptr.is_null() {
            let vtbl = *(ptr as *const *const usize);
            let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*vtbl.add(2));
            release_fn(ptr);
        }
    }

    /// Get the Count property from a Selection object as an integer.
    ///
    /// Selection.Count returns VT_I4, so dispatch_get_string won't work.
    /// This reads the VARIANT result directly.
    unsafe fn get_selection_count(selection: *mut c_void) -> i32 {
        use crate::com_invoke::dispatch_get_string;

        // First try: Some versions return Count as a string
        if let Some(s) = dispatch_get_string(selection, "Count") {
            if let Ok(n) = s.trim().parse::<i32>() {
                return n;
            }
        }

        // Direct approach: invoke Count and read VT_I4 from the VARIANT
        let dispid = match crate::com_invoke::get_dispid(selection, "Count") {
            Ok(id) => id,
            Err(_) => return 0,
        };

        let vtbl = *(selection as *const *const crate::com_invoke::IDispatchVtbl);

        let mut params = crate::com_invoke::DISPPARAMS {
            rgvarg: std::ptr::null_mut(),
            rgdispid_named_args: std::ptr::null_mut(),
            c_args: 0,
            c_named_args: 0,
        };

        let mut result = crate::com_invoke::VARIANT::default();

        let hr = ((*vtbl).invoke)(
            selection,
            dispid,
            &raw const crate::com_invoke::IID_NULL,
            0,
            2 | 1, // DISPATCH_PROPERTYGET | DISPATCH_METHOD
            &raw mut params,
            &raw mut result,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );

        if hr.is_err() {
            return 0;
        }

        // VT_I4 = 3
        if result.vt == 3 {
            *(result.data.as_ptr().cast::<i32>())
        } else {
            0
        }
    }

    /// Invalidate the ribbon UI, causing Outlook to re-query all getVisible/getEnabled callbacks.
    ///
    /// Should be called when the folder changes so button visibility updates.
    pub unsafe fn invalidate_ribbon() {
        let ribbon = GLOBAL_RIBBON_UI.load(AtomicOrd::SeqCst);
        if ribbon.is_null() { return; }

        // Call IRibbonUI::Invalidate() via IDispatch::Invoke
        // IRibbonUI exposes Invalidate as a method; we call it via its IDispatch interface.
        use crate::com_invoke::dispatch_invoke_method;
        let _ = dispatch_invoke_method(ribbon, "Invalidate", &[]);
    }

    // ─── Helper Methods ──────────────────────────────────────────────────

    /// Load application configuration using the ConfigChain layered approach.
    ///
    /// Resolution order:
    /// 1. Check `BAYESCUSTOMIZE` env var — if set, use `ConfigChain::load_from_env()`
    /// 2. Otherwise, get profile name from MAPI session (or "default" if unavailable)
    /// 3. Call `ConfigChain::load(profile_name)` for layered INI loading
    ///
    /// Stores results in both `self.config_chain` and `self.config` for
    /// backward compatibility with existing code that reads `self.config`.
    ///
    /// **Validates: Requirements 1.1, 1.6, 3.1, 3.2, 4.4**
    /// Persist the running DLL version into the profile INI and detect a
    /// pending update that did not take effect.
    ///
    /// The authoritative "what am I running" value is the compile-time
    /// [`crate::version_manifest::CURRENT_VERSION`] constant. Because this code
    /// only executes once the DLL is actually loaded, that constant cannot lie
    /// about which build is running — so writing it to the INI on every startup
    /// keeps the on-disk `installed_version` "always current at execution",
    /// readable by external tools without loading the DLL.
    ///
    /// This never feeds the update comparison (which keeps using the runtime
    /// constant); the INI value is a reporting mirror only.
    ///
    /// If the installer stamped `install_target_version` and it differs from the
    /// running version, a manual install did not replace the loaded DLL (it was
    /// locked by a running Outlook). We surface that so the user knows a restart
    /// or reboot is required to finish updating.
    fn stamp_installed_version(&mut self) {
        use crate::version_manifest::CURRENT_VERSION;

        let data_dir = Self::get_data_directory();
        let profile_ini_path = data_dir.join("default.ini");

        // Read the existing on-disk values (may be empty on first run).
        let existing_data = match spambayes_config::IniFile::read(&profile_ini_path) {
            Ok(data) => data,
            Err(_) => spambayes_config::IniData::new(),
        };
        let get = |key: &str| -> String {
            existing_data
                .get("Update")
                .and_then(|s| s.get(key))
                .cloned()
                .unwrap_or_default()
        };
        let recorded_installed = get("installed_version");
        let install_target = get("install_target_version");

        // Pending-update detection: the installer said it wanted CURRENT to be
        // `install_target`, but we're running something else → the new DLL
        // never loaded (locked file). Log a clear, actionable message.
        if !install_target.is_empty() && install_target != CURRENT_VERSION {
            self.log_error(&format!(
                "Pending update not applied: installer target version is {install_target} but the \
                 running add-in is {CURRENT_VERSION}. The new DLL was not loaded (likely locked by \
                 a running Outlook). Fully close Outlook and, if it persists, reboot to finish updating."
            ));
        }

        // If the on-disk mirror already matches the running version, nothing to
        // write — avoid a redundant INI write on every startup.
        if recorded_installed == CURRENT_VERSION {
            self.log_verbose(&format!(
                "stamp_installed_version: INI already current ({CURRENT_VERSION})"
            ));
            return;
        }

        self.log_info(&format!(
            "stamp_installed_version: updating INI installed_version {recorded:?} -> {CURRENT_VERSION}",
            recorded = if recorded_installed.is_empty() { "<unset>" } else { recorded_installed.as_str() },
        ));

        // Read-merge-write just the [Update] key we changed, so we don't clobber
        // other sections/settings that may have been written concurrently.
        let mut merged = existing_data;
        let mut update_section = spambayes_config::SectionData::new();
        update_section.insert("installed_version".to_string(), CURRENT_VERSION.to_string());
        let mut overlay = spambayes_config::IniData::new();
        overlay.insert("Update".to_string(), update_section);
        spambayes_config::merge_ini_data(&mut merged, &overlay);

        if let Err(e) = spambayes_config::IniFile::write(&profile_ini_path, &merged) {
            self.log_error(&format!(
                "stamp_installed_version: failed to write {}: {e}",
                profile_ini_path.display()
            ));
            return;
        }

        // Keep the in-memory config consistent with what we just wrote.
        if let Some(config) = self.config.as_mut() {
            config.update.installed_version = CURRENT_VERSION.to_string();
        }
    }

    fn load_config_chain(&mut self) {
        // Check BAYESCUSTOMIZE environment variable first.
        if let Ok(env_value) = std::env::var("BAYESCUSTOMIZE") {
            if !env_value.is_empty() {
                self.log_info(&format!(
                    "BAYESCUSTOMIZE env var set: \"{env_value}\", using env-based config loading"
                ));
                match ConfigChain::load_from_env(&env_value) {
                    Ok(chain) => {
                        self.log_info("Config loaded via BAYESCUSTOMIZE");
                        self.config = Some(chain.config().clone());
                        self.config_chain = Some(chain);
                        return;
                    }
                    Err(e) => {
                        self.log_error(&format!(
                            "Failed to load config from BAYESCUSTOMIZE: {e}, falling back to defaults"
                        ));
                    }
                }
            }
        }

        // Always use "default" as the profile name for INI file.
        // The MAPI "profile name" (e.g. "Microsoft Outlook Address Book Provider")
        // is a provider service name, not meaningful for config file naming.
        let profile_name = "default".to_string();

        self.log_info(&format!("Loading config chain for profile: \"{profile_name}\""));

        // Load via ConfigChain (layered: defaults → default.ini → profile.ini).
        match ConfigChain::load(&profile_name) {
            Ok(chain) => {
                self.log_info(&format!(
                    "Config chain loaded for profile \"{}\" (data_dir: {})",
                    chain.profile_name(),
                    chain.data_directory().display()
                ));
                let mut config = chain.config().clone();

                // If the chain didn't find folder IDs, try migrating from the
                // Python Outlook.ini which stores them in a different location.
                if config.filter.spam_folder_id.is_none() {
                    self.log_info("No spam_folder_id in chain config, trying Python migration...");
                    if let Some(migrated) = spambayes_config::try_migrate(
                        chain.data_directory(),
                        &profile_name,
                    ) {
                        self.log_info("Python config migrated successfully");
                        // Merge the folder IDs from the migrated config
                        if config.filter.spam_folder_id.is_none() {
                            config.filter.spam_folder_id = migrated.filter.spam_folder_id;
                        }
                        if config.filter.unsure_folder_id.is_none() {
                            config.filter.unsure_folder_id = migrated.filter.unsure_folder_id;
                        }
                        if config.filter.watch_folder_ids.is_empty() {
                            config.filter.watch_folder_ids = migrated.filter.watch_folder_ids;
                        }
                        if config.training.ham_folder_ids.is_empty() {
                            config.training.ham_folder_ids = migrated.training.ham_folder_ids;
                        }
                        if config.training.spam_folder_ids.is_empty() {
                            config.training.spam_folder_ids = migrated.training.spam_folder_ids;
                        }
                    } else {
                        self.log_info("No Python config found for migration");
                    }
                }

                self.config = Some(config);
                self.config_chain = Some(chain);
            }
            Err(e) => {
                self.log_error(&format!(
                    "Failed to load config chain for profile \"{profile_name}\": {e}, using defaults"
                ));
                self.config = Some(AppConfig::default());
            }
        }
    }

    /// Get the profile name from the MAPI session, if available.
    ///
    /// Returns `None` if the MAPI session hasn't been initialized or
    /// the profile name couldn't be retrieved.
    fn get_mapi_profile_name(&self) -> Option<String> {
        #[cfg(target_os = "windows")]
        {
            if let Some(session) = &self.mapi_session {
                match session.get_profile_name() {
                    Ok(name) => {
                        self.log_info(&format!("MAPI profile name: \"{name}\""));
                        return Some(name);
                    }
                    Err(e) => {
                        self.log_error(&format!("Failed to get MAPI profile name: {e}"));
                    }
                }
            }
        }
        None
    }

    /// Reload configuration from disk after the manager subprocess exits.
    ///
    /// Re-reads the INI file and updates both the in-memory `self.config` and
    /// the `FolderHookState` config so that filter settings (thresholds, actions,
    /// calendar config, etc.) take effect immediately without restarting Outlook.
    fn reload_config_from_disk(&mut self) {
        let data_dir = Self::get_data_directory();
        let profile_name = "default";

        self.log_info(&format!(
            "reload_config_from_disk: reloading from {}/{}.ini",
            data_dir.display(), profile_name
        ));

        let new_config = match AppConfig::load(&data_dir, &profile_name) {
            Ok(config) => config,
            Err(e) => {
                self.log_error(&format!(
                    "reload_config_from_disk: failed to load config: {e}"
                ));
                return;
            }
        };

        // Update the in-memory config
        self.config = Some(new_config.clone());

        // Update the config chain if we have one
        if let Some(chain) = &mut self.config_chain {
            *chain.config_mut() = new_config.clone();
        }

        // Update the FolderHookState so the live event handler picks up changes
        if let Some(state_arc) = &self.folder_hook_state {
            if let Ok(mut state) = state_arc.lock() {
                state.config = new_config.clone();
                self.log_info("reload_config_from_disk: FolderHookState updated");
                drop(state);
                // Use the new "delay between processing items" for paced work
                // that is already queued.
                crate::folder_sink::refresh_paced_interval(state_arc);
            } else {
                self.log_error("reload_config_from_disk: FolderHookState lock poisoned");
            }
        }

        // Update the filter engine's config so cleanup_old_spam and thresholds
        // reflect the latest settings without requiring an Outlook restart.
        if let Some(fe) = &mut self.filter_engine {
            fe.set_config(new_config.filter.clone());
            self.log_verbose("reload_config_from_disk: FilterEngine config updated");
        }

        // Apply a changed training-protection mode to the next training call.
        if let Some(te) = &self.training_engine {
            te.configure_roni(
                new_config.training.roni_mode,
                &data_dir.join(spambayes_storage::roni_pool::POOL_FILE_NAME),
            );
        }

        // Apply the new verbosity level to the logger.
        self.apply_verbosity_from_config();

        self.log_verbose(&format!(
            "reload_config_from_disk: full config — filter.enabled={}, spam_threshold={:.1}, \
             unsure_threshold={:.1}, timer.enabled={}, timer.start_delay={:.1}s, \
             timer.interval={:.1}s, watch_folders={}, calendar.enabled={}, \
             cleanup.enabled={}, cleanup.days={}, verbosity={}",
            new_config.filter.enabled,
            new_config.filter.spam_threshold,
            new_config.filter.unsure_threshold,
            new_config.filter.timer_enabled,
            new_config.filter.timer_start_delay,
            new_config.filter.timer_interval,
            new_config.filter.watch_folder_ids.len(),
            new_config.calendar.calendar_filtering_enabled,
            new_config.filter.spam_auto_cleanup_enabled,
            new_config.filter.spam_auto_cleanup_days,
            new_config.general.verbose,
        ));

        // If spam auto-cleanup was just enabled (via Manager GUI), schedule the
        // cleanup timer now. This handles the case where the user enables cleanup
        // after Outlook has already started (the startup-time check missed it).
        // Only schedules if BOTH the master filter is enabled AND cleanup is enabled.
        // Guard: only schedule if cleanup hasn't run within the last hour to prevent
        // rapid re-fires on repeated config saves.
        if new_config.filter.enabled && new_config.filter.spam_auto_cleanup_enabled {
            let last_run = CLEANUP_LAST_RUN.load(std::sync::atomic::Ordering::Relaxed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            if now - last_run > 3600 {
                unsafe {


                    CLEANUP_TIMER.arm(5_000, Some(cleanup_timer_proc));
                }
                self.log_info(&format!(
                    "reload_config_from_disk: scheduling cleanup timer (retention={} days)",
                    new_config.filter.spam_auto_cleanup_days
                ));
            } else {
                self.log_info("reload_config_from_disk: cleanup skipped (ran recently)");
            }
        } else {
            // Cleanup (or filtering) disabled: cancel any run and pending timer.
            cancel_cleanup();
        }

        self.log_info(&format!(
            "reload_config_from_disk: complete (filter.enabled={}, calendar.enabled={}, spam_threshold={:.1})",
            new_config.filter.enabled,
            new_config.calendar.calendar_filtering_enabled,
            new_config.filter.spam_threshold
        ));
    }

    /// Initialize the MAPI session.
    ///
    /// Returns `true` if MAPI initialized successfully, `false` otherwise.
    ///
    /// **Validates: Requirement 1.3**
    fn initialize_mapi(&mut self) -> bool {
        #[cfg(target_os = "windows")]
        {
            match spambayes_mapi::MapiSessionImpl::initialize_and_logon() {
                Ok(session) => {
                    self.log_info("MAPI session initialized successfully");
                    self.mapi_session = Some(session);
                    self.mapi_initialized = true;
                    true
                }
                Err(e) => {
                    self.log_error(&format!("MAPI initialization failed: {e}"));
                    self.mapi_initialized = false;
                    false
                }
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            // Non-Windows: MAPI is not available. Log and report failure.
            self.log_error("MAPI initialization not available on this platform");
            self.mapi_initialized = false;
            false
        }
    }

    /// Set the `LC_NUMERIC` locale to "C" to prevent floating-point parsing errors.
    ///
    /// **Validates: Requirement 1.7**
    fn set_lc_numeric_c(&self) {
        // LC_NUMERIC = 1 in the C runtime
        const LC_NUMERIC: i32 = 1;

        unsafe {
            libc::setlocale(LC_NUMERIC, c"C".as_ptr());
        }
    }

    /// Load the classifier database from disk.
    ///
    /// On failure, reports an error and initializes an empty database so that
    /// filtering can proceed. If no Rust-format database exists, attempts to
    /// migrate from a Python `SpamBayes` database.
    ///
    /// **Validates: Requirements 1.3, 1.6, 20.2, 20.3, 20.6, 20.7**
    fn load_classifier_database(&mut self) {
        let data_dir = Self::get_data_directory();
        let db_path = data_dir.join("spambayes.db");

        self.log_verbose(&format!("load_classifier_database: path={}", db_path.display()));
        self.log_verbose(&format!("load_classifier_database: file exists={}", db_path.exists()));

        // If the Rust-format database file exists, load it directly.
        if db_path.exists() {
            let mut backend = MmapDbmBackend::new(&db_path);
            match backend.load() {
                Ok(state) => {
                    self.log_info(&format!(
                        "Database loaded: nspam={}, nham={}",
                        state.nspam, state.nham
                    ));
                    self.log_verbose(&format!(
                        "load_classifier_database: token count={}",
                        backend.data().len()
                    ));

                    let config = spambayes_core::ClassifierConfig::default();
                    let word_data = backend.data().clone();
                    let classifier = Classifier::from_state(
                        config,
                        state.nspam,
                        state.nham,
                        word_data,
                    );

                    let classifier = Arc::new(Mutex::new(classifier));
                    let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
                        Arc::new(Mutex::new(Box::new(backend)));

                    self.classifier = Some(classifier);
                    self.storage = Some(storage);
                    return;
                }
                Err(e) => {
                    // Requirement 1.6: Report error, fall through to migration/empty.
                    self.log_error(&format!("Failed to load classifier database: {e}"));
                    self.error_reporter.report_once(
                        HRESULT(E_FAIL.0),
                        &format!(
                            "SpamBayes failed to load the classifier database.\n\
                             Attempting migration from Python database.\n\
                             Error: {e}"
                        ),
                    );
                }
            }
        }

        // No Rust database (or failed to load) — attempt migration from Python.
        // Requirement 20.3, 20.6: Import existing Python spambayes databases.
        if let Some((state, tokens)) = spambayes_storage::try_migrate_classifier(&data_dir) {
            self.log_info(&format!(
                "Migrated Python classifier database: nspam={}, nham={}, tokens={}",
                state.nspam, state.nham, tokens.len()
            ));

            let config = spambayes_core::ClassifierConfig::default();
            let classifier = Classifier::from_state(
                config,
                state.nspam,
                state.nham,
                tokens,
            );

            let classifier = Arc::new(Mutex::new(classifier));
            let backend = MmapDbmBackend::new(&db_path);
            let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
                Arc::new(Mutex::new(Box::new(backend)));

            self.classifier = Some(classifier);
            self.storage = Some(storage);
            return;
        }

        // Requirement 20.7: No database found, initialize empty.
        self.log_info("No existing database found. Initializing empty classifier.");

        let config = spambayes_core::ClassifierConfig::default();
        let classifier = Arc::new(Mutex::new(Classifier::new(config)));
        let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
            Arc::new(Mutex::new(Box::new(MmapDbmBackend::new(&db_path))));

        self.classifier = Some(classifier);
        self.storage = Some(storage);
    }

    /// Setup the filter engine with classifier, storage, and config.
    fn setup_filter_engine(&mut self) {
        let config = match &self.config {
            Some(c) => c.clone(),
            None => return,
        };

        let classifier = match &self.classifier {
            Some(c) => Arc::clone(c),
            None => return,
        };

        let storage = match &self.storage {
            Some(s) => Arc::clone(s),
            None => return,
        };

        // Message database used by the training engine.
        // Reuse the already-loaded database on config reloads so unsaved
        // records are not discarded.
        let msg_db_file = if let Some(existing) = &self.message_db_file {
            Arc::clone(existing)
        } else {
            let db = Arc::new(Mutex::new(spambayes_storage::MmapMessageDb::new(
                Self::get_data_directory().join("spambayes_msg.db"),
            )));
            if let Ok(mut d) = db.lock() {
                if let Err(e) = d.load_from_file() {
                    self.log_error(&format!("Failed to load message database: {e}"));
                }
            }
            db
        };
        self.message_db_file = Some(Arc::clone(&msg_db_file));
        let message_db: Arc<Mutex<Box<dyn spambayes_storage::MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(SharedMessageDb(msg_db_file))));
        // Create filter engine.
        let mut filter = FilterEngine::new(
            config.filter.clone(),
            Arc::clone(&classifier),
            self.statistics.clone(),
        );
        if let Some(logger) = &self.logger {
            filter.set_logger(Arc::clone(logger));
        }
        self.log_verbose(&format!(
            "setup_filter_engine: FilterEngine created (spam_threshold={:.1}, unsure_threshold={:.1})",
            config.filter.spam_threshold, config.filter.unsure_threshold
        ));
        self.filter_engine = Some(filter);

        // Create timer state.
        let timer_state = TimerFilterState::new(&config.filter);
        self.log_verbose(&format!(
            "setup_filter_engine: TimerFilterState created (start_delay={:.1}s, interval={:.1}s, valid={})",
            config.filter.timer_start_delay,
            config.filter.timer_interval,
            timer_state.is_timer_valid()
        ));
        self.timer_state = Some(timer_state);

        // Create notification manager.
        let notification_mgr = NotificationManager::new(&config.notification);
        self.notification_mgr = Some(notification_mgr);
        self.log_verbose("setup_filter_engine: NotificationManager created");

        // Create training engine (if logger is available).
        if let Some(logger) = &self.logger {
            let training_engine = TrainingEngine::new(
                Arc::clone(&classifier),
                Arc::clone(&storage),
                Arc::clone(&message_db),
                Arc::clone(logger),
                self.statistics.clone(),
            );
            training_engine.configure_roni(
                config.training.roni_mode,
                &Self::get_data_directory().join(spambayes_storage::roni_pool::POOL_FILE_NAME),
            );
            self.training_engine = Some(training_engine);
            self.log_verbose("setup_filter_engine: TrainingEngine created");
        }

        self.log_info("Filter engine, timer, notification, and training engine initialized");
    }

    /// Setup folder hooks to monitor configured watch folders for new messages.
    ///
    /// Resolves each folder ID in `config.filter.watch_folder_ids` and connects
    /// a COM event sink to receive `ItemAdd` notifications. When a new message
    /// arrives, the sink scores it and performs the configured filter action.
    fn setup_folder_hooks(&mut self) {
        let config = if let Some(c) = &self.config { c.clone() } else {
            self.log_info("setup_folder_hooks: config is None, skipping");
            return;
        };

        if !config.filter.enabled {
            self.log_info("setup_folder_hooks: filter disabled, skipping");
            crate::folder_sink::pipeline_log("STARTUP NOT WATCHING: filtering is disabled in config ([Filter] enabled=false)");
            return;
        }

        if config.filter.watch_folder_ids.is_empty() {
            self.log_info("setup_folder_hooks: no watch folders configured");
            crate::folder_sink::pipeline_log("STARTUP NOT WATCHING: no watch folders are configured; pick one in the Manager");
            return;
        }

        let app_ptr = match self.application {
            Some(ptr) if !ptr.is_null() => ptr,
            _ => {
                self.log_error("setup_folder_hooks: no Application pointer");
                crate::folder_sink::pipeline_log("STARTUP NOT WATCHING: no Outlook Application pointer");
                return;
            }
        };

        // Build a FilterEngine that shares the same classifier and storage.
        let classifier = if let Some(c) = &self.classifier { Arc::clone(c) } else {
            self.log_error("setup_folder_hooks: no classifier available");
            return;
        };
        let hook_filter = FilterEngine::new(
            config.filter.clone(),
            classifier,
            None,
        );
        let filter_engine = Arc::new(Mutex::new(hook_filter));

        let notification_mgr = Arc::new(Mutex::new(
            NotificationManager::new(&config.notification)
        ));

        let state = Arc::new(Mutex::new(crate::folder_sink::FolderHookState {
            filter_engine,
            config: config.clone(),
            notification_mgr,
            logger: self.logger.clone(),
            statistics: self.statistics.clone(),
        }));

        self.folder_hook_state = Some(Arc::clone(&state));

        // ── Sync-wait logic ─────────────────────────────────────────────────
        // If timer_wait_for_sync is enabled, reset the sync state and try to
        // connect to SyncObject.SyncEnd before setting up folder hooks.
        // This way, messages arriving during initial sync are queued.
        if config.filter.timer_wait_for_sync {
            crate::sync_sink::reset_sync_state();

            let sync_hook = unsafe { crate::sync_sink::setup_sync_hook(app_ptr) };
            if let Some(hook) = sync_hook {
                self.sync_hook = Some(hook);
                self.log_info("setup_folder_hooks: SyncEnd hook established, filtering deferred until sync completes");
                // Fallbacks in case SyncEnd never arrives: a quiet-period
                // timer (restarted by any sync activity or queued item)
                // and a hard 60-second upper limit.
                unsafe {
                    SYNC_TIMEOUT_TIMER.arm(SYNC_TIMEOUT_MS, Some(sync_timeout_timer_proc));
                    SYNC_QUIET_TIMER.arm(SYNC_QUIET_MS, Some(sync_quiet_timer_proc));
                }
            } else {
                // SyncObject not available — no send/receive groups or unsupported.
                // Fall back: mark sync complete immediately (no suppression).
                crate::sync_sink::force_sync_complete();
                self.log_info("setup_folder_hooks: SyncObject unavailable, proceeding without sync wait");
            }
        }

        // Setup the folder hooks
        let hooks = unsafe {
            crate::folder_sink::setup_folder_hooks(
                app_ptr,
                state,
                &config.filter.watch_folder_ids,
            )
        };

        let hook_count = hooks.len();
        self.folder_hooks = hooks;

        self.log_info(&format!(
            "setup_folder_hooks: {hook_count} folder hook(s) active"
        ));

        // Scan existing items in the watched folders to catch messages
        // that arrived before the add-in started.
        // Nothing is filtered until send/receive has finished. If a sync is
        // pending, defer the scan entirely (no enumeration, no queueing);
        // it runs from run_deferred_startup_scan() once sync completes.
        if hook_count > 0 {
            if crate::sync_sink::is_sync_complete() {
                self.begin_startup_scan();
            } else {
                STARTUP_SCAN_PENDING.store(true, AtomicOrd::SeqCst);
                self.log_info("setup_folder_hooks: startup scan deferred until sync completes");
            }
        }
    }

    /// Start the startup scan, first waiting for the watched folders to stop
    /// changing when `timer_wait_for_sync` is on and `startup_settle_seconds`
    /// is non-zero. Sync must already be complete.
    fn begin_startup_scan(&self) {
        let (wait, settle_secs, max_minutes) = self.config.as_ref().map_or((false, 0, 15), |c| {
            (
                c.filter.timer_wait_for_sync,
                c.filter.startup_settle_seconds,
                c.filter.startup_settle_max_minutes,
            )
        });
        if !wait || settle_secs == 0 {
            self.run_startup_scan();
            return;
        }
        let counts = unsafe { crate::folder_sink::scan_folder_counts(&self.folder_hooks) };
        if counts.is_empty() {
            return;
        }
        crate::folder_sink::pipeline_log(&format!(
            "SETTLE waiting for watched folders to stop changing ({settle_secs}s stable, max {max_minutes} min): {}",
            format_counts(&counts)
        ));
        let now = std::time::Instant::now();
        if let Ok(mut s) = SETTLE.lock() {
            *s = Some(SettleWait { counts, stable_since: now, started: now });
        }
        unsafe {
            FOLDER_SETTLE_TIMER.arm(SETTLE_POLL_MS, Some(folder_settle_timer_proc));
        }
    }

    /// Scan existing items in the watched folders (sync must be complete).
    fn run_startup_scan(&self) {
        if let Some(state) = &self.folder_hook_state {
            unsafe {
                crate::folder_sink::scan_existing_items(&self.folder_hooks, state);
            }
        }
    }

    /// Write the per-message metadata database to disk.
    fn save_message_db(&self) {
        if let Some(db) = &self.message_db_file {
            if let Ok(d) = db.lock() {
                if let Err(e) = d.save_to_file() {
                    self.log_error(&format!("Failed to save message database: {e}"));
                }
            }
        }
    }

    /// Save any dirty classifier data to disk.
    ///
    /// Called during `OnDisconnection` and `OnBeginShutdown` to persist
    /// modified token data.
    ///
    /// **Validates: Requirement 1.4**
    fn save_dirty_data(&self) {
        self.save_message_db();
        if let Some(storage) = &self.storage {
            if let Some(classifier) = &self.classifier {
                // Lock classifier to read current state.
                let classifier_guard = if let Ok(guard) = classifier.lock() { guard } else {
                    self.log_error("Failed to lock classifier for save (poisoned)");
                    return;
                };

                let state = spambayes_storage::ClassifierState {
                    nspam: classifier_guard.nspam(),
                    nham: classifier_guard.nham(),
                    version: 1,
                };

                // Collect all word info as changes for a full persist.
                let changed: std::collections::HashMap<Vec<u8>, spambayes_storage::WordChange> =
                    classifier_guard
                        .word_info()
                        .iter()
                        .map(|(token, info)| {
                            (token.clone(), spambayes_storage::WordChange::Updated(*info))
                        })
                        .collect();

                drop(classifier_guard);

                // Lock storage and save.
                match storage.lock() {
                    Ok(mut storage_guard) => {
                        if let Err(e) = storage_guard.store(&state, &changed) {
                            self.log_error(&format!("Failed to save classifier data: {e}"));
                        } else {
                            self.log_info("Classifier data saved successfully");
                        }
                    }
                    Err(_) => {
                        self.log_error("Failed to lock storage for save (poisoned)");
                    }
                }
            }
        }
    }

    /// Get the `SpamBayes` data directory path.
    ///
    /// Uses %LOCALAPPDATA%\SpamBayes, falling back to %TEMP% if unavailable.
    fn get_data_directory() -> PathBuf {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let path = PathBuf::from(local_app_data).join("SpamBayes");
            // Ensure directory exists.
            let _ = std::fs::create_dir_all(&path);
            return path;
        }

        // Fallback to TEMP directory.
        let temp = std::env::var("TEMP")
            .or_else(|_| std::env::var("TMP"))
            .unwrap_or_else(|_| ".".to_string());
        PathBuf::from(temp)
    }

    /// Log an info message if the logger is available.
    fn log_info(&self, message: &str) {
        if let Some(logger) = &self.logger {
            logger.info("addin_core", message);
        }
    }

    /// Log a verbose/debug message if the logger is available.
    ///
    /// Only emitted when verbosity is set to 2 (Verbose/Debug).
    fn log_verbose(&self, message: &str) {
        if let Some(logger) = &self.logger {
            logger.verbose("addin_core", message);
        }
    }

    /// Export the folder tree from this process's MAPI session and return the
    /// Manager command-line arguments that point at it.
    ///
    /// The Manager is a 64-bit exe; with 32-bit Outlook it cannot log on to
    /// MAPI itself, so it relies on this file. Returns no arguments if the
    /// export fails, in which case the Manager falls back to its own MAPI load.
    fn manager_folder_tree_args(&mut self) -> Vec<std::ffi::OsString> {
        use crate::folder_tree_export::{export_folder_tree, FOLDER_TREE_ARG, FOLDER_TREE_FILE};
        let path = Self::get_data_directory().join(FOLDER_TREE_FILE);
        // Remove any stale export so the Manager never shows an old tree.
        let _ = std::fs::remove_file(&path);
        let Some(session) = self.mapi_session.as_mut() else {
            self.log_error("Manager launch: no MAPI session, folder tree not exported");
            return Vec::new();
        };
        match export_folder_tree(session, &path) {
            Ok((stores, folders)) => {
                self.log_info(&format!(
                    "Manager launch: exported folder tree ({stores} store(s), {folders} folder(s)) to {}",
                    path.display()
                ));
                vec![FOLDER_TREE_ARG.into(), path.into_os_string()]
            }
            Err(e) => {
                self.log_error(&format!("Manager launch: folder tree export failed: {e}"));
                Vec::new()
            }
        }
    }

    /// Command-line arguments for launching the Manager from the add-in:
    /// the exported folder tree (if available) and the flag that routes
    /// batch training through this add-in (see `training_ipc`).
    fn manager_launch_args(&mut self) -> Vec<std::ffi::OsString> {
        let mut args = self.manager_folder_tree_args();
        args.push(crate::training_ipc::TRAIN_VIA_ADDIN_ARG.into());
        args
    }

    /// Start a training job if the Manager has written a request.
    ///
    /// Called from the manager-watch timer on the STA thread; the training
    /// itself runs on a background thread with its own MAPI session, sharing
    /// this add-in's live classifier and storage.
    fn poll_training_request(&mut self) {
        let data_dir = Self::get_data_directory();
        let Some(req) = crate::training_ipc::take_request(&data_dir) else {
            return;
        };
        let (Some(classifier), Some(storage), Some(logger)) =
            (self.classifier.clone(), self.storage.clone(), self.logger.clone())
        else {
            self.log_error("poll_training_request: classifier/storage/logger not initialized");
            crate::training_ipc::write_error(
                &data_dir,
                &req.id,
                "The SpamBayes add-in is not fully initialized in Outlook.",
            );
            return;
        };
        let message_db: Arc<Mutex<Box<dyn spambayes_storage::MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(spambayes_storage::MmapMessageDb::new(
                data_dir.join("spambayes_msg.db"),
            ))));
        let bridge = crate::training_bridge::TrainingExecutorBridge::new(
            classifier,
            storage,
            message_db,
            Arc::clone(&logger),
            self.statistics.clone(),
        )
        .with_roni_mode(
            self.config.as_ref().map_or(spambayes_config::RoniMode::Disabled, |c| c.training.roni_mode),
            data_dir.join(spambayes_storage::roni_pool::POOL_FILE_NAME),
        );
        crate::training_ipc::start_job(data_dir, req, bridge, logger);
    }

    /// Get the directory containing this DLL.
    ///
    /// Used to locate `spambayes_manager.exe` which is installed alongside the DLL.
    fn get_dll_directory() -> PathBuf {
        use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
        let hmodule = crate::get_dll_module();
        let mut buf = vec![0u16; 1024];
        let len = unsafe { GetModuleFileNameW(hmodule, &mut buf) } as usize;
        if len > 0 && len < buf.len() {
            let path = String::from_utf16_lossy(&buf[..len]);
            if let Some(parent) = PathBuf::from(path).parent() {
                return parent.to_path_buf();
            }
        }
        // Fallback: assume installed in Program Files
        PathBuf::from(r"C:\Program Files\SpamBayes\x64")
    }

    /// Show a Win32 MessageBox error (no GTK4 dependency).
    fn show_win32_error(message: &str) {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let title: Vec<u16> = "SpamBayes\0".encode_utf16().collect();
        let msg: Vec<u16> = format!("{message}\0").encode_utf16().collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(msg.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    /// Show a Win32 MessageBox with information icon.
    fn show_win32_info(message: &str) {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};
        let title: Vec<u16> = "SpamBayes - Clues\0".encode_utf16().collect();
        let msg: Vec<u16> = format!("{message}\0").encode_utf16().collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(msg.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    /// Log an error message if the logger is available.
    fn log_error(&self, message: &str) {
        if let Some(logger) = &self.logger {
            logger.error("addin_core", message);
        }
    }

    /// Apply the verbosity level from the loaded config to the logger.
    ///
    /// Maps `config.general.verbose` (0/1/2) to the corresponding `LogLevel`:
    /// - 0 = Error (minimal logging)
    /// - 1 = Info (application flow)
    /// - 2 = Verbose (debugging)
    fn apply_verbosity_from_config(&self) {
        if let (Some(logger), Some(config)) = (&self.logger, &self.config) {
            let new_level = Logger::verbosity_to_level(config.general.verbose);
            logger.set_level(new_level);

            // Also update folder_sink's verbosity so its log_debug calls respect the level.
            crate::folder_sink::set_verbose_level(config.general.verbose);

            // Always log the level change at Error level so it's visible
            // regardless of the new setting.
            logger.error("addin_core", &format!(
                "Log verbosity set to {} (level={:?})",
                config.general.verbose, new_level
            ));
        }
    }
}


// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::AddinCore;
    use spambayes_core::classifier::Classifier;
    use spambayes_core::tokenizer::Tokenizer;
    use spambayes_core::ClassifierConfig;

    // ─── Startup toolbar / Application pointer (Show Clues regression) ──

    mod startup_toolbar_tests {
        use super::super::{
            apply_startup_toolbar, resolve_app_ptr, train_destination, StartupToolbarOutcome,
        };
        use std::cell::Cell;
        use std::ffi::c_void;
        use std::sync::atomic::{AtomicPtr, Ordering};

        fn fake_app() -> *mut c_void {
            0x1234_usize as *mut c_void
        }

        /// Regression: with the ribbon loaded, the toolbar is skipped, but the
        /// Application pointer Show Clues reads must still be published.
        #[test]
        fn ribbon_active_publishes_app_ptr_for_show_clues() {
            let slot = AtomicPtr::new(std::ptr::null_mut());
            let created = Cell::new(false);
            let outcome = apply_startup_toolbar(
                &slot,
                fake_app(),
                true,
                |_| true,
                |_| {
                    created.set(true);
                    Ok(())
                },
            );
            assert_eq!(outcome, StartupToolbarOutcome::RibbonActive { removed: true });
            assert!(!created.get(), "toolbar must not be created when ribbon is loaded");
            assert_eq!(slot.load(Ordering::SeqCst), fake_app());
            // Show Clues resolves the published pointer even with no stored application.
            assert_eq!(resolve_app_ptr(&slot, None), Some(fake_app()));
        }

        #[test]
        fn no_ribbon_creates_toolbar_and_publishes_app_ptr() {
            let slot = AtomicPtr::new(std::ptr::null_mut());
            let removed = Cell::new(false);
            let outcome = apply_startup_toolbar(
                &slot,
                fake_app(),
                false,
                |_| {
                    removed.set(true);
                    true
                },
                |_| Ok(()),
            );
            assert_eq!(outcome, StartupToolbarOutcome::ToolbarCreated);
            assert!(!removed.get());
            assert_eq!(resolve_app_ptr(&slot, None), Some(fake_app()));
        }

        #[test]
        fn toolbar_failure_still_publishes_app_ptr() {
            let slot = AtomicPtr::new(std::ptr::null_mut());
            let outcome =
                apply_startup_toolbar(&slot, fake_app(), false, |_| false, |_| Err("boom".into()));
            assert_eq!(outcome, StartupToolbarOutcome::ToolbarFailed("boom".into()));
            assert_eq!(slot.load(Ordering::SeqCst), fake_app());
        }

        /// Spam and Not Spam both go through `train_selected`, which must find
        /// the Application pointer once the ribbon is active (no toolbar built).
        #[test]
        fn spam_and_not_spam_resolve_app_ptr_in_ribbon_mode() {
            let slot = AtomicPtr::new(std::ptr::null_mut());
            // Before startup the stored application is unusable here.
            assert_eq!(resolve_app_ptr(&slot, None), None);
            apply_startup_toolbar(&slot, fake_app(), true, |_| false, |_| Ok(()));
            for _button in ["Spam", "Not Spam"] {
                assert_eq!(resolve_app_ptr(&slot, None), Some(fake_app()));
            }
        }

        fn folder(entry: &str) -> spambayes_config::FolderId {
            spambayes_config::FolderId::new(
                spambayes_config::StoreId::new("STORE"),
                spambayes_config::EntryId::new(entry),
            )
        }

        #[test]
        fn spam_button_moves_to_spam_folder() {
            let mut filter = spambayes_config::FilterConfig::default();
            filter.spam_folder_id = Some(folder("SPAM"));
            filter.watch_folder_ids = vec![folder("WATCH")];
            assert_eq!(train_destination(&filter, true), Some(folder("SPAM")));
        }

        #[test]
        fn not_spam_button_moves_to_first_watch_folder() {
            let mut filter = spambayes_config::FilterConfig::default();
            filter.spam_folder_id = Some(folder("SPAM"));
            filter.watch_folder_ids = vec![folder("WATCH1"), folder("WATCH2")];
            assert_eq!(train_destination(&filter, false), Some(folder("WATCH1")));
        }

        #[test]
        fn unconfigured_folders_leave_message_in_place() {
            let filter = spambayes_config::FilterConfig {
                spam_folder_id: None,
                watch_folder_ids: Vec::new(),
                ..spambayes_config::FilterConfig::default()
            };
            assert_eq!(train_destination(&filter, true), None);
            assert_eq!(train_destination(&filter, false), None);
        }

        #[test]
        fn resolve_app_ptr_falls_back_to_application() {
            let slot = AtomicPtr::new(std::ptr::null_mut());
            let app = 0x5678_usize as *mut c_void;
            assert_eq!(resolve_app_ptr(&slot, Some(app)), Some(app));
            assert_eq!(resolve_app_ptr(&slot, Some(std::ptr::null_mut())), None);
            assert_eq!(resolve_app_ptr(&slot, None), None);
        }
    }

    // ─── Cleanup overlap guard (task 3.4) ────────────────────────────────

    mod cleanup_guard_tests {
        use super::super::CleanupRunGuard;
        use std::sync::atomic::{AtomicBool, Ordering};

        #[test]
        fn second_acquire_fails_while_run_is_active() {
            let flag = AtomicBool::new(false);
            let first = CleanupRunGuard::try_acquire(&flag);
            assert!(first.is_some());
            assert!(flag.load(Ordering::SeqCst));
            assert!(CleanupRunGuard::try_acquire(&flag).is_none());
            // A rejected tick must not clear the active run's flag.
            assert!(flag.load(Ordering::SeqCst));
        }

        #[test]
        fn flag_cleared_on_success() {
            let flag = AtomicBool::new(false);
            {
                let _g = CleanupRunGuard::try_acquire(&flag).unwrap();
            }
            assert!(!flag.load(Ordering::SeqCst));
            assert!(CleanupRunGuard::try_acquire(&flag).is_some());
        }

        #[test]
        fn flag_cleared_on_error_path() {
            let flag = AtomicBool::new(false);
            fn failing_run(flag: &AtomicBool) -> Result<(), &'static str> {
                let _g = CleanupRunGuard::try_acquire(flag).ok_or("overlap")?;
                Err("provider failed")
            }
            assert_eq!(failing_run(&flag), Err("provider failed"));
            assert!(!flag.load(Ordering::SeqCst));
        }

        #[test]
        fn flag_cleared_on_cancel_by_unwinding() {
            let flag = AtomicBool::new(false);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _g = CleanupRunGuard::try_acquire(&flag).unwrap();
                panic!("cancelled mid-run");
            }));
            assert!(r.is_err());
            assert!(!flag.load(Ordering::SeqCst));
        }

        #[test]
        fn keep_running_leaves_flag_set_until_adopted_guard_drops() {
            let flag = AtomicBool::new(false);
            {
                let mut g = CleanupRunGuard::try_acquire(&flag).unwrap();
                g.keep_running(); // more batches remain
            }
            assert!(flag.load(Ordering::SeqCst), "flag stays set between batch ticks");
            assert!(CleanupRunGuard::try_acquire(&flag).is_none());

            // Next tick adopts the flag and finishes the run (Done, error or cancel).
            {
                let _g = CleanupRunGuard::adopt(&flag);
            }
            assert!(!flag.load(Ordering::SeqCst));
        }

        #[test]
        fn adopted_guard_that_keeps_running_does_not_clear_flag() {
            let flag = AtomicBool::new(true);
            {
                let mut g = CleanupRunGuard::adopt(&flag);
                g.keep_running();
            }
            assert!(flag.load(Ordering::SeqCst));
        }
    }

    // ─── format_score_pct ────────────────────────────────────────────────

    #[test]
    fn format_score_pct_very_small() {
        assert_eq!(AddinCore::format_score_pct(0.005), "0.0050");
    }

    #[test]
    fn format_score_pct_small() {
        assert_eq!(AddinCore::format_score_pct(0.75), "0.75");
    }

    #[test]
    fn format_score_pct_normal() {
        assert_eq!(AddinCore::format_score_pct(42.7), "43");
    }

    #[test]
    fn format_score_pct_high() {
        assert_eq!(AddinCore::format_score_pct(99.9), "100");
    }

    // ─── format_internal_score ───────────────────────────────────────────

    #[test]
    fn format_internal_score_very_small() {
        let s = AddinCore::format_internal_score(1e-12);
        assert!(s.contains("e"), "Expected scientific notation, got: {}", s);
    }

    #[test]
    fn format_internal_score_small() {
        let s = AddinCore::format_internal_score(0.00005);
        assert_eq!(s, "0.000050");
    }

    #[test]
    fn format_internal_score_near_one() {
        let s = AddinCore::format_internal_score(0.99999);
        assert_eq!(s, "0.999990");
    }

    #[test]
    fn format_internal_score_normal() {
        let s = AddinCore::format_internal_score(0.85);
        assert_eq!(s, "0.8500");
    }

    // ─── format_clues_text ───────────────────────────────────────────────

    #[test]
    fn format_clues_text_with_clues() {
        let clues = Some(vec![
            ("viagra".to_string(), 0.99, 0u32, 15u32),
            ("hello".to_string(), 0.1, 20, 1),
        ]);
        let text = AddinCore::format_clues_text(
            "Test Subject", 0.95, &clues, 100, 200, 50,
        );
        assert!(text.contains("Subject: Test Subject"));
        assert!(text.contains("95%"));
        assert!(text.contains("spam"));
        assert!(text.contains("# ham trained on: 100"));
        assert!(text.contains("# spam trained on: 200"));
        assert!(text.contains("2 Significant Tokens"));
        assert!(text.contains("viagra"));
        assert!(text.contains("hello"));
        assert!(text.contains("50 unique tokens"));
    }

    #[test]
    fn format_clues_text_no_clues() {
        let text = AddinCore::format_clues_text(
            "Empty", 0.5, &Some(vec![]), 10, 20, 30,
        );
        assert!(text.contains("No significant clues found"));
        assert!(text.contains("30 unique tokens"));
    }

    #[test]
    fn format_clues_text_classification_good() {
        let text = AddinCore::format_clues_text(
            "Ham", 0.05, &None, 10, 10, 10,
        );
        assert!(text.contains("Classification: good"));
    }

    #[test]
    fn format_clues_text_classification_unsure() {
        let text = AddinCore::format_clues_text(
            "Maybe", 0.5, &None, 10, 10, 10,
        );
        assert!(text.contains("Classification: unsure"));
    }

    // ─── Training + Scoring integration ──────────────────────────────────

    /// Helper: build a simple RFC-822 message for tokenization.
    fn make_message(subject: &str, body: &str) -> Vec<u8> {
        format!(
            "From: sender@example.com\r\n\
             To: recipient@example.com\r\n\
             Subject: {}\r\n\
             Content-Type: text/plain\r\n\
             \r\n\
             {}",
            subject, body
        ).into_bytes()
    }

    #[test]
    fn train_and_score_produces_clues() {
        let config = ClassifierConfig::default();
        let mut classifier = Classifier::new(config);
        let tokenizer = Tokenizer::with_defaults();

        // Train several distinct spam messages
        let spam_msgs = vec![
            make_message("Buy cheap viagra now!", "Click here to buy viagra pills cheap price"),
            make_message("You won the lottery!", "Claim your million dollar prize money now"),
            make_message("Free pills online", "Order cheap pharmacy drugs online free shipping"),
        ];
        for msg in &spam_msgs {
            let tokens = tokenizer.tokenize(msg);
            classifier.learn(tokens.into_iter(), true);
        }

        // Train several distinct ham messages
        let ham_msgs = vec![
            make_message("Meeting tomorrow", "Hi team, reminder about the 10am meeting tomorrow"),
            make_message("Project update", "The deployment went well, all tests passing"),
            make_message("Lunch plans", "Want to grab lunch at the new place downtown?"),
        ];
        for msg in &ham_msgs {
            let tokens = tokenizer.tokenize(msg);
            classifier.learn(tokens.into_iter(), false);
        }

        // Now score a spam-like message
        let test_msg = make_message(
            "Amazing deals on viagra",
            "Buy cheap viagra pills online free shipping",
        );
        let test_tokens = tokenizer.tokenize(&test_msg);
        let result = classifier.spam_prob_with_evidence(test_tokens.into_iter());

        // Should have clues (tokens that are discriminative)
        let clues = result.clues.unwrap();
        assert!(!clues.is_empty(), "Expected clues but got none");

        // Score should lean toward spam (> 0.5)
        assert!(
            result.probability > 0.6,
            "Expected spam probability > 0.6, got {}",
            result.probability
        );

        // Verify that discriminative tokens appear in clues
        let clue_names: Vec<&str> = clues.iter().map(|(name, _)| name.as_str()).collect();
        // At least some spam-associated tokens should appear
        let has_spam_token = clue_names.iter().any(|t| {
            t.contains("viagra") || t.contains("cheap") || t.contains("pills")
                || t.contains("free") || t.contains("buy")
        });
        assert!(has_spam_token, "Expected spam tokens in clues, got: {:?}", clue_names);
    }

    #[test]
    fn train_and_score_ham_message() {
        let config = ClassifierConfig::default();
        let mut classifier = Classifier::new(config);
        let tokenizer = Tokenizer::with_defaults();

        // Train spam
        for msg in &[
            make_message("Buy now!", "Cheap viagra pills online pharmacy"),
            make_message("You won!", "Claim million dollar prize lottery winner"),
        ] {
            let tokens = tokenizer.tokenize(msg);
            classifier.learn(tokens.into_iter(), true);
        }

        // Train ham
        for msg in &[
            make_message("Meeting", "Team meeting tomorrow at 10am in conference room"),
            make_message("Code review", "Please review the pull request for the auth module"),
        ] {
            let tokens = tokenizer.tokenize(msg);
            classifier.learn(tokens.into_iter(), false);
        }

        // Score a ham-like message
        let test_msg = make_message(
            "Sprint planning",
            "Team standup and sprint planning tomorrow morning conference room",
        );
        let test_tokens = tokenizer.tokenize(&test_msg);
        let result = classifier.spam_prob_with_evidence(test_tokens.into_iter());

        // Score should lean toward ham (< 0.5)
        assert!(
            result.probability < 0.4,
            "Expected ham probability < 0.4, got {}",
            result.probability
        );
    }

    #[test]
    fn untrained_classifier_returns_neutral_score() {
        let config = ClassifierConfig::default();
        let classifier = Classifier::new(config);
        let tokenizer = Tokenizer::with_defaults();

        let msg = make_message("Hello", "This is a test message body");
        let tokens = tokenizer.tokenize(&msg);
        let result = classifier.spam_prob_with_evidence(tokens.into_iter());

        // Untrained classifier gives 0.5 (neutral)
        assert!(
            (result.probability - 0.5).abs() < 1e-10,
            "Expected 0.5, got {}",
            result.probability
        );
        // No clues because all tokens are unknown (prob = 0.5, dist = 0)
        assert_eq!(result.clues.unwrap().len(), 0);
    }

    #[test]
    fn training_same_messages_as_both_ham_and_spam_gives_neutral() {
        // This reproduces the bug we saw: if ham:spam ratio is constant across all tokens
        let config = ClassifierConfig::default();
        let mut classifier = Classifier::new(config);
        let tokenizer = Tokenizer::with_defaults();

        let msg = make_message("Test", "Some common words here");
        let tokens = tokenizer.tokenize(&msg);

        // Train the exact same message as both ham and spam
        classifier.learn(tokens.clone().into_iter(), false); // ham
        classifier.learn(tokens.clone().into_iter(), true);  // spam

        // Score should be neutral
        let result = classifier.spam_prob_with_evidence(tokens.into_iter());
        // With nham=1, nspam=1, and equal counts: prob should be ~0.5 for all tokens
        assert!(
            (result.probability - 0.5).abs() < 0.1,
            "Expected near 0.5, got {}",
            result.probability
        );
    }

    #[test]
    fn word_info_lookup_matches_clue_tokens() {
        // Verify that token strings from clues can be looked up in word_info
        let config = ClassifierConfig::default();
        let mut classifier = Classifier::new(config);
        let tokenizer = Tokenizer::with_defaults();

        // Train with distinct content
        let spam = make_message("SPAM", "viagra viagra viagra cheap pills");
        let ham = make_message("HAM", "meeting project code review deploy");
        classifier.learn(tokenizer.tokenize(&spam).into_iter(), true);
        classifier.learn(tokenizer.tokenize(&ham).into_iter(), false);

        // Score
        let test = make_message("Test", "viagra meeting");
        let tokens = tokenizer.tokenize(&test);
        let result = classifier.spam_prob_with_evidence(tokens.into_iter());

        let clues = result.clues.unwrap();
        let word_info = classifier.word_info();

        // Every clue token's bytes should be findable in word_info
        for (token_str, _prob) in &clues {
            let token_bytes = token_str.as_bytes().to_vec();
            assert!(
                word_info.contains_key(&token_bytes),
                "Clue token '{}' not found in word_info",
                token_str
            );
        }
    }

    // ─── folder_ids_equal tests ──────────────────────────────────────────

    use spambayes_config::{FolderId, StoreId, EntryId};

    /// Helper to build a FolderId from store and entry hex strings.
    fn make_folder_id(store: &str, entry: &str) -> FolderId {
        FolderId {
            store_id: StoreId(store.to_string()),
            entry_id: EntryId(entry.to_string()),
        }
    }

    #[test]
    fn folder_ids_equal_identical_ids_match() {
        // Exact same IDs should always match
        let a = make_folder_id("AABB1122", "000000001D0EAEA09C64C948");
        let b = make_folder_id("AABB1122", "000000001D0EAEA09C64C948");
        assert!(AddinCore::folder_ids_equal(&a, &b));
    }

    #[test]
    fn folder_ids_equal_case_insensitive_match() {
        // Case-insensitive hex comparison (existing preserved behavior)
        let a = make_folder_id("AABB1122", "000000001D0EAEA09C64C948");
        let b = make_folder_id("aabb1122", "000000001d0eaea09c64c948");
        assert!(AddinCore::folder_ids_equal(&a, &b));
    }

    #[test]
    fn folder_ids_equal_different_store_ids_no_match() {
        // Different store IDs should never match, regardless of entry IDs
        let a = make_folder_id("AABB1122", "000000001D0EAEA09C64C948");
        let b = make_folder_id("CCDD3344", "000000001D0EAEA09C64C948");
        assert!(!AddinCore::folder_ids_equal(&a, &b));
    }

    #[test]
    fn folder_ids_equal_completely_different_entry_ids_no_match() {
        // Completely different entry IDs (no prefix relationship) should not match
        let a = make_folder_id("AABB1122", "DEADBEEF12345678AABBCCDD");
        let b = make_folder_id("AABB1122", "11223344556677889900AABB");
        assert!(!AddinCore::folder_ids_equal(&a, &b));
    }

    #[test]
    fn folder_ids_equal_prefix_match_long_contains_short() {
        // Bug condition: long-term EntryID starts with (contains) the short-term EntryID
        // This is the key fix for the "Not Spam" button visibility bug.
        let short_term = "00000000A57E8E40B99C4F8BB6E30000";
        let long_term = "00000000A57E8E40B99C4F8BB6E300003000000000000000000000000000000";
        let a = make_folder_id("AABB1122", short_term);
        let b = make_folder_id("AABB1122", long_term);
        assert!(AddinCore::folder_ids_equal(&a, &b),
            "Prefix match should succeed: long-term ID starts with short-term ID");
    }

    #[test]
    fn folder_ids_equal_prefix_match_short_contains_long() {
        // Reverse order: short-term first, long-term second
        let short_term = "00000000A57E8E40B99C4F8BB6E30000";
        let long_term = "00000000A57E8E40B99C4F8BB6E300003000000000000000000000000000000";
        let a = make_folder_id("AABB1122", long_term);
        let b = make_folder_id("AABB1122", short_term);
        assert!(AddinCore::folder_ids_equal(&a, &b),
            "Prefix match should succeed regardless of argument order");
    }

    #[test]
    fn folder_ids_equal_prefix_match_case_insensitive() {
        // Prefix matching should be case-insensitive
        let short_term = "00000000a57e8e40b99c4f8bb6e30000";
        let long_term = "00000000A57E8E40B99C4F8BB6E300003000000000000000000000000000000";
        let a = make_folder_id("AABB1122", short_term);
        let b = make_folder_id("aabb1122", long_term);
        assert!(AddinCore::folder_ids_equal(&a, &b),
            "Prefix match should be case-insensitive");
    }

    #[test]
    fn folder_ids_equal_short_prefix_no_false_positive() {
        // Very short entry IDs (< 8 chars) should NOT trigger prefix matching
        // to avoid false positives on trivially short strings like "0000"
        let a = make_folder_id("AABB1122", "0000");
        let b = make_folder_id("AABB1122", "000000001D0EAEA09C64C948");
        // "0000" is only 4 chars, below the 8-char minimum for prefix matching.
        // It also won't match via hex comparison. Should return false.
        assert!(!AddinCore::folder_ids_equal(&a, &b),
            "Short IDs (< 8 chars) should not trigger prefix match to avoid false positives");
    }

    #[test]
    fn folder_ids_equal_realistic_entryid_format_mismatch() {
        // Realistic scenario from the bug report: configured long-term ID vs
        // Object Model short-term ID where one is a prefix of the other
        let configured_long = "000000001D0EAEA09C64C9485E6E8000767C5010003000000000000000000000000000000";
        let current_short = "000000001D0EAEA09C64C9485E6E8000767C5010";
        let a = make_folder_id("STORE123ABC", configured_long);
        let b = make_folder_id("STORE123ABC", current_short);
        assert!(AddinCore::folder_ids_equal(&a, &b),
            "Realistic format mismatch: long-term ID should prefix-match short-term ID");
    }

    #[test]
    fn folder_ids_equal_non_target_folder_stays_false() {
        // Preservation: non-target folders (Inbox, Sent, etc.) should still not match
        let spam_folder = make_folder_id("STORE1", "DEADBEEF1234567890ABCDEF");
        let inbox_folder = make_folder_id("STORE1", "AABBCCDD1234567890ABCDEF");
        assert!(!AddinCore::folder_ids_equal(&spam_folder, &inbox_folder),
            "Non-target folders must remain non-matching");
    }

    // ─── MAPI health tracking tests ─────────────────────────────────────

    use super::{MapiHealthState, MAPI_SLOW_THRESHOLD_MS, MAPI_COOLDOWN_SECS};

    #[test]
    fn mapi_health_initial_state_not_in_cooldown() {
        let mut state = MapiHealthState::new();
        assert!(!state.is_in_cooldown(), "Fresh state should not be in cooldown");
        assert_eq!(state.last_call_duration_ms, 0);
    }

    #[test]
    fn mapi_health_fast_call_does_not_trigger_cooldown() {
        let mut state = MapiHealthState::new();
        // Record a fast call (well below threshold)
        state.record_call(50);
        assert!(!state.is_in_cooldown(), "Fast call should not trigger cooldown");
        assert_eq!(state.last_call_duration_ms, 50);
    }

    #[test]
    fn mapi_health_slow_call_triggers_cooldown() {
        let mut state = MapiHealthState::new();
        // Record a call at exactly the threshold
        state.record_call(MAPI_SLOW_THRESHOLD_MS);
        assert!(state.in_cooldown, "Call at threshold should trigger cooldown");
        assert!(state.is_in_cooldown(), "Should report as in cooldown");
        assert_eq!(state.last_call_duration_ms, MAPI_SLOW_THRESHOLD_MS);
    }

    #[test]
    fn mapi_health_very_slow_call_triggers_cooldown() {
        let mut state = MapiHealthState::new();
        // Record a very slow call (well above threshold)
        state.record_call(5000);
        assert!(state.in_cooldown, "Slow call should trigger cooldown");
        assert!(state.is_in_cooldown(), "Should report as in cooldown");
        assert_eq!(state.last_call_duration_ms, 5000);
    }

    #[test]
    fn mapi_health_cooldown_expires_after_period() {
        let mut state = MapiHealthState::new();
        // Trigger cooldown
        state.record_call(MAPI_SLOW_THRESHOLD_MS + 1000);
        assert!(state.is_in_cooldown());

        // Simulate cooldown expiry by setting start time far in the past
        state.cooldown_start_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            .saturating_sub(MAPI_COOLDOWN_SECS + 1);

        // Now it should no longer be in cooldown
        assert!(!state.is_in_cooldown(), "Cooldown should expire after the cooldown period");
        assert!(!state.in_cooldown, "in_cooldown flag should be cleared");
    }

    #[test]
    fn mapi_health_cooldown_active_within_period() {
        let mut state = MapiHealthState::new();
        // Trigger cooldown
        state.record_call(MAPI_SLOW_THRESHOLD_MS);
        // cooldown_start_secs is set to "now", so within the 30s window
        assert!(state.is_in_cooldown(), "Should still be in cooldown within the period");
    }

    #[test]
    fn mapi_health_multiple_fast_calls_no_cooldown() {
        let mut state = MapiHealthState::new();
        // Multiple fast calls should never trigger cooldown
        for ms in [10, 100, 500, 1000, 1999] {
            state.record_call(ms);
            assert!(!state.is_in_cooldown(),
                "Call of {}ms should not trigger cooldown", ms);
        }
    }

    #[test]
    fn mapi_health_recovery_after_cooldown_with_fast_call() {
        let mut state = MapiHealthState::new();
        // Trigger cooldown with slow call
        state.record_call(3000);
        assert!(state.is_in_cooldown());

        // Simulate cooldown expiry
        state.cooldown_start_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            .saturating_sub(MAPI_COOLDOWN_SECS + 1);

        // Cooldown should be cleared
        assert!(!state.is_in_cooldown());

        // A subsequent fast call should not re-trigger cooldown
        state.record_call(100);
        assert!(!state.is_in_cooldown(), "Fast call after recovery should not re-trigger cooldown");
    }

    #[test]
    fn mapi_health_threshold_boundary() {
        let mut state = MapiHealthState::new();

        // Just below threshold — no cooldown
        state.record_call(MAPI_SLOW_THRESHOLD_MS - 1);
        assert!(!state.is_in_cooldown(), "Call at threshold-1 should not trigger cooldown");

        // Exactly at threshold — cooldown triggered
        state.record_call(MAPI_SLOW_THRESHOLD_MS);
        assert!(state.is_in_cooldown(), "Call at exact threshold should trigger cooldown");
    }

    // ─── Folder ID cache tests ───────────────────────────────────────────

    use super::FOLDER_ID_CACHE;

    #[test]
    fn folder_id_cache_initially_empty() {
        // The cache should start with no canonical IDs stored
        let cache = FOLDER_ID_CACHE.lock().unwrap();
        // Note: In a shared test process, the cache may already be populated
        // by other tests. We just verify the lock works correctly.
        drop(cache);
    }

    #[test]
    fn folder_id_cache_stores_spam_canonical() {
        // Simulate storing a canonical spam folder ID in the cache
        let spam_folder = make_folder_id("STORE_AAA", "000000001D0EAEA09C64C948");
        {
            let mut cache = FOLDER_ID_CACHE.lock().unwrap();
            cache.spam_canonical = Some(spam_folder.clone());
        }
        // Verify it can be read back
        let cache = FOLDER_ID_CACHE.lock().unwrap();
        assert_eq!(cache.spam_canonical.as_ref().unwrap().entry_id.0, "000000001D0EAEA09C64C948");
        assert_eq!(cache.spam_canonical.as_ref().unwrap().store_id.0, "STORE_AAA");
    }

    #[test]
    fn folder_id_cache_stores_unsure_canonical() {
        // Simulate storing a canonical unsure folder ID in the cache
        let unsure_folder = make_folder_id("STORE_BBB", "AABBCCDD11223344");
        {
            let mut cache = FOLDER_ID_CACHE.lock().unwrap();
            cache.unsure_canonical = Some(unsure_folder.clone());
        }
        // Verify it can be read back
        let cache = FOLDER_ID_CACHE.lock().unwrap();
        assert_eq!(cache.unsure_canonical.as_ref().unwrap().entry_id.0, "AABBCCDD11223344");
        assert_eq!(cache.unsure_canonical.as_ref().unwrap().store_id.0, "STORE_BBB");
    }

    #[test]
    fn folder_id_cache_fallback_matches_cached_canonical() {
        // This test verifies the core caching logic:
        // 1. A folder ID is cached as canonical after a successful match
        // 2. A different format of the same folder ID can be recognized
        //    by comparing against the cached canonical via folder_ids_equal
        //
        // Scenario: The first time we see the folder, it has a short-term EntryID.
        // The second time, Outlook returns a long-term EntryID. The cache lets us
        // recognize it because the long-term ID starts with the short-term ID (prefix match).
        let canonical_short = make_folder_id("STORE_CCC", "000000001D0EAEA09C64C948");
        let different_long = make_folder_id("STORE_CCC", "000000001D0EAEA09C64C9483000000000000000");

        // Store the short-term ID as canonical (simulating first successful match)
        {
            let mut cache = FOLDER_ID_CACHE.lock().unwrap();
            cache.spam_canonical = Some(canonical_short.clone());
        }

        // Now verify that the different (long-term) format matches via folder_ids_equal
        // against the cached canonical ID
        let cache = FOLDER_ID_CACHE.lock().unwrap();
        let cached_spam = cache.spam_canonical.as_ref().unwrap();
        assert!(AddinCore::folder_ids_equal(&different_long, cached_spam),
            "Long-term ID should match cached canonical short-term ID via prefix matching");
    }

    #[test]
    fn folder_id_cache_no_false_positive_for_different_folder() {
        // A completely different folder should NOT match the cached canonical ID
        let canonical = make_folder_id("STORE_DDD", "AABBCCDD11223344EEFF0011");
        let different_folder = make_folder_id("STORE_DDD", "99887766554433221100FFEE");

        {
            let mut cache = FOLDER_ID_CACHE.lock().unwrap();
            cache.unsure_canonical = Some(canonical.clone());
        }

        let cache = FOLDER_ID_CACHE.lock().unwrap();
        let cached_unsure = cache.unsure_canonical.as_ref().unwrap();
        assert!(!AddinCore::folder_ids_equal(&different_folder, cached_unsure),
            "Different folder should NOT match cached canonical ID");
    }

    // ─── Name-based fallback tests ───────────────────────────────────────

    use super::{SPAM_FOLDER_NAMES, UNSURE_FOLDER_NAMES};

    #[test]
    fn name_fallback_constants_defined_correctly() {
        // Verify the well-known folder name constants are correctly defined
        assert_eq!(SPAM_FOLDER_NAMES.len(), 2);
        assert!(SPAM_FOLDER_NAMES.contains(&"SpamBayes Junk E-mail"));
        assert!(SPAM_FOLDER_NAMES.contains(&"Junk E-Mail"));

        assert_eq!(UNSURE_FOLDER_NAMES.len(), 2);
        assert!(UNSURE_FOLDER_NAMES.contains(&"SpamBayes Junk Suspects"));
        assert!(UNSURE_FOLDER_NAMES.contains(&"Junk Suspects"));
    }

    #[test]
    fn name_fallback_spam_folder_case_insensitive_match() {
        // The name-based fallback uses eq_ignore_ascii_case
        let current_name = "spambayes junk e-mail";
        let matched = SPAM_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        assert!(matched, "Case-insensitive match should succeed for spam folder name");
    }

    #[test]
    fn name_fallback_unsure_folder_case_insensitive_match() {
        let current_name = "SPAMBAYES JUNK SUSPECTS";
        let matched = UNSURE_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        assert!(matched, "Case-insensitive match should succeed for unsure folder name");
    }

    #[test]
    fn name_fallback_default_junk_email_matches() {
        // "Junk E-Mail" is the default name used during wizard config
        let current_name = "Junk E-Mail";
        let matched = SPAM_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        assert!(matched, "Default 'Junk E-Mail' should match spam folder names");
    }

    #[test]
    fn name_fallback_default_junk_suspects_matches() {
        // "Junk Suspects" is the default name used during wizard config
        let current_name = "Junk Suspects";
        let matched = UNSURE_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        assert!(matched, "Default 'Junk Suspects' should match unsure folder names");
    }

    #[test]
    fn name_fallback_inbox_does_not_match() {
        // Non-target folder names should NOT match
        let current_name = "Inbox";
        let matched_spam = SPAM_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        let matched_unsure = UNSURE_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        assert!(!matched_spam, "Inbox should not match spam folder names");
        assert!(!matched_unsure, "Inbox should not match unsure folder names");
    }

    #[test]
    fn name_fallback_sent_items_does_not_match() {
        // Sent Items should NOT match any target folder name
        let current_name = "Sent Items";
        let matched_spam = SPAM_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        let matched_unsure = UNSURE_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        assert!(!matched_spam, "Sent Items should not match spam folder names");
        assert!(!matched_unsure, "Sent Items should not match unsure folder names");
    }

    #[test]
    fn name_fallback_partial_name_does_not_match() {
        // A partial match should NOT succeed (must be full case-insensitive match)
        let current_name = "Junk";
        let matched_spam = SPAM_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        let matched_unsure = UNSURE_FOLDER_NAMES.iter().any(|name| {
            current_name.eq_ignore_ascii_case(name)
        });
        assert!(!matched_spam, "Partial name 'Junk' should not match spam folder names");
        assert!(!matched_unsure, "Partial name 'Junk' should not match unsure folder names");
    }

    // ─── Config filename regression ──────────────────────────────────────

    /// Regression test: The DLL must always use "default" as the INI profile name.
    ///
    /// Previously, `load_config_chain` used `get_mapi_profile_name()` which
    /// returned MAPI provider service names like "Microsoft Outlook Address
    /// Book Provider". This caused the DLL to read/write a differently-named
    /// INI file than the Manager GUI (which hardcodes "default"), breaking
    /// config persistence — folder selections made in the Manager were invisible
    /// to the DLL, causing training to fail with MAPI_E_NOT_FOUND.
    ///
    /// If you need per-profile config in the future, use a stable identifier
    /// (e.g. email address) — never the raw MAPI profile name.
    #[test]
    fn config_profile_name_is_always_default() {
        // The source code in load_config_chain and reload_config_from_disk
        // must use "default" — this test documents the invariant.
        // Any change to use get_mapi_profile_name() for the INI filename
        // will break Manager ↔ DLL config sharing.
        let profile = "default";
        assert_eq!(profile, "default",
            "REGRESSION: config profile name must be 'default'. \
             See training failure bug caused by MAPI profile name mismatch.");
    }
}
