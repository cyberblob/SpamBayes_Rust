//! Folder event sink for monitoring watched folders.
//!
//! Implements a COM `IDispatch` sink that connects to Outlook's
//! `Items.ItemAdd` event on each configured watch folder. When a new
//! message arrives in a watched folder, the sink invokes the filter engine
//! to classify and move the message.
//!
//! This is the Rust equivalent of the Python `HamFolderItemsEvent` class
//! in `Outlook2000/addin.py`.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// Reentrancy guard and event queue for ItemAdd processing.
/// When COM pumps messages during handle_item_add (e.g., during a
/// dispatch_get_string call), new ItemAdd events can fire reentrantly.
/// Instead of dropping them, we queue them and process after the current
/// event finishes. This ensures no events are lost during multi-select
/// operations.
struct EventQueue {
    /// Whether we are currently inside handle_item_add processing.
    processing: bool,
    /// Queued events: (sink_ptr, mail_item_ptr) — mail_item has been AddRef'd.
    pending: std::collections::VecDeque<(*mut c_void, *mut c_void)>,
}

// SAFETY: EventQueue is only accessed from the COM STA thread.
unsafe impl Send for EventQueue {}
unsafe impl Sync for EventQueue {}

static EVENT_QUEUE: std::sync::LazyLock<Mutex<EventQueue>> =
    std::sync::LazyLock::new(|| Mutex::new(EventQueue {
        processing: false,
        pending: std::collections::VecDeque::new(),
    }));

/// Global verbosity level for folder_sink debug logging.
/// Updated from config.general.verbose when folder hooks are set up or config is reloaded.
/// 0 = no folder_sink logging, 1 = errors/important only, 2 = full verbose trace.
static FOLDER_SINK_VERBOSE: AtomicU32 = AtomicU32::new(0);

/// Set of message identifiers (Subject + SenderName hash) recently moved by
/// user action (train as ham/spam). Messages in this set are skipped by
/// `handle_item_add` to avoid re-filtering after a deliberate move.
/// The Python version uses a message database keyed by PR_SEARCH_KEY;
/// we use a simple in-memory set that's cleared periodically.
///
/// The value is `true` if moved as ham (Not Spam), `false` if moved as spam.
/// Only ham moves should skip re-filtering; spam moves that bounce back
/// need to be re-moved to the spam folder.
static RECENTLY_MOVED: std::sync::LazyLock<Mutex<std::collections::HashMap<String, bool>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Tracks messages recently moved by the filter engine (not user action).
/// Used for bounce-back detection on Exchange/Outlook.com/Hotmail stores
/// where we cannot persist the score to the message's UserProperties.
/// Key: message identity, Value: score percentage at time of filtering.
static RECENTLY_FILTERED: std::sync::LazyLock<Mutex<std::collections::HashMap<String, f64>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Queue of messages held pending sync completion.
///
/// When `timer_wait_for_sync` is enabled and `is_sync_complete()` returns
/// false, arriving messages are AddRef'd and stored here. Once sync
/// completes (or times out), `drain_sync_queue` processes them all.
///
/// Each entry is (sink_state, mail_item_ptr, folder_name, calendar_only).
/// The mail_item has been AddRef'd and must be Release'd after processing.
static SYNC_PENDING_QUEUE: std::sync::LazyLock<Mutex<Vec<SyncPendingItem>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

/// An item queued while waiting for sync to complete.
struct SyncPendingItem {
    /// Shared state for the folder hook.
    state: Arc<Mutex<FolderHookState>>,
    /// The MailItem IDispatch pointer (AddRef'd).
    mail_item: *mut c_void,
    /// Folder name for logging.
    folder_name: String,
    /// Whether this is a calendar-only hook.
    calendar_only: bool,
}

// SAFETY: SyncPendingItem holds COM pointers only accessed on the STA thread.
unsafe impl Send for SyncPendingItem {}
unsafe impl Sync for SyncPendingItem {}

/// Record that a message was moved by user action (to skip re-filtering).
/// `is_ham` = true means "Not Spam" (should stay in watch folder if it bounces back).
/// `is_ham` = false means "Spam" (should be re-moved to spam if it bounces back).
pub fn mark_as_user_moved(mail_item: *mut c_void, is_ham: bool) {
    unsafe {
        let key = get_message_identity(mail_item);
        if let Some(k) = key {
            if let Ok(mut map) = RECENTLY_MOVED.lock() {
                let _ = map.insert(k, is_ham);
            }
        }
    }
}

/// Check if a message was recently moved by user action as ham (Not Spam).
/// Returns true only for ham moves — these should be skipped.
/// Spam moves that bounce back are NOT skipped (they need re-moving).
fn was_user_moved_as_ham(mail_item: *mut c_void) -> bool {
    unsafe {
        let key = get_message_identity(mail_item);
        if let Some(k) = key {
            if let Ok(map) = RECENTLY_MOVED.lock() {
                return map.get(&k).copied() == Some(true);
            }
        }
    }
    false
}

/// Check if a message was recently moved by user action as spam (Spam button).
/// Returns true only for spam moves — these should be re-moved to spam folder
/// if Exchange bounces them back to the watch folder.
fn was_user_moved_as_spam(mail_item: *mut c_void) -> bool {
    unsafe {
        let key = get_message_identity(mail_item);
        if let Some(k) = key {
            if let Ok(map) = RECENTLY_MOVED.lock() {
                return map.get(&k).copied() == Some(false);
            }
        }
    }
    false
}

/// Remove a message from the recently-moved map (after it's been handled).
fn clear_user_moved(mail_item: *mut c_void) {
    unsafe {
        let key = get_message_identity(mail_item);
        if let Some(k) = key {
            if let Ok(mut map) = RECENTLY_MOVED.lock() {
                map.remove(&k);
            }
        }
    }
}

/// How long after a filter move an item reappearing in the watched folder
/// is treated as an Exchange bounce-back rather than a user recovery. Also
/// how long ItemAdd events in the spam folder are attributed to the filter.
const BOUNCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// When the filter last moved/copied each message (this session only).
static FILTER_MOVE_TIMES: std::sync::LazyLock<Mutex<std::collections::HashMap<String, std::time::Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Note that the filter is about to move/copy the message with this identity.
fn note_filter_move(key: &str) {
    if let Ok(mut map) = FILTER_MOVE_TIMES.lock() {
        let now = std::time::Instant::now();
        if map.len() > 512 {
            map.retain(|_, t| now.duration_since(*t) < BOUNCE_WINDOW * 10);
        }
        map.insert(key.to_string(), now);
    }
}

/// Time since the filter last moved/copied this message, if this session did.
fn filter_move_age(key: &str) -> Option<std::time::Duration> {
    FILTER_MOVE_TIMES
        .lock()
        .ok()
        .and_then(|m| m.get(key).map(std::time::Instant::elapsed))
}

/// Forget in-session filter-move tracking for a message the user has
/// deliberately put somewhere else.
fn forget_filter_move(key: &str) {
    if let Ok(mut m) = FILTER_MOVE_TIMES.lock() {
        m.remove(key);
    }
    if let Ok(mut m) = RECENTLY_FILTERED.lock() {
        m.remove(key);
    }
}

/// Read the message content used for training: MIME if available, else
/// transport headers plus body.
unsafe fn get_training_bytes(mail_item: *mut c_void) -> Option<Vec<u8>> {
    if let Some(bytes) = get_mime_content(mail_item) {
        if !bytes.is_empty() {
            return Some(bytes);
        }
    }
    let body = dispatch_get_string(mail_item, "Body").unwrap_or_default();
    let headers = get_transport_headers(mail_item).unwrap_or_default();
    if headers.is_empty() && body.is_empty() {
        return None;
    }
    let mut content = String::new();
    if headers.is_empty() {
        let subject = dispatch_get_string(mail_item, "Subject").unwrap_or_default();
        content.push_str(&format!("Subject: {subject}\r\n\r\n"));
    } else {
        content.push_str(&headers);
        content.push_str("\r\n\r\n");
    }
    content.push_str(&body);
    Some(content.into_bytes())
}

/// Recovery training: a message the filter earlier moved to the spam or
/// unsure folder (or that the user trained as spam) has turned up in a
/// watched folder again. Train it as ham.
///
/// Returns `true` if the message was trained and must not be filtered again.
unsafe fn try_recovery_training(
    sink: &FolderItemsSink,
    mail_item: *mut c_void,
    subject: &str,
    debug_path: &str,
) -> bool {
    let enabled = sink.state.lock().is_ok_and(|s| s.config.training.train_recovered_spam);
    if !enabled {
        return false;
    }
    // The Not Spam button has already trained and moved this message.
    if was_user_moved_as_ham(mail_item) {
        return false;
    }
    let Some(key) = get_message_identity(mail_item) else { return false };
    let Some(info) = crate::addin_core::incr_lookup(&key) else { return false };
    let filtered_away = matches!(
        info.classification,
        Some(Classification::Spam | Classification::Unsure)
    ) && info.original_folder.is_some();
    let trained_spam = info.trained_as == Some(true);
    if (!filtered_away && !trained_spam) || info.trained_as == Some(false) {
        return false;
    }
    // Shortly after our own move, a return is an Exchange bounce-back and
    // is handled by the bounce logic, not training.
    if filter_move_age(&key).is_some_and(|age| age < BOUNCE_WINDOW) {
        return false;
    }
    let Some(bytes) = get_training_bytes(mail_item) else { return false };
    match crate::addin_core::incr_train(&key, &bytes, subject, false) {
        Ok(()) => {
            forget_filter_move(&key);
            log_pipe(debug_path, &format!(
                "RECOVERY '{subject}' came back from spam/unsure; trained as ham and left in place"
            ));
            true
        }
        Err(e) => {
            log_pipe(debug_path, &format!(
                "RECOVERY training failed for '{subject}': {e}; message will be filtered normally"
            ));
            false
        }
    }
}

/// Manual-spam training: a message appeared in the spam folder. If the
/// filter didn't put it there, the user dragged it there; train as spam.
unsafe fn handle_spam_folder_add(sink: &FolderItemsSink, mail_item: *mut c_void) {
    let debug_path = debug_log_path();
    let enabled = sink.state.lock().is_ok_and(|s| s.config.training.train_manual_spam);
    // Items synced down while Outlook is still receiving are not user drags.
    if !enabled || !crate::sync_sink::is_sync_complete() {
        return;
    }
    let class = dispatch_get_string(mail_item, "MessageClass")
        .unwrap_or_default()
        .to_uppercase();
    if !class.starts_with("IPM.NOTE") {
        return;
    }
    let Some(key) = get_message_identity(mail_item) else { return };
    // Our own move (or bounce re-move) into the spam folder.
    if filter_move_age(&key).is_some_and(|age| age < BOUNCE_WINDOW) {
        return;
    }
    // The Spam button already trained this message.
    if was_user_moved_as_spam(mail_item) {
        return;
    }
    if let Some(info) = crate::addin_core::incr_lookup(&key) {
        if info.trained_as == Some(true) {
            return;
        }
        // Classified as spam and not since recovered: nothing new to learn.
        if info.classification == Some(Classification::Spam) && info.trained_as.is_none() {
            return;
        }
    }
    let subject = dispatch_get_string(mail_item, "Subject")
        .or_else(|| dispatch_get_string(mail_item, "ConversationTopic"))
        .unwrap_or_else(|| "<no subject>".to_string());
    let Some(bytes) = get_training_bytes(mail_item) else { return };
    match crate::addin_core::incr_train(&key, &bytes, &subject, true) {
        Ok(()) => log_pipe(&debug_path, &format!(
            "MANUAL SPAM '{subject}' was moved to the spam folder; trained as spam"
        )),
        Err(e) => log_pipe(&debug_path, &format!(
            "MANUAL SPAM training skipped for '{subject}': {e}"
        )),
    }
}

/// Record that a message was moved by the filter engine (for bounce-back detection
/// on Exchange stores that don't support persisting scores to UserProperties).
fn mark_as_filter_moved(mail_item: *mut c_void, score_pct: f64) {
    unsafe {
        let key = get_message_identity(mail_item);
        if let Some(k) = key {
            if let Ok(mut map) = RECENTLY_FILTERED.lock() {
                let _ = map.insert(k, score_pct);
            }
        }
    }
}

/// Check if a message was recently moved by the filter engine.
/// Returns the score if found, None otherwise.
fn get_filter_moved_score(mail_item: *mut c_void) -> Option<f64> {
    unsafe {
        let key = get_message_identity(mail_item);
        if let Some(k) = key {
            if let Ok(map) = RECENTLY_FILTERED.lock() {
                return map.get(&k).copied();
            }
        }
    }
    None
}

/// Get a stable identity for a message that survives moves.
/// Uses InternetMessageId (Message-ID header) which is unique and immutable.
/// Falls back to Subject + SenderName + ConversationIndex as a composite key.
/// ConversationIndex contains a timestamp + GUID that is unique per message,
/// unlike Subject + SenderName alone which collides for bulk spam.
unsafe fn get_message_identity(mail_item: *mut c_void) -> Option<String> {
    // Try PR_INTERNET_MESSAGE_ID first (most reliable, doesn't change on move)
    if let Some(msg_id) = dispatch_get_string(mail_item, "InternetMessageId") {
        if !msg_id.is_empty() {
            return Some(msg_id);
        }
    }
    // Fallback: composite key including ConversationIndex for uniqueness.
    // ConversationIndex is a hex string with an embedded timestamp + GUID,
    // making it unique even when Subject and SenderName are identical.
    let subject = dispatch_get_string(mail_item, "Subject").unwrap_or_default();
    let sender = dispatch_get_string(mail_item, "SenderName").unwrap_or_default();
    let conv_index = dispatch_get_string(mail_item, "ConversationIndex").unwrap_or_default();
    if subject.is_empty() && sender.is_empty() && conv_index.is_empty() {
        return None;
    }
    Some(format!("{subject}|{sender}|{conv_index}"))
}

use windows::core::{GUID, HRESULT, PCWSTR};

use crate::com_invoke::{dispatch_get, dispatch_get_string, VariantArg};
use crate::filter::{FilterEngine};
use crate::notification::NotificationManager;

use spambayes_config::{AppConfig, CalendarSpamAction, FolderId, GeneralConfig};
use spambayes_core::Classification;

// ─── Constants ───────────────────────────────────────────────────────────────

/// IID for `ItemsEvents` dispatch source interface.
/// {00063077-0000-0000-C000-000000000046}
const IID_ITEMS_EVENTS: GUID = GUID::from_u128(
    0x00063077_0000_0000_C000_000000000046,
);

/// DISPID for ItemAdd event in Outlook's Items collection.
const DISPID_ITEM_ADD: i32 = 0xF001;

/// IID for IConnectionPointContainer: {B196B284-BAB4-101A-B69C-00AA00341D07}
const IID_ICONNECTION_POINT_CONTAINER: GUID = GUID::from_u128(
    0xB196B284_BAB4_101A_B69C_00AA00341D07,
);

/// IID for IUnknown
const IID_IUNKNOWN: GUID = GUID::from_u128(
    0x00000000_0000_0000_C000_000000000046,
);

/// IID for IDispatch
const IID_IDISPATCH: GUID = GUID::from_u128(
    0x00020400_0000_0000_C000_000000000046,
);

// ─── VARIANT / DISPPARAMS (duplicated from com_invoke for self-containment) ──

/// Size of the VARIANT value union: 16 bytes on x64, 8 bytes on x86.
/// The total VARIANT must be 24 bytes on x64 and 16 on x86; an oversized
/// struct breaks `rgvarg` array indexing (arg 2+ is read at the wrong offset),
/// which made two-argument calls such as GetFolderFromID fail on 32-bit Outlook.
const VARIANT_DATA_SIZE: usize = if cfg!(target_pointer_width = "64") { 16 } else { 8 };
const _: () = assert!(
    std::mem::size_of::<Variant>() == if cfg!(target_pointer_width = "64") { 24 } else { 16 }
);

#[repr(C)]
#[derive(Clone)]
struct Variant {
    vt: u16,
    _reserved1: u16,
    _reserved2: u16,
    _reserved3: u16,
    data: [u8; VARIANT_DATA_SIZE],
}

impl Default for Variant {
    fn default() -> Self {
        Self {
            vt: 0,
            _reserved1: 0,
            _reserved2: 0,
            _reserved3: 0,
            data: [0u8; VARIANT_DATA_SIZE],
        }
    }
}

#[repr(C)]
struct DispParams {
    rgvarg: *mut Variant,
    rgdispid_named_args: *mut i32,
    c_args: u32,
    c_named_args: u32,
}

const VT_DISPATCH: u16 = 9;

// ─── IDispatch VTable (for sink) ─────────────────────────────────────────────

#[repr(C)]
struct IDispatchVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_type_info_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    get_type_info: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> HRESULT,
    get_ids_of_names: unsafe extern "system" fn(*mut c_void, *const GUID, *mut PCWSTR, u32, u32, *mut i32) -> HRESULT,
    invoke: unsafe extern "system" fn(*mut c_void, i32, *const GUID, u32, u16, *mut DispParams, *mut Variant, *mut c_void, *mut u32) -> HRESULT,
}

// ─── Connection Point VTables ────────────────────────────────────────────────

#[repr(C)]
struct IConnectionPointContainerVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    enum_connection_points: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    find_connection_point: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IConnectionPointVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_connection_interface: unsafe extern "system" fn(*mut c_void, *mut GUID) -> HRESULT,
    get_connection_point_container: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    advise: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> HRESULT,
    unadvise: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    enum_connections: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

// ─── Shared State for Folder Hooks ───────────────────────────────────────────

/// Shared state accessible by all folder event sinks.
///
/// This is stored in an `Arc<Mutex<_>>` and passed to each `FolderItemsSink`.
/// When an `ItemAdd` event fires, the sink locks this state to access the
/// filter engine, config, and notification manager.
pub struct FolderHookState {
    /// The filter engine for scoring messages.
    pub filter_engine: Arc<Mutex<FilterEngine>>,
    /// Application configuration.
    pub config: AppConfig,
    /// Notification manager for sounds/popups.
    pub notification_mgr: Arc<Mutex<NotificationManager>>,
    /// Logger for debug output.
    pub logger: Option<Arc<crate::logger::Logger>>,
    /// Statistics manager for tracking classification counts.
    pub statistics: Option<crate::statistics::StatisticsManager>,
}

// ─── FolderHook ──────────────────────────────────────────────────────────────

/// Represents one active folder hook (an advise connection on a folder's Items).
pub struct FolderHook {
    /// The Items IDispatch pointer we're sinking events on.
    items_ptr: *mut c_void,
    /// The connection point pointer (needed for Unadvise).
    connection_point: *mut c_void,
    /// The advise cookie returned by IConnectionPoint::Advise.
    cookie: u32,
    /// The folder name (for logging).
    pub folder_name: String,
    /// If true, this hook only processes calendar items (no startup scan).
    pub calendar_only: bool,
    /// If true, this hook watches the spam folder for manual-spam training
    /// (no startup scan, no filtering).
    pub spam_watch: bool,
}

// SAFETY: FolderHook is only accessed from the COM STA thread.
unsafe impl Send for FolderHook {}

impl FolderHook {
    /// Disconnect the event sink and release COM references.
    pub fn disconnect(&mut self) {
        unsafe {
            if !self.connection_point.is_null() {
                let vtbl = *(self.connection_point as *const *const IConnectionPointVtbl);
                let _ = ((*vtbl).unadvise)(self.connection_point, self.cookie);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute((*vtbl).release);
                release(self.connection_point);
                self.connection_point = ptr::null_mut();
            }
            if !self.items_ptr.is_null() {
                // Release the Items collection
                let vtbl = *(self.items_ptr as *const *const [usize; 3]);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute((*vtbl)[2]);
                release(self.items_ptr);
                self.items_ptr = ptr::null_mut();
            }
        }
    }
}

impl Drop for FolderHook {
    fn drop(&mut self) {
        self.disconnect();
    }
}

// ─── FolderItemsSink ─────────────────────────────────────────────────────────

/// COM event sink for Outlook Items.ItemAdd events.
///
/// When Outlook fires ItemAdd (DISPID 0xF001) on a watched folder's Items
/// collection, this sink's Invoke method is called with the new MailItem as
/// a DISPATCH argument. We then extract the message body, score it, and
/// perform the configured filter action.
#[repr(C)]
struct FolderItemsSink {
    vtbl: *const IDispatchVtbl,
    ref_count: AtomicU32,
    /// Shared state for accessing filter engine, config, etc.
    state: Arc<Mutex<FolderHookState>>,
    /// Name of the folder being watched (for logging).
    folder_name: String,
    /// If true, only process calendar items (skip regular mail).
    /// Used for the Inbox hook that exists solely for calendar filtering.
    calendar_only: bool,
    /// If true, this sink watches the spam folder and only reacts to
    /// messages the user moved there (manual-spam incremental training).
    spam_watch: bool,
}

// SAFETY: FolderItemsSink is allocated on the heap and accessed via COM
// pointers on the STA thread.
unsafe impl Send for FolderItemsSink {}
unsafe impl Sync for FolderItemsSink {}

static FOLDER_SINK_VTBL: IDispatchVtbl = IDispatchVtbl {
    query_interface: folder_sink_qi,
    add_ref: folder_sink_add_ref,
    release: folder_sink_release,
    get_type_info_count: folder_sink_get_type_info_count,
    get_type_info: folder_sink_get_type_info,
    get_ids_of_names: folder_sink_get_ids_of_names,
    invoke: folder_sink_invoke,
};

// ─── IUnknown / IDispatch implementation for FolderItemsSink ─────────────────

unsafe extern "system" fn folder_sink_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return HRESULT(0x80004003_u32 as i32); // E_POINTER
    }
    let iid = &*riid;
    if *iid == IID_IUNKNOWN || *iid == IID_IDISPATCH || *iid == IID_ITEMS_EVENTS {
        *ppv = this;
        folder_sink_add_ref(this);
        HRESULT(0)
    } else {
        *ppv = ptr::null_mut();
        HRESULT(0x80004002_u32 as i32) // E_NOINTERFACE
    }
}

unsafe extern "system" fn folder_sink_add_ref(this: *mut c_void) -> u32 {
    let sink = &*(this as *const FolderItemsSink);
    sink.ref_count.fetch_add(1, Ordering::SeqCst) + 1
}

unsafe extern "system" fn folder_sink_release(this: *mut c_void) -> u32 {
    let sink = &*(this as *const FolderItemsSink);
    let prev = sink.ref_count.fetch_sub(1, Ordering::SeqCst);
    let new_count = prev - 1;
    if new_count == 0 {
        let _ = Box::from_raw(this.cast::<FolderItemsSink>());
    }
    new_count
}

unsafe extern "system" fn folder_sink_get_type_info_count(
    _this: *mut c_void,
    pctinfo: *mut u32,
) -> HRESULT {
    if !pctinfo.is_null() {
        *pctinfo = 0;
    }
    HRESULT(0)
}

unsafe extern "system" fn folder_sink_get_type_info(
    _this: *mut c_void, _: u32, _: u32, _: *mut *mut c_void,
) -> HRESULT {
    HRESULT(0x80004001_u32 as i32) // E_NOTIMPL
}

unsafe extern "system" fn folder_sink_get_ids_of_names(
    _this: *mut c_void, _: *const GUID, _: *mut PCWSTR, _: u32, _: u32, _: *mut i32,
) -> HRESULT {
    HRESULT(0x80020006_u32 as i32) // DISP_E_UNKNOWNNAME
}

/// The main event handler. Outlook calls this when ItemAdd fires.
///
/// For ItemAdd (DISPID 0xF001), the first argument in rgvarg is the
/// IDispatch pointer to the new MailItem.
unsafe extern "system" fn folder_sink_invoke(
    this: *mut c_void,
    disp_id: i32,
    _riid: *const GUID,
    _lcid: u32,
    _flags: u16,
    params: *mut DispParams,
    _result: *mut Variant,
    _excep: *mut c_void,
    _arg_err: *mut u32,
) -> HRESULT {
    let debug_path = debug_log_path();

    if disp_id != DISPID_ITEM_ADD {
        log_debug(&debug_path, &format!(
            "[folder_sink_invoke] Non-ItemAdd event received: DISPID=0x{disp_id:X}"
        ));
        return HRESULT(0); // S_OK — ignore other events
    }

    log_debug(&debug_path, "[folder_sink_invoke] ItemAdd event received");

    let sink = &*(this as *const FolderItemsSink);

    // Extract the MailItem IDispatch pointer from the event arguments.
    // ItemAdd passes one argument: the new Item (VT_DISPATCH).
    if params.is_null() {
        log_debug(&debug_path, "[folder_sink_invoke] params is NULL, ignoring");
        return HRESULT(0);
    }
    let dp = &*params;
    if dp.c_args == 0 || dp.rgvarg.is_null() {
        log_debug(&debug_path, &format!(
            "[folder_sink_invoke] No args: c_args={}, rgvarg_null={}",
            dp.c_args, dp.rgvarg.is_null()
        ));
        return HRESULT(0);
    }

    let arg = &*dp.rgvarg;
    if arg.vt != VT_DISPATCH {
        log_debug(&debug_path, &format!(
            "[folder_sink_invoke] Arg is not VT_DISPATCH: vt={}", arg.vt
        ));
        return HRESULT(0);
    }

    let mail_item = *(arg.data.as_ptr().cast::<*mut c_void>());
    if mail_item.is_null() {
        log_debug(&debug_path, "[folder_sink_invoke] mail_item pointer is NULL");
        return HRESULT(0);
    }

    // Event queue: if we're already inside handle_item_add (reentrant call via
    // STA message pump), queue this event for later processing instead of
    // dropping it. This ensures multi-select operations don't lose events.
    {
        let mut queue = if let Ok(q) = EVENT_QUEUE.lock() { q } else {
            log_debug(&debug_path, "[folder_sink_invoke] EVENT_QUEUE lock poisoned, processing directly");
            handle_item_add(sink, mail_item);
            return HRESULT(0);
        };

        if queue.processing {
            // Already inside handle_item_add — queue this event.
            // AddRef the mail_item so it stays alive until we process it.
            addref_dispatch(mail_item);
            queue.pending.push_back((this, mail_item));
            log_debug(&debug_path, &format!(
                "[folder_sink_invoke] Queued event (queue size: {})", queue.pending.len()
            ));
            return HRESULT(0);
        }

        // Mark as processing — we'll handle this event now.
        queue.processing = true;
    }

    log_debug(&debug_path, "[folder_sink_invoke] Dispatching to handle_item_add");

    // Process the current item.
    handle_item_add(sink, mail_item);

    // Drain the queue: process any events that arrived while we were busy.
    loop {
        let next = {
            let mut queue = match EVENT_QUEUE.lock() {
                Ok(q) => q,
                Err(_) => break,
            };
            queue.pending.pop_front()
        };

        match next {
            Some((queued_sink_ptr, queued_mail_item)) => {
                log_debug(&debug_path, "[folder_sink_invoke] Processing queued event");
                let queued_sink = &*(queued_sink_ptr as *const FolderItemsSink);
                handle_item_add(queued_sink, queued_mail_item);
                // Release the AddRef we took when queuing.
                release_dispatch(queued_mail_item);
            }
            None => break,
        }
    }

    // Clear the processing flag.
    if let Ok(mut queue) = EVENT_QUEUE.lock() {
        queue.processing = false;
    }

    HRESULT(0) // S_OK
}

// ─── Message Processing ──────────────────────────────────────────────────────

/// Handle a new item arriving in a watched folder.
///
/// Extracts the message body/headers from the Outlook MailItem, scores it
/// with the filter engine, and performs the configured action (move/copy).
unsafe fn handle_item_add(sink: &FolderItemsSink, mail_item: *mut c_void) {
    let debug_path = debug_log_path();

    // The spam-folder hook is only for manual-spam training, never filtering.
    if sink.spam_watch {
        handle_spam_folder_add(sink, mail_item);
        return;
    }
    // New mail in a watched folder means Outlook is still delivering:
    // restart the startup-scan settle wait, if one is running.
    if !sink.calendar_only {
        crate::addin_core::note_settle_activity(&sink.folder_name);
    }

    // ── Sync suppression gate ───────────────────────────────────────────────
    // When timer_wait_for_sync is enabled and sync hasn't completed yet,
    // queue the message for later processing instead of filtering now.
    if !crate::sync_sink::is_sync_complete() {
        let wait_for_sync = match sink.state.lock() {
            Ok(s) => s.config.filter.timer_wait_for_sync,
            Err(_) => false,
        };
        if wait_for_sync {
            // AddRef the mail_item so it stays alive while queued.
            addref_dispatch(mail_item);
            if let Ok(mut queue) = SYNC_PENDING_QUEUE.lock() {
                queue.push(SyncPendingItem {
                    state: Arc::clone(&sink.state),
                    mail_item,
                    folder_name: sink.folder_name.clone(),
                    calendar_only: sink.calendar_only,
                });
                log_debug_important(&debug_path, &format!(
                    "Sync not complete, queueing message (queue size: {})",
                    queue.len()
                ));
                log_pipe(&debug_path, &format!(
                    "DEFER message in '{}' held until send/receive sync completes (queue size: {})",
                    sink.folder_name, queue.len()
                ));
            }
            // New mail is still arriving: restart the quiet-period timer.
            crate::addin_core::note_sync_activity();
            return;
        }
    }

    // Get message properties for logging
    let raw_subject = dispatch_get_string(mail_item, "Subject");
    let raw_conv_topic = dispatch_get_string(mail_item, "ConversationTopic");
    let subject = raw_subject.clone()
        .or_else(|| raw_conv_topic.clone())
        .unwrap_or_else(|| "<no subject>".to_string());
    let sender = dispatch_get_string(mail_item, "SenderName")
        .or_else(|| dispatch_get_string(mail_item, "Organizer"))
        .unwrap_or_else(|| "<unknown>".to_string());
    let msg_class = dispatch_get_string(mail_item, "MessageClass")
        .unwrap_or_else(|| "IPM.Note".to_string());
    // Result text for the single verbosity-0 OUTCOME line; None = nothing was done.
    let mut outcome: Option<&str> = None;

    log_debug(&debug_path, &format!(
        "  [DEBUG] raw Subject={raw_subject:?}, ConversationTopic={raw_conv_topic:?}, resolved='{subject}'"
    ));

    // If this sink is calendar-only (Inbox hook), skip non-calendar items immediately
    if sink.calendar_only {
        let upper = msg_class.to_uppercase();
        if !upper.starts_with("IPM.SCHEDULE.MEETING")
            && !upper.starts_with("IPM.SCHEDULE.CANCELED")
            && !upper.starts_with("IPM.APPOINTMENT")
        {
            // Not a calendar item — ignore silently (don't filter regular Inbox mail)
            return;
        }
        log_debug(&debug_path, &format!(
            "========== ItemAdd FIRED in '{}' (calendar-only hook) ==========", sink.folder_name
        ));
    }

    log_pipe(&debug_path, &format!(
        "PICKUP folder='{}' class={} sender='{}' subject='{}'",
        sink.folder_name, msg_class, sender, subject
    ));
    log_debug(&debug_path, &format!(
        "========== ItemAdd FIRED in '{}' ==========", sink.folder_name
    ));
    log_debug(&debug_path, &format!("  Subject: {subject}"));
    log_debug(&debug_path, &format!("  Sender: {sender}"));
    log_debug(&debug_path, &format!("  MessageClass: {msg_class}"));

    // ── Message class gate ──────────────────────────────────────────────────
    // Only IPM.Note.* and IPM.Anti-Virus.* are regular mail. Anything else
    // (calendar invites, delivery receipts, posts, etc.) needs special handling.
    let upper_class = msg_class.to_uppercase();

    log_debug(&debug_path, &format!("  MessageClass (raw): '{msg_class}'"));
    log_debug(&debug_path, &format!("  MessageClass (upper): '{upper_class}'"));

    let is_calendar_item = upper_class.starts_with("IPM.SCHEDULE.MEETING")
        || upper_class.starts_with("IPM.SCHEDULE.CANCELED")
        || upper_class.starts_with("IPM.APPOINTMENT");

    log_debug(&debug_path, &format!("  is_calendar_item: {is_calendar_item}"));
    log_debug(&debug_path, &format!(
        "  starts_with IPM.SCHEDULE.MEETING: {}",
        upper_class.starts_with("IPM.SCHEDULE.MEETING")
    ));
    log_debug(&debug_path, &format!(
        "  starts_with IPM.SCHEDULE.CANCELED: {}",
        upper_class.starts_with("IPM.SCHEDULE.CANCELED")
    ));
    log_debug(&debug_path, &format!(
        "  starts_with IPM.APPOINTMENT: {}",
        upper_class.starts_with("IPM.APPOINTMENT")
    ));
    log_debug(&debug_path, &format!(
        "  starts_with IPM.NOTE: {}",
        upper_class.starts_with("IPM.NOTE")
    ));

    if is_calendar_item {
        log_debug(&debug_path, "  >> CALENDAR PATH: entering calendar handling");
        // Re-read the CalendarConfig from the INI file on disk, because the
        // in-memory config may be stale (the manager subprocess writes config
        // changes to disk but the COM addin doesn't reload automatically).
        let calendar_config = {
            let data_dir = {
                let local_app_data = std::env::var("LOCALAPPDATA").unwrap_or_default();
                std::path::PathBuf::from(local_app_data).join("SpamBayes")
            };

            // Determine profile name from the state's config (general.data_directory
            // is empty when using the default profile name)
            let profile_name = {
                let state = if let Ok(s) = sink.state.lock() { s } else {
                    log_debug_important(&debug_path, "ERROR: FolderHookState lock poisoned");
                    return;
                };
                // Use the profile name from the config chain or default
                if state.config.general.data_directory.is_empty() {
                    "default".to_string()
                } else {
                    state.config.general.data_directory.clone()
                }
            };

            log_debug(&debug_path, &format!(
                "  Reloading CalendarConfig from disk: dir={}, profile={}",
                data_dir.display(), profile_name
            ));

            match spambayes_config::AppConfig::load(&data_dir, &profile_name) {
                Ok(fresh_config) => {
                    log_debug(&debug_path, &format!(
                        "  Fresh CalendarConfig from disk: enabled={}, action={:?}",
                        fresh_config.calendar.calendar_filtering_enabled,
                        fresh_config.calendar.calendar_spam_action
                    ));
                    fresh_config.calendar
                }
                Err(e) => {
                    log_debug(&debug_path, &format!(
                        "  Failed to reload config from disk: {e:?}, falling back to in-memory"
                    ));
                    // Fall back to in-memory config
                    let state = if let Ok(s) = sink.state.lock() { s } else {
                        log_debug_important(&debug_path, "ERROR: FolderHookState lock poisoned");
                        return;
                    };
                    state.config.calendar.clone()
                }
            }
        };

        log_debug(&debug_path, &format!(
            "  CalendarConfig: enabled={}, action={:?}",
            calendar_config.calendar_filtering_enabled,
            calendar_config.calendar_spam_action
        ));

        if !calendar_config.calendar_filtering_enabled {
            log_debug(&debug_path, "  Calendar item detected but calendar filtering is DISABLED, skipping");
            return;
        }

        log_debug(&debug_path, &format!(
            "  Calendar item detected, calendar filtering ENABLED (action: {:?})",
            calendar_config.calendar_spam_action
        ));
        // Calendar filtering is enabled — fall through to classify the item
        // and apply the calendar-specific action below.
    } else if !upper_class.starts_with("IPM.NOTE") && !upper_class.starts_with("IPM.ANTI-VIRUS") {
        // Non-mail, non-calendar item (e.g. delivery receipt, post, task)
        log_debug(&debug_path, &format!(
            "  >> NON-MAIL PATH: message class '{msg_class}' not recognized, skipping"
        ));
        log_pipe(&debug_path, &format!(
            "SKIP message class '{msg_class}' is not IPM.Note/IPM.Anti-Virus (not filtered)"
        ));
        return;
    } else {
        log_debug(&debug_path, "  >> MAIL PATH: proceeding with normal mail filtering");
    }

    // Lock shared state — extract what we need quickly, then release
    let (filter_enabled, save_spam_info, general_config, filter_config) = {
        let state = if let Ok(s) = sink.state.lock() { s } else {
            log_debug_important(&debug_path, "ERROR: FolderHookState lock poisoned");
            return;
        };
        (
            state.config.filter.enabled,
            state.config.filter.save_spam_info,
            state.config.general.clone(),
            state.config.filter.clone(),
        )
    };

    // Check if filtering is enabled
    if !filter_enabled {
        log_debug_important(&debug_path, "Filter disabled, ignoring message");
        log_pipe(&debug_path, "SKIP filtering is disabled in config");
        return;
    }

    // Incremental training: a message recovered from spam/unsure is ham.
    if !is_calendar_item && try_recovery_training(sink, mail_item, &subject, &debug_path) {
        return;
    }

    // Skip messages that have already been scored/trained.
    // When the user clicks "Not Spam" and the message is moved back to the
    // watch folder, ItemAdd fires again. The message already has a score
    // property set from its original classification, so we skip it to avoid
    // duplicates or re-filtering trained messages.
    //
    // However, if the message was previously classified as spam/unsure but
    // ended up back in the watch folder (Exchange server-side rules undid
    // our move), we need to re-move it to the correct SpamBayes folder.
    // If use_cached_scores is false (like Python), always re-score.
    if check_has_score(mail_item, &general_config.field_score_name) && filter_config.use_cached_scores {
        // Check if this was a user-initiated ham move (Not Spam button)
        if was_user_moved_as_ham(mail_item) {
            log_debug(&debug_path, "  Message already scored AND was user-moved as ham, skipping");
            log_pipe(&debug_path, "SKIP already scored and user-moved as ham (Not Spam)");
            clear_user_moved(mail_item);
            return;
        }

        let existing_score = get_score_value(mail_item, &general_config.field_score_name);
        if let Some(score) = existing_score {
            if score >= filter_config.spam_threshold {
                // Was spam — re-move to spam folder
                log_debug(&debug_path, &format!(
                    "  Bounce-back detected: score {score:.1}% (spam), re-moving to spam folder"
                ));
                log_pipe(&debug_path, &format!(
                    "CACHED message already has stored score {score:.1}% (spam); re-moving to spam folder WITHOUT re-scoring (use_cached_scores=true)"
                ));
                if let Some(dest) = &filter_config.spam_folder_id {
                    if filter_config.clear_exchange_scl {
                        clear_scl_on_item(mail_item, &debug_path);
                    }
                    // Set cleanup timestamp via PropertyAccessor (Exchange-compatible)
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    set_cleanup_timestamp_via_property_accessor(mail_item, now_secs, &debug_path);
                    move_item_to_folder(mail_item, dest, &debug_path);
                }
                return;
            } else if score >= filter_config.unsure_threshold {
                // Was unsure — re-move to unsure folder
                log_debug(&debug_path, &format!(
                    "  Bounce-back detected: score {score:.1}% (unsure), re-moving to unsure folder"
                ));
                log_pipe(&debug_path, &format!(
                    "CACHED message already has stored score {score:.1}% (unsure); re-moving to unsure folder WITHOUT re-scoring (use_cached_scores=true)"
                ));
                if let Some(dest) = &filter_config.unsure_folder_id {
                    if filter_config.clear_exchange_scl {
                        clear_scl_on_item(mail_item, &debug_path);
                    }
                    move_item_to_folder(mail_item, dest, &debug_path);
                }
                return;
            }
        }

        // Score is ham or couldn't read score — just skip
        log_debug(&debug_path, &format!(
            "  Message already has score field '{}', classified as ham — skipping",
            general_config.field_score_name
        ));
        log_pipe(&debug_path, &format!(
            "SKIP message already has score field '{}' below the unsure threshold (or unreadable); NOT re-scored because use_cached_scores=true",
            general_config.field_score_name
        ));
        return;
    }

    // Skip messages that were just moved by user as ham (Not Spam button).
    if was_user_moved_as_ham(mail_item) {
        log_debug(&debug_path, "  Message was recently moved by user as ham, skipping");
        log_pipe(&debug_path, "SKIP message was recently moved by the user as ham (Not Spam)");
        clear_user_moved(mail_item);
        return;
    }

    // Handle spam moves that bounced back from Exchange.
    // When use_cached_scores is false, the score-based bounce detection above
    // is skipped. This explicit check catches user-initiated spam moves that
    // Exchange bounced back to the watch folder and re-moves them to spam.
    if was_user_moved_as_spam(mail_item) {
        log_debug(&debug_path, "  User-moved spam bounced back from Exchange, re-moving to spam folder");
        log_pipe(&debug_path, "BOUNCE user-moved spam came back from Exchange; re-moving to spam folder");
        let spam_dest = filter_config.spam_folder_id.clone();
        if let Some(dest) = &spam_dest {
            if filter_config.clear_exchange_scl {
                clear_scl_on_item(mail_item, &debug_path);
            }
            // Set cleanup timestamp via PropertyAccessor (Exchange-compatible)
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            set_cleanup_timestamp_via_property_accessor(mail_item, now_secs, &debug_path);
            move_item_to_folder(mail_item, dest, &debug_path);
        } else {
            log_debug(&debug_path, "  No spam folder configured, cannot re-move");
        }
        clear_user_moved(mail_item);
        return;
    }

    // Bounce-back detection for Exchange/Outlook.com/Hotmail stores where
    // the score couldn't be persisted to UserProperties. If we recently
    // filter-moved this message, use the in-memory score to re-move it.
    if let Some(score) = get_filter_moved_score(mail_item) {
        if score >= filter_config.spam_threshold {
            log_debug(&debug_path, &format!(
                "  Bounce-back detected (in-memory): score {score:.1}% (spam), re-moving to spam folder"
            ));
            log_pipe(&debug_path, &format!(
                "BOUNCE message we moved earlier (score {score:.1}%, spam) returned to the watched folder; re-moving to spam folder"
            ));
            if let Some(dest) = &filter_config.spam_folder_id {
                if filter_config.clear_exchange_scl {
                    clear_scl_on_item(mail_item, &debug_path);
                }
                // Set cleanup timestamp via PropertyAccessor (Exchange-compatible)
                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                set_cleanup_timestamp_via_property_accessor(mail_item, now_secs, &debug_path);
                move_item_to_folder(mail_item, dest, &debug_path);
            }
            return;
        } else if score >= filter_config.unsure_threshold {
            log_debug(&debug_path, &format!(
                "  Bounce-back detected (in-memory): score {score:.1}% (unsure), re-moving to unsure folder"
            ));
            log_pipe(&debug_path, &format!(
                "BOUNCE message we moved earlier (score {score:.1}%, unsure) returned to the watched folder; re-moving to unsure folder"
            ));
            if let Some(dest) = &filter_config.unsure_folder_id {
                if filter_config.clear_exchange_scl {
                    clear_scl_on_item(mail_item, &debug_path);
                }
                move_item_to_folder(mail_item, dest, &debug_path);
            }
            return;
        }
        // Score was ham — message should stay in watch folder
        log_debug(&debug_path, "  Previously filtered as ham (in-memory), skipping");
        log_pipe(&debug_path, &format!(
            "SKIP this message was already scored {score:.1}% (ham) earlier this session; not re-scored"
        ));
        return;
    }

    // Get the raw message content via MailItem MIME content.
    // Use PropertyAccessor to get the PR_TRANSPORT_MESSAGE_HEADERS + Body,
    // or use the MIME content property.
    let mime_content = get_mime_content(mail_item);
    let message_bytes = match mime_content {
        Some(bytes) if !bytes.is_empty() => {
            log_debug(&debug_path, &format!(
                "  Content source: MIME ({} bytes)", bytes.len()
            ));
            bytes
        }
        _ => {
            // Fallback: construct pseudo-message from Subject + Body
            let body = dispatch_get_string(mail_item, "Body")
                .unwrap_or_default();
            let headers = get_transport_headers(mail_item)
                .unwrap_or_default();
            if headers.is_empty() && body.is_empty() {
                log_debug(&debug_path, "  No content available, skipping");
                log_pipe(&debug_path, "SKIP no MIME content, headers or body could be read from the item");
                return;
            }
            let mut content = String::new();
            if headers.is_empty() {
                content.push_str(&format!("Subject: {subject}\r\n\r\n"));
                log_debug(&debug_path, &format!(
                    "  Content source: Subject + Body ({} bytes)", body.len()
                ));
            } else {
                content.push_str(&headers);
                content.push_str("\r\n\r\n");
                log_debug(&debug_path, &format!(
                    "  Content source: Headers ({} bytes) + Body ({} bytes)",
                    headers.len(), body.len()
                ));
            }
            content.push_str(&body);
            content.into_bytes()
        }
    };

    // Lock filter engine (briefly) to classify
    let result = {
        let state = if let Ok(s) = sink.state.lock() { s } else {
            log_debug_important(&debug_path, "ERROR: FolderHookState lock poisoned");
            return;
        };
        let filter_engine = if let Ok(fe) = state.filter_engine.lock() { fe } else {
            log_debug_important(&debug_path, "ERROR: FilterEngine lock poisoned");
            return;
        };
        // Log classifier state for debugging score discrepancies
        {
            if let Ok(c) = filter_engine.classifier().lock() {
                log_debug(&debug_path, &format!(
                    "  Classifier state: nham={}, nspam={}, word_info_size={}",
                    c.nham(), c.nspam(), c.word_info().len()
                ));
            }
        }
        match filter_engine.classify_raw(&message_bytes) {
            Ok(r) => r,
            Err(e) => {
                log_debug_important(&debug_path, &format!("Classify error: {e:?}"));
                log_pipe(&debug_path, &format!("CLASSIFY FAILED {e:?}; message left in place"));
                return;
            }
        }
    };

    let classification_name = match result.classification {
        Classification::Spam => "Spam",
        Classification::Unsure => "Unsure",
        Classification::Ham => "Ham",
    };

    log_debug(&debug_path, &format!(
        "  *** CLASSIFICATION: {classification_name} ***"
    ));
    log_debug(&debug_path, &format!(
        "  Score: {:.2}%", result.score_pct
    ));
    log_debug(&debug_path, &format!(
        "  Spam threshold: {:.2}%, Unsure threshold: {:.2}%",
        filter_config.spam_threshold, filter_config.unsure_threshold
    ));
    log_pipe(&debug_path, &format!(
        "CLASSIFY {} score={:.2}% (spam>={:.1}, unsure>={:.1}, {} bytes scored)",
        classification_name, result.score_pct,
        filter_config.spam_threshold, filter_config.unsure_threshold,
        message_bytes.len()
    ));

    // Record the classification in the statistics manager and persist immediately.
    // Messages arrive at low frequency so per-message saves have negligible overhead.
    if let Ok(state) = sink.state.lock() {
        if let Some(stats) = &state.statistics {
            stats.on_classified(result.classification);
            stats.save();
        }
    }

    // Detect whether the source store is Exchange/Outlook.com/Hotmail.
    // These online stores don't support saving custom properties back, and
    // modifying a message in the Exchange "Junk Email" folder can trigger
    // server-side re-evaluation that bounces it back.
    let is_online_store = is_exchange_or_online_store(mail_item);
    let should_save_score = save_spam_info && !is_online_store;

    if is_online_store && save_spam_info {
        log_debug(&debug_path, "  Skipping score save: Exchange/Outlook.com/Hotmail store detected");
    }

    // Determine action based on classification (using local config copy)
    // For calendar items with calendar filtering enabled, use the calendar-specific
    // action instead of the normal filter action.
    if is_calendar_item {
        // Calendar-specific handling — re-read from disk (same logic as above)
        let calendar_config = {
            let data_dir = {
                let local_app_data = std::env::var("LOCALAPPDATA").unwrap_or_default();
                std::path::PathBuf::from(local_app_data).join("SpamBayes")
            };
            let profile_name = {
                let state = match sink.state.lock() {
                    Ok(s) => s,
                    Err(_) => { return; }
                };
                if state.config.general.data_directory.is_empty() {
                    "default".to_string()
                } else {
                    state.config.general.data_directory.clone()
                }
            };
            spambayes_config::AppConfig::load(&data_dir, &profile_name).map_or_else(|_| {
                    let state = sink.state.lock().unwrap();
                    state.config.calendar.clone()
                }, |c| c.calendar)
        };

        log_debug(&debug_path, &format!(
            "  Calendar action phase: action={:?}", calendar_config.calendar_spam_action
        ));

        match result.classification {
            Classification::Ham => {
                log_debug(&debug_path, "  Calendar item classified as Ham, leaving in place");
            }
            Classification::Spam | Classification::Unsure => {
                match calendar_config.calendar_spam_action {
                    CalendarSpamAction::Prompt => {
                        log_debug(&debug_path, "  Calendar spam action: PROMPT — showing dialog");
                        let user_action = show_calendar_prompt(&subject, &sender);
                        match user_action {
                            CalendarPromptResult::Ham => {
                                log_debug(&debug_path, "  User chose: Train as Ham (leave in place)");
                            }
                            CalendarPromptResult::Delete => {
                                log_debug(&debug_path, "  User chose: Delete");
                                delete_item(mail_item, &debug_path);
                            }
                            CalendarPromptResult::DoNothing => {
                                log_debug(&debug_path, "  User chose: Do Nothing (leaving in place)");
                            }
                        }
                    }
                    CalendarSpamAction::Trash => {
                        log_debug(&debug_path, "  Calendar spam action: TRASH (deleting item)");
                        delete_item(mail_item, &debug_path);
                    }
                    CalendarSpamAction::Move => {
                        if let Some(dest_folder_id) = &filter_config.spam_folder_id {
                            log_debug(&debug_path, &format!(
                                "  Calendar spam action: MOVE to spam folder (entry={}...)",
                                &dest_folder_id.entry_id.0[..16.min(dest_folder_id.entry_id.0.len())]
                            ));
                            if filter_config.clear_exchange_scl && is_online_store {
                                clear_scl_on_item(mail_item, &debug_path);
                            }
                            // Set cleanup timestamp via PropertyAccessor (Exchange-compatible)
                            let now_secs = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_secs() as i64);
                            set_cleanup_timestamp_via_property_accessor(mail_item, now_secs, &debug_path);
                            move_item_to_folder(mail_item, dest_folder_id, &debug_path);
                        } else {
                            log_debug(&debug_path, "  Calendar spam action: MOVE but no spam folder configured, leaving in place");
                        }
                    }
                }
            }
        }
    } else {
    // Normal mail action determination
    let (action, folder_id, mark_as_read) = match result.classification {
        Classification::Spam => (
            &filter_config.spam_action,
            &filter_config.spam_folder_id,
            filter_config.spam_mark_as_read,
        ),
        Classification::Unsure => (
            &filter_config.unsure_action,
            &filter_config.unsure_folder_id,
            filter_config.unsure_mark_as_read,
        ),
        Classification::Ham => (
            &filter_config.ham_action,
            &filter_config.ham_folder_id,
            filter_config.ham_mark_as_read,
        ),
    };

    // Mark as read if configured
    if mark_as_read {
        let _ = crate::com_invoke::dispatch_put(
            mail_item, "UnRead", VariantArg::Bool(false)
        );
        log_debug(&debug_path, "  Marked as read");
    }

    // Remember the classification so a later user move (recovery from
    // spam/unsure, or a drag to the spam folder) can train the classifier.
    // `rec_origin` is set only once a Move has actually succeeded.
    let rec_key = get_message_identity(mail_item);
    let rec_origin = if matches!(result.classification, Classification::Spam | Classification::Unsure) {
        sink.state.lock().ok().and_then(|s| s.config.filter.watch_folder_ids.first().cloned())
    } else {
        None
    };
    if let Some(k) = &rec_key {
        if matches!(action, spambayes_config::FilterAction::Move | spambayes_config::FilterAction::Copy)
            && folder_id.is_some()
        {
            // Lets the spam-folder hook tell our own move from a user drag.
            note_filter_move(k);
        }
        crate::addin_core::incr_record(k, result.classification, result.score_pct, None);
    }

    // Perform filter action (move/copy)
    use spambayes_config::FilterAction;
    log_pipe(&debug_path, &format!(
        "ACTION configured for {}: {:?} (destination {})",
        classification_name, action,
        if folder_id.is_some() { "set" } else { "NOT SET" }
    ));
    match action {
        FilterAction::Move => {
            if let Some(dest_folder_id) = folder_id {
                log_debug(&debug_path, &format!(
                    "  Action: MOVE to {} folder (entry={}...)",
                    classification_name,
                    &dest_folder_id.entry_id.0[..16.min(dest_folder_id.entry_id.0.len())]
                ));
                // Track in memory for bounce-back detection on Exchange stores
                // where we can't persist the score to UserProperties.
                if is_online_store {
                    mark_as_filter_moved(mail_item, result.score_pct);
                }
                // Clear Exchange SCL to prevent server-side junk rules from
                // bouncing the message back after we move it.
                if filter_config.clear_exchange_scl && is_online_store {
                    clear_scl_on_item(mail_item, &debug_path);
                }
                // Set cleanup timestamp via PropertyAccessor for spam messages (Exchange-compatible)
                if result.classification == Classification::Spam {
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    set_cleanup_timestamp_via_property_accessor(mail_item, now_secs, &debug_path);
                }
                let moved = move_item_to_folder(mail_item, dest_folder_id, &debug_path);
                outcome = Some(if moved { "moved" } else { "MOVE FAILED, left in place" });
                if moved && rec_origin.is_some() {
                    if let Some(k) = &rec_key {
                        crate::addin_core::incr_record(
                            k, result.classification, result.score_pct, rec_origin.clone(),
                        );
                    }
                }
            } else {
                log_debug(&debug_path, &format!(
                    "  Action: MOVE but no {classification_name} folder configured, leaving in place"
                ));
                log_pipe(&debug_path, &format!(
                    "ACTION SKIPPED action is Move but no {classification_name} destination folder is configured; message left in place"
                ));
                outcome = Some("NOT MOVED, no destination folder configured");
            }
        }
        FilterAction::Copy => {
            if let Some(dest_folder_id) = folder_id {
                log_debug(&debug_path, &format!(
                    "  Action: COPY to {classification_name} folder"
                ));
                if is_online_store {
                    mark_as_filter_moved(mail_item, result.score_pct);
                }
                // Clear Exchange SCL to prevent server-side junk rules from
                // bouncing the message back after we copy it.
                if filter_config.clear_exchange_scl && is_online_store {
                    clear_scl_on_item(mail_item, &debug_path);
                }
                // Set cleanup timestamp via PropertyAccessor for spam messages (Exchange-compatible)
                if result.classification == Classification::Spam {
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    set_cleanup_timestamp_via_property_accessor(mail_item, now_secs, &debug_path);
                }
                copy_item_to_folder(mail_item, dest_folder_id, &debug_path);
                outcome = Some("copied");
            } else {
                log_debug(&debug_path, &format!(
                    "  Action: COPY but no {classification_name} folder configured"
                ));
                log_pipe(&debug_path, &format!(
                    "ACTION SKIPPED action is Copy but no {classification_name} destination folder is configured; message left in place"
                ));
                outcome = Some("NOT COPIED, no destination folder configured");
            }
        }
        FilterAction::Untouched => {
            log_debug(&debug_path, "  Action: UNTOUCHED (leave in place)");
            log_pipe(&debug_path, &format!(
                "ACTION {classification_name} is set to Untouched; message left in place"
            ));
        }
    }

    // Save score AFTER the move, not before.
    // Saving before the move modifies the message in the Exchange-managed
    // source folder (e.g. "Junk Email"), which can trigger server-side
    // re-evaluation and bounce the message back.
    // For Exchange/Outlook.com/Hotmail stores, skip entirely — these
    // platforms don't support saving custom UserProperties.
    if should_save_score {
        save_score_to_item(mail_item, &general_config, result.score_pct);
    }

    } // end else (normal mail path)

    // Fire notification
    if let Ok(state) = sink.state.lock() {
        if let Ok(mut notif) = state.notification_mgr.lock() {
            let _commands = notif.record_classification(result.classification);
            // Commands (start timer etc.) would be handled by the main event loop.
            // For now we just record — sound playback is deferred.
        }
    }

    log_debug(&debug_path, &format!(
        "  Processing COMPLETE for '{subject}'\n"
    ));
    log_pipe(&debug_path, &format!(
        "DONE '{}' -> {} ({:.2}%)", subject, classification_name, result.score_pct
    ));
    if let Some(text) = outcome {
        log_outcome(&debug_path, &format!(
            "{classification_name} {:.2}% -> {text}: '{subject}' from '{sender}' ({})",
            result.score_pct, sink.folder_name
        ));
    }
}

// ─── COM Helpers for MailItem operations ─────────────────────────────────────

/// Get the MIME content of a mail item via PropertyAccessor.
///
/// Uses the MAPI property PR_MIME_CONTENT (schema:
/// "http://schemas.microsoft.com/mapi/proptag/0x10090102").
pub unsafe fn get_mime_content(mail_item: *mut c_void) -> Option<Vec<u8>> {
    // Get PropertyAccessor
    let prop_accessor = dispatch_get(mail_item, "PropertyAccessor").ok()?;
    if prop_accessor.is_null() {
        return None;
    }

    // PR_MIME_CONTENT schema URL
    let schema = "http://schemas.microsoft.com/mapi/proptag/0x10090102";

    // Call GetProperty(schema) — returns a byte array VARIANT
    let dispid = get_dispid_on(prop_accessor, "GetProperty")?;
    let vtbl = *(prop_accessor as *const *const IDispatchVtblRaw);

    let mut schema_variant = Variant::default();
    schema_variant.vt = 8; // VT_BSTR
    let bstr = sys_alloc_string_local(schema);
    *(schema_variant.data.as_mut_ptr().cast::<*mut u16>()) = bstr;

    let mut params = DispParams {
        rgvarg: &raw mut schema_variant,
        rgdispid_named_args: ptr::null_mut(),
        c_args: 1,
        c_named_args: 0,
    };

    let mut result = Variant::default();
    let hr = ((*vtbl).invoke)(
        prop_accessor,
        dispid,
        &GUID::from_u128(0),
        0,
        1, // DISPATCH_METHOD
        &raw mut params,
        &raw mut result,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    SysFreeString(bstr);
    release_dispatch(prop_accessor);

    if hr.0 != 0 {
        return None;
    }

    // Result should be VT_ARRAY|VT_UI1 (0x2011) or a BSTR with base64.
    // For simplicity, try reading as a string and converting.
    // Outlook often returns MIME as a string via this property.
    if result.vt == 8 {
        // VT_BSTR
        let bstr_ptr = *(result.data.as_ptr().cast::<*const u16>());
        if bstr_ptr.is_null() {
            return None;
        }
        let len_ptr = bstr_ptr.cast::<u8>().sub(4).cast::<u32>();
        let byte_len = *len_ptr as usize;
        let char_len = byte_len / 2;
        let slice = std::slice::from_raw_parts(bstr_ptr, char_len);
        let s = String::from_utf16_lossy(slice);
        SysFreeString(bstr_ptr.cast_mut());
        Some(s.into_bytes())
    } else if result.vt == (0x2000 | 0x11) {
        // VT_ARRAY | VT_UI1 — SafeArray of bytes
        // For now, return None and fall back to headers+body
        None
    } else {
        None
    }
}

/// Get transport headers from a mail item via PropertyAccessor.
unsafe fn get_transport_headers(mail_item: *mut c_void) -> Option<String> {
    // PR_TRANSPORT_MESSAGE_HEADERS schema
    let prop_accessor = dispatch_get(mail_item, "PropertyAccessor").ok()?;
    if prop_accessor.is_null() {
        return None;
    }

    let schema = "http://schemas.microsoft.com/mapi/proptag/0x007D001F";
    let dispid = get_dispid_on(prop_accessor, "GetProperty")?;
    let vtbl = *(prop_accessor as *const *const IDispatchVtblRaw);

    let mut schema_variant = Variant::default();
    schema_variant.vt = 8; // VT_BSTR
    let bstr = sys_alloc_string_local(schema);
    *(schema_variant.data.as_mut_ptr().cast::<*mut u16>()) = bstr;

    let mut params = DispParams {
        rgvarg: &raw mut schema_variant,
        rgdispid_named_args: ptr::null_mut(),
        c_args: 1,
        c_named_args: 0,
    };

    let mut result_var = Variant::default();
    let hr = ((*vtbl).invoke)(
        prop_accessor,
        dispid,
        &GUID::from_u128(0),
        0,
        1,
        &raw mut params,
        &raw mut result_var,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    SysFreeString(bstr);
    release_dispatch(prop_accessor);

    if hr.0 != 0 || result_var.vt != 8 {
        return None;
    }

    let bstr_ptr = *(result_var.data.as_ptr().cast::<*const u16>());
    if bstr_ptr.is_null() {
        return None;
    }
    let len_ptr = bstr_ptr.cast::<u8>().sub(4).cast::<u32>();
    let byte_len = *len_ptr as usize;
    let char_len = byte_len / 2;
    let slice = std::slice::from_raw_parts(bstr_ptr, char_len);
    let s = String::from_utf16_lossy(slice);
    SysFreeString(bstr_ptr.cast_mut());
    Some(s)
}

/// Detect whether the mail item resides in an Exchange, Outlook.com, or Hotmail store.
///
/// These online stores do not reliably support saving custom user properties
/// back to messages. Additionally, modifying a message in an Exchange-managed
/// folder (like "Junk Email") can trigger server-side rule re-evaluation and
/// cause bounce-back loops.
///
/// Detection strategy: check `MailItem.Parent.Store.ExchangeStoreType`.
/// If the property exists and is non-zero (olExchangeMailbox=1, olExchangePublicFolder=2,
/// olPrimaryExchangeMailbox=3, olAdditionalExchangeMailbox=4), it's an Exchange store.
/// Outlook.com and Hotmail accounts also present as Exchange stores in Outlook.
unsafe fn is_exchange_or_online_store(mail_item: *mut c_void) -> bool {
    // Navigate: MailItem → Parent (folder) → Store → ExchangeStoreType
    let parent = match dispatch_get(mail_item, "Parent") {
        Ok(p) if !p.is_null() => p,
        _ => return false,
    };

    let store = match dispatch_get(parent, "Store") {
        Ok(s) if !s.is_null() => {
            release_dispatch(parent);
            s
        }
        _ => {
            release_dispatch(parent);
            return false;
        }
    };

    // ExchangeStoreType: 0 = olNotExchange, 1+ = some form of Exchange
    let exchange_type = get_long_property(store, "ExchangeStoreType");
    release_dispatch(store);

    // Any non-zero value means Exchange/Outlook.com/Hotmail
    exchange_type.unwrap_or(0) != 0
}

/// Get a Long (i32) property from an IDispatch object by name.
///
/// Returns None if the property doesn't exist or can't be read.
unsafe fn get_long_property(obj: *mut c_void, name: &str) -> Option<i32> {
    let dispid = get_dispid_on(obj, name)?;
    let vtbl = *(obj as *const *const IDispatchVtblRaw);

    let mut params = DispParams {
        rgvarg: ptr::null_mut(),
        rgdispid_named_args: ptr::null_mut(),
        c_args: 0,
        c_named_args: 0,
    };

    let mut result_var = Variant::default();
    let hr = ((*vtbl).invoke)(
        obj,
        dispid,
        &GUID::from_u128(0),
        0,
        2, // DISPATCH_PROPERTYGET
        &raw mut params,
        &raw mut result_var,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    if hr.0 != 0 {
        return None;
    }

    // VT_I4 = 3, VT_INT = 22 — accept either
    match result_var.vt {
        3 | 22 => Some(*(result_var.data.as_ptr().cast::<i32>())),
        _ => None,
    }
}

/// Clear the Exchange Spam Confidence Level (SCL) on a message.
///
/// Sets `PR_CONTENT_FILTER_SCL` (property tag 0x40760003) to -1 via
/// the Outlook Object Model's `PropertyAccessor.SetProperty`. A value
/// of -1 tells Exchange that the message has been explicitly whitelisted,
/// preventing server-side junk rules from re-evaluating and bouncing it
/// back to the Junk Email folder after we move it.
///
/// This is only effective on Exchange/Outlook.com/Hotmail stores and
/// should only be called when the `clear_exchange_scl` config option
/// is enabled.
unsafe fn clear_scl_on_item(mail_item: *mut c_void, debug_path: &str) {
    // Get PropertyAccessor from the MailItem
    let prop_accessor = match dispatch_get(mail_item, "PropertyAccessor") {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(debug_path, "  clear_scl: cannot get PropertyAccessor");
            return;
        }
    };

    // PR_CONTENT_FILTER_SCL schema URL (MAPI property tag 0x40760003 = PT_LONG)
    let schema = "http://schemas.microsoft.com/mapi/proptag/0x40760003";

    let dispid = if let Some(id) = get_dispid_on(prop_accessor, "SetProperty") { id } else {
        log_debug(debug_path, "  clear_scl: cannot resolve SetProperty DISPID");
        release_dispatch(prop_accessor);
        return;
    };

    let vtbl = *(prop_accessor as *const *const IDispatchVtblRaw);

    // Build arguments: SetProperty(SchemaName, Value)
    // COM args are in reverse order: Value first (index 0), SchemaName second (index 1)
    let bstr_schema = sys_alloc_string_local(schema);

    let mut args = [Variant::default(), Variant::default()];
    // arg[0] = Value (-1 as VT_I4)
    args[0].vt = 3; // VT_I4
    *(args[0].data.as_mut_ptr().cast::<i32>()) = -1;
    // arg[1] = SchemaName (VT_BSTR)
    args[1].vt = 8; // VT_BSTR
    *(args[1].data.as_mut_ptr().cast::<*mut u16>()) = bstr_schema;

    let mut params = DispParams {
        rgvarg: args.as_mut_ptr(),
        rgdispid_named_args: ptr::null_mut(),
        c_args: 2,
        c_named_args: 0,
    };

    let hr = ((*vtbl).invoke)(
        prop_accessor,
        dispid,
        &GUID::from_u128(0),
        0,
        1, // DISPATCH_METHOD
        &raw mut params,
        ptr::null_mut(),
        ptr::null_mut(),
        ptr::null_mut(),
    );

    SysFreeString(bstr_schema);
    release_dispatch(prop_accessor);

    if hr.0 == 0 {
        log_debug(debug_path, "  clear_scl: PR_CONTENT_FILTER_SCL set to -1 (whitelisted)");
    } else {
        log_debug(debug_path, &format!(
            "  clear_scl: SetProperty failed (HRESULT={:#X}) — Exchange may not support this property",
            hr.0 as u32
        ));
    }
}

/// Persist the spam cleanup timestamp on a MailItem via PropertyAccessor.
///
/// Writes the `SpamBayesCleanupTimestamp` named property using
/// `PropertyAccessor.SetProperty` with the MAPI named property schema in
/// the `PS_PUBLIC_STRINGS` namespace. The timestamp is stored as a VT_BSTR
/// (decimal string of Unix epoch seconds) for maximum compatibility with
/// Exchange/OST stores where `UserProperties` writes are silently lost
/// after sync.
///
/// This function follows the same pattern as `clear_scl_on_item`.
///
/// # Safety
/// `mail_item` must be a valid, non-null IDispatch pointer to a MailItem.
pub(crate) unsafe fn set_cleanup_timestamp_via_property_accessor(
    mail_item: *mut c_void,
    timestamp: i64,
    debug_path: &str,
) {
    // Get PropertyAccessor from the MailItem
    let prop_accessor = match dispatch_get(mail_item, "PropertyAccessor") {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(debug_path, "  set_cleanup_ts: cannot get PropertyAccessor");
            return;
        }
    };

    // Named property schema in PS_PUBLIC_STRINGS namespace
    let schema = "http://schemas.microsoft.com/mapi/string/{00020329-0000-0000-C000-000000000046}/SpamBayesCleanupTimestamp";

    let dispid = if let Some(id) = get_dispid_on(prop_accessor, "SetProperty") { id } else {
        log_debug(debug_path, "  set_cleanup_ts: cannot resolve SetProperty DISPID");
        release_dispatch(prop_accessor);
        return;
    };

    let vtbl = *(prop_accessor as *const *const IDispatchVtblRaw);

    // Build arguments: SetProperty(SchemaName, Value)
    // COM args are in reverse order: Value first (index 0), SchemaName second (index 1)
    let bstr_schema = sys_alloc_string_local(schema);
    let timestamp_str = timestamp.to_string();
    let bstr_value = sys_alloc_string_local(&timestamp_str);

    let mut args = [Variant::default(), Variant::default()];
    // arg[0] = Value (VT_BSTR — timestamp as decimal string)
    args[0].vt = 8; // VT_BSTR
    *(args[0].data.as_mut_ptr().cast::<*mut u16>()) = bstr_value;
    // arg[1] = SchemaName (VT_BSTR)
    args[1].vt = 8; // VT_BSTR
    *(args[1].data.as_mut_ptr().cast::<*mut u16>()) = bstr_schema;

    let mut params = DispParams {
        rgvarg: args.as_mut_ptr(),
        rgdispid_named_args: ptr::null_mut(),
        c_args: 2,
        c_named_args: 0,
    };

    let hr = ((*vtbl).invoke)(
        prop_accessor,
        dispid,
        &GUID::from_u128(0),
        0,
        1, // DISPATCH_METHOD
        &raw mut params,
        ptr::null_mut(),
        ptr::null_mut(),
        ptr::null_mut(),
    );

    SysFreeString(bstr_value);
    SysFreeString(bstr_schema);
    release_dispatch(prop_accessor);

    if hr.0 == 0 {
        log_debug(debug_path, &format!(
            "  set_cleanup_ts: SpamBayesCleanupTimestamp set to {timestamp} via PropertyAccessor"
        ));
    } else {
        log_debug(debug_path, &format!(
            "  set_cleanup_ts: SetProperty failed (HRESULT={:#X})",
            hr.0 as u32
        ));
    }
}

/// Save the spam score to the message's custom property field.
unsafe fn save_score_to_item(
    mail_item: *mut c_void,
    general: &GeneralConfig,
    score_pct: f64,
) {
    // Use UserProperties to set the score field
    let user_props = match dispatch_get(mail_item, "UserProperties") {
        Ok(p) if !p.is_null() => p,
        _ => return,
    };

    // Add or find the property: UserProperties.Find(field_name)
    // If not found, Add it: UserProperties.Add(field_name, olNumber)
    let field_name = &general.field_score_name;

    // Try Find first
    let existing = dispatch_invoke_with_bstr(user_props, "Find", field_name);
    let prop = if existing.is_null() {
        // Add(Name, Type) where olNumber = 1
        let added = dispatch_add_property(user_props, field_name, 1);
        if added.is_null() {
            release_dispatch(user_props);
            return;
        }
        added
    } else {
        existing
    };

    // Set Value property on the UserProperty
    // Score is stored as a float percentage
    set_variant_property(prop, "Value", score_pct);

    release_dispatch(prop);
    release_dispatch(user_props);

    // Save the MailItem
    let _ = crate::com_invoke::dispatch_invoke_method(
        mail_item, "Save", &[]
    );
}

/// Move a MailItem to a destination folder identified by FolderId.
///
/// Resolves the folder via Namespace.GetFolderFromID and calls MailItem.Move.
pub unsafe fn move_item_to_folder(
    mail_item: *mut c_void,
    dest: &FolderId,
    debug_path: &str,
) -> bool {
    // Get the MailItem's Application.GetNamespace("MAPI")
    let app = match dispatch_get(mail_item, "Application") {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(debug_path, "move_item: cannot get Application");
            log_pipe(debug_path, "MOVE FAILED cannot get MailItem.Application");
            return false;
        }
    };

    let namespace = match crate::com_invoke::dispatch_invoke_method(
        app, "GetNamespace", &[VariantArg::BStr("MAPI")]
    ) {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(debug_path, "move_item: cannot get MAPI namespace");
            log_pipe(debug_path, "MOVE FAILED cannot get MAPI namespace");
            return false;
        }
    };

    // GetFolderFromID(EntryID, StoreID)
    let folder = match dispatch_invoke_2bstr(
        namespace,
        "GetFolderFromID",
        &dest.entry_id.0,
        &dest.store_id.0,
    ) {
        Some(p) if !p.is_null() => p,
        _ => {
            log_debug(debug_path, "move_item: GetFolderFromID failed");
            log_pipe(debug_path, "MOVE FAILED destination folder could not be resolved (stale folder ID? re-select the destination folder in the Manager)");
            release_dispatch(namespace);
            return false;
        }
    };

    // MailItem.Move(DestFolder)
    let dispid = if let Some(id) = get_dispid_on(mail_item, "Move") { id } else {
        log_debug(debug_path, "move_item: cannot resolve Move DISPID");
        log_pipe(debug_path, "MOVE FAILED cannot resolve MailItem.Move");
        release_dispatch(folder);
        release_dispatch(namespace);
        return false;
    };

    let mut arg = Variant::default();
    arg.vt = VT_DISPATCH;
    *(arg.data.as_mut_ptr().cast::<*mut c_void>()) = folder;

    let mut params = DispParams {
        rgvarg: &raw mut arg,
        rgdispid_named_args: ptr::null_mut(),
        c_args: 1,
        c_named_args: 0,
    };

    let vtbl = *(mail_item as *const *const IDispatchVtblRaw);
    let hr = ((*vtbl).invoke)(
        mail_item,
        dispid,
        &GUID::from_u128(0),
        0,
        1, // DISPATCH_METHOD
        &raw mut params,
        ptr::null_mut(),
        ptr::null_mut(),
        ptr::null_mut(),
    );

    release_dispatch(folder);
    release_dispatch(namespace);

    if hr.0 == 0 {
        log_pipe(debug_path, "MOVE OK MailItem.Move succeeded");
        true
    } else {
        log_pipe(debug_path, &format!(
            "MOVE FAILED MailItem.Move returned HRESULT={:#X}; message stays in the watched folder",
            hr.0 as u32
        ));
        false
    }
}

/// Delete a MailItem by calling MailItem.Delete().
unsafe fn delete_item(mail_item: *mut c_void, debug_path: &str) {
    match crate::com_invoke::dispatch_invoke_method(mail_item, "Delete", &[]) {
        Ok(_) => {
            log_debug(debug_path, "  Item deleted successfully");
        }
        Err(e) => {
            log_debug(debug_path, &format!("  Failed to delete item: {e:?}"));
        }
    }
}

// ─── Calendar Prompt Dialog ──────────────────────────────────────────────────

/// Result of the calendar spam prompt dialog.
enum CalendarPromptResult {
    /// User chose to treat as ham (not spam).
    Ham,
    /// User chose to delete the item.
    Delete,
    /// User chose to do nothing (leave in place, no training).
    DoNothing,
}

/// Show a Win32 MessageBox prompting the user about a calendar item classified
/// as spam. Uses a single Yes/No/Cancel dialog:
///   - Yes = Delete (it's spam, get rid of it)
///   - No = Keep (it's not spam, train as ham)
///   - Cancel = Do Nothing (leave in place, don't train)
///
/// This is safe to call from the COM STA thread.
fn show_calendar_prompt(subject: &str, sender: &str) -> CalendarPromptResult {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, IDNO,
        MB_ICONWARNING, MB_YESNOCANCEL,
    };

    let title = "SpamBayes - Spam Calendar Invitation";
    let message = format!(
        "A calendar invitation has been classified as spam.\n\n\
         Subject: {subject}\n\
         From: {sender}\n\n\
         ─────────────────────────────────\n\
         [Yes]       Delete this item\n\
         [No]        Keep it (not spam)\n\
         [Cancel]   Do nothing\n\
         ─────────────────────────────────"
    );

    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let msg_w: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();

    let result = unsafe {
        MessageBoxW(
            None,
            PCWSTR(msg_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_YESNOCANCEL | MB_ICONWARNING,
        )
    };

    match result {
        r if r == IDYES => CalendarPromptResult::Delete,
        r if r == IDNO => CalendarPromptResult::Ham,
        _ => CalendarPromptResult::DoNothing, // Cancel or closed
    }
}
/// Copy a MailItem to a destination folder identified by FolderId.
unsafe fn copy_item_to_folder(
    mail_item: *mut c_void,
    dest: &FolderId,
    debug_path: &str,
) {
    let app = match dispatch_get(mail_item, "Application") {
        Ok(p) if !p.is_null() => p,
        _ => return,
    };

    let namespace = match crate::com_invoke::dispatch_invoke_method(
        app, "GetNamespace", &[VariantArg::BStr("MAPI")]
    ) {
        Ok(p) if !p.is_null() => p,
        _ => return,
    };

    let folder = match dispatch_invoke_2bstr(
        namespace,
        "GetFolderFromID",
        &dest.entry_id.0,
        &dest.store_id.0,
    ) {
        Some(p) if !p.is_null() => p,
        _ => {
            release_dispatch(namespace);
            return;
        }
    };

    // MailItem.Copy() returns a new MailItem
    let copy = match crate::com_invoke::dispatch_invoke_method(
        mail_item, "Copy", &[]
    ) {
        Ok(p) if !p.is_null() => p,
        _ => {
            release_dispatch(folder);
            release_dispatch(namespace);
            return;
        }
    };

    // copy.Move(folder)
    if let Some(dispid) = get_dispid_on(copy, "Move") {
        let mut arg = Variant::default();
        arg.vt = VT_DISPATCH;
        *(arg.data.as_mut_ptr().cast::<*mut c_void>()) = folder;

        let mut params = DispParams {
            rgvarg: &raw mut arg,
            rgdispid_named_args: ptr::null_mut(),
            c_args: 1,
            c_named_args: 0,
        };

        let vtbl = *(copy as *const *const IDispatchVtblRaw);
        let _hr = ((*vtbl).invoke)(
            copy,
            dispid,
            &GUID::from_u128(0),
            0,
            1,
            &raw mut params,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        );
    }

    release_dispatch(copy);
    release_dispatch(folder);
    release_dispatch(namespace);
    log_debug(debug_path, "copy_item_to_folder: done");
}

// ─── Public API: Setup Folder Hooks ──────────────────────────────────────────

/// Set up folder monitoring hooks for all configured watch folders.
///
/// For each folder in `config.filter.watch_folder_ids`, resolves the folder
/// via the Outlook Object Model, gets its `Items` collection, and connects
/// our `FolderItemsSink` to receive `ItemAdd` events.
///
/// Returns a Vec of active `FolderHook`s (caller must keep them alive).
pub unsafe fn setup_folder_hooks(
    _app_ptr: *mut c_void,
    state: Arc<Mutex<FolderHookState>>,
    watch_folder_ids: &[FolderId],
) -> Vec<FolderHook> {
    let debug_path = debug_log_path();
    let mut hooks = Vec::new();

    log_debug(&debug_path, &format!(
        "setup_folder_hooks: build={}", env!("SPAMBAYES_BUILD_ID")
    ));
    log_debug(&debug_path, &format!(
        "setup_folder_hooks: {} folders to watch", watch_folder_ids.len()
    ));

    // Pipeline summary: the effective filter configuration and classifier state.
    log_pipe(&debug_path, &format!(
        "STARTUP build={} verbose={} watch_folders={}",
        env!("SPAMBAYES_BUILD_ID"),
        FOLDER_SINK_VERBOSE.load(Ordering::Relaxed),
        watch_folder_ids.len()
    ));
    if let Ok(s) = state.lock() {
        let f = &s.config.filter;
        let dest = |id: &Option<FolderId>| if id.is_some() { "set" } else { "NOT SET" };
        log_pipe(&debug_path, &format!(
            "CONFIG enabled={} spam>={:.1} unsure>={:.1} spam_action={:?}->{} unsure_action={:?}->{} ham_action={:?}->{}",
            f.enabled, f.spam_threshold, f.unsure_threshold,
            f.spam_action, dest(&f.spam_folder_id),
            f.unsure_action, dest(&f.unsure_folder_id),
            f.ham_action, dest(&f.ham_folder_id)
        ));
        log_pipe(&debug_path, &format!(
            "CONFIG use_cached_scores={} save_spam_info={} clear_exchange_scl={} wait_for_sync={} calendar_filtering={}",
            f.use_cached_scores, f.save_spam_info, f.clear_exchange_scl,
            f.timer_wait_for_sync, s.config.calendar.calendar_filtering_enabled
        ));
        log_pipe(&debug_path, &format!(
            "CONFIG timer_enabled={} start_delay={:.1}s interval={:.1}s settle={}s settle_max={}min \
             fast_batch={} fast_threshold={} fast_size={} fast_pause={:.1}s",
            f.timer_enabled, f.timer_start_delay, f.timer_interval,
            f.startup_settle_seconds, f.startup_settle_max_minutes,
            f.fast_batch_enabled, f.fast_batch_threshold, f.fast_batch_size, f.fast_batch_pause
        ));
        if let Ok(fe) = s.filter_engine.lock() {
            if let Ok(c) = fe.classifier().lock() {
                log_pipe(&debug_path, &format!(
                    "CLASSIFIER nham={} nspam={} tokens={}",
                    c.nham(), c.nspam(), c.word_info().len()
                ));
                if c.nham() == 0 || c.nspam() == 0 {
                    log_pipe(&debug_path, "WARNING classifier has no ham or no spam training; every message will score ~50% (Unsure/Ham)");
                }
            }
        }
        if f.spam_action == spambayes_config::FilterAction::Untouched
            && f.unsure_action == spambayes_config::FilterAction::Untouched
        {
            log_pipe(&debug_path, "WARNING spam and unsure actions are both Untouched; nothing will ever be moved");
        }
    }

    // Get Application via CoCreateInstance("Outlook.Application")
    // The pointer passed from OnConnection doesn't reliably support
    // IDispatch::GetIDsOfNames for Outlook methods. Use CoCreateInstance
    // to get a proper Outlook.Application dispatch pointer.
    let app_ptr = get_outlook_application();
    if app_ptr.is_null() {
        log_debug(&debug_path, "setup_folder_hooks: cannot get Outlook.Application");
        log_pipe(&debug_path, "HOOK FAILED cannot get Outlook.Application; no folders will be watched");
        return hooks;
    }

    // Get Application.GetNamespace("MAPI")
    let namespace = match crate::com_invoke::dispatch_invoke_method(
        app_ptr, "GetNamespace", &[VariantArg::BStr("MAPI")]
    ) {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(&debug_path, "setup_folder_hooks: cannot get MAPI namespace");
            log_pipe(&debug_path, "HOOK FAILED cannot get MAPI namespace; no folders will be watched");
            release_dispatch(app_ptr);
            return hooks;
        }
    };

    for folder_id in watch_folder_ids {
        if let Some(hook) = hook_single_folder(namespace, folder_id, Arc::clone(&state), false) {
            log_debug(&debug_path, &format!(
                "Watching folder '{}' for new messages", hook.folder_name
            ));
            log_pipe(&debug_path, &format!(
                "HOOK OK watching '{}' for ItemAdd events", hook.folder_name
            ));
            hooks.push(hook);
        } else {
            log_debug(&debug_path, &format!(
                "Failed to hook folder: store={}, entry={}",
                &folder_id.store_id.0[..8.min(folder_id.store_id.0.len())],
                &folder_id.entry_id.0[..8.min(folder_id.entry_id.0.len())]
            ));
            log_pipe(&debug_path, &format!(
                "HOOK FAILED folder store={}..., entry={}... (stale/unresolvable folder ID? re-select the watched folder in the Manager)",
                &folder_id.store_id.0[..8.min(folder_id.store_id.0.len())],
                &folder_id.entry_id.0[..8.min(folder_id.entry_id.0.len())]
            ));
        }
    }

    // Manual-spam training: watch the spam folder for messages the user
    // drags into it (Python add-in: SpamFolderItemsEvent).
    let mut extra_requested = 0;
    let spam_watch_id = state.lock().ok().and_then(|s| {
        if s.config.training.train_manual_spam {
            s.config.filter.spam_folder_id.clone()
        } else {
            None
        }
    });
    if let Some(spam_id) = spam_watch_id {
        if !watch_folder_ids.contains(&spam_id) {
            extra_requested += 1;
            if let Some(hook) = hook_single_folder(namespace, &spam_id, Arc::clone(&state), true) {
                log_pipe(&debug_path, &format!(
                    "HOOK OK watching spam folder '{}' for manually moved messages (manual-spam training)",
                    hook.folder_name
                ));
                hooks.push(hook);
            } else {
                log_pipe(&debug_path, "HOOK FAILED could not watch the spam folder for manual-spam training");
            }
        }
    }
    // If calendar filtering is enabled, also hook the Inbox (olFolderInbox = 6)
    // because calendar meeting requests arrive in the Inbox, not Junk Email.
    {
        let calendar_enabled = match state.lock() {
            Ok(s) => s.config.calendar.calendar_filtering_enabled,
            Err(_) => false,
        };

        if calendar_enabled {
            log_debug(&debug_path, "setup_folder_hooks: calendar filtering enabled, hooking Inbox for meeting requests");
            match hook_default_folder(namespace, 6, Arc::clone(&state)) {
                Some(hook) => {
                    log_debug(&debug_path, &format!(
                        "Watching Inbox '{}' for calendar items", hook.folder_name
                    ));
                    hooks.push(hook);
                }
                None => {
                    log_debug(&debug_path, "setup_folder_hooks: failed to hook Inbox for calendar items");
                }
            }
        } else {
            log_debug(&debug_path, "setup_folder_hooks: calendar filtering disabled, not hooking Inbox");
        }
    }

    release_dispatch(namespace);
    release_dispatch(app_ptr);
    log_debug(&debug_path, &format!(
        "setup_folder_hooks: {} hooks active", hooks.len()
    ));
    log_pipe(&debug_path, &format!(
        "HOOKS ACTIVE {} of {} requested{}",
        hooks.len(), watch_folder_ids.len() + extra_requested,
        if hooks.is_empty() { " (NOTHING IS BEING WATCHED)" } else { "" }
    ));
    hooks
}

/// Drain the sync-pending queue and process all held messages.
///
/// Called when `SyncEnd` fires or when the sync timeout expires.
/// Each queued message is processed through `handle_item_add` and then
/// Released (to balance the AddRef when queued).
///
/// # Safety
/// Must be called from the COM STA thread.
pub unsafe fn drain_sync_queue() {
    drain_sync_queue_inner();
    // Now that sync is done, run any startup scan that was postponed.
    crate::addin_core::run_deferred_startup_scan();
}

unsafe fn drain_sync_queue_inner() {
    let debug_path = debug_log_path();

    let items: Vec<SyncPendingItem> = {
        if let Ok(mut queue) = SYNC_PENDING_QUEUE.lock() { queue.drain(..).collect() } else {
            log_debug_important(&debug_path, "drain_sync_queue: SYNC_PENDING_QUEUE lock poisoned");
            return;
        }
    };

    let count = items.len();
    if count == 0 {
        log_debug_important(&debug_path, "drain_sync_queue: no queued messages to process");
        return;
    }
    // Process the backlog on a timer (start delay, then one per interval)
    // instead of in one blocking loop on the UI thread.
    let Some(items) = defer_to_paced_queue(items) else { return };

    log_debug_important(&debug_path, &format!(
        "drain_sync_queue: processing {count} queued messages"
    ));

    for item in items {
        // Build a temporary sink reference to reuse handle_item_add.
        let temp_sink = FolderItemsSink {
            vtbl: &raw const FOLDER_SINK_VTBL,
            ref_count: AtomicU32::new(1),
            state: item.state,
            folder_name: item.folder_name,
            calendar_only: item.calendar_only,
            spam_watch: false,
        };
        handle_item_add(&temp_sink, item.mail_item);
        // Release the AddRef we took when queuing.
        release_dispatch(item.mail_item);
        // Don't drop temp_sink's ref_count to zero (it's stack-allocated, not Box'd).
        // The AtomicU32 is just a value; FolderItemsSink doesn't implement Drop.
    }

    log_debug_important(&debug_path, &format!(
        "drain_sync_queue: finished processing {count} messages"
    ));
}

// ─── Paced (timer-driven) backlog processing ────────────────────────────────
//
// The startup backlog (messages held while waiting for sync, plus the scan of
// existing items) used to be processed in one tight loop on the Outlook UI
// thread, which froze Outlook. It is now processed by a timer: wait
// `timer_start_delay`, then handle ONE real item per `timer_interval`.
// Items that need no work (already-scored ham) are skipped within a short
// time budget and do not consume an interval.

/// Cursor over one folder's Items collection for a paced startup scan.
struct ScanCursor {
    /// Items collection (AddRef'd by us; released when the scan ends).
    items_ptr: *mut c_void,
    folder_name: String,
    state: Arc<Mutex<FolderHookState>>,
    score_field: String,
    use_cached_scores: bool,
    /// Next 1-based index to examine (counts down).
    next: i32,
    /// Lowest 1-based index to examine.
    first: i32,
    processed: u32,
    skipped: u32,
    /// Fast batch mode: the folder held at least `fast_batch_threshold` items
    /// when the scan started.
    fast: bool,
}

// SAFETY: COM pointers are only touched on the STA thread.
unsafe impl Send for ScanCursor {}

#[derive(Default)]
struct PacedState {
    queue: std::collections::VecDeque<SyncPendingItem>,
    scans: std::collections::VecDeque<ScanCursor>,
    interval_ms: u32,
    /// Real items processed so far in the current fast batch.
    batch_done: u32,
}

static PACED: std::sync::LazyLock<Mutex<PacedState>> =
    std::sync::LazyLock::new(|| Mutex::new(PacedState::default()));
static PACED_TIMER: crate::addin_core::TimerSlot = crate::addin_core::TimerSlot::new();
static PACED_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PACED_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Smallest/largest delay (seconds) accepted for pacing, matching `timer.rs`.
const PACED_MIN_SECS: f64 = 0.4;
const PACED_MAX_SECS: f64 = 60.0;
/// Max time one tick may spend skipping already-scored items.
const PACED_SKIP_BUDGET_MS: u128 = 100;
/// Re-arm delay after a tick that only skipped items.
const PACED_SKIP_REARM_MS: u32 = 30;
/// Max time one fast-batch tick may run before yielding to Outlook's message
/// pump. A batch of N items is processed over as many slices as needed.
const PACED_FAST_SLICE_MS: u128 = 250;

/// Pacing for the startup scan. Unlike `paced_params`, this never turns
/// pacing off: out-of-range delays are clamped and a disabled timer still
/// paces with the configured (clamped) delays, so the scan never runs as one
/// blocking loop. Returns `(start_ms, interval_ms, note)`, where `note`
/// explains any adjustment for the log.
fn scan_paced_params(f: &spambayes_config::FilterConfig) -> (u32, u32, Option<String>) {
    let clamp = |v: f64| if v.is_finite() { v.clamp(PACED_MIN_SECS, PACED_MAX_SECS) } else { PACED_MIN_SECS };
    let start = clamp(f.timer_start_delay);
    let interval = clamp(f.timer_interval);
    let mut notes = Vec::new();
    if !f.timer_enabled {
        notes.push("background filtering is off, pacing the scan anyway".to_string());
    }
    if (start - f.timer_start_delay).abs() > f64::EPSILON {
        notes.push(format!("start delay {:.1}s out of range, using {start:.1}s", f.timer_start_delay));
    }
    if (interval - f.timer_interval).abs() > f64::EPSILON {
        notes.push(format!("interval {:.1}s out of range, using {interval:.1}s", f.timer_interval));
    }
    let note = if notes.is_empty() { None } else { Some(notes.join("; ")) };
    ((start * 1000.0) as u32, (interval * 1000.0) as u32, note)
}

/// Whether fast batch mode applies to a folder holding `count` items.
/// Requires "Enable background filtering" (`timer_enabled`).
fn fast_mode_applies(f: &spambayes_config::FilterConfig, count: i32) -> bool {
    f.timer_enabled
        && f.fast_batch_enabled
        && f.fast_batch_size >= 1
        && f.fast_batch_threshold > 0
        && i64::from(count) >= i64::from(f.fast_batch_threshold)
}

/// Delay (ms) before the next fast tick, and whether the batch is complete.
///
/// A completed batch waits `pause_ms`; a slice that ended early re-arms
/// quickly so the rest of the batch continues after Outlook handles messages.
fn fast_next_delay_ms(batch_done: u32, batch_size: u32, pause_ms: u32, did_real_work: bool) -> (u32, bool) {
    if did_real_work && batch_done >= batch_size {
        (pause_ms, true)
    } else {
        (PACED_SKIP_REARM_MS, false)
    }
}

/// Fast-batch parameters `(batch_size, pause_ms)` for the next tick, or `None`
/// for normal pacing. Held-message queue items always use normal pacing.
fn paced_fast_params() -> Option<(u32, u32)> {
    let state = {
        let p = PACED.lock().ok()?;
        if !p.queue.is_empty() {
            return None;
        }
        let c = p.scans.front()?;
        if !c.fast {
            return None;
        }
        Arc::clone(&c.state)
    };
    let st = state.lock().ok()?;
    let f = &st.config.filter;
    if !f.timer_enabled || !f.fast_batch_enabled || f.fast_batch_size < 1 {
        return None;
    }
    Some((f.fast_batch_size, (f.fast_batch_pause.clamp(0.0, 3600.0) * 1000.0) as u32))
}

/// Returns `(start_delay_ms, interval_ms)` when paced processing is enabled
/// and the configured delays are valid.
fn paced_params(state: &Arc<Mutex<FolderHookState>>) -> Option<(u32, u32)> {
    let st = state.lock().ok()?;
    let f = &st.config.filter;
    let ok = |v: f64| (PACED_MIN_SECS..=PACED_MAX_SECS).contains(&v);
    if f.timer_enabled && ok(f.timer_start_delay) && ok(f.timer_interval) {
        Some(((f.timer_start_delay * 1000.0) as u32, (f.timer_interval * 1000.0) as u32))
    } else {
        None
    }
}

/// Apply a changed `timer_interval` to paced work that is already queued.
///
/// Called after the config is reloaded from disk so the new interval is used
/// from the next tick, without waiting for a new batch to be queued.
pub fn refresh_paced_interval(state: &Arc<Mutex<FolderHookState>>) {
    let interval = paced_params(state).map(|(_, i)| i).or_else(|| {
        // The startup scan is always paced, even when `paced_params` is off.
        let scanning = PACED.lock().map_or(false, |p| !p.scans.is_empty());
        if scanning {
            state.lock().ok().map(|s| scan_paced_params(&s.config.filter).1)
        } else {
            None
        }
    });
    if let Some(interval_ms) = interval {
        if let Ok(mut p) = PACED.lock() {
            if p.interval_ms != interval_ms {
                log_pipe(&debug_log_path(), &format!(
                    "PACED interval updated: {} ms -> {interval_ms} ms", p.interval_ms
                ));
                p.interval_ms = interval_ms;
            }
        }
    }
}/// Arm the pacing timer with the start delay unless it is already running.
unsafe fn arm_paced_if_idle(start_delay_ms: u32) {
    if !PACED_ARMED.swap(true, Ordering::SeqCst) {
        PACED_TIMER.arm(start_delay_ms, Some(paced_timer_proc));
    }
}

/// Hand drained sync-queue items to the paced processor.
/// Returns the items back (`Some`) when pacing is disabled.
unsafe fn defer_to_paced_queue(items: Vec<SyncPendingItem>) -> Option<Vec<SyncPendingItem>> {
    let Some(first) = items.first() else { return Some(items) };
    let Some((start_ms, interval_ms)) = paced_params(&first.state) else {
        return Some(items);
    };
    let count = items.len();
    if let Ok(mut p) = PACED.lock() {
        p.interval_ms = interval_ms;
        p.queue.extend(items);
    }
    log_pipe(&debug_log_path(), &format!(
        "PACED {count} held message(s): start delay {start_ms} ms, then one per {interval_ms} ms"
    ));
    arm_paced_if_idle(start_ms);
    None
}

/// Begin a paced scan of one folder. Returns false when pacing is disabled
/// (caller then scans immediately).
unsafe fn start_paced_scan(
    items_ptr: *mut c_void,
    folder_name: &str,
    state: &Arc<Mutex<FolderHookState>>,
    score_field: &str,
    use_cached_scores: bool,
    first: i32,
    count: i32,
) -> bool {
    let Ok((start_ms, interval_ms, note, fast)) = state.lock().map(|s| {
        let (a, b, n) = scan_paced_params(&s.config.filter);
        (a, b, n, fast_mode_applies(&s.config.filter, count))
    }) else {
        return false;
    };
    if let Some(note) = note {
        log_pipe(&debug_log_path(), &format!("PACED '{folder_name}': {note}"));
    }
    if fast {
        let (size, pause) = state
            .lock()
            .map_or((0, 0.0), |s| (s.config.filter.fast_batch_size, s.config.filter.fast_batch_pause));
        log_pipe(&debug_log_path(), &format!(
            "FAST BATCH MODE for '{folder_name}': {count} items, {size} per batch, {pause:.1}s between batches"
        ));
    }
    addref_dispatch(items_ptr);
    if let Ok(mut p) = PACED.lock() {
        p.interval_ms = interval_ms;
        p.scans.push_back(ScanCursor {
            items_ptr,
            folder_name: folder_name.to_string(),
            state: Arc::clone(state),
            score_field: score_field.to_string(),
            use_cached_scores,
            next: count,
            first,
            processed: 0,
            skipped: 0,
            fast,
        });
    }
    log_pipe(&debug_log_path(), &format!(
        "PACED STARTUP SCAN '{folder_name}': start delay {start_ms} ms, then one item per {interval_ms} ms"
    ));
    arm_paced_if_idle(start_ms);
    true
}

/// Stop paced processing and release everything it holds. Call before the
/// folder hooks are disconnected.
///
/// # Safety
/// Must be called from the COM STA thread.
pub unsafe fn cancel_paced_work() {
    PACED_TIMER.kill();
    PACED_ARMED.store(false, Ordering::SeqCst);
    let (queue, scans) = if let Ok(mut p) = PACED.lock() {
        (std::mem::take(&mut p.queue), std::mem::take(&mut p.scans))
    } else {
        return;
    };
    for item in queue {
        release_dispatch(item.mail_item);
    }
    for c in scans {
        release_dispatch(c.items_ptr);
    }
}

enum PacedStep {
    Empty,
    Queued(SyncPendingItem),
    ScanItem {
        items_ptr: *mut c_void,
        index: i32,
        folder_name: String,
        state: Arc<Mutex<FolderHookState>>,
        score_field: String,
        use_cached_scores: bool,
    },
}

unsafe fn next_paced_step() -> PacedStep {
    let Ok(mut p) = PACED.lock() else { return PacedStep::Empty };
    if let Some(item) = p.queue.pop_front() {
        return PacedStep::Queued(item);
    }
    loop {
        let Some(c) = p.scans.front_mut() else { return PacedStep::Empty };
        if c.next < c.first {
            if let Some(done) = p.scans.pop_front() {
                log_pipe(&debug_log_path(), &format!(
                    "STARTUP SCAN '{}' done: processed={}, skipped={} (already scored ham)",
                    done.folder_name, done.processed, done.skipped
                ));
                release_dispatch(done.items_ptr);
            }
            continue;
        }
        let index = c.next;
        c.next -= 1;
        return PacedStep::ScanItem {
            items_ptr: c.items_ptr,
            index,
            folder_name: c.folder_name.clone(),
            state: Arc::clone(&c.state),
            score_field: c.score_field.clone(),
            use_cached_scores: c.use_cached_scores,
        };
    }
}

/// Examine one item of a paced scan. Returns true if it was sent through the
/// filter (consumes an interval), false if skipped.
unsafe fn scan_one_item(
    items_ptr: *mut c_void,
    index: i32,
    folder_name: &str,
    state: &Arc<Mutex<FolderHookState>>,
    score_field: &str,
    use_cached_scores: bool,
) -> bool {
    // Items.Item() returns an AddRef'd item that we own. It must be released
    // on every path: each unreleased item keeps a message open in the MAPI
    // session, and Exchange caps open messages per session. Past the cap,
    // Outlook can still return Subject/MessageClass from the folder table,
    // but sender, body and MIME reads fail ("SKIP no MIME content").
    let item = get_items_item(items_ptr, index);
    if item.is_null() {
        return false;
    }
    if use_cached_scores && check_has_score(item, score_field) {
        let unsure_threshold = state
            .lock()
            .map_or(f64::MAX, |s| s.config.filter.unsure_threshold);
        if let Some(score) = get_score_value(item, score_field) {
            if score < unsure_threshold {
                release_dispatch(item);
                return false; // already scored ham
            }
        }
        // spam/unsure (or unreadable score): go through handle_item_add so the
        // bounce-back logic can re-move it.
    }
    let temp_sink = FolderItemsSink {
        vtbl: &raw const FOLDER_SINK_VTBL,
        ref_count: AtomicU32::new(1),
        state: Arc::clone(state),
        folder_name: folder_name.to_string(),
        calendar_only: false,
        spam_watch: false,
    };
    // handle_item_add does not take ownership (it AddRefs anything it queues).
    handle_item_add(&temp_sink, item);
    release_dispatch(item);
    true
}

unsafe extern "system" fn paced_timer_proc(
    _hwnd: windows::Win32::Foundation::HWND,
    _msg: u32,
    id_event: usize,
    _time: u32,
) {
    PACED_TIMER.fired(id_event);
    PACED_ARMED.store(false, Ordering::SeqCst);

    // Guard against re-entry from a message pump inside a COM call.
    if PACED_RUNNING.swap(true, Ordering::SeqCst) {
        PACED_ARMED.store(true, Ordering::SeqCst);
        PACED_TIMER.arm(PACED_SKIP_REARM_MS, Some(paced_timer_proc));
        return;
    }

    let started = std::time::Instant::now();
    let mut did_real_work = false;
    let mut more = true;
    let fast = paced_fast_params();
    let tick_budget_ms = if fast.is_some() { PACED_FAST_SLICE_MS } else { PACED_SKIP_BUDGET_MS };
    loop {
        match next_paced_step() {
            PacedStep::Empty => {
                more = false;
                break;
            }
            PacedStep::Queued(item) => {
                let temp_sink = FolderItemsSink {
                    vtbl: &raw const FOLDER_SINK_VTBL,
                    ref_count: AtomicU32::new(1),
                    state: item.state,
                    folder_name: item.folder_name,
                    calendar_only: item.calendar_only,
                    spam_watch: false,
                };
                handle_item_add(&temp_sink, item.mail_item);
                release_dispatch(item.mail_item);
                did_real_work = true;
                break;
            }
            PacedStep::ScanItem { items_ptr, index, folder_name, state, score_field, use_cached_scores } => {
                let real = scan_one_item(items_ptr, index, &folder_name, &state, &score_field, use_cached_scores);
                if let Ok(mut p) = PACED.lock() {
                    if let Some(c) = p.scans.front_mut() {
                        if real { c.processed += 1; } else { c.skipped += 1; }
                    }
                }
                if real {
                    did_real_work = true;
                    let Some((batch_size, _)) = fast else { break };
                    // Fast mode: no delay between items. Stop when the batch
                    // is full or the time slice is used up.
                    let done = PACED.lock().map_or(batch_size, |mut p| {
                        p.batch_done += 1;
                        p.batch_done
                    });
                    if done >= batch_size {
                        break;
                    }
                }
                if started.elapsed().as_millis() >= tick_budget_ms {
                    break;
                }
            }
        }
    }
    PACED_RUNNING.store(false, Ordering::SeqCst);

    if !more {
        if let Ok(mut p) = PACED.lock() {
            p.batch_done = 0;
        }
    }
    if more {
        let ms = if let Some((batch_size, pause_ms)) = fast {
            let done = PACED.lock().map_or(0, |p| p.batch_done);
            let (ms, batch_complete) = fast_next_delay_ms(done, batch_size, pause_ms, did_real_work);
            if batch_complete {
                if let Ok(mut p) = PACED.lock() {
                    p.batch_done = 0;
                }
                log_pipe(&debug_log_path(), &format!(
                    "FAST BATCH of {batch_size} complete in tick; next batch in {pause_ms} ms"
                ));
            }
            ms
        } else {
            let interval = PACED.lock().map_or(2000, |p| p.interval_ms);
            if did_real_work { interval } else { PACED_SKIP_REARM_MS }
        };
        PACED_ARMED.store(true, Ordering::SeqCst);
        PACED_TIMER.arm(ms, Some(paced_timer_proc));
    }
}

/// Item counts of the folders the startup scan covers (skips calendar-only
/// and spam-watch hooks). `None` for a folder whose count can't be read.
///
/// # Safety
/// Must be called from the COM STA thread.
pub unsafe fn scan_folder_counts(hooks: &[FolderHook]) -> Vec<(String, Option<i32>)> {
    hooks
        .iter()
        .filter(|h| !h.calendar_only && !h.spam_watch && !h.items_ptr.is_null())
        .map(|h| (h.folder_name.clone(), get_items_count(h.items_ptr)))
        .collect()
}

/// Returns the number of messages currently queued pending sync completion.
pub fn sync_queue_len() -> usize {
    SYNC_PENDING_QUEUE.lock().map_or(0, |q| q.len())
}

/// Scan existing items in watched folders and filter any that haven't been scored.
///
/// Called once after folder hooks are established to process messages that
/// arrived before the add-in started (e.g., messages Outlook's junk filter
/// moved while Outlook was loading).
pub unsafe fn scan_existing_items(
    hooks: &[FolderHook],
    state: &Arc<Mutex<FolderHookState>>,
) {
    let debug_path = debug_log_path();

    let app_ptr = get_outlook_application();
    if app_ptr.is_null() {
        log_debug(&debug_path, "scan_existing_items: cannot get Outlook.Application");
        return;
    }

    let namespace = match crate::com_invoke::dispatch_invoke_method(
        app_ptr, "GetNamespace", &[VariantArg::BStr("MAPI")]
    ) {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(&debug_path, "scan_existing_items: cannot get MAPI namespace");
            release_dispatch(app_ptr);
            return;
        }
    };

    // Get the score field name and use_cached_scores from config
    let score_field = {
        let st = if let Ok(s) = state.lock() { s } else {
            release_dispatch(namespace);
            release_dispatch(app_ptr);
            return;
        };
        st.config.general.field_score_name.clone()
    };

    let use_cached_scores = {
        let st = if let Ok(s) = state.lock() { s } else {
            release_dispatch(namespace);
            release_dispatch(app_ptr);
            return;
        };
        st.config.filter.use_cached_scores
    };

    let max_items = state
        .lock()
        .map_or(0, |s| s.config.filter.startup_scan_max_items);

    for hook in hooks {
        // Skip calendar-only hooks (Inbox) — don't scan existing items there
        if hook.calendar_only || hook.spam_watch {
            log_debug(&debug_path, &format!(
                "scan_existing_items: skipping '{}' (calendar-only or spam-watch hook)", hook.folder_name
            ));
            continue;
        }
        scan_folder_items(
            &hook.items_ptr,
            &hook.folder_name,
            state,
            &score_field,
            &debug_path,
            use_cached_scores,
            max_items,
        );
    }

    release_dispatch(namespace);
    release_dispatch(app_ptr);
}

/// Iterate items in a folder's Items collection and process unscored ones.
unsafe fn scan_folder_items(
    items_ptr: &*mut c_void,
    folder_name: &str,
    state: &Arc<Mutex<FolderHookState>>,
    score_field: &str,
    debug_path: &str,
    use_cached_scores: bool,
    max_items: u32,
) {
    if items_ptr.is_null() {
        return;
    }

    // Get Items.Count
    let count_str = dispatch_get_string(*items_ptr, "Count");
    let count: i32 = match count_str {
        Some(ref s) => s.parse().unwrap_or(0),
        None => {
            // Try getting it as a dispatch property that returns a number
            // Use dispatch_get which returns VT_DISPATCH or null
            // Actually Items.Count returns VT_I4, need a different approach
            if let Some(c) = get_items_count(*items_ptr) { c } else {
                log_debug(debug_path, &format!(
                    "scan_folder_items: cannot get count for '{folder_name}'"
                ));
                return;
            }
        }
    };

    log_debug(debug_path, &format!(
        "scan_folder_items: '{folder_name}' has {count} items"
    ));
    log_pipe(debug_path, &format!(
        "STARTUP SCAN '{folder_name}' has {count} existing items to check"
    ));

    if count == 0 {
        return;
    }

    // Optionally limit the scan to the newest items (0 = no limit). New mail
    // is appended at the end of the collection, so scan the tail.
    let first = if max_items == 0 {
        1
    } else {
        (i64::from(count) - i64::from(max_items) + 1).max(1) as i32
    };
    // Paced mode: a timer walks the folder (start delay, then one item per
    // interval) so Outlook stays responsive.
    if start_paced_scan(*items_ptr, folder_name, state, score_field, use_cached_scores, first, count) {
        return;
    }
    if first > 1 {
        log_pipe(debug_path, &format!(
            "STARTUP SCAN '{folder_name}' limited to newest {max_items} of {count} items"
        ));
    }

    // Iterate items (1-based index in COM), newest first
    let mut processed = 0;
    let mut skipped = 0;
    for i in (first..=count).rev() {
        let item = get_items_item(*items_ptr, i);
        if item.is_null() {
            continue;
        }

        // Check if already scored (has the score field set)
        let has_score = check_has_score(item, score_field);
        
        // Build a temporary sink reference to reuse handle_item_add
        let temp_sink = FolderItemsSink {
            vtbl: &raw const FOLDER_SINK_VTBL,
            ref_count: AtomicU32::new(1),
            state: Arc::clone(state),
            folder_name: folder_name.to_string(),
            calendar_only: false,
            spam_watch: false,
        };

        // If has_score and use_cached_scores, still call handle_item_add
        // because it has bounce-back logic to re-move spam/unsure messages
        // that ended up back in the watch folder. We only skip fully-scored
        // ham messages to avoid re-processing them.
        if has_score && use_cached_scores {
            // Read the existing score - if ham, skip; if spam/unsure, re-move
            let existing_score = get_score_value(item, score_field);
            let state_guard = if let Ok(s) = temp_sink.state.lock() { s } else {
                release_dispatch(item);
                continue;
            };
            let unsure_threshold = state_guard.config.filter.unsure_threshold;
            drop(state_guard);
            
            if let Some(score) = existing_score {
                if score < unsure_threshold {
                    // Already scored as ham - skip
                    skipped += 1;
                    release_dispatch(item);
                    continue;
                }
                // Score is spam or unsure - go through handle_item_add for bounce-back
                log_debug(debug_path, &format!(
                    "  Scanned spam/unsure (score {score:.1}%), processing for bounce-back"
                ));
            } else {
                // Couldn't read score - go through handle_item_add
            }
        }

        handle_item_add(&temp_sink, item);
        processed += 1;

        // Items.Item() returned a reference we own; release it even if the
        // item was moved (Release on a moved item is valid). Leaking it keeps
        // the message open and exhausts Exchange's per-session limit.
        release_dispatch(item);
    }

    log_debug(debug_path, &format!(
        "scan_folder_items: '{folder_name}' processed={processed}, skipped={skipped} (already scored)"
    ));
    log_pipe(debug_path, &format!(
        "STARTUP SCAN '{folder_name}' done: processed={processed}, skipped={skipped} (already scored ham)"
    ));
}

/// Hook a single folder for ItemAdd events.
unsafe fn hook_single_folder(
    namespace: *mut c_void,
    folder_id: &FolderId,
    state: Arc<Mutex<FolderHookState>>,
    spam_watch: bool,
) -> Option<FolderHook> {
    let debug_path = debug_log_path();

    // Namespace.GetFolderFromID(EntryID, StoreID)
    let folder = match dispatch_invoke_2bstr(
        namespace,
        "GetFolderFromID",
        &folder_id.entry_id.0,
        &folder_id.store_id.0,
    ) {
        Some(p) if !p.is_null() => p,
        _ => {
            log_pipe(&debug_path, "HOOK Namespace.GetFolderFromID failed for configured watch folder");
            return None;
        }
    };

    // Get folder name for logging
    let folder_name = dispatch_get_string(folder, "Name")
        .unwrap_or_else(|| "Unknown".to_string());

    // FolderPath is "\\<store display name>\<folder>", which identifies the
    // account the folder lives in.
    let folder_path = dispatch_get_string(folder, "FolderPath")
        .unwrap_or_else(|| "<unknown path>".to_string());

    log_debug(&debug_path, &format!(
        "hook_single_folder: resolved folder '{}' path='{}' (entry_id={}.. store_id={}..)",
        folder_name,
        folder_path,
        folder_id.entry_id.0.chars().take(16).collect::<String>(),
        folder_id.store_id.0.chars().take(16).collect::<String>(),
    ));
    log_pipe(&debug_path, &format!(
        "HOOK TARGET '{folder_name}' path='{folder_path}'"
    ));

    // Get folder.Items collection
    let items = match dispatch_get(folder, "Items") {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(&debug_path, "hook_single_folder: cannot get Items collection");
            release_dispatch(folder);
            return None;
        }
    };

    // Release the folder (we keep Items alive)
    release_dispatch(folder);

    // Connect our sink to the Items collection's ItemsEvents connection point
    let (cp_ptr, cookie) = if let Some(result) = advise_items_event(items, state, &folder_name, false, spam_watch) { result } else {
        log_debug(&debug_path, "hook_single_folder: advise failed");
        log_pipe(&debug_path, &format!(
            "HOOK FAILED could not connect ItemAdd event sink to '{folder_name}'"
        ));
        release_dispatch(items);
        return None;
    };

    Some(FolderHook {
        items_ptr: items,
        connection_point: cp_ptr,
        cookie,
        folder_name,
        calendar_only: false,
        spam_watch,
    })
}

/// Hook a default Outlook folder by type constant (e.g., olFolderInbox = 6).
///
/// Uses Namespace.GetDefaultFolder(folder_type) to resolve the folder.
unsafe fn hook_default_folder(
    namespace: *mut c_void,
    folder_type: i32,
    state: Arc<Mutex<FolderHookState>>,
) -> Option<FolderHook> {
    let debug_path = debug_log_path();

    // Namespace.GetDefaultFolder(folder_type)
    let folder = match crate::com_invoke::dispatch_invoke_method(
        namespace, "GetDefaultFolder", &[VariantArg::I4(folder_type)]
    ) {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(&debug_path, &format!(
                "hook_default_folder: GetDefaultFolder({folder_type}) failed"
            ));
            return None;
        }
    };

    // Get folder name for logging
    let folder_name = dispatch_get_string(folder, "Name")
        .unwrap_or_else(|| format!("DefaultFolder({folder_type})"));

    log_debug(&debug_path, &format!(
        "hook_default_folder: resolved to '{folder_name}'"
    ));

    // Get folder.Items collection
    let items = match dispatch_get(folder, "Items") {
        Ok(p) if !p.is_null() => p,
        _ => {
            log_debug(&debug_path, "hook_default_folder: cannot get Items collection");
            release_dispatch(folder);
            return None;
        }
    };

    // Release the folder (we keep Items alive)
    release_dispatch(folder);

    // Connect our sink (calendar-only for default folder hooks)
    let (cp_ptr, cookie) = if let Some(result) = advise_items_event(items, state, &folder_name, true, false) { result } else {
        log_debug(&debug_path, "hook_default_folder: advise failed");
        release_dispatch(items);
        return None;
    };

    Some(FolderHook {
        items_ptr: items,
        connection_point: cp_ptr,
        cookie,
        folder_name,
        calendar_only: true,
        spam_watch: false,
    })
}

/// Connect our FolderItemsSink to the Items collection's event connection point.
///
/// Returns (IConnectionPoint*, cookie) on success.
unsafe fn advise_items_event(
    items_ptr: *mut c_void,
    state: Arc<Mutex<FolderHookState>>,
    folder_name: &str,
    calendar_only: bool,
    spam_watch: bool,
) -> Option<(*mut c_void, u32)> {
    // QI for IConnectionPointContainer on the Items collection
    let vtbl = *(items_ptr as *const *const [usize; 3]);
    let qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
        std::mem::transmute((*vtbl)[0]);

    let mut cpc_ptr: *mut c_void = ptr::null_mut();
    let hr = qi(items_ptr, &IID_ICONNECTION_POINT_CONTAINER, &raw mut cpc_ptr);
    if hr.0 != 0 || cpc_ptr.is_null() {
        return None;
    }

    // FindConnectionPoint for ItemsEvents
    let cpc_vtbl = *(cpc_ptr as *const *const IConnectionPointContainerVtbl);
    let mut cp_ptr: *mut c_void = ptr::null_mut();
    let hr = ((*cpc_vtbl).find_connection_point)(cpc_ptr, &IID_ITEMS_EVENTS, &raw mut cp_ptr);

    // Release CPC
    let cpc_release: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute((*cpc_vtbl).release);
    cpc_release(cpc_ptr);

    if hr.0 != 0 || cp_ptr.is_null() {
        return None;
    }

    // Create our sink
    let sink = Box::new(FolderItemsSink {
        vtbl: &raw const FOLDER_SINK_VTBL,
        ref_count: AtomicU32::new(1),
        state,
        folder_name: folder_name.to_string(),
        calendar_only,
        spam_watch,
    });
    let sink_ptr = Box::into_raw(sink).cast::<c_void>();

    // Advise
    let cp_vtbl = *(cp_ptr as *const *const IConnectionPointVtbl);
    let mut cookie: u32 = 0;
    let hr = ((*cp_vtbl).advise)(cp_ptr, sink_ptr, &raw mut cookie);

    if hr.0 != 0 {
        // Advise failed — release our sink
        folder_sink_release(sink_ptr);
        // Release CP
        let cp_release: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute((*cp_vtbl).release);
        cp_release(cp_ptr);
        return None;
    }

    Some((cp_ptr, cookie))
}

// ─── Low-level COM Utility Functions ─────────────────────────────────────────

/// Get the Outlook.Application IDispatch pointer via CoCreateInstance.
///
/// Since Outlook is already running (we're loaded in-process), this
/// connects to the existing running instance rather than starting a new one.
unsafe fn get_outlook_application() -> *mut c_void {
    // Prefer the trusted Application from OnConnection: items reached from a
    // CoCreateInstance Application are untrusted and can raise Outlook's
    // "program is trying to access email address information" prompt.
    let trusted = crate::com_invoke::trusted_application_addref();
    if !trusted.is_null() {
        return trusted;
    }
    if !crate::com_invoke::untrusted_fallback_allowed() {
        log_debug(&debug_log_path(), "get_outlook_application: no trusted Application and antivirus unhealthy; not creating an untrusted one");
        return ptr::null_mut();
    }
    // CLSID for Outlook.Application: {0006F03A-0000-0000-C000-000000000046}
    let outlook_clsid = GUID::from_u128(0x0006F03A_0000_0000_C000_000000000046);
    let iid_dispatch = GUID::from_u128(0x00020400_0000_0000_C000_000000000046);

    #[link(name = "ole32")]
    extern "system" {
        fn CoCreateInstance(
            rclsid: *const GUID,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> i32;
    }

    let mut app_ptr: *mut c_void = ptr::null_mut();
    let hr = CoCreateInstance(
        &raw const outlook_clsid,
        ptr::null_mut(),
        4, // CLSCTX_LOCAL_SERVER
        &raw const iid_dispatch,
        &raw mut app_ptr,
    );

    if hr != 0 || app_ptr.is_null() {
        log_debug(&debug_log_path(), &format!(
            "get_outlook_application: CoCreateInstance failed hr={hr:#X}"
        ));
        return ptr::null_mut();
    }

    app_ptr
}

/// Raw IDispatch vtable pointer type (for direct invoke calls).
type IDispatchVtblRaw = IDispatchVtbl;

extern "system" {
    fn SysAllocString(psz: *const u16) -> *mut u16;
    fn SysFreeString(bstr: *mut u16);
}

unsafe fn sys_alloc_string_local(s: &str) -> *mut u16 {
    let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    SysAllocString(wide.as_ptr())
}

/// Release a COM dispatch pointer.
unsafe fn release_dispatch(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let vtbl = *(ptr as *const *const [usize; 3]);
    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute((*vtbl)[2]);
    release(ptr);
}

/// AddRef a COM dispatch pointer (increment reference count).
/// Used when queuing a mail_item pointer for deferred processing.
unsafe fn addref_dispatch(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let vtbl = *(ptr as *const *const [usize; 3]);
    let addref: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute((*vtbl)[1]);
    addref(ptr);
}

/// Get a DISPID by name on a raw IDispatch pointer.
unsafe fn get_dispid_on(disp: *mut c_void, name: &str) -> Option<i32> {
    if disp.is_null() {
        return None;
    }
    let vtbl = *(disp as *const *const IDispatchVtbl);
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut name_ptr = PCWSTR(wide.as_ptr());
    let mut dispid: i32 = 0;

    let hr = ((*vtbl).get_ids_of_names)(
        disp,
        &GUID::from_u128(0),
        &raw mut name_ptr,
        1,
        0,
        &raw mut dispid,
    );

    if hr.0 == 0 {
        Some(dispid)
    } else {
        None
    }
}

/// Invoke a method with two BSTR arguments and return an IDispatch pointer.
///
/// Used for Namespace.GetFolderFromID(EntryID, StoreID).
unsafe fn dispatch_invoke_2bstr(
    disp: *mut c_void,
    method_name: &str,
    arg1: &str,
    arg2: &str,
) -> Option<*mut c_void> {
    let dispid = get_dispid_on(disp, method_name)?;
    let vtbl = *(disp as *const *const IDispatchVtbl);

    // COM args are in reverse order
    let bstr1 = sys_alloc_string_local(arg1);
    let bstr2 = sys_alloc_string_local(arg2);

    let mut args = [Variant::default(), Variant::default()];
    // Reversed: arg2 first (index 0 = last positional arg in COM)
    args[0].vt = 8; // VT_BSTR
    *(args[0].data.as_mut_ptr().cast::<*mut u16>()) = bstr2;
    args[1].vt = 8; // VT_BSTR
    *(args[1].data.as_mut_ptr().cast::<*mut u16>()) = bstr1;

    let mut params = DispParams {
        rgvarg: args.as_mut_ptr(),
        rgdispid_named_args: ptr::null_mut(),
        c_args: 2,
        c_named_args: 0,
    };

    let mut result = Variant::default();
    let hr = ((*vtbl).invoke)(
        disp,
        dispid,
        &GUID::from_u128(0),
        0,
        1, // DISPATCH_METHOD
        &raw mut params,
        &raw mut result,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    SysFreeString(bstr1);
    SysFreeString(bstr2);

    if hr.0 != 0 {
        log_pipe(&debug_log_path(), &format!(
            "COM {} failed: HRESULT={:#X} (entry_id len={} starts '{}', store_id len={} starts '{}')",
            method_name, hr.0 as u32,
            arg1.len(), &arg1[..arg1.len().min(8)],
            arg2.len(), &arg2[..arg2.len().min(8)]
        ));
        return None;
    }

    if result.vt == VT_DISPATCH {
        let ptr = *(result.data.as_ptr().cast::<*mut c_void>());
        Some(ptr)
    } else {
        None
    }
}

/// Invoke UserProperties.Find(name) — returns dispatch pointer or null.
unsafe fn dispatch_invoke_with_bstr(
    disp: *mut c_void,
    method_name: &str,
    arg: &str,
) -> *mut c_void {
    let dispid = match get_dispid_on(disp, method_name) {
        Some(id) => id,
        None => return ptr::null_mut(),
    };
    let vtbl = *(disp as *const *const IDispatchVtbl);

    let bstr = sys_alloc_string_local(arg);
    let mut variant_arg = Variant::default();
    variant_arg.vt = 8; // VT_BSTR
    *(variant_arg.data.as_mut_ptr().cast::<*mut u16>()) = bstr;

    let mut params = DispParams {
        rgvarg: &raw mut variant_arg,
        rgdispid_named_args: ptr::null_mut(),
        c_args: 1,
        c_named_args: 0,
    };

    let mut result = Variant::default();
    let hr = ((*vtbl).invoke)(
        disp,
        dispid,
        &GUID::from_u128(0),
        0,
        1, // DISPATCH_METHOD
        &raw mut params,
        &raw mut result,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    SysFreeString(bstr);

    if hr.0 != 0 || result.vt != VT_DISPATCH {
        return ptr::null_mut();
    }

    *(result.data.as_ptr().cast::<*mut c_void>())
}

/// Call UserProperties.Add(Name, Type) where Type is olNumber=1.
unsafe fn dispatch_add_property(
    user_props: *mut c_void,
    name: &str,
    prop_type: i32,
) -> *mut c_void {
    let dispid = match get_dispid_on(user_props, "Add") {
        Some(id) => id,
        None => return ptr::null_mut(),
    };
    let vtbl = *(user_props as *const *const IDispatchVtbl);

    let bstr = sys_alloc_string_local(name);

    // Args in reverse: type first (index 0), name second (index 1)
    let mut args = [Variant::default(), Variant::default()];
    args[0].vt = 3; // VT_I4
    *(args[0].data.as_mut_ptr().cast::<i32>()) = prop_type;
    args[1].vt = 8; // VT_BSTR
    *(args[1].data.as_mut_ptr().cast::<*mut u16>()) = bstr;

    let mut params = DispParams {
        rgvarg: args.as_mut_ptr(),
        rgdispid_named_args: ptr::null_mut(),
        c_args: 2,
        c_named_args: 0,
    };

    let mut result = Variant::default();
    let hr = ((*vtbl).invoke)(
        user_props,
        dispid,
        &GUID::from_u128(0),
        0,
        1,
        &raw mut params,
        &raw mut result,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    SysFreeString(bstr);

    if hr.0 != 0 || result.vt != VT_DISPATCH {
        return ptr::null_mut();
    }

    *(result.data.as_ptr().cast::<*mut c_void>())
}

/// Set a float property via IDispatch PROPERTYPUT.
unsafe fn set_variant_property(disp: *mut c_void, name: &str, value: f64) {
    let dispid = match get_dispid_on(disp, name) {
        Some(id) => id,
        None => return,
    };
    let vtbl = *(disp as *const *const IDispatchVtbl);

    let mut arg = Variant::default();
    arg.vt = 5; // VT_R8 (double)
    *(arg.data.as_mut_ptr().cast::<f64>()) = value;

    let mut named_arg: i32 = -3; // DISPID_PROPERTYPUT

    let mut params = DispParams {
        rgvarg: &raw mut arg,
        rgdispid_named_args: &raw mut named_arg,
        c_args: 1,
        c_named_args: 1,
    };

    let _hr = ((*vtbl).invoke)(
        disp,
        dispid,
        &GUID::from_u128(0),
        0,
        4, // DISPATCH_PROPERTYPUT
        &raw mut params,
        ptr::null_mut(),
        ptr::null_mut(),
        ptr::null_mut(),
    );
}

// ─── Debug Logging ───────────────────────────────────────────────────────────

/// Update the folder_sink verbosity level from config.
///
/// Called when the addin starts up or when config is reloaded.
/// - `0` = no folder_sink debug logging (silent)
/// - `1` = important messages only (errors, folder hook setup)
/// - `2` = full verbose trace (every ItemAdd event, scoring details)
pub fn set_verbose_level(level: u32) {
    FOLDER_SINK_VERBOSE.store(level, Ordering::Relaxed);
}

fn debug_log_path() -> String {
    let data_dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
    format!("{data_dir}\\SpamBayes\\folder_monitor.log")
}

/// Log a debug message to folder_monitor.log.
///
/// Only writes when `FOLDER_SINK_VERBOSE >= 2` (verbose/debug mode).
/// Use `log_debug_important` for messages that should appear at level 1+.
fn log_debug(path: &str, msg: &str) {
    if FOLDER_SINK_VERBOSE.load(Ordering::Relaxed) < 2 {
        return;
    }
    write_log_line(path, msg);
}

/// Log a pipeline milestone to folder_monitor.log, regardless of verbosity.
///
/// Used for the "pickup → processing → action" trail so that a user whose
/// verbosity is 0 can still see why a message was or was not filtered.
/// Lines are tagged `[PIPE]` so they can be grepped out of the verbose trace.
fn log_pipe(path: &str, msg: &str) {
    let level = FOLDER_SINK_VERBOSE.load(Ordering::Relaxed);
    if level == 0 && !pipe_line_shown_at_level_0(msg) {
        return;
    }
    write_log_line(path, &format!("[PIPE] {msg}"));
}
/// Prefixes of `[PIPE]` lines that are still written at verbosity 0.
///
/// Level 0 keeps failures, warnings, bounce handling, training results and the
/// startup summary. The per-message trail (PICKUP, CLASSIFY, ACTION, MOVE OK,
/// SKIP, DONE, CONFIG, PACED ...) needs level 1 or higher; at level 0 each
/// handled message gets a single `OUTCOME` line instead.
fn pipe_line_shown_at_level_0(msg: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "OUTCOME", "STARTUP build=", "STARTUP NOT WATCHING", "HOOKS ACTIVE", "CLASSIFIER", "WARNING",
        "HOOK FAILED", "MOVE FAILED", "CLASSIFY FAILED", "ACTION SKIPPED",
        "BOUNCE", "CACHED", "RECOVERY", "MANUAL SPAM", "COM ", "SHOW CLUES",
    ];
    PREFIXES.iter().any(|p| msg.starts_with(p))
}
/// Write the single per-message result line used at verbosity 0.
///
/// Called after the move/copy result is known. At level 1+ the `[PIPE]`
/// trail already says the same thing, so nothing is written here.
fn log_outcome(path: &str, msg: &str) {
    if FOLDER_SINK_VERBOSE.load(Ordering::Relaxed) == 0 {
        write_log_line(path, &format!("[PIPE] OUTCOME {msg}"));
    }
}

/// Public entry point for other modules to write a `[PIPE]` line.
pub fn pipeline_log(msg: &str) {
    log_pipe(&debug_log_path(), msg);
}

/// Path of `folder_monitor.log`, for callers that pass a log path through
/// (e.g. the Spam/Not Spam buttons calling [`move_item_to_folder`]).
pub fn pipeline_log_path() -> String {
    debug_log_path()
}

/// Public entry point for the single verbosity-0 `OUTCOME` line.
pub fn pipeline_outcome(msg: &str) {
    log_outcome(&debug_log_path(), msg);
}

/// Text of the `SHOW CLUES` line (shown at every verbosity level).
/// `thresholds` is `(spam, unsure)` in percent; `None` omits the class.
pub fn show_clues_log_text(
    subject: &str,
    sender: &str,
    score_pct: f64,
    thresholds: Option<(f64, f64)>,
) -> String {
    let class = match thresholds {
        Some((spam, _)) if score_pct >= spam => "Spam ",
        Some((_, unsure)) if score_pct >= unsure => "Unsure ",
        Some(_) => "Ham ",
        None => "",
    };
    format!("SHOW CLUES '{subject}' from '{sender}' -> {class}{score_pct:.2}%")
}

/// Move result of a Spam/Not Spam button click, for [`button_outcome_text`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonMove {
    Moved,
    Failed,
    NoDestination,
    /// Deliberately not moved (e.g. rejected by training protection).
    LeftInPlace,
}

/// Text of the verbosity-0 `OUTCOME MANUAL ...` line for a button click.
/// `training` is `Err(reason)` when the message was not learned.
pub fn button_outcome_text(
    is_spam: bool,
    training: Result<(), &str>,
    moved: ButtonMove,
    subject: &str,
    sender: &str,
) -> String {
    let button = if is_spam { "Spam" } else { "Not Spam" };
    let trained = match training {
        Ok(()) => format!("trained as {}", if is_spam { "spam" } else { "ham" }),
        Err(reason) => format!("NOT trained ({reason})"),
    };
    let moved = match moved {
        ButtonMove::Moved => "moved",
        ButtonMove::Failed => "MOVE FAILED, left in place",
        ButtonMove::NoDestination => "NOT MOVED (no destination folder configured)",
        ButtonMove::LeftInPlace => "left in place",
    };
    format!("MANUAL {button} button -> {trained}, {moved}: '{subject}' from '{sender}'")
}

/// Log an important message (errors, lifecycle events) to folder_monitor.log.
///
/// Writes when `FOLDER_SINK_VERBOSE >= 1`.
fn log_debug_important(path: &str, msg: &str) {
    if FOLDER_SINK_VERBOSE.load(Ordering::Relaxed) < 1 {
        return;
    }
    write_log_line(path, msg);
}

/// Set once the previous session's log has been rotated out of the way.
static LOG_ROTATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Start a clean `folder_monitor.log` for this Outlook launch.
///
/// On the first write of the process the existing log is renamed to
/// `folder_monitor.prev.log`, replacing any older copy, so only the current and
/// the previous launch are kept. If the rename fails the old log is truncated.
fn rotate_log_once(path: &str) {
    if LOG_ROTATED.swap(true, Ordering::SeqCst) {
        return;
    }
    let log = std::path::Path::new(path);
    if !log.exists() {
        return;
    }
    let prev = log.with_file_name("folder_monitor.prev.log");
    let _ = std::fs::remove_file(&prev);
    if std::fs::rename(log, &prev).is_err() {
        let _ = std::fs::File::create(log);
    }
}
fn write_log_line(path: &str, msg: &str) {
    use std::io::Write;
    if path.ends_with("folder_monitor.log") {
        rotate_log_once(path);
    }
    // Format as YYYY-MM-DD HH:MM:SS (approximate from epoch)
    // Local wall-clock time (not UTC), so entries match the user's clock.
    let local = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let (hours, minutes, seconds) = (local.wHour, local.wMinute, local.wSecond);
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "[{hours:02}:{minutes:02}:{seconds:02}] {msg}"));
}

// ─── Items Collection Helpers ────────────────────────────────────────────────

/// Get Items.Count as an i32.
unsafe fn get_items_count(items: *mut c_void) -> Option<i32> {
    let dispid = get_dispid_on(items, "Count")?;
    let vtbl = *(items as *const *const IDispatchVtbl);

    let mut params = DispParams {
        rgvarg: ptr::null_mut(),
        rgdispid_named_args: ptr::null_mut(),
        c_args: 0,
        c_named_args: 0,
    };

    let mut result = Variant::default();
    let hr = ((*vtbl).invoke)(
        items,
        dispid,
        &GUID::from_u128(0),
        0,
        2, // DISPATCH_PROPERTYGET
        &raw mut params,
        &raw mut result,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    if hr.0 != 0 {
        return None;
    }

    // Count is VT_I4 (3)
    if result.vt == 3 {
        let val = *(result.data.as_ptr().cast::<i32>());
        Some(val)
    } else {
        None
    }
}

/// Get Items.Item(index) — returns an IDispatch pointer to the mail item.
/// Index is 1-based.
unsafe fn get_items_item(items: *mut c_void, index: i32) -> *mut c_void {
    let dispid = match get_dispid_on(items, "Item") {
        Some(id) => id,
        None => return ptr::null_mut(),
    };
    let vtbl = *(items as *const *const IDispatchVtbl);

    let mut arg = Variant::default();
    arg.vt = 3; // VT_I4
    *(arg.data.as_mut_ptr().cast::<i32>()) = index;

    let mut params = DispParams {
        rgvarg: &raw mut arg,
        rgdispid_named_args: ptr::null_mut(),
        c_args: 1,
        c_named_args: 0,
    };

    let mut result = Variant::default();
    let hr = ((*vtbl).invoke)(
        items,
        dispid,
        &GUID::from_u128(0),
        0,
        1, // DISPATCH_METHOD
        &raw mut params,
        &raw mut result,
        ptr::null_mut(),
        ptr::null_mut(),
    );

    if hr.0 != 0 || result.vt != VT_DISPATCH {
        return ptr::null_mut();
    }

    *(result.data.as_ptr().cast::<*mut c_void>())
}

/// Check if a MailItem already has a spam score set in UserProperties.
unsafe fn check_has_score(mail_item: *mut c_void, score_field: &str) -> bool {
    let user_props = match dispatch_get(mail_item, "UserProperties") {
        Ok(p) if !p.is_null() => p,
        _ => return false,
    };

    let prop = dispatch_invoke_with_bstr(user_props, "Find", score_field);
    release_dispatch(user_props);

    if prop.is_null() {
        return false;
    }

    // Property exists — check if it has a value
    release_dispatch(prop);
    true
}

/// Get the numeric score value from a MailItem's UserProperties.
/// Returns None if the property doesn't exist or can't be read as a number.
unsafe fn get_score_value(mail_item: *mut c_void, score_field: &str) -> Option<f64> {
    let user_props = match dispatch_get(mail_item, "UserProperties") {
        Ok(p) if !p.is_null() => p,
        _ => return None,
    };

    let prop = dispatch_invoke_with_bstr(user_props, "Find", score_field);
    release_dispatch(user_props);

    if prop.is_null() {
        return None;
    }

    // Read the Value property as a string and parse as f64
    let value_str = dispatch_get_string(prop, "Value");
    release_dispatch(prop);

    value_str.and_then(|s| s.parse::<f64>().ok())
}

// ─── MapiCleanupProvider (Spam Auto-Cleanup) ─────────────────────────────────

use crate::filter::{CleanupMessage, CleanupProvider, FieldValue};
use spambayes_mapi::MsgStoreError;

/// A MAPI-based cleanup message wrapping an Outlook MailItem COM pointer.
///
/// Implements [`CleanupMessage`] by reading the cleanup timestamp from
/// UserProperties and calling MailItem.Delete().
struct MapiCleanupMessage {
    /// The MailItem IDispatch pointer. Released once in `Drop`, then nulled.
    mail_item: *mut c_void,
    /// Shared with the batch provider; incremented on each successful delete
    /// so the provider can tell how far the collection shifted.
    deleted_counter: Option<Arc<AtomicU32>>,
}

/// Number of `MapiCleanupMessage` releases (test seam).
#[cfg(test)]
static CLEANUP_RELEASE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Release a cleanup MailItem pointer. Under test this only counts the call.
unsafe fn release_cleanup_item(p: *mut c_void) {
    #[cfg(test)]
    {
        CLEANUP_RELEASE_COUNT.fetch_add(1, Ordering::SeqCst);
        let _ = p;
    }
    #[cfg(not(test))]
    release_dispatch(p);
}

impl Drop for MapiCleanupMessage {
    fn drop(&mut self) {
        if !self.mail_item.is_null() {
            unsafe { release_cleanup_item(self.mail_item) };
            self.mail_item = ptr::null_mut();
        }
    }
}

impl CleanupMessage for MapiCleanupMessage {
    fn get_field(&self, name: &str) -> Option<FieldValue> {
        unsafe {
            // ReceivedTime is a standard MailItem property (not UserProperty).
            // Outlook returns it as a string like "7/10/2025 3:45:00 PM" via
            // IDispatch. We read it as a string and convert to a Unix timestamp.
            if name == "ReceivedTime" {
                return self.get_received_time_as_timestamp();
            }

            // SpamBayesCleanupTimestamp: try PropertyAccessor first (persists
            // on Exchange/OST stores), then fall back to UserProperties.Find
            // for backwards compatibility with PST stores or older messages.
            if name == "SpamBayesCleanupTimestamp" {
                if let Some(val) = self.get_cleanup_timestamp_via_property_accessor() {
                    return Some(val);
                }
                // Fall through to UserProperties.Find for legacy messages
            }

            let user_props = dispatch_get(self.mail_item, "UserProperties").ok()?;
            if user_props.is_null() {
                return None;
            }
            let prop = dispatch_invoke_with_bstr(user_props, "Find", name);
            release_dispatch(user_props);
            if prop.is_null() {
                return None;
            }
            let value_str = dispatch_get_string(prop, "Value");
            release_dispatch(prop);
            // Try to parse as integer (timestamp) first, then float
            value_str.and_then(|s| {
                if let Ok(i) = s.parse::<i64>() {
                    Some(FieldValue::Integer(i))
                } else if let Ok(f) = s.parse::<f64>() {
                    Some(FieldValue::Float(f))
                } else {
                    Some(FieldValue::String(s))
                }
            })
        }
    }

    fn delete(&mut self) -> Result<(), MsgStoreError> {
        unsafe {
            match crate::com_invoke::dispatch_invoke_method(self.mail_item, "Delete", &[]) {
                Ok(p) => {
                    release_dispatch(p);
                    if let Some(c) = &self.deleted_counter {
                        c.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(())
                }
                Err(_) => Err(MsgStoreError::ReadOnly("cleanup delete failed".to_string())),
            }
        }
    }
}

impl MapiCleanupMessage {
    /// Read `SpamBayesCleanupTimestamp` via PropertyAccessor.GetProperty using
    /// the PS_PUBLIC_STRINGS named property schema.
    ///
    /// The write side (task 3.1) stores the value as VT_BSTR containing a
    /// decimal string of the Unix timestamp. This reader handles:
    /// - VT_BSTR (8): parse the string as i64
    /// - VT_R8 (5): cast the double to i64
    /// - VT_I4 (3): read as i32, widen to i64
    /// - VT_I8 (20): read directly as i64
    ///
    /// Returns `None` if PropertyAccessor is unavailable or the property is
    /// not found (e.g., on PST stores or messages written before the fix).
    unsafe fn get_cleanup_timestamp_via_property_accessor(&self) -> Option<FieldValue> {
        let prop_accessor = dispatch_get(self.mail_item, "PropertyAccessor").ok()?;
        if prop_accessor.is_null() {
            return None;
        }

        let schema = "http://schemas.microsoft.com/mapi/string/{00020329-0000-0000-C000-000000000046}/SpamBayesCleanupTimestamp";

        let dispid = if let Some(id) = get_dispid_on(prop_accessor, "GetProperty") { id } else {
            release_dispatch(prop_accessor);
            return None;
        };

        let vtbl = *(prop_accessor as *const *const IDispatchVtblRaw);

        let mut schema_variant = Variant::default();
        schema_variant.vt = 8; // VT_BSTR
        let bstr = sys_alloc_string_local(schema);
        *(schema_variant.data.as_mut_ptr().cast::<*mut u16>()) = bstr;

        let mut params = DispParams {
            rgvarg: &raw mut schema_variant,
            rgdispid_named_args: ptr::null_mut(),
            c_args: 1,
            c_named_args: 0,
        };

        let mut result = Variant::default();
        let hr = ((*vtbl).invoke)(
            prop_accessor,
            dispid,
            &GUID::from_u128(0),
            0,
            1, // DISPATCH_METHOD
            &raw mut params,
            &raw mut result,
            ptr::null_mut(),
            ptr::null_mut(),
        );

        SysFreeString(bstr);
        release_dispatch(prop_accessor);

        if hr.0 != 0 {
            // Property not found or other error — fall back to UserProperties
            return None;
        }

        // VT_BSTR (8): decimal string of Unix timestamp (written by task 3.1)
        if result.vt == 8 {
            let bstr_ptr = *(result.data.as_ptr().cast::<*const u16>());
            if !bstr_ptr.is_null() {
                let len_ptr = bstr_ptr.cast::<u8>().sub(4).cast::<u32>();
                let byte_len = *len_ptr as usize;
                let char_len = byte_len / 2;
                let slice = std::slice::from_raw_parts(bstr_ptr, char_len);
                let s = String::from_utf16_lossy(slice);
                SysFreeString(bstr_ptr.cast_mut());
                if let Ok(ts) = s.parse::<i64>() {
                    return Some(FieldValue::Integer(ts));
                }
            }
        }

        // VT_R8 (5): double — cast to i64
        if result.vt == 5 {
            let val = *(result.data.as_ptr().cast::<f64>());
            return Some(FieldValue::Integer(val as i64));
        }

        // VT_I4 (3): 32-bit integer — widen to i64
        if result.vt == 3 {
            let val = *(result.data.as_ptr().cast::<i32>());
            return Some(FieldValue::Integer(i64::from(val)));
        }

        // VT_I8 (20): 64-bit integer — read directly
        if result.vt == 20 {
            let val = *(result.data.as_ptr().cast::<i64>());
            return Some(FieldValue::Integer(val));
        }

        None
    }

    /// Read MailItem.ReceivedTime and convert the OLE Automation date to a
    /// Unix timestamp (seconds since 1970-01-01).
    ///
    /// Outlook's ReceivedTime is a VT_DATE internally (days since 1899-12-30).
    /// We read it via PropertyAccessor using the MAPI property tag for
    /// PR_MESSAGE_DELIVERY_TIME, which reliably returns as a float even on
    /// Exchange stores.
    unsafe fn get_received_time_as_timestamp(&self) -> Option<FieldValue> {
        // Use PropertyAccessor.GetProperty with the MAPI schema for
        // PR_MESSAGE_DELIVERY_TIME (0x0E060040 = PT_SYSTIME).
        // This returns a VT_DATE (OLE Automation double) reliably.
        let prop_accessor = dispatch_get(self.mail_item, "PropertyAccessor").ok()?;
        if prop_accessor.is_null() {
            return None;
        }

        // PR_MESSAGE_DELIVERY_TIME schema — works on all store types
        let schema = "http://schemas.microsoft.com/mapi/proptag/0x0E060040";

        let dispid = get_dispid_on(prop_accessor, "GetProperty")?;
        let vtbl = *(prop_accessor as *const *const IDispatchVtbl);

        let mut schema_variant = Variant::default();
        schema_variant.vt = 8; // VT_BSTR
        let bstr = sys_alloc_string_local(schema);
        *(schema_variant.data.as_mut_ptr().cast::<*mut u16>()) = bstr;

        let mut params = DispParams {
            rgvarg: &raw mut schema_variant,
            rgdispid_named_args: ptr::null_mut(),
            c_args: 1,
            c_named_args: 0,
        };

        let mut result = Variant::default();
        let hr = ((*vtbl).invoke)(
            prop_accessor,
            dispid,
            &GUID::from_u128(0),
            0,
            1, // DISPATCH_METHOD
            &raw mut params,
            &raw mut result,
            ptr::null_mut(),
            ptr::null_mut(),
        );

        SysFreeString(bstr);
        release_dispatch(prop_accessor);

        if hr.0 != 0 {
            return None;
        }

        // VT_DATE = 7 (OLE Automation date as f64: days since 1899-12-30)
        if result.vt == 7 {
            let ole_date = *(result.data.as_ptr().cast::<f64>());
            if ole_date > 0.0 {
                // OLE date epoch: 1899-12-30 → Unix epoch: 1970-01-01 = 25569 days
                let unix_timestamp = ((ole_date - 25569.0) * 86400.0) as i64;
                return Some(FieldValue::Integer(unix_timestamp));
            }
        }

        // VT_BSTR = 8 (sometimes returned as a date string)
        if result.vt == 8 {
            let bstr_ptr = *(result.data.as_ptr().cast::<*const u16>());
            if !bstr_ptr.is_null() {
                let len_ptr = bstr_ptr.cast::<u8>().sub(4).cast::<u32>();
                let byte_len = *len_ptr as usize;
                let char_len = byte_len / 2;
                let slice = std::slice::from_raw_parts(bstr_ptr, char_len);
                let s = String::from_utf16_lossy(slice);
                SysFreeString(bstr_ptr.cast_mut());

                // Try parsing as OLE date float
                if let Ok(ole_date) = s.parse::<f64>() {
                    if ole_date > 0.0 {
                        let unix_timestamp = ((ole_date - 25569.0) * 86400.0) as i64;
                        return Some(FieldValue::Integer(unix_timestamp));
                    }
                }

                // Try parsing as date string
                if let Some(ts) = parse_outlook_date_string(&s) {
                    return Some(FieldValue::Integer(ts));
                }
            }
        }

        // VT_R8 = 5 (double — some stores return this instead of VT_DATE)
        if result.vt == 5 {
            let ole_date = *(result.data.as_ptr().cast::<f64>());
            if ole_date > 0.0 {
                let unix_timestamp = ((ole_date - 25569.0) * 86400.0) as i64;
                return Some(FieldValue::Integer(unix_timestamp));
            }
        }

        None
    }
}

/// Parse a date string from Outlook into a Unix timestamp.
///
/// Handles common formats:
/// - "M/D/YYYY H:MM:SS AM/PM" (US locale)
/// - "D/M/YYYY H:MM:SS" (EU locale)
/// - "YYYY-MM-DD HH:MM:SS" (ISO)
///
/// Returns None if the string can't be parsed.
fn parse_outlook_date_string(s: &str) -> Option<i64> {
    // Try ISO format first: "YYYY-MM-DD..."
    if s.len() >= 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
        let year: i64 = s[0..4].parse().ok()?;
        let month: i64 = s[5..7].parse().ok()?;
        let day: i64 = s[8..10].parse().ok()?;
        if year >= 1970 && month >= 1 && month <= 12 && day >= 1 && day <= 31 {
            return Some(date_to_unix_timestamp(year, month, day));
        }
    }

    // Try US format: "M/D/YYYY..." (split on space to get date portion)
    let date_part = s.split_whitespace().next()?;
    let parts: Vec<&str> = date_part.split('/').collect();
    if parts.len() == 3 {
        let month: i64 = parts[0].parse().ok()?;
        let day: i64 = parts[1].parse().ok()?;
        let year: i64 = parts[2].parse().ok()?;
        if year >= 1970 && month >= 1 && month <= 12 && day >= 1 && day <= 31 {
            return Some(date_to_unix_timestamp(year, month, day));
        }
    }

    None
}

/// Convert a year/month/day to a Unix timestamp (seconds since 1970-01-01 00:00:00 UTC).
/// Uses a simplified calculation (ignores time-of-day).
fn date_to_unix_timestamp(year: i64, month: i64, day: i64) -> i64 {
    // Days from 1970-01-01 to the given date using a standard algorithm.
    let mut y = year;
    let mut m = month;
    if m <= 2 {
        y -= 1;
        m += 12;
    }
    // Modified Julian Day Number calculation
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * (m - 3) + 2) / 5 + day - 719469;
    days * 86400
}

/// MAPI-based provider for the spam auto-cleanup operation.
///
/// Opens the spam folder via the Outlook Object Model and enumerates
/// messages for cleanup scanning.
pub struct MapiCleanupProvider {
    /// The Outlook Application pointer (for accessing MAPI namespace).
    app_ptr: Option<*mut c_void>,
    /// Batch state: the (possibly restricted) Items collection. Released in `Drop`.
    items: *mut c_void,
    /// Batch state: shared count of successful deletes by returned messages.
    deleted_counter: Arc<AtomicU32>,
    /// Batch state: items returned by the previous `next_batch` call.
    last_returned: u32,
    /// Batch state: items that stay in the collection (not deleted) and
    /// must be skipped when restarting from `GetFirst`.
    kept: u32,
    /// Batch state: next call must restart from `GetFirst`.
    restart: bool,
    /// Batch state: collection exhausted.
    finished: bool,
}

/// Maximum number of cleanup items opened per batch tick.
pub const CLEANUP_BATCH_SIZE: usize = 200;

/// Minimum interval between runs that skip the `ReceivedTime` pre-filter
/// so items without `ReceivedTime` get evaluated (24 hours, in seconds).
pub const FULL_SCAN_INTERVAL: i64 = 24 * 60 * 60;

/// Unix time (seconds) of the last run that skipped the pre-filter.
static LAST_FULL_SCAN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Set once the Restrict fallback has been logged.
static RESTRICT_FALLBACK_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Format a local date/time as Outlook's `Restrict` expects:
/// `MM/dd/yyyy hh:mm AM/PM` (US format, 12-hour clock). `hour24` is 0..=23.
#[must_use]
pub fn format_restrict_date(year: u16, month: u16, day: u16, hour24: u16, minute: u16) -> String {
    let (h12, ampm) = match hour24 {
        0 => (12, "AM"),
        1..=11 => (hour24, "AM"),
        12 => (12, "PM"),
        _ => (hour24 - 12, "PM"),
    };
    format!("{month:02}/{day:02}/{year:04} {h12:02}:{minute:02} {ampm}")
}

/// Build the `Restrict` filter for a cutoff given as local date/time parts.
#[must_use]
pub fn build_restrict_filter(year: u16, month: u16, day: u16, hour24: u16, minute: u16) -> String {
    format!(
        "[ReceivedTime] <= '{}'",
        format_restrict_date(year, month, day, hour24, minute)
    )
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct RawSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct RawFileTime {
    low: u32,
    high: u32,
}

extern "system" {
    fn FileTimeToSystemTime(ft: *const RawFileTime, st: *mut RawSystemTime) -> i32;
    fn SystemTimeToTzSpecificLocalTime(
        tz: *const c_void,
        utc: *const RawSystemTime,
        local: *mut RawSystemTime,
    ) -> i32;
}

/// Build the Restrict filter for a Unix cutoff, expressed in local time.
///
/// The cutoff is rounded up to the next minute so the pre-filter is a
/// superset of the exact retention check.
fn restrict_filter_for_cutoff(cutoff: i64) -> Option<String> {
    let rounded = cutoff.checked_add(59)?.checked_div(60)?.checked_mul(60)?;
    let ticks = rounded.checked_add(11_644_473_600)?.checked_mul(10_000_000)?;
    if ticks < 0 {
        return None;
    }
    let ft = RawFileTime {
        low: (ticks as u64 & 0xFFFF_FFFF) as u32,
        high: ((ticks as u64) >> 32) as u32,
    };
    let mut utc = RawSystemTime::default();
    let mut local = RawSystemTime::default();
    unsafe {
        if FileTimeToSystemTime(&raw const ft, &raw mut utc) == 0 {
            return None;
        }
        if SystemTimeToTzSpecificLocalTime(ptr::null(), &raw const utc, &raw mut local) == 0 {
            return None;
        }
    }
    Some(build_restrict_filter(local.year, local.month, local.day, local.hour, local.minute))
}

impl MapiCleanupProvider {
    /// Create a new provider. `app_ptr` is the stored Application IDispatch.
    #[must_use]
    pub fn new(app_ptr: Option<*mut c_void>) -> Self {
        Self {
            app_ptr,
            items: ptr::null_mut(),
            deleted_counter: Arc::new(AtomicU32::new(0)),
            last_returned: 0,
            kept: 0,
            restart: true,
            finished: false,
        }
    }

    /// Release the batch `Items` pointer, if any.
    fn release_items(&mut self) {
        if !self.items.is_null() {
            unsafe { release_dispatch(self.items) };
            self.items = ptr::null_mut();
        }
    }

    /// Open the spam folder's `Items` collection (owned reference).
    unsafe fn open_items(&self, folder_id: &FolderId) -> Result<*mut c_void, MsgStoreError> {
        let fresh = get_outlook_application();
        let (app, release_app) = if fresh.is_null() {
            match self.app_ptr {
                Some(p) if !p.is_null() => (p, false),
                _ => {
                    return Err(MsgStoreError::ReadOnly(
                        "cannot get Outlook Application".to_string(),
                    ))
                }
            }
        } else {
            (fresh, true)
        };
        let done = |r: Result<*mut c_void, MsgStoreError>| {
            if release_app {
                release_dispatch(app);
            }
            r
        };

        let namespace = match crate::com_invoke::dispatch_invoke_method(
            app,
            "GetNamespace",
            &[VariantArg::BStr("MAPI")],
        ) {
            Ok(p) if !p.is_null() => p,
            _ => return done(Err(MsgStoreError::ReadOnly("cannot get MAPI namespace".to_string()))),
        };
        let folder = match dispatch_invoke_2bstr(
            namespace,
            "GetFolderFromID",
            &folder_id.entry_id.0,
            &folder_id.store_id.0,
        ) {
            Some(p) if !p.is_null() => p,
            _ => {
                release_dispatch(namespace);
                return done(Err(MsgStoreError::ReadOnly("GetFolderFromID failed".to_string())));
            }
        };
        let items = dispatch_get(folder, "Items");
        release_dispatch(folder);
        release_dispatch(namespace);
        match items {
            Ok(p) if !p.is_null() => done(Ok(p)),
            _ => done(Err(MsgStoreError::ReadOnly("cannot get Items collection".to_string()))),
        }
    }
}

impl Drop for MapiCleanupProvider {
    fn drop(&mut self) {
        self.release_items();
    }
}

impl crate::filter::BatchCleanupProvider for MapiCleanupProvider {
    fn begin(&mut self, folder_id: &FolderId, cutoff: i64) -> Result<(), MsgStoreError> {
        self.release_items();
        self.deleted_counter.store(0, Ordering::SeqCst);
        self.last_returned = 0;
        self.kept = 0;
        self.restart = true;
        self.finished = false;

        unsafe {
            let items = self.open_items(folder_id)?;

            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let last = LAST_FULL_SCAN.load(Ordering::SeqCst);
            if now.saturating_sub(last) >= FULL_SCAN_INTERVAL {
                // Full pass: no pre-filter, so items without ReceivedTime are evaluated.
                LAST_FULL_SCAN.store(now, Ordering::SeqCst);
                self.items = items;
                return Ok(());
            }

            let mut restricted: *mut c_void = ptr::null_mut();
            if let Some(filter) = restrict_filter_for_cutoff(cutoff) {
                if let Ok(p) = crate::com_invoke::dispatch_invoke_method(
                    items,
                    "Restrict",
                    &[VariantArg::BStr(&filter)],
                ) {
                    restricted = p;
                }
            }

            let use_restricted = if restricted.is_null() {
                false
            } else {
                let rc = get_items_count(restricted).unwrap_or(0);
                if rc == 0 && get_items_count(items).unwrap_or(0) > 0 {
                    // Unreliable store: Restrict returned nothing for a non-empty folder.
                    false
                } else {
                    true
                }
            };

            if use_restricted {
                release_dispatch(items);
                self.items = restricted;
            } else {
                release_dispatch(restricted);
                if !RESTRICT_FALLBACK_LOGGED.swap(true, Ordering::SeqCst) {
                    log_debug_important(
                        &debug_log_path(),
                        "cleanup: Items.Restrict failed or returned no rows; using unrestricted iteration",
                    );
                }
                self.items = items;
            }
        }
        Ok(())
    }

    fn next_batch(&mut self, max: usize) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
        let mut batch: Vec<Box<dyn CleanupMessage>> = Vec::new();
        if self.finished || self.items.is_null() {
            return Ok(batch);
        }

        // Account for the previous batch: deleted items left the collection,
        // everything else stays and must be skipped on restart.
        let deleted = self.deleted_counter.swap(0, Ordering::SeqCst);
        self.kept += self.last_returned.saturating_sub(deleted);
        if deleted > 0 {
            self.restart = true;
        }
        self.last_returned = 0;

        unsafe {
            let items = self.items;
            let mut cur = if self.restart {
                self.restart = false;
                let mut c = crate::com_invoke::dispatch_invoke_method(items, "GetFirst", &[])
                    .unwrap_or(ptr::null_mut());
                for _ in 0..self.kept {
                    if c.is_null() {
                        break;
                    }
                    release_dispatch(c);
                    c = crate::com_invoke::dispatch_invoke_method(items, "GetNext", &[])
                        .unwrap_or(ptr::null_mut());
                }
                c
            } else {
                crate::com_invoke::dispatch_invoke_method(items, "GetNext", &[])
                    .unwrap_or(ptr::null_mut())
            };

            while !cur.is_null() {
                batch.push(Box::new(MapiCleanupMessage {
                    mail_item: cur,
                    deleted_counter: Some(Arc::clone(&self.deleted_counter)),
                }));
                if batch.len() >= max {
                    break;
                }
                cur = crate::com_invoke::dispatch_invoke_method(items, "GetNext", &[])
                    .unwrap_or(ptr::null_mut());
            }
        }

        self.last_returned = batch.len() as u32;
        if batch.is_empty() {
            self.finished = true;
            self.release_items();
        }
        Ok(batch)
    }
}

impl CleanupProvider for MapiCleanupProvider {
    fn get_spam_folder_messages(
        &self,
        folder_id: &FolderId,
    ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
        unsafe {
            // Get a fresh Outlook.Application via CoCreateInstance
            let app = get_outlook_application();
            if app.is_null() {
                // Fallback to stored pointer
                let app = match self.app_ptr {
                    Some(p) if !p.is_null() => p,
                    _ => return Err(MsgStoreError::ReadOnly("cannot get Outlook Application".to_string())),
                };
                return self.enumerate_folder(app, folder_id, false);
            }
            let result = self.enumerate_folder(app, folder_id, true);
            result
        }
    }
}

impl MapiCleanupProvider {
    /// Enumerate messages in a folder. If `release_app` is true, releases the app pointer when done.
    unsafe fn enumerate_folder(
        &self,
        app: *mut c_void,
        folder_id: &FolderId,
        release_app: bool,
    ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
        let namespace = match crate::com_invoke::dispatch_invoke_method(
            app, "GetNamespace", &[VariantArg::BStr("MAPI")]
        ) {
            Ok(p) if !p.is_null() => p,
            _ => {
                if release_app { release_dispatch(app); }
                return Err(MsgStoreError::ReadOnly("cannot get MAPI namespace".to_string()));
            }
        };

        let folder = match dispatch_invoke_2bstr(
            namespace,
            "GetFolderFromID",
            &folder_id.entry_id.0,
            &folder_id.store_id.0,
        ) {
            Some(p) if !p.is_null() => p,
            _ => {
                release_dispatch(namespace);
                if release_app { release_dispatch(app); }
                return Err(MsgStoreError::ReadOnly("GetFolderFromID failed".to_string()));
            }
        };

        let items = match dispatch_get(folder, "Items") {
            Ok(p) if !p.is_null() => p,
            _ => {
                release_dispatch(folder);
                release_dispatch(namespace);
                if release_app { release_dispatch(app); }
                return Err(MsgStoreError::ReadOnly("cannot get Items collection".to_string()));
            }
        };

        let count = get_items_count(items).unwrap_or(0);
        let mut messages: Vec<Box<dyn CleanupMessage>> = Vec::new();

        for i in 1..=count {
            let item = get_items_item(items, i);
            if !item.is_null() {
                messages.push(Box::new(MapiCleanupMessage {
                    mail_item: item,
                    deleted_counter: None,
                }));
            }
        }

        release_dispatch(items);
        release_dispatch(folder);
        release_dispatch(namespace);
        if release_app { release_dispatch(app); }

        Ok(messages)
    }
}

#[cfg(test)]
mod cleanup_provider_tests {
    use super::*;

    #[test]
    fn restrict_date_format_12_hour_clock() {
        assert_eq!(format_restrict_date(2025, 7, 4, 0, 5), "07/04/2025 12:05 AM");
        assert_eq!(format_restrict_date(2025, 7, 4, 9, 30), "07/04/2025 09:30 AM");
        assert_eq!(format_restrict_date(2025, 12, 31, 12, 0), "12/31/2025 12:00 PM");
        assert_eq!(format_restrict_date(2025, 12, 31, 23, 59), "12/31/2025 11:59 PM");
    }

    #[test]
    fn restrict_date_format_additional_hours_and_padding() {
        assert_eq!(format_restrict_date(2025, 1, 1, 11, 59), "01/01/2025 11:59 AM");
        assert_eq!(format_restrict_date(2025, 1, 1, 12, 59), "01/01/2025 12:59 PM");
        assert_eq!(format_restrict_date(2025, 1, 1, 13, 0), "01/01/2025 01:00 PM");
        assert_eq!(format_restrict_date(2025, 1, 1, 0, 0), "01/01/2025 12:00 AM");
        assert_eq!(format_restrict_date(999, 11, 22, 18, 5), "11/22/0999 06:05 PM");
    }

    #[test]
    fn restrict_filter_text() {
        assert_eq!(
            build_restrict_filter(2024, 1, 2, 15, 7),
            "[ReceivedTime] <= '01/02/2024 03:07 PM'"
        );
    }

    #[test]
    fn cleanup_message_drop_releases_once() {
        let before = CLEANUP_RELEASE_COUNT.load(Ordering::SeqCst);
        let msg = MapiCleanupMessage {
            mail_item: 0x1000 as *mut c_void,
            deleted_counter: None,
        };
        drop(msg);
        let null_msg = MapiCleanupMessage {
            mail_item: ptr::null_mut(),
            deleted_counter: None,
        };
        drop(null_msg);
        // Other tests do not create cleanup messages, so the delta is exact.
        assert_eq!(CLEANUP_RELEASE_COUNT.load(Ordering::SeqCst) - before, 1);
    }
}

#[cfg(test)]
mod fast_batch_tests {
    use super::*;
    #[test]
    fn button_outcome_text_covers_spam_and_not_spam() {
        assert_eq!(
            button_outcome_text(true, Ok(()), ButtonMove::Moved, "Win", "Bob"),
            "MANUAL Spam button -> trained as spam, moved: 'Win' from 'Bob'"
        );
        assert_eq!(
            button_outcome_text(false, Ok(()), ButtonMove::Failed, "Hi", "Ann"),
            "MANUAL Not Spam button -> trained as ham, MOVE FAILED, left in place: 'Hi' from 'Ann'"
        );
        assert_eq!(
            button_outcome_text(true, Err("training protection: x"), ButtonMove::NoDestination, "S", "T"),
            "MANUAL Spam button -> NOT trained (training protection: x), \
             NOT MOVED (no destination folder configured): 'S' from 'T'"
        );
    }

    #[test]
    fn show_clues_log_text_names_class_from_thresholds() {
        let t = Some((90.0, 15.0));
        assert_eq!(show_clues_log_text("A", "B", 99.5, t), "SHOW CLUES 'A' from 'B' -> Spam 99.50%");
        assert_eq!(show_clues_log_text("A", "B", 50.0, t), "SHOW CLUES 'A' from 'B' -> Unsure 50.00%");
        assert_eq!(show_clues_log_text("A", "B", 1.0, t), "SHOW CLUES 'A' from 'B' -> Ham 1.00%");
        assert_eq!(show_clues_log_text("A", "B", 1.0, None), "SHOW CLUES 'A' from 'B' -> 1.00%");
        assert!(pipe_line_shown_at_level_0(&show_clues_log_text("A", "B", 1.0, t)));
    }

    #[test]
    fn level_0_keeps_failures_and_hides_the_trail() {
        assert!(pipe_line_shown_at_level_0("MOVE FAILED cannot resolve MailItem.Move"));
        assert!(pipe_line_shown_at_level_0("OUTCOME Spam 100.00% -> moved: 'x'"));
        assert!(!pipe_line_shown_at_level_0("PICKUP folder='Inbox'"));
        assert!(!pipe_line_shown_at_level_0("MOVE OK MailItem.Move succeeded"));
        assert!(!pipe_line_shown_at_level_0("DONE 'x' -> Spam (100.00%)"));
        // Manual actions: button trail is level 1+, its OUTCOME and Show Clues show at 0.
        assert!(!pipe_line_shown_at_level_0("BUTTON SPAM 'x' from 'y'"));
        assert!(!pipe_line_shown_at_level_0("TRAINED as spam (10 tokens)"));
        assert!(pipe_line_shown_at_level_0("OUTCOME MANUAL Spam button -> trained as spam, moved: 'x' from 'y'"));
        assert!(pipe_line_shown_at_level_0("SHOW CLUES 'x' from 'y' -> Spam 99.00%"));
    }

    #[test]
    fn fast_mode_starts_at_threshold() {
        let f = spambayes_config::FilterConfig::default();
        assert!(!fast_mode_applies(&f, 9_999));
        assert!(fast_mode_applies(&f, 10_000));
        assert!(fast_mode_applies(&f, 79_000));
    }

    #[test]
    fn fast_mode_respects_disable_and_zero_size() {
        let mut f = spambayes_config::FilterConfig::default();
        f.fast_batch_enabled = false;
        assert!(!fast_mode_applies(&f, 50_000));
        f.fast_batch_enabled = true;
        f.fast_batch_size = 0;
        assert!(!fast_mode_applies(&f, 50_000));
    }

    #[test]
    fn fast_mode_requires_background_filtering() {
        let mut f = spambayes_config::FilterConfig::default();
        f.timer_enabled = false;
        assert!(!fast_mode_applies(&f, 50_000));
    }

    #[test]
    fn scan_pacing_clamps_zero_delays() {
        let mut f = spambayes_config::FilterConfig::default();
        f.timer_enabled = true;
        f.timer_start_delay = 0.0;
        f.timer_interval = 0.0;
        let (start, interval, note) = scan_paced_params(&f);
        assert_eq!((start, interval), (400, 400));
        assert!(note.unwrap().contains("out of range"));
    }

    #[test]
    fn scan_pacing_runs_when_timer_disabled() {
        let mut f = spambayes_config::FilterConfig::default();
        f.timer_enabled = false;
        f.timer_start_delay = 2.0;
        f.timer_interval = 1.0;
        let (start, interval, note) = scan_paced_params(&f);
        assert_eq!((start, interval), (2000, 1000));
        assert!(note.unwrap().contains("background filtering is off"));
    }

    #[test]
    fn settle_outcomes() {
        use crate::addin_core::{settle_outcome, SettleOutcome};
        use std::time::Duration;
        let s = Duration::from_secs;
        assert_eq!(settle_outcome(s(10), s(10), 30, 15), SettleOutcome::Wait);
        assert_eq!(settle_outcome(s(30), s(400), 30, 15), SettleOutcome::Stable);
        assert_eq!(settle_outcome(s(5), s(900), 30, 15), SettleOutcome::TimedOut);
    }

    #[test]
    fn completed_batch_waits_for_pause() {
        assert_eq!(fast_next_delay_ms(500, 500, 5000, true), (5000, true));
    }

    #[test]
    fn partial_batch_continues_quickly() {
        assert_eq!(fast_next_delay_ms(120, 500, 5000, true), (PACED_SKIP_REARM_MS, false));
        assert_eq!(fast_next_delay_ms(0, 500, 5000, false), (PACED_SKIP_REARM_MS, false));
    }
}