//! Background worker for spam auto-cleanup (Phase 2 of the UI-freeze fix).
//!
//! [`start_cleanup_worker`] claims `CLEANUP_RUNNING` and spawns a thread that
//! performs the whole cleanup with Extended MAPI, so the Outlook UI thread
//! does no cleanup work beyond starting the worker.
//!
//! # Threading model
//!
//! No COM or MAPI pointer crosses a thread boundary. The worker receives only
//! plain data ([`WorkerParams`]: a [`FolderId`], the retention days, the shared
//! logger and a window handle as an integer). Inside the thread it calls
//! `CoInitializeEx(MULTITHREADED)`, `MAPIInitialize`/`MAPILogonEx` (through
//! [`MapiSession`]), opens its own store and spam folder, builds the restricted
//! contents table and pages through it.
//!
//! Release order on every exit path: table and folder ([`ContentsTable`]), then
//! the store ops, then the session (`MAPIUninitialize` in its `Drop`), then
//! `CoUninitialize`. `CLEANUP_RUNNING` is cleared by the RAII
//! [`CleanupRunGuard`] when the thread ends, including after a panic.
//!
//! # Result reporting
//!
//! `StatisticsManager` is only safe on the STA thread, so the worker never
//! touches it. When it finishes it posts [`WM_CLEANUP_WORKER_DONE`] to the
//! window in [`WorkerParams::notify_hwnd`]: `WPARAM` is the deleted count and
//! `LPARAM` is a [`WorkerStatus`] value. The summary is written through the
//! shared (thread-safe) logger.
//!
//! # Requirements
//!
//! 2.1, 2.3, 2.4, 2.5, 2.6, 3.1 - 3.6

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use spambayes_config::FolderId;
use spambayes_mapi::session::MapiSession;
use spambayes_mapi::{chunk_entry_ids, CleanupRow, ContentsTable, MessageStoreOps, MsgStoreError};

use crate::addin_core::{CleanupRunGuard, CLEANUP_RUNNING};
use crate::filter::{is_expired, Decision};
use crate::logger::Logger;

// ─── Constants ───────────────────────────────────────────────────────────────

/// Rows read per `QueryRows` call.
pub const QUERY_ROWS_PAGE: u32 = 500;

/// Entry ids passed to one `DeleteMessages` call.
pub const DELETE_CHUNK: usize = 100;

/// Pause between delete chunks, to limit load on the store.
pub const CHUNK_PAUSE: Duration = Duration::from_millis(10);

/// How long shutdown or disable waits for the worker to stop.
pub const WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Examined rows between progress log lines.
const PROGRESS_INTERVAL: u32 = 1000;

/// Message posted to the UI thread when the worker ends (`WM_APP + 0x5B07`).
///
/// `WPARAM` = deleted count, `LPARAM` = [`WorkerStatus`] as `isize`.
pub const WM_CLEANUP_WORKER_DONE: u32 = 0x8000 + 0x5B07;

const LOG_MODULE: &str = "cleanup_worker";

// ─── Shared state ────────────────────────────────────────────────────────────

/// Set to stop the worker between pages and delete chunks (shutdown, disable).
pub static CLEANUP_CANCEL: AtomicBool = AtomicBool::new(false);

/// Join handle of the most recent worker thread.
static WORKER_HANDLE: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// How a worker run ended; sent in `LPARAM` of [`WM_CLEANUP_WORKER_DONE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(isize)]
pub enum WorkerStatus {
    /// The table was read to the end.
    Completed = 0,
    /// The run was cancelled between pages or chunks.
    Cancelled = 1,
    /// MAPI, the store or the folder could not be opened. Nothing was
    /// deleted; the caller should fall back to the Object Model path.
    InitFailed = 2,
    /// A table read failed mid-run (the deleted count is still valid).
    RunFailed = 3,
}

impl WorkerStatus {
    /// Decode an `LPARAM` value. Unknown values map to `RunFailed`.
    #[must_use]
    pub fn from_lparam(value: isize) -> Self {
        match value {
            0 => Self::Completed,
            1 => Self::Cancelled,
            2 => Self::InitFailed,
            _ => Self::RunFailed,
        }
    }
}

/// Plain-data parameters for the worker. Contains no COM pointers.
#[derive(Clone)]
pub struct WorkerParams {
    /// Spam folder to clean.
    pub folder_id: FolderId,
    /// Retention in days (`spam_auto_cleanup_days`). Zero means no cleanup.
    pub days: u32,
    /// Shared thread-safe logger.
    pub logger: Option<Arc<Logger>>,
    /// Raw `HWND` (as an integer) that receives [`WM_CLEANUP_WORKER_DONE`].
    /// Zero disables the notification.
    pub notify_hwnd: isize,
}

// ─── Public API ──────────────────────────────────────────────────────────────

/// Start the cleanup worker thread.
///
/// Returns `true` when the worker was started. Returns `false` without
/// starting anything when `days` is zero, when a run is already active
/// (`CLEANUP_RUNNING` could not be claimed with `compare_exchange`), or when
/// the thread could not be spawned (the flag is released in that case).
#[must_use]
pub fn start_cleanup_worker(params: WorkerParams) -> bool {
    if params.days == 0 {
        return false;
    }
    let Some(guard) = CleanupRunGuard::try_acquire(&CLEANUP_RUNNING) else {
        return false;
    };
    CLEANUP_CANCEL.store(false, Ordering::Release);

    let spawned = std::thread::Builder::new()
        .name("spambayes-cleanup".to_string())
        .spawn(move || worker_main(&params, guard));
    // If spawn failed the closure (and its guard) was dropped, clearing the flag.
    match spawned {
        Ok(handle) => {
            *WORKER_HANDLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
            true
        }
        Err(_) => false,
    }
}

/// Ask the worker to stop and wait up to `timeout` for it to finish.
///
/// Returns `true` when no worker is running afterwards. On timeout the thread
/// is left to finish by itself (it still owns `CLEANUP_RUNNING` and clears it),
/// the handle is kept for a later call, and `false` is returned.
pub fn stop_cleanup_worker(timeout: Duration) -> bool {
    CLEANUP_CANCEL.store(true, Ordering::Release);
    let handle = WORKER_HANDLE.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(handle) = handle else {
        return true;
    };
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            *WORKER_HANDLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = handle.join();
    true
}

// ─── Worker thread ───────────────────────────────────────────────────────────

/// Counters for one run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct WorkerStats {
    pub examined: u32,
    pub deleted: u32,
    pub kept: u32,
    pub skipped: u32,
    pub failed: u32,
}

/// How the table loop ended.
#[derive(Debug)]
pub(crate) enum LoopEnd {
    Done,
    Cancelled,
    Failed(MsgStoreError),
}

/// Table operations used by the loop (implemented by [`ContentsTable`]).
pub(crate) trait CleanupTable {
    fn query_rows(&mut self, max: u32) -> Result<Vec<CleanupRow>, MsgStoreError>;
    fn delete_messages(&mut self, ids: &[Vec<u8>]) -> Result<(), MsgStoreError>;
    fn seek_from_start(&mut self, offset: i32) -> Result<(), MsgStoreError>;
}

impl CleanupTable for ContentsTable {
    fn query_rows(&mut self, max: u32) -> Result<Vec<CleanupRow>, MsgStoreError> {
        ContentsTable::query_rows(self, max)
    }

    fn delete_messages(&mut self, ids: &[Vec<u8>]) -> Result<(), MsgStoreError> {
        ContentsTable::delete_messages(self, ids)
    }

    fn seek_from_start(&mut self, offset: i32) -> Result<(), MsgStoreError> {
        self.seek_row_from_start(offset).map(|_| ())
    }
}

/// Calls `CoUninitialize` on drop when `CoInitializeEx` succeeded.
struct ComApartment(bool);

impl ComApartment {
    fn init_mta() -> Self {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        // SAFETY: called once on this worker thread before any MAPI use.
        let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self(ok)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx on this thread.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Thread entry. `_guard` clears `CLEANUP_RUNNING` when the thread ends.
fn worker_main(params: &WorkerParams, _guard: CleanupRunGuard<'static>) {
    let started = Instant::now();
    let logger = params.logger.clone();
    let log = move |msg: &str| {
        if let Some(l) = &logger {
            l.info(LOG_MODULE, msg);
        }
    };
    log(&format!("worker started (retention={} days)", params.days));

    let com = ComApartment::init_mta();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_on_mapi(params, &CLEANUP_CANCEL, &log)
    }));
    drop(com); // after every MAPI object has been released by run_on_mapi

    let (stats, status) = match outcome {
        Ok(Ok((stats, LoopEnd::Done))) => (stats, WorkerStatus::Completed),
        Ok(Ok((stats, LoopEnd::Cancelled))) => (stats, WorkerStatus::Cancelled),
        Ok(Ok((stats, LoopEnd::Failed(e)))) => {
            if let Some(l) = &params.logger {
                l.error(LOG_MODULE, &format!("table read failed: {e}"));
            }
            (stats, WorkerStatus::RunFailed)
        }
        Ok(Err(e)) => {
            if let Some(l) = &params.logger {
                l.error(LOG_MODULE, &format!("worker could not initialise: {e}"));
            }
            (WorkerStats::default(), WorkerStatus::InitFailed)
        }
        Err(_) => {
            if let Some(l) = &params.logger {
                l.error(LOG_MODULE, "worker panicked");
            }
            (WorkerStats::default(), WorkerStatus::RunFailed)
        }
    };

    log(&summary_line(&stats, status, started.elapsed()));
    notify_ui(params.notify_hwnd, stats.deleted, status);
}

fn summary_line(s: &WorkerStats, status: WorkerStatus, elapsed: Duration) -> String {
    format!(
        "COMPLETE ({status:?}) - examined={}, deleted={}, kept={}, skipped={}, failed={}, elapsed={:.1}s",
        s.examined,
        s.deleted,
        s.kept,
        s.skipped,
        s.failed,
        elapsed.as_secs_f64()
    )
}

/// Post the result to the UI thread so `StatisticsManager` is updated there.
fn notify_ui(hwnd: isize, deleted: u32, status: WorkerStatus) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    if hwnd == 0 {
        return;
    }
    // SAFETY: PostMessageW is thread-safe; an invalid window just fails.
    unsafe {
        let _ = PostMessageW(
            HWND(hwnd as *mut c_void),
            WM_CLEANUP_WORKER_DONE,
            WPARAM(deleted as usize),
            LPARAM(status as isize),
        );
    }
}

/// Open MAPI objects on this thread and run the table loop.
///
/// Locals drop in reverse order (table, store ops, session), so every MAPI
/// object is released before `MAPIUninitialize` runs in `MapiSession::drop`.
fn run_on_mapi(
    params: &WorkerParams,
    cancel: &AtomicBool,
    log: &dyn Fn(&str),
) -> Result<(WorkerStats, LoopEnd), MsgStoreError> {
    let now = unix_now();
    let cutoff = now.saturating_sub(i64::from(params.days).saturating_mul(86_400));

    let mut session = MapiSession::initialize_and_logon()?;
    let store_eid = params.folder_id.store_id_bytes();
    let store_ptr = session.open_store(&store_eid)?;
    // SAFETY: store_ptr is owned by `session`, which outlives `ops`.
    let ops = unsafe { MessageStoreOps::new(store_ptr, store_eid) };
    let folder_ptr = ops.open_folder_raw(&params.folder_id.entry_id_bytes())?;
    // SAFETY: folder_ptr is a valid IMAPIFolder opened on this thread; the
    // table takes ownership of that reference.
    let mut table = unsafe { ContentsTable::open(folder_ptr, cutoff)? };

    match table.row_count() {
        Ok(n) => log(&format!(
            "candidate rows: {n} (cleanup timestamp column: {})",
            table.has_cleanup_column()
        )),
        Err(e) => log(&format!("row count unavailable: {e}")),
    }

    Ok(run_cleanup_loop(&mut table, now, params.days, cancel, CHUNK_PAUSE, log))
}

/// Page through the restricted table, evaluate rows with [`is_expired`] and
/// delete expired rows in chunks of [`DELETE_CHUNK`].
///
/// Deleting rows from a live table shifts the rows behind them, so after a
/// page with deletions the cursor is re-seeked to the number of rows that
/// remain in the table ahead of it (kept + skipped + failed). If a row that
/// was already deleted is returned again, the table did not refresh and the
/// run stops with an error instead of looping.
pub(crate) fn run_cleanup_loop<T: CleanupTable>(
    table: &mut T,
    now: i64,
    days: u32,
    cancel: &AtomicBool,
    pause: Duration,
    log: &dyn Fn(&str),
) -> (WorkerStats, LoopEnd) {
    let mut s = WorkerStats::default();
    let mut next_progress = PROGRESS_INTERVAL;
    let mut prev_deleted: HashSet<Vec<u8>> = HashSet::new();

    let end = 'run: loop {
        if cancel.load(Ordering::Acquire) {
            break LoopEnd::Cancelled;
        }
        let rows = match table.query_rows(QUERY_ROWS_PAGE) {
            Ok(rows) => rows,
            Err(e) => break LoopEnd::Failed(e),
        };
        if rows.is_empty() {
            break LoopEnd::Done;
        }
        if rows.iter().any(|r| prev_deleted.contains(&r.entry_id)) {
            break LoopEnd::Failed(MsgStoreError::Mapi {
                hr: -1,
                message: "contents table did not refresh after DeleteMessages".to_string(),
            });
        }
        prev_deleted.clear();

        let mut to_delete: Vec<Vec<u8>> = Vec::new();
        for row in rows {
            s.examined += 1;
            match is_expired(row.age_timestamp(), now, days) {
                Decision::Delete => to_delete.push(row.entry_id),
                Decision::Keep => s.kept += 1,
                Decision::Skip => s.skipped += 1,
            }
        }

        for chunk in chunk_entry_ids(&to_delete, DELETE_CHUNK) {
            if cancel.load(Ordering::Acquire) {
                break 'run LoopEnd::Cancelled;
            }
            if table.delete_messages(chunk).is_ok() {
                s.deleted += u32::try_from(chunk.len()).unwrap_or(u32::MAX);
                prev_deleted.extend(chunk.iter().cloned());
            } else {
                // Retry each item once, then count it as failed.
                for id in chunk {
                    if table.delete_messages(std::slice::from_ref(id)).is_ok() {
                        s.deleted += 1;
                        prev_deleted.insert(id.clone());
                    } else {
                        s.failed += 1;
                    }
                }
            }
            std::thread::sleep(pause);
        }

        if s.examined >= next_progress {
            log(&format!(
                "progress: examined={}, deleted={}, failed={}",
                s.examined, s.deleted, s.failed
            ));
            while next_progress <= s.examined {
                next_progress += PROGRESS_INTERVAL;
            }
        }

        if !prev_deleted.is_empty() {
            let retained = i32::try_from(s.kept + s.skipped + s.failed).unwrap_or(i32::MAX);
            if let Err(e) = table.seek_from_start(retained) {
                break LoopEnd::Failed(e);
            }
        }
    };
    (s, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 86_400;

    fn row(id: u32, age_days: Option<i64>) -> CleanupRow {
        CleanupRow {
            entry_id: id.to_le_bytes().to_vec(),
            delivery_unix: age_days.map(|d| NOW - d * DAY),
            cleanup_unix: None,
        }
    }

    /// Live-table mock: deleting a row shifts the cursor like a MAPI table.
    struct MockTable {
        rows: Vec<CleanupRow>,
        cursor: usize,
        fail_ids: HashSet<Vec<u8>>,
        stale: bool,
        delete_calls: Vec<usize>,
    }

    impl MockTable {
        fn new(rows: Vec<CleanupRow>) -> Self {
            Self { rows, cursor: 0, fail_ids: HashSet::new(), stale: false, delete_calls: Vec::new() }
        }
    }

    impl CleanupTable for MockTable {
        fn query_rows(&mut self, max: u32) -> Result<Vec<CleanupRow>, MsgStoreError> {
            let end = (self.cursor + max as usize).min(self.rows.len());
            let out = self.rows[self.cursor..end].to_vec();
            self.cursor = end;
            Ok(out)
        }

        fn delete_messages(&mut self, ids: &[Vec<u8>]) -> Result<(), MsgStoreError> {
            self.delete_calls.push(ids.len());
            if ids.iter().any(|i| self.fail_ids.contains(i)) {
                return Err(MsgStoreError::Mapi { hr: -1, message: "fail".into() });
            }
            if self.stale {
                return Ok(());
            }
            let mut removed_before = 0;
            let mut idx = 0;
            self.rows.retain(|r| {
                let drop_it = ids.contains(&r.entry_id);
                if drop_it && idx < self.cursor {
                    removed_before += 1;
                }
                idx += 1;
                !drop_it
            });
            self.cursor -= removed_before;
            Ok(())
        }

        fn seek_from_start(&mut self, offset: i32) -> Result<(), MsgStoreError> {
            self.cursor = (offset as usize).min(self.rows.len());
            Ok(())
        }
    }

    fn no_log(_: &str) {}

    #[test]
    fn deletes_exactly_expired_rows_across_pages_and_chunks() {
        // 1,300 rows: every third row is expired (age 40d vs 30d retention),
        // one row has no timestamp.
        let mut rows: Vec<CleanupRow> =
            (0..1300).map(|i| row(i, Some(if i % 3 == 0 { 40 } else { 5 }))).collect();
        rows[1].delivery_unix = None;
        let expected_deleted: HashSet<Vec<u8>> =
            rows.iter().filter(|r| r.delivery_unix.is_some_and(|t| NOW - t >= 30 * DAY)).map(|r| r.entry_id.clone()).collect();
        let mut table = MockTable::new(rows);
        let cancel = AtomicBool::new(false);

        let (stats, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);

        assert!(matches!(end, LoopEnd::Done));
        let remaining: HashSet<Vec<u8>> = table.rows.iter().map(|r| r.entry_id.clone()).collect();
        assert!(remaining.is_disjoint(&expected_deleted));
        assert_eq!(stats.deleted as usize, expected_deleted.len());
        assert_eq!(stats.examined, 1300);
        assert_eq!(stats.skipped, 1);
        assert_eq!(stats.examined, stats.deleted + stats.kept + stats.skipped + stats.failed);
        assert!(table.delete_calls.iter().all(|&n| n <= DELETE_CHUNK));
    }

    #[test]
    fn failed_chunk_is_retried_per_item_then_counted_failed() {
        let rows: Vec<CleanupRow> = (0..10).map(|i| row(i, Some(60))).collect();
        let bad = rows[4].entry_id.clone();
        let mut table = MockTable::new(rows);
        table.fail_ids.insert(bad.clone());
        let cancel = AtomicBool::new(false);

        let (stats, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);

        assert!(matches!(end, LoopEnd::Done));
        assert_eq!((stats.deleted, stats.failed), (9, 1));
        assert_eq!(table.rows.len(), 1);
        assert_eq!(table.rows[0].entry_id, bad);
        // One chunk call, then ten single-item retries.
        assert_eq!(table.delete_calls.len(), 11);
    }

    #[test]
    fn cancel_stops_before_any_work() {
        let mut table = MockTable::new((0..5).map(|i| row(i, Some(60))).collect());
        let cancel = AtomicBool::new(true);
        let (stats, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);
        assert!(matches!(end, LoopEnd::Cancelled));
        assert_eq!(stats, WorkerStats::default());
        assert_eq!(table.rows.len(), 5);
    }

    #[test]
    fn stale_table_stops_instead_of_looping() {
        let mut table = MockTable::new((0..5).map(|i| row(i, Some(60))).collect());
        table.stale = true; // DeleteMessages "succeeds" but rows stay in the table
        let cancel = AtomicBool::new(false);
        let (_, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);
        assert!(matches!(end, LoopEnd::Failed(_)));
    }

    #[test]
    fn empty_table_completes() {
        let mut table = MockTable::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let (stats, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);
        assert!(matches!(end, LoopEnd::Done));
        assert_eq!(stats, WorkerStats::default());
    }

    #[test]
    fn status_round_trips_through_lparam() {
        for s in [WorkerStatus::Completed, WorkerStatus::Cancelled, WorkerStatus::InitFailed, WorkerStatus::RunFailed] {
            assert_eq!(WorkerStatus::from_lparam(s as isize), s);
        }
    }

    // Overlap/cancel flag tests use local flags so they cannot race with other
    // tests that touch the global CLEANUP_RUNNING.

    #[test]
    fn running_flag_blocks_overlap_and_clears_on_success() {
        let flag = AtomicBool::new(false);
        {
            let _g = CleanupRunGuard::try_acquire(&flag).expect("first claim");
            assert!(CleanupRunGuard::try_acquire(&flag).is_none(), "overlap must be refused");
            let mut table = MockTable::new((0..3).map(|i| row(i, Some(60))).collect());
            let cancel = AtomicBool::new(false);
            let (_, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);
            assert!(matches!(end, LoopEnd::Done));
        }
        assert!(!flag.load(Ordering::SeqCst));
        assert!(CleanupRunGuard::try_acquire(&flag).is_some());
    }

    #[test]
    fn running_flag_clears_on_error_path() {
        let flag = AtomicBool::new(false);
        {
            let _g = CleanupRunGuard::try_acquire(&flag).unwrap();
            let mut table = MockTable::new((0..3).map(|i| row(i, Some(60))).collect());
            table.stale = true;
            let cancel = AtomicBool::new(false);
            let (_, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);
            assert!(matches!(end, LoopEnd::Failed(_)));
        }
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn running_flag_clears_on_cancel_and_on_panic() {
        let flag = AtomicBool::new(false);
        {
            let _g = CleanupRunGuard::try_acquire(&flag).unwrap();
            let mut table = MockTable::new((0..3).map(|i| row(i, Some(60))).collect());
            let cancel = AtomicBool::new(true);
            let (_, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);
            assert!(matches!(end, LoopEnd::Cancelled));
        }
        assert!(!flag.load(Ordering::SeqCst));

        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = CleanupRunGuard::try_acquire(&flag).unwrap();
            panic!("boom");
        }));
        assert!(r.is_err());
        assert!(!flag.load(Ordering::SeqCst));
    }

    /// Table that raises the cancel flag when the first delete chunk runs.
    struct CancelOnDelete<'a> {
        inner: MockTable,
        cancel: &'a AtomicBool,
    }

    impl CleanupTable for CancelOnDelete<'_> {
        fn query_rows(&mut self, max: u32) -> Result<Vec<CleanupRow>, MsgStoreError> {
            self.inner.query_rows(max)
        }
        fn delete_messages(&mut self, ids: &[Vec<u8>]) -> Result<(), MsgStoreError> {
            self.cancel.store(true, Ordering::SeqCst);
            self.inner.delete_messages(ids)
        }
        fn seek_from_start(&mut self, offset: i32) -> Result<(), MsgStoreError> {
            self.inner.seek_from_start(offset)
        }
    }

    #[test]
    fn cancel_between_chunks_stops_after_current_chunk() {
        let cancel = AtomicBool::new(false);
        let mut table = CancelOnDelete {
            inner: MockTable::new((0..250).map(|i| row(i, Some(60))).collect()),
            cancel: &cancel,
        };
        let (stats, end) = run_cleanup_loop(&mut table, NOW, 30, &cancel, Duration::ZERO, &no_log);
        assert!(matches!(end, LoopEnd::Cancelled));
        assert_eq!(stats.deleted as usize, DELETE_CHUNK);
        assert_eq!(table.inner.rows.len(), 250 - DELETE_CHUNK);
    }

    #[test]
    fn zero_days_never_starts_a_worker() {
        let params = WorkerParams {
            folder_id: FolderId::new(
                spambayes_config::folder_id::StoreId::new("00"),
                spambayes_config::folder_id::EntryId::new("00"),
            ),
            days: 0,
            logger: None,
            notify_hwnd: 0,
        };
        assert!(!start_cleanup_worker(params));
        assert!(!CLEANUP_RUNNING.load(Ordering::SeqCst));
    }
}
