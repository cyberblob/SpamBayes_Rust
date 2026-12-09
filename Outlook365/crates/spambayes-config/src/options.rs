//! Typed configuration option definitions with defaults.
//!
//! All default values match the Python `SpamBayes` implementation to ensure
//! seamless migration from existing installations.

use std::path::Path;

use crate::errors::ConfigError;
use crate::folder_id::{format_folder_id_list, parse_folder_id_list, FolderId};
use crate::ini_parser::{IniData, IniFile, SectionData};

// ─── FilterAction ────────────────────────────────────────────────────────────

/// Action to take on a message after classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterAction {
    /// Move the message to the target folder.
    Move,
    /// Copy the message to the target folder (original stays in place).
    Copy,
    /// Leave the message untouched in its current folder.
    Untouched,
}

impl FilterAction {
    /// Parse from INI string value (Python format).
    #[must_use]
    pub fn from_ini_str(s: &str) -> Option<Self> {
        match s.trim() {
            "Moved" | "Move" => Some(FilterAction::Move),
            "Copied" | "Copy" => Some(FilterAction::Copy),
            "Untouched" => Some(FilterAction::Untouched),
            _ => None,
        }
    }

    /// Serialize to INI string value (Python format).
    #[must_use]
    pub fn to_ini_str(&self) -> &'static str {
        match self {
            FilterAction::Move => "Moved",
            FilterAction::Copy => "Copied",
            FilterAction::Untouched => "Untouched",
        }
    }
}

// ─── MessageReadState ────────────────────────────────────────────────────────

/// How the message 'read' flag should be modified after an action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageReadState {
    /// Do not change the read state.
    None,
    /// Mark the message as read.
    Read,
    /// Mark the message as unread.
    Unread,
}

impl MessageReadState {
    /// Parse from INI string value.
    #[must_use]
    pub fn from_ini_str(s: &str) -> Option<Self> {
        match s.trim() {
            "None" => Some(MessageReadState::None),
            "Read" => Some(MessageReadState::Read),
            "Unread" => Some(MessageReadState::Unread),
            _ => None,
        }
    }

    /// Serialize to INI string value.
    #[must_use]
    pub fn to_ini_str(&self) -> &'static str {
        match self {
            MessageReadState::None => "None",
            MessageReadState::Read => "Read",
            MessageReadState::Unread => "Unread",
        }
    }
}

// ─── AppConfig ───────────────────────────────────────────────────────────────

/// Top-level application configuration loaded from INI files.
#[derive(Clone, Debug, Default)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub filter: FilterConfig,
    pub filter_now: FilterNowConfig,
    pub training: TrainingConfig,
    pub notification: NotificationConfig,
    pub calendar: CalendarConfig,
    pub update: UpdateConfig,
    pub experimental: ExperimentalConfig,
}

// ─── GeneralConfig ───────────────────────────────────────────────────────────

/// General application settings.
#[derive(Clone, Debug)]
pub struct GeneralConfig {
    /// The name of the custom field used to store the spam score.
    /// Default: `"Spam"`.
    pub field_score_name: String,
    /// The directory where `SpamBayes` data files are stored.
    /// Empty string means use the default location.
    pub data_directory: String,
    /// How the 'read' flag is modified when "Delete as Spam" is used.
    pub delete_as_spam_message_state: MessageReadState,
    /// How the 'read' flag is modified when "Recover from Spam" is used.
    pub recover_from_spam_message_state: MessageReadState,
    /// Verbosity level for debug output (0 = minimal, higher = more verbose).
    pub verbose: u32,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            field_score_name: "Spam".to_string(),
            data_directory: String::new(),
            delete_as_spam_message_state: MessageReadState::None,
            recover_from_spam_message_state: MessageReadState::None,
            verbose: 0,
        }
    }
}

// ─── FilterConfig ────────────────────────────────────────────────────────────

/// Configuration for the real-time message filter.
#[derive(Clone, Debug)]
pub struct FilterConfig {
    /// Whether filtering is enabled.
    pub enabled: bool,
    /// Score at or above which a message is classified as spam.
    /// Default: `90.0`.
    pub spam_threshold: f64,
    /// Score at or above which a message is classified as unsure.
    /// Default: `15.0`.
    pub unsure_threshold: f64,
    /// Folder to move/copy spam messages to.
    pub spam_folder_id: Option<FolderId>,
    /// Folder to move/copy unsure messages to.
    pub unsure_folder_id: Option<FolderId>,
    /// Folder to move/copy ham (good) messages to.
    pub ham_folder_id: Option<FolderId>,
    /// Action to take for spam messages.
    pub spam_action: FilterAction,
    /// Action to take for unsure messages.
    pub unsure_action: FilterAction,
    /// Action to take for ham (good) messages.
    pub ham_action: FilterAction,
    /// Whether to mark spam messages as read when filtered.
    pub spam_mark_as_read: bool,
    /// Whether to mark unsure messages as read when filtered.
    pub unsure_mark_as_read: bool,
    /// Whether to mark ham messages as read when filtered.
    pub ham_mark_as_read: bool,
    /// Whether to save spam score info in each filtered message.
    /// Default: `false`.
    pub save_spam_info: bool,
    /// Folders to watch for new incoming messages.
    pub watch_folder_ids: Vec<FolderId>,
    /// Whether to use a timer for background filtering.
    /// Default: `true`.
    pub timer_enabled: bool,
    /// Delay in seconds before the filter timer starts after a new message.
    /// Default: `2.0`.
    pub timer_start_delay: f64,
    /// Interval in seconds between timer checks for new messages.
    /// Default: `1.0`.
    pub timer_interval: f64,
    /// Whether the timer should only apply to receive (Inbox-style) folders.
    /// Default: `true`.
    pub timer_only_receive_folders: bool,
    /// Whether automatic spam cleanup is enabled.
    /// Default: `false`.
    pub spam_auto_cleanup_enabled: bool,
    /// Number of days to keep spam before automatic deletion.
    /// Default: `30`.
    pub spam_auto_cleanup_days: u32,
    /// Whether to use cached/scored messages instead of re-scoring.
    /// When `true` (default), messages with an existing score are skipped.
    /// When `false`, all messages are re-scored (like Python behavior).
    /// Default: `true`.
    pub use_cached_scores: bool,
    /// Whether to clear the Exchange SCL (Spam Confidence Level) property
    /// on messages before moving them out of the watched folder.
    ///
    /// When enabled, the add-in sets `PR_CONTENT_FILTER_SCL` to -1 on
    /// messages it moves. This tells Exchange the message has been
    /// whitelisted and prevents server-side junk rules from bouncing
    /// the message back to the Junk Email folder.
    ///
    /// Only effective on Exchange/Outlook.com/Hotmail stores.
    /// Default: `false`.
    pub clear_exchange_scl: bool,
    /// Whether to wait for Outlook's initial sync to complete before
    /// starting background filtering.
    ///
    /// When enabled, the add-in listens for `SyncObject.SyncEnd` and
    /// queues incoming messages until sync completes. This prevents
    /// filtering partially-downloaded messages during startup.
    ///
    /// Falls back to quiescence-based detection if `SyncEnd` never fires.
    /// Default: `true`.
    pub timer_wait_for_sync: bool,
    /// Maximum number of newest existing items the startup scan checks in
    /// each watched folder. `0` means no limit. Default: `0`.
    pub startup_scan_max_items: u32,
    /// Enable fast batch processing for very large watched folders.
    /// Default: `true`.
    pub fast_batch_enabled: bool,
    /// Fast batch mode starts when a watched folder holds at least this many
    /// items. Default: `10000`.
    pub fast_batch_threshold: u32,
    /// Items processed per fast batch, with no delay between items.
    /// Default: `500`.
    pub fast_batch_size: u32,
    /// Seconds to wait between fast batches. Default: `5.0`.
    pub fast_batch_pause: f64,
    /// After sync is reported complete, the startup scan waits until every
    /// watched folder's item count is unchanged for this many seconds.
    /// `0` disables the settle wait. Default: `30`.
    pub startup_settle_seconds: u32,
    /// Hard upper limit (minutes) on the settle wait. Default: `15`.
    pub startup_settle_max_minutes: u32,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            spam_threshold: 90.0,
            unsure_threshold: 15.0,
            spam_folder_id: None,
            unsure_folder_id: None,
            ham_folder_id: None,
            spam_action: FilterAction::Move,
            unsure_action: FilterAction::Move,
            ham_action: FilterAction::Untouched,
            spam_mark_as_read: false,
            unsure_mark_as_read: false,
            ham_mark_as_read: false,
            save_spam_info: false,
            watch_folder_ids: Vec::new(),
            timer_enabled: true,
            timer_start_delay: 10.0,
            timer_interval: 4.0,
            timer_only_receive_folders: true,
            spam_auto_cleanup_enabled: false,
            spam_auto_cleanup_days: 30,
            use_cached_scores: false,
            clear_exchange_scl: false,
            timer_wait_for_sync: true,
            startup_scan_max_items: 0,
            fast_batch_enabled: true,
            fast_batch_threshold: 10_000,
            fast_batch_size: 500,
            fast_batch_pause: 5.0,
            startup_settle_seconds: 30,
            startup_settle_max_minutes: 15,
        }
    }
}

// ─── FilterConfig helper methods ─────────────────────────────────────────────

impl FilterConfig {
    /// Returns `true` if the unsure folder is configured (i.e., `unsure_folder_id` is `Some`),
    /// regardless of whether the stored ID matches the current Outlook format.
    ///
    /// Logs a warning via `eprintln!` if the folder ID exists but has empty
    /// `entry_id` or `store_id` strings (corrupted configuration state).
    #[must_use]
    pub fn has_unsure_folder_configured(&self) -> bool {
        match &self.unsure_folder_id {
            Some(fid) => {
                if fid.entry_id.0.is_empty() || fid.store_id.0.is_empty() {
                    eprintln!(
                        "Warning: unsure_folder_id is configured but has empty entry_id or store_id"
                    );
                }
                true
            }
            None => false,
        }
    }

    /// Returns `true` if the spam folder is configured (i.e., `spam_folder_id` is `Some`),
    /// regardless of whether the stored ID matches the current Outlook format.
    ///
    /// Logs a warning via `eprintln!` if the folder ID exists but has empty
    /// `entry_id` or `store_id` strings (corrupted configuration state).
    #[must_use]
    pub fn has_spam_folder_configured(&self) -> bool {
        match &self.spam_folder_id {
            Some(fid) => {
                if fid.entry_id.0.is_empty() || fid.store_id.0.is_empty() {
                    eprintln!(
                        "Warning: spam_folder_id is configured but has empty entry_id or store_id"
                    );
                }
                true
            }
            None => false,
        }
    }
}

// ─── FilterNowConfig ─────────────────────────────────────────────────────────

/// Configuration for the "Filter Now" batch operation.
#[derive(Clone, Debug)]
pub struct FilterNowConfig {
    /// Folders to filter during a "Filter Now" operation.
    pub folder_ids: Vec<FolderId>,
    /// Whether to include sub-folders of the nominated folders.
    pub include_sub: bool,
    /// Whether to only filter unread messages.
    pub only_unread: bool,
    /// Whether to only filter messages that have never been scored.
    pub only_unseen: bool,
    /// Whether to perform all filter actions (move/copy) or just score.
    /// Default: `true`.
    pub action_all: bool,
}

impl Default for FilterNowConfig {
    fn default() -> Self {
        Self {
            folder_ids: Vec::new(),
            include_sub: false,
            only_unread: false,
            only_unseen: false,
            action_all: true,
        }
    }
}

// ─── TrainingConfig ──────────────────────────────────────────────────────────

/// Training-poisoning defense level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoniMode {
    /// No defenses; original learning path.
    Disabled,
    /// Token guards and impact check with lenient thresholds.
    #[default]
    Lenient,
    /// Stricter thresholds, plus blocking training on self-filtered spam.
    Strict,
}

impl RoniMode {
    /// Config-file spelling of this mode.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Lenient => "lenient",
            Self::Strict => "strict",
        }
    }

    /// Parse case-insensitively, ignoring surrounding whitespace.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "disabled" => Some(Self::Disabled),
            "lenient" => Some(Self::Lenient),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }
}

/// Configuration for training operations.
#[derive(Clone, Debug)]
pub struct TrainingConfig {
    /// Folders containing known ham (good) messages for training.
    pub ham_folder_ids: Vec<FolderId>,
    /// Whether ham folder selection includes sub-folders.
    pub ham_include_sub: bool,
    /// Folders containing known spam messages for training.
    pub spam_folder_ids: Vec<FolderId>,
    /// Whether spam folder selection includes sub-folders.
    pub spam_include_sub: bool,
    /// Whether to automatically train messages recovered from spam.
    /// Default: `true`.
    pub train_recovered_spam: bool,
    /// Whether to automatically train messages manually moved to spam.
    /// Default: `true`.
    pub train_manual_spam: bool,
    /// Whether to rescore messages after training.
    /// Default: `true`.
    pub rescore: bool,
    /// Whether to rebuild the entire database during training.
    /// Default: `true`.
    pub rebuild: bool,
    /// Training-poisoning defense level (`[Training] roni_mode`).
    /// Default: `Lenient`.
    pub roni_mode: RoniMode,
}

impl Default for TrainingConfig {
    fn default() -> Self {
        Self {
            ham_folder_ids: Vec::new(),
            ham_include_sub: false,
            spam_folder_ids: Vec::new(),
            spam_include_sub: false,
            train_recovered_spam: true,
            train_manual_spam: true,
            rescore: true,
            rebuild: true,
            roni_mode: RoniMode::default(),
        }
    }
}

// ─── NotificationConfig ──────────────────────────────────────────────────────

/// Configuration for sound notifications.
#[derive(Clone, Debug)]
pub struct NotificationConfig {
    /// Whether sound notifications are enabled.
    /// Default: `false`.
    pub notify_sound_enabled: bool,
    /// Path to the WAV file for ham (good) message notifications.
    pub notify_ham_sound: String,
    /// Path to the WAV file for unsure message notifications.
    pub notify_unsure_sound: String,
    /// Path to the WAV file for spam message notifications.
    pub notify_spam_sound: String,
    /// Delay in seconds to accumulate messages before playing notification.
    /// Default: `10.0`.
    pub notify_accumulate_delay: f64,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            notify_sound_enabled: false,
            notify_ham_sound: String::new(),
            notify_unsure_sound: String::new(),
            notify_spam_sound: String::new(),
            notify_accumulate_delay: 10.0,
        }
    }
}

// ─── CalendarSpamAction ───────────────────────────────────────────────────────

/// Action to take when a calendar invitation is classified as spam.
///
/// This is a config-level enum for the Calendar tab settings, distinct from
/// `CalendarAction` (runtime dialog response: Ham/Delete/Move).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalendarSpamAction {
    /// Prompt the user what to do for each spam calendar item.
    Prompt,
    /// Automatically delete the spam calendar item.
    Trash,
    /// Move the spam calendar item to the spam folder.
    Move,
}

impl CalendarSpamAction {
    /// Parse from INI string value.
    #[must_use]
    pub fn from_ini_str(s: &str) -> Option<Self> {
        match s.trim() {
            "Prompt" => Some(CalendarSpamAction::Prompt),
            "Trash" => Some(CalendarSpamAction::Trash),
            "Move" => Some(CalendarSpamAction::Move),
            _ => None,
        }
    }

    /// Serialize to INI string value.
    #[must_use]
    pub fn to_ini_str(&self) -> &'static str {
        match self {
            CalendarSpamAction::Prompt => "Prompt",
            CalendarSpamAction::Trash => "Trash",
            CalendarSpamAction::Move => "Move",
        }
    }
}

// ─── CalendarConfig ──────────────────────────────────────────────────────────

/// Configuration for calendar invitation filtering.
#[derive(Clone, Debug)]
pub struct CalendarConfig {
    /// Whether calendar invitation filtering is enabled.
    /// Default: `false`.
    pub calendar_filtering_enabled: bool,
    /// Action to take when a calendar invitation is classified as spam.
    /// Default: `Prompt`.
    pub calendar_spam_action: CalendarSpamAction,
}

impl Default for CalendarConfig {
    fn default() -> Self {
        Self {
            calendar_filtering_enabled: false,
            calendar_spam_action: CalendarSpamAction::Prompt,
        }
    }
}

// ─── UpdateCheckInterval ──────────────────────────────────────────────────────

/// How often to check for updates.
///
/// Default: `Weekly`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateCheckInterval {
    /// Check once per week (every 168 hours).
    Weekly,
    /// Check once per month (every 720 hours / 30 days).
    Monthly,
}

impl UpdateCheckInterval {
    /// Return the interval as seconds.
    #[must_use]
    pub const fn as_secs(self) -> u64 {
        match self {
            Self::Weekly => 7 * 24 * 3600,   // 604 800
            Self::Monthly => 30 * 24 * 3600, // 2 592 000
        }
    }

    /// Serialize to INI string value.
    #[must_use]
    pub fn to_ini_str(self) -> &'static str {
        match self {
            Self::Weekly => "Weekly",
            Self::Monthly => "Monthly",
        }
    }

    /// Parse from INI string value.
    /// Falls back to `Weekly` (the default) for unrecognised values.
    #[must_use]
    pub fn from_ini_str(s: &str) -> Self {
        match s.trim() {
            "Monthly" | "monthly" => Self::Monthly,
            _ => Self::Weekly,
        }
    }
}

impl Default for UpdateCheckInterval {
    fn default() -> Self {
        Self::Weekly
    }
}

// ─── UpdateConfig ─────────────────────────────────────────────────────────────

/// Configuration for the automatic update checker.
#[derive(Clone, Debug)]
pub struct UpdateConfig {
    /// Whether automatic update checking is enabled.
    /// Default: `true`.
    pub enabled: bool,
    /// URL of the version manifest JSON file to check for updates.
    /// Default: GitHub releases manifest URL.
    pub update_url: String,
    /// How often to check for updates.
    /// Default: `Weekly`.
    pub check_interval: UpdateCheckInterval,
    /// Unix timestamp (seconds) of the last successful update check.
    /// Default: `0` (never checked).
    pub last_check_timestamp: u64,
    /// Whether the user has been notified about the latest available version.
    /// Resets when a new version is detected.
    /// Default: `false`.
    pub update_notified: bool,
    /// The version string of the latest known available update (if any).
    /// Empty string means no update info cached.
    pub latest_known_version: String,
    /// The download URL for the latest known update (if any).
    pub latest_download_url: String,
    /// The version of the add-in DLL that is actually running.
    ///
    /// This is a persisted mirror of the compile-time `CURRENT_VERSION`
    /// constant, refreshed on every Outlook startup by the add-in. It is a
    /// reporting/diagnostic value only — the update comparison always uses the
    /// runtime constant, never this field — so it can never lie about which
    /// code is loaded. External tools (installer, Manager GUI) can read it
    /// without loading the DLL.
    /// Empty string means it has not been stamped yet.
    pub installed_version: String,
    /// The version the installer intended to place on disk, written by the
    /// installer. If it differs from `installed_version` after startup, a
    /// pending update did not take effect (e.g. the DLL was locked by a running
    /// Outlook and needs a restart/reboot to finish).
    /// Empty string means no installer stamp is present.
    pub install_target_version: String,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            update_url: "https://raw.githubusercontent.com/cyberblob/SpamBayes_Rust/main/Outlook365/installer/version_manifest.json".to_string(),
            check_interval: UpdateCheckInterval::Weekly,
            last_check_timestamp: 0,
            update_notified: false,
            latest_known_version: String::new(),
            latest_download_url: String::new(),
            installed_version: String::new(),
            install_target_version: String::new(),
        }
    }
}

// ─── ExperimentalConfig ──────────────────────────────────────────────────────

/// Experimental options that may change or be removed in future versions.
///
/// These are preserved for migration compatibility with older Python configs.
#[derive(Clone, Debug)]
pub struct ExperimentalConfig {
    /// Obsolete timer start delay (migrated to Filter section).
    pub timer_start_delay: u32,
    /// Obsolete timer interval (migrated to Filter section).
    pub timer_interval: u32,
    /// Obsolete `timer_only_receive_folders` (migrated to Filter section).
    pub timer_only_receive_folders: bool,
}

impl Default for ExperimentalConfig {
    fn default() -> Self {
        Self {
            timer_start_delay: 0,
            timer_interval: 1000,
            timer_only_receive_folders: true,
        }
    }
}

// ─── Parsing helpers ─────────────────────────────────────────────────────────

/// Parse a boolean from Python INI format ("True"/"False").
/// Returns None for invalid values.
fn parse_bool(s: &str) -> Option<bool> {
    match s.trim() {
        "True" | "true" | "1" | "yes" => Some(true),
        "False" | "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Format a boolean to Python INI format.
fn format_bool(b: bool) -> &'static str {
    if b { "True" } else { "False" }
}

/// Parse an f64, returning None for invalid values.
fn parse_f64(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok()
}

/// Parse a u32, returning None for invalid values.
fn parse_u32(s: &str) -> Option<u32> {
    s.trim().parse::<u32>().ok()
}

/// Get a string value from a section, returning None if not present.
fn get_value<'a>(section: Option<&'a SectionData>, key: &str) -> Option<&'a str> {
    section.and_then(|s| s.get(key).map(std::string::String::as_str))
}

// ─── AppConfig impl ──────────────────────────────────────────────────────────

impl AppConfig {
    /// Load configuration from INI files in the given data directory.
    ///
    /// Reads `{data_dir}/{profile_name}.ini` as the main config file.
    /// If the file does not exist, returns defaults.
    /// Then applies `{data_dir}/bayes_customize.ini` as an overlay
    /// (overlay values override main values).
    ///
    /// Invalid or missing values use defaults with a warning printed to stderr.
    pub fn load(data_dir: &Path, profile_name: &str) -> Result<Self, ConfigError> {
        let config_path = data_dir.join(format!("{profile_name}.ini"));

        // Start with defaults
        let mut config = AppConfig::default();

        // Read main config file (if it exists)
        let main_data = match IniFile::read(&config_path) {
            Ok(data) => Some(data),
            Err(ConfigError::FileNotFound(_)) => None,
            Err(e) => return Err(e),
        };

        // Read bayes_customize.ini overlay (if it exists)
        let overlay_path = data_dir.join("bayes_customize.ini");
        let overlay_data = match IniFile::read(&overlay_path) {
            Ok(data) => Some(data),
            Err(ConfigError::FileNotFound(_)) => None,
            Err(e) => return Err(e),
        };

        // Helper: get value from overlay first, then main config
        // This implements the overlay precedence requirement
        let get = |section: &str, key: &str| -> Option<String> {
            if let Some(ref overlay) = overlay_data {
                if let Some(val) = get_value(overlay.get(section), key) {
                    return Some(val.to_string());
                }
            }
            if let Some(ref main) = main_data {
                if let Some(val) = get_value(main.get(section), key) {
                    return Some(val.to_string());
                }
            }
            None
        };

        // ── General section ──
        if let Some(v) = get("General", "field_score_name") {
            config.general.field_score_name = v;
        }
        if let Some(v) = get("General", "data_directory") {
            config.general.data_directory = v;
        }
        if let Some(v) = get("General", "delete_as_spam_message_state") {
            match MessageReadState::from_ini_str(&v) {
                Some(state) => config.general.delete_as_spam_message_state = state,
                None => eprintln!(
                    "Warning: invalid value for [General] delete_as_spam_message_state: {v:?}, using default"
                ),
            }
        }
        if let Some(v) = get("General", "recover_from_spam_message_state") {
            match MessageReadState::from_ini_str(&v) {
                Some(state) => config.general.recover_from_spam_message_state = state,
                None => eprintln!(
                    "Warning: invalid value for [General] recover_from_spam_message_state: {v:?}, using default"
                ),
            }
        }
        if let Some(v) = get("General", "verbose") {
            match parse_u32(&v) {
                Some(n) => config.general.verbose = n,
                None => eprintln!(
                    "Warning: invalid value for [General] verbose: {v:?}, using default"
                ),
            }
        }

        // ── Filter section ──
        Self::load_filter_section(&mut config.filter, &get);

        // ── Filter_Now section ──
        Self::load_filter_now_section(&mut config.filter_now, &get);

        // ── Training section ──
        Self::load_training_section(&mut config.training, &get);

        // ── Notification section ──
        Self::load_notification_section(&mut config.notification, &get);

        // ── Calendar section ──
        Self::load_calendar_section(&mut config.calendar, &get);

        // ── Update section ──
        Self::load_update_section(&mut config.update, &get);

        // ── Experimental section ──
        Self::load_experimental_section(&mut config.experimental, &get);

        Ok(config)
    }

    /// Create an `AppConfig` from a single merged `IniData`.
    ///
    /// This applies all section-loading logic to the provided data, using the
    /// same field-parsing rules as `load`. Useful when INI data has already been
    /// merged from multiple sources (e.g., by `ConfigChain`).
    #[must_use]
    pub fn from_ini_data(data: &IniData) -> Self {
        let mut config = Self::default();

        let get = |section: &str, key: &str| -> Option<String> {
            get_value(data.get(section), key).map(ToString::to_string)
        };

        // ── General section ──
        if let Some(v) = get("General", "field_score_name") {
            config.general.field_score_name = v;
        }
        if let Some(v) = get("General", "data_directory") {
            config.general.data_directory = v;
        }
        if let Some(v) = get("General", "delete_as_spam_message_state") {
            match MessageReadState::from_ini_str(&v) {
                Some(state) => config.general.delete_as_spam_message_state = state,
                None => eprintln!(
                    "Warning: invalid value for [General] delete_as_spam_message_state: {v:?}, using default"
                ),
            }
        }
        if let Some(v) = get("General", "recover_from_spam_message_state") {
            match MessageReadState::from_ini_str(&v) {
                Some(state) => config.general.recover_from_spam_message_state = state,
                None => eprintln!(
                    "Warning: invalid value for [General] recover_from_spam_message_state: {v:?}, using default"
                ),
            }
        }
        if let Some(v) = get("General", "verbose") {
            match parse_u32(&v) {
                Some(n) => config.general.verbose = n,
                None => eprintln!(
                    "Warning: invalid value for [General] verbose: {v:?}, using default"
                ),
            }
        }

        // ── Filter section ──
        Self::load_filter_section(&mut config.filter, &get);

        // ── Filter_Now section ──
        Self::load_filter_now_section(&mut config.filter_now, &get);

        // ── Training section ──
        Self::load_training_section(&mut config.training, &get);

        // ── Notification section ──
        Self::load_notification_section(&mut config.notification, &get);

        // ── Calendar section ──
        Self::load_calendar_section(&mut config.calendar, &get);

        // ── Update section ──
        Self::load_update_section(&mut config.update, &get);

        // ── Experimental section ──
        Self::load_experimental_section(&mut config.experimental, &get);

        config
    }

    fn load_filter_section(
        filter: &mut FilterConfig,
        get: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if let Some(v) = get("Filter", "enabled") {
            match parse_bool(&v) {
                Some(b) => filter.enabled = b,
                None => eprintln!("Warning: invalid value for [Filter] enabled: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "spam_threshold") {
            match parse_f64(&v) {
                Some(f) => filter.spam_threshold = f,
                None => eprintln!("Warning: invalid value for [Filter] spam_threshold: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "unsure_threshold") {
            match parse_f64(&v) {
                Some(f) => filter.unsure_threshold = f,
                None => eprintln!("Warning: invalid value for [Filter] unsure_threshold: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "spam_folder_id") {
            if !v.is_empty() {
                filter.spam_folder_id = FolderId::from_ini_str(&v);
                if filter.spam_folder_id.is_none() && !v.trim().is_empty() && v.trim() != "None" {
                    eprintln!("Warning: invalid value for [Filter] spam_folder_id: {v:?}, using default");
                }
            }
        }
        if let Some(v) = get("Filter", "unsure_folder_id") {
            if !v.is_empty() {
                filter.unsure_folder_id = FolderId::from_ini_str(&v);
                if filter.unsure_folder_id.is_none() && !v.trim().is_empty() && v.trim() != "None" {
                    eprintln!("Warning: invalid value for [Filter] unsure_folder_id: {v:?}, using default");
                }
            }
        }
        if let Some(v) = get("Filter", "ham_folder_id") {
            if !v.is_empty() {
                filter.ham_folder_id = FolderId::from_ini_str(&v);
                if filter.ham_folder_id.is_none() && !v.trim().is_empty() && v.trim() != "None" {
                    eprintln!("Warning: invalid value for [Filter] ham_folder_id: {v:?}, using default");
                }
            }
        }
        if let Some(v) = get("Filter", "spam_action") {
            match FilterAction::from_ini_str(&v) {
                Some(a) => filter.spam_action = a,
                None => eprintln!("Warning: invalid value for [Filter] spam_action: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "unsure_action") {
            match FilterAction::from_ini_str(&v) {
                Some(a) => filter.unsure_action = a,
                None => eprintln!("Warning: invalid value for [Filter] unsure_action: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "ham_action") {
            match FilterAction::from_ini_str(&v) {
                Some(a) => filter.ham_action = a,
                None => eprintln!("Warning: invalid value for [Filter] ham_action: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "spam_mark_as_read") {
            match parse_bool(&v) {
                Some(b) => filter.spam_mark_as_read = b,
                None => eprintln!("Warning: invalid value for [Filter] spam_mark_as_read: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "unsure_mark_as_read") {
            match parse_bool(&v) {
                Some(b) => filter.unsure_mark_as_read = b,
                None => eprintln!("Warning: invalid value for [Filter] unsure_mark_as_read: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "ham_mark_as_read") {
            match parse_bool(&v) {
                Some(b) => filter.ham_mark_as_read = b,
                None => eprintln!("Warning: invalid value for [Filter] ham_mark_as_read: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "save_spam_info") {
            match parse_bool(&v) {
                Some(b) => filter.save_spam_info = b,
                None => eprintln!("Warning: invalid value for [Filter] save_spam_info: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "watch_folder_ids") {
            filter.watch_folder_ids = parse_folder_id_list(&v);
        }
        if let Some(v) = get("Filter", "timer_enabled") {
            match parse_bool(&v) {
                Some(b) => filter.timer_enabled = b,
                None => eprintln!("Warning: invalid value for [Filter] timer_enabled: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "timer_start_delay") {
            match parse_f64(&v) {
                Some(f) => filter.timer_start_delay = f,
                None => eprintln!("Warning: invalid value for [Filter] timer_start_delay: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "timer_interval") {
            match parse_f64(&v) {
                Some(f) => filter.timer_interval = f,
                None => eprintln!("Warning: invalid value for [Filter] timer_interval: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "timer_only_receive_folders") {
            match parse_bool(&v) {
                Some(b) => filter.timer_only_receive_folders = b,
                None => eprintln!("Warning: invalid value for [Filter] timer_only_receive_folders: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "spam_auto_cleanup_enabled") {
            match parse_bool(&v) {
                Some(b) => filter.spam_auto_cleanup_enabled = b,
                None => eprintln!("Warning: invalid value for [Filter] spam_auto_cleanup_enabled: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "spam_auto_cleanup_days") {
            match parse_u32(&v) {
                Some(n) => filter.spam_auto_cleanup_days = n,
                None => eprintln!("Warning: invalid value for [Filter] spam_auto_cleanup_days: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "use_cached_scores") {
            match parse_bool(&v) {
                Some(b) => filter.use_cached_scores = b,
                None => eprintln!("Warning: invalid value for [Filter] use_cached_scores: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "clear_exchange_scl") {
            match parse_bool(&v) {
                Some(b) => filter.clear_exchange_scl = b,
                None => eprintln!("Warning: invalid value for [Filter] clear_exchange_scl: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "timer_wait_for_sync") {
            match parse_bool(&v) {
                Some(b) => filter.timer_wait_for_sync = b,
                None => eprintln!("Warning: invalid value for [Filter] timer_wait_for_sync: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "startup_scan_max_items") {
            match v.trim().parse::<u32>() {
                Ok(n) => filter.startup_scan_max_items = n,
                Err(_) => eprintln!("Warning: invalid value for [Filter] startup_scan_max_items: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "fast_batch_enabled") {
            match parse_bool(&v) {
                Some(b) => filter.fast_batch_enabled = b,
                None => eprintln!("Warning: invalid value for [Filter] fast_batch_enabled: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "fast_batch_threshold") {
            match v.trim().parse::<u32>() {
                Ok(n) => filter.fast_batch_threshold = n,
                Err(_) => eprintln!("Warning: invalid value for [Filter] fast_batch_threshold: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "fast_batch_size") {
            match v.trim().parse::<u32>() {
                Ok(n) if n >= 1 => filter.fast_batch_size = n,
                _ => eprintln!("Warning: invalid value for [Filter] fast_batch_size: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "fast_batch_pause") {
            match v.trim().parse::<f64>() {
                Ok(f) if f.is_finite() && f >= 0.0 => filter.fast_batch_pause = f,
                _ => eprintln!("Warning: invalid value for [Filter] fast_batch_pause: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "startup_settle_seconds") {
            match v.trim().parse::<u32>() {
                Ok(n) => filter.startup_settle_seconds = n,
                Err(_) => eprintln!("Warning: invalid value for [Filter] startup_settle_seconds: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter", "startup_settle_max_minutes") {
            match v.trim().parse::<u32>() {
                Ok(n) if n >= 1 => filter.startup_settle_max_minutes = n,
                _ => eprintln!("Warning: invalid value for [Filter] startup_settle_max_minutes: {v:?}, using default"),
            }
        }
    }

    fn load_filter_now_section(
        filter_now: &mut FilterNowConfig,
        get: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if let Some(v) = get("Filter_Now", "folder_ids") {
            filter_now.folder_ids = parse_folder_id_list(&v);
        }
        if let Some(v) = get("Filter_Now", "include_sub") {
            match parse_bool(&v) {
                Some(b) => filter_now.include_sub = b,
                None => eprintln!("Warning: invalid value for [Filter_Now] include_sub: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter_Now", "only_unread") {
            match parse_bool(&v) {
                Some(b) => filter_now.only_unread = b,
                None => eprintln!("Warning: invalid value for [Filter_Now] only_unread: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter_Now", "only_unseen") {
            match parse_bool(&v) {
                Some(b) => filter_now.only_unseen = b,
                None => eprintln!("Warning: invalid value for [Filter_Now] only_unseen: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Filter_Now", "action_all") {
            match parse_bool(&v) {
                Some(b) => filter_now.action_all = b,
                None => eprintln!("Warning: invalid value for [Filter_Now] action_all: {v:?}, using default"),
            }
        }
    }

    fn load_training_section(
        training: &mut TrainingConfig,
        get: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if let Some(v) = get("Training", "ham_folder_ids") {
            training.ham_folder_ids = parse_folder_id_list(&v);
        }
        if let Some(v) = get("Training", "ham_include_sub") {
            match parse_bool(&v) {
                Some(b) => training.ham_include_sub = b,
                None => eprintln!("Warning: invalid value for [Training] ham_include_sub: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Training", "spam_folder_ids") {
            training.spam_folder_ids = parse_folder_id_list(&v);
        }
        if let Some(v) = get("Training", "spam_include_sub") {
            match parse_bool(&v) {
                Some(b) => training.spam_include_sub = b,
                None => eprintln!("Warning: invalid value for [Training] spam_include_sub: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Training", "train_recovered_spam") {
            match parse_bool(&v) {
                Some(b) => training.train_recovered_spam = b,
                None => eprintln!("Warning: invalid value for [Training] train_recovered_spam: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Training", "train_manual_spam") {
            match parse_bool(&v) {
                Some(b) => training.train_manual_spam = b,
                None => eprintln!("Warning: invalid value for [Training] train_manual_spam: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Training", "roni_mode") {
            match RoniMode::parse(&v) {
                Some(m) => training.roni_mode = m,
                None => eprintln!("Warning: invalid value for [Training] roni_mode: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Training", "rescore") {
            match parse_bool(&v) {
                Some(b) => training.rescore = b,
                None => eprintln!("Warning: invalid value for [Training] rescore: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Training", "rebuild") {
            match parse_bool(&v) {
                Some(b) => training.rebuild = b,
                None => eprintln!("Warning: invalid value for [Training] rebuild: {v:?}, using default"),
            }
        }
    }

    fn load_notification_section(
        notification: &mut NotificationConfig,
        get: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if let Some(v) = get("Notification", "notify_sound_enabled") {
            match parse_bool(&v) {
                Some(b) => notification.notify_sound_enabled = b,
                None => eprintln!("Warning: invalid value for [Notification] notify_sound_enabled: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Notification", "notify_ham_sound") {
            notification.notify_ham_sound = v;
        }
        if let Some(v) = get("Notification", "notify_unsure_sound") {
            notification.notify_unsure_sound = v;
        }
        if let Some(v) = get("Notification", "notify_spam_sound") {
            notification.notify_spam_sound = v;
        }
        if let Some(v) = get("Notification", "notify_accumulate_delay") {
            match parse_f64(&v) {
                Some(f) => notification.notify_accumulate_delay = f,
                None => eprintln!("Warning: invalid value for [Notification] notify_accumulate_delay: {v:?}, using default"),
            }
        }
    }

    fn load_calendar_section(
        calendar: &mut CalendarConfig,
        get: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if let Some(v) = get("Calendar", "calendar_filtering_enabled") {
            match parse_bool(&v) {
                Some(b) => calendar.calendar_filtering_enabled = b,
                None => eprintln!("Warning: invalid value for [Calendar] calendar_filtering_enabled: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Calendar", "calendar_spam_action") {
            match CalendarSpamAction::from_ini_str(&v) {
                Some(a) => calendar.calendar_spam_action = a,
                None => eprintln!("Warning: invalid value for [Calendar] calendar_spam_action: {v:?}, using default"),
            }
        }
    }

    fn load_update_section(
        update: &mut UpdateConfig,
        get: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if let Some(v) = get("Update", "enabled") {
            match parse_bool(&v) {
                Some(b) => update.enabled = b,
                None => eprintln!("Warning: invalid value for [Update] enabled: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Update", "update_url") {
            if !v.is_empty() {
                update.update_url = v;
            }
        }
        if let Some(v) = get("Update", "check_interval_hours") {
            // Legacy: old numeric hours value — always map to the default (Weekly) since we're
            // moving away from frequent checks.
            if parse_u32(&v).is_none() {
                eprintln!("Warning: invalid value for [Update] check_interval_hours: {v:?}, using default");
            }
            // Intentionally ignore the numeric value — Weekly is the new default.
        }
        if let Some(v) = get("Update", "check_interval") {
            update.check_interval = UpdateCheckInterval::from_ini_str(&v);
        }
        if let Some(v) = get("Update", "last_check_timestamp") {
            match v.trim().parse::<u64>() {
                Ok(n) => update.last_check_timestamp = n,
                Err(_) => eprintln!("Warning: invalid value for [Update] last_check_timestamp: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Update", "update_notified") {
            match parse_bool(&v) {
                Some(b) => update.update_notified = b,
                None => eprintln!("Warning: invalid value for [Update] update_notified: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Update", "latest_known_version") {
            update.latest_known_version = v;
        }
        if let Some(v) = get("Update", "latest_download_url") {
            update.latest_download_url = v;
        }
        if let Some(v) = get("Update", "installed_version") {
            update.installed_version = v;
        }
        if let Some(v) = get("Update", "install_target_version") {
            update.install_target_version = v;
        }
    }

    fn load_experimental_section(
        experimental: &mut ExperimentalConfig,
        get: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if let Some(v) = get("Experimental", "timer_start_delay") {
            match parse_u32(&v) {
                Some(n) => experimental.timer_start_delay = n,
                None => eprintln!("Warning: invalid value for [Experimental] timer_start_delay: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Experimental", "timer_interval") {
            match parse_u32(&v) {
                Some(n) => experimental.timer_interval = n,
                None => eprintln!("Warning: invalid value for [Experimental] timer_interval: {v:?}, using default"),
            }
        }
        if let Some(v) = get("Experimental", "timer_only_receive_folders") {
            match parse_bool(&v) {
                Some(b) => experimental.timer_only_receive_folders = b,
                None => eprintln!("Warning: invalid value for [Experimental] timer_only_receive_folders: {v:?}, using default"),
            }
        }
    }

    /// Save the current configuration to disk.
    ///
    /// Writes to `{data_dir}/{profile_name}.ini` using safe file writing
    /// (temp file + rename) via `IniFile::write()`.
    pub fn save(&self, data_dir: &Path, profile_name: &str) -> Result<(), ConfigError> {
        let config_path = data_dir.join(format!("{profile_name}.ini"));
        let data = self.to_ini_data();
        IniFile::write(&config_path, &data)
    }

    /// Serialize only non-default config values to `IniData` (sparse save).
    ///
    /// Compares each field against `AppConfig::default()` and only includes
    /// fields that differ. This produces a minimal INI file suitable for
    /// profile-specific overrides.
    #[must_use]
    pub fn to_sparse_ini_data(&self) -> IniData {
        let defaults = AppConfig::default();
        let mut data = IniData::new();

        // ── General section ──
        let mut general = SectionData::new();
        if self.general.field_score_name != defaults.general.field_score_name {
            general.insert("field_score_name".to_string(), self.general.field_score_name.clone());
        }
        if self.general.data_directory != defaults.general.data_directory {
            general.insert("data_directory".to_string(), self.general.data_directory.clone());
        }
        if self.general.delete_as_spam_message_state != defaults.general.delete_as_spam_message_state {
            general.insert(
                "delete_as_spam_message_state".to_string(),
                self.general.delete_as_spam_message_state.to_ini_str().to_string(),
            );
        }
        if self.general.recover_from_spam_message_state != defaults.general.recover_from_spam_message_state {
            general.insert(
                "recover_from_spam_message_state".to_string(),
                self.general.recover_from_spam_message_state.to_ini_str().to_string(),
            );
        }
        if self.general.verbose != defaults.general.verbose {
            general.insert("verbose".to_string(), self.general.verbose.to_string());
        }
        if !general.is_empty() {
            data.insert("General".to_string(), general);
        }

        // ── Filter section ──
        let mut filter = SectionData::new();
        if self.filter.enabled != defaults.filter.enabled {
            filter.insert("enabled".to_string(), format_bool(self.filter.enabled).to_string());
        }
        if format!("{:.1}", self.filter.spam_threshold) != format!("{:.1}", defaults.filter.spam_threshold) {
            filter.insert("spam_threshold".to_string(), format!("{:.1}", self.filter.spam_threshold));
        }
        if format!("{:.1}", self.filter.unsure_threshold) != format!("{:.1}", defaults.filter.unsure_threshold) {
            filter.insert("unsure_threshold".to_string(), format!("{:.1}", self.filter.unsure_threshold));
        }
        if self.filter.spam_folder_id != defaults.filter.spam_folder_id {
            filter.insert(
                "spam_folder_id".to_string(),
                self.filter.spam_folder_id.as_ref().map_or_else(String::new, super::folder_id::FolderId::to_ini_str),
            );
        }
        if self.filter.unsure_folder_id != defaults.filter.unsure_folder_id {
            filter.insert(
                "unsure_folder_id".to_string(),
                self.filter.unsure_folder_id.as_ref().map_or_else(String::new, super::folder_id::FolderId::to_ini_str),
            );
        }
        if self.filter.ham_folder_id != defaults.filter.ham_folder_id {
            filter.insert(
                "ham_folder_id".to_string(),
                self.filter.ham_folder_id.as_ref().map_or_else(String::new, super::folder_id::FolderId::to_ini_str),
            );
        }
        if self.filter.spam_action != defaults.filter.spam_action {
            filter.insert("spam_action".to_string(), self.filter.spam_action.to_ini_str().to_string());
        }
        if self.filter.unsure_action != defaults.filter.unsure_action {
            filter.insert("unsure_action".to_string(), self.filter.unsure_action.to_ini_str().to_string());
        }
        if self.filter.ham_action != defaults.filter.ham_action {
            filter.insert("ham_action".to_string(), self.filter.ham_action.to_ini_str().to_string());
        }
        if self.filter.spam_mark_as_read != defaults.filter.spam_mark_as_read {
            filter.insert("spam_mark_as_read".to_string(), format_bool(self.filter.spam_mark_as_read).to_string());
        }
        if self.filter.unsure_mark_as_read != defaults.filter.unsure_mark_as_read {
            filter.insert("unsure_mark_as_read".to_string(), format_bool(self.filter.unsure_mark_as_read).to_string());
        }
        if self.filter.ham_mark_as_read != defaults.filter.ham_mark_as_read {
            filter.insert("ham_mark_as_read".to_string(), format_bool(self.filter.ham_mark_as_read).to_string());
        }
        if self.filter.save_spam_info != defaults.filter.save_spam_info {
            filter.insert("save_spam_info".to_string(), format_bool(self.filter.save_spam_info).to_string());
        }
        if format_folder_id_list(&self.filter.watch_folder_ids) != format_folder_id_list(&defaults.filter.watch_folder_ids) {
            filter.insert("watch_folder_ids".to_string(), format_folder_id_list(&self.filter.watch_folder_ids));
        }
        if self.filter.timer_enabled != defaults.filter.timer_enabled {
            filter.insert("timer_enabled".to_string(), format_bool(self.filter.timer_enabled).to_string());
        }
        if format!("{:.1}", self.filter.timer_start_delay) != format!("{:.1}", defaults.filter.timer_start_delay) {
            filter.insert("timer_start_delay".to_string(), format!("{:.1}", self.filter.timer_start_delay));
        }
        if format!("{:.1}", self.filter.timer_interval) != format!("{:.1}", defaults.filter.timer_interval) {
            filter.insert("timer_interval".to_string(), format!("{:.1}", self.filter.timer_interval));
        }
        if self.filter.timer_only_receive_folders != defaults.filter.timer_only_receive_folders {
            filter.insert("timer_only_receive_folders".to_string(), format_bool(self.filter.timer_only_receive_folders).to_string());
        }
        if self.filter.spam_auto_cleanup_enabled != defaults.filter.spam_auto_cleanup_enabled {
            filter.insert("spam_auto_cleanup_enabled".to_string(), format_bool(self.filter.spam_auto_cleanup_enabled).to_string());
        }
        if self.filter.spam_auto_cleanup_days != defaults.filter.spam_auto_cleanup_days {
            filter.insert("spam_auto_cleanup_days".to_string(), self.filter.spam_auto_cleanup_days.to_string());
        }
        if self.filter.clear_exchange_scl != defaults.filter.clear_exchange_scl {
            filter.insert("clear_exchange_scl".to_string(), format_bool(self.filter.clear_exchange_scl).to_string());
        }
        if self.filter.timer_wait_for_sync != defaults.filter.timer_wait_for_sync {
            filter.insert("timer_wait_for_sync".to_string(), format_bool(self.filter.timer_wait_for_sync).to_string());
        }
        if self.filter.startup_scan_max_items != defaults.filter.startup_scan_max_items {
            filter.insert("startup_scan_max_items".to_string(), self.filter.startup_scan_max_items.to_string());
        }
        if self.filter.fast_batch_enabled != defaults.filter.fast_batch_enabled {
            filter.insert("fast_batch_enabled".to_string(), format_bool(self.filter.fast_batch_enabled).to_string());
        }
        if self.filter.fast_batch_threshold != defaults.filter.fast_batch_threshold {
            filter.insert("fast_batch_threshold".to_string(), self.filter.fast_batch_threshold.to_string());
        }
        if self.filter.fast_batch_size != defaults.filter.fast_batch_size {
            filter.insert("fast_batch_size".to_string(), self.filter.fast_batch_size.to_string());
        }
        if format!("{:.1}", self.filter.fast_batch_pause) != format!("{:.1}", defaults.filter.fast_batch_pause) {
            filter.insert("fast_batch_pause".to_string(), format!("{:.1}", self.filter.fast_batch_pause));
        }
        if self.filter.startup_settle_seconds != defaults.filter.startup_settle_seconds {
            filter.insert("startup_settle_seconds".to_string(), self.filter.startup_settle_seconds.to_string());
        }
        if self.filter.startup_settle_max_minutes != defaults.filter.startup_settle_max_minutes {
            filter.insert("startup_settle_max_minutes".to_string(), self.filter.startup_settle_max_minutes.to_string());
        }
        if !filter.is_empty() {
            data.insert("Filter".to_string(), filter);
        }

        // ── Filter_Now section ──
        let mut filter_now = SectionData::new();
        if format_folder_id_list(&self.filter_now.folder_ids) != format_folder_id_list(&defaults.filter_now.folder_ids) {
            filter_now.insert("folder_ids".to_string(), format_folder_id_list(&self.filter_now.folder_ids));
        }
        if self.filter_now.include_sub != defaults.filter_now.include_sub {
            filter_now.insert("include_sub".to_string(), format_bool(self.filter_now.include_sub).to_string());
        }
        if self.filter_now.only_unread != defaults.filter_now.only_unread {
            filter_now.insert("only_unread".to_string(), format_bool(self.filter_now.only_unread).to_string());
        }
        if self.filter_now.only_unseen != defaults.filter_now.only_unseen {
            filter_now.insert("only_unseen".to_string(), format_bool(self.filter_now.only_unseen).to_string());
        }
        if self.filter_now.action_all != defaults.filter_now.action_all {
            filter_now.insert("action_all".to_string(), format_bool(self.filter_now.action_all).to_string());
        }
        if !filter_now.is_empty() {
            data.insert("Filter_Now".to_string(), filter_now);
        }

        // ── Training section ──
        let mut training = SectionData::new();
        if format_folder_id_list(&self.training.ham_folder_ids) != format_folder_id_list(&defaults.training.ham_folder_ids) {
            training.insert("ham_folder_ids".to_string(), format_folder_id_list(&self.training.ham_folder_ids));
        }
        if self.training.ham_include_sub != defaults.training.ham_include_sub {
            training.insert("ham_include_sub".to_string(), format_bool(self.training.ham_include_sub).to_string());
        }
        if format_folder_id_list(&self.training.spam_folder_ids) != format_folder_id_list(&defaults.training.spam_folder_ids) {
            training.insert("spam_folder_ids".to_string(), format_folder_id_list(&self.training.spam_folder_ids));
        }
        if self.training.spam_include_sub != defaults.training.spam_include_sub {
            training.insert("spam_include_sub".to_string(), format_bool(self.training.spam_include_sub).to_string());
        }
        if self.training.train_recovered_spam != defaults.training.train_recovered_spam {
            training.insert("train_recovered_spam".to_string(), format_bool(self.training.train_recovered_spam).to_string());
        }
        if self.training.train_manual_spam != defaults.training.train_manual_spam {
            training.insert("train_manual_spam".to_string(), format_bool(self.training.train_manual_spam).to_string());
        }
        if self.training.roni_mode != defaults.training.roni_mode {
            training.insert("roni_mode".to_string(), self.training.roni_mode.as_str().to_string());
        }
        if self.training.rescore != defaults.training.rescore {
            training.insert("rescore".to_string(), format_bool(self.training.rescore).to_string());
        }
        if self.training.rebuild != defaults.training.rebuild {
            training.insert("rebuild".to_string(), format_bool(self.training.rebuild).to_string());
        }
        if !training.is_empty() {
            data.insert("Training".to_string(), training);
        }

        // ── Notification section ──
        let mut notification = SectionData::new();
        if self.notification.notify_sound_enabled != defaults.notification.notify_sound_enabled {
            notification.insert("notify_sound_enabled".to_string(), format_bool(self.notification.notify_sound_enabled).to_string());
        }
        if self.notification.notify_ham_sound != defaults.notification.notify_ham_sound {
            notification.insert("notify_ham_sound".to_string(), self.notification.notify_ham_sound.clone());
        }
        if self.notification.notify_unsure_sound != defaults.notification.notify_unsure_sound {
            notification.insert("notify_unsure_sound".to_string(), self.notification.notify_unsure_sound.clone());
        }
        if self.notification.notify_spam_sound != defaults.notification.notify_spam_sound {
            notification.insert("notify_spam_sound".to_string(), self.notification.notify_spam_sound.clone());
        }
        if format!("{:.1}", self.notification.notify_accumulate_delay) != format!("{:.1}", defaults.notification.notify_accumulate_delay) {
            notification.insert("notify_accumulate_delay".to_string(), format!("{:.1}", self.notification.notify_accumulate_delay));
        }
        if !notification.is_empty() {
            data.insert("Notification".to_string(), notification);
        }

        // ── Calendar section ──
        let mut calendar = SectionData::new();
        if self.calendar.calendar_filtering_enabled != defaults.calendar.calendar_filtering_enabled {
            calendar.insert("calendar_filtering_enabled".to_string(), format_bool(self.calendar.calendar_filtering_enabled).to_string());
        }
        if self.calendar.calendar_spam_action != defaults.calendar.calendar_spam_action {
            calendar.insert("calendar_spam_action".to_string(), self.calendar.calendar_spam_action.to_ini_str().to_string());
        }
        if !calendar.is_empty() {
            data.insert("Calendar".to_string(), calendar);
        }

        // ── Update section ──
        let mut update = SectionData::new();
        if self.update.enabled != defaults.update.enabled {
            update.insert("enabled".to_string(), format_bool(self.update.enabled).to_string());
        }
        if self.update.update_url != defaults.update.update_url {
            update.insert("update_url".to_string(), self.update.update_url.clone());
        }
        if self.update.check_interval != defaults.update.check_interval {
            update.insert("check_interval".to_string(), self.update.check_interval.to_ini_str().to_string());
        }
        if self.update.last_check_timestamp != defaults.update.last_check_timestamp {
            update.insert("last_check_timestamp".to_string(), self.update.last_check_timestamp.to_string());
        }
        if self.update.update_notified != defaults.update.update_notified {
            update.insert("update_notified".to_string(), format_bool(self.update.update_notified).to_string());
        }
        if self.update.latest_known_version != defaults.update.latest_known_version {
            update.insert("latest_known_version".to_string(), self.update.latest_known_version.clone());
        }
        if self.update.latest_download_url != defaults.update.latest_download_url {
            update.insert("latest_download_url".to_string(), self.update.latest_download_url.clone());
        }
        if self.update.installed_version != defaults.update.installed_version {
            update.insert("installed_version".to_string(), self.update.installed_version.clone());
        }
        if self.update.install_target_version != defaults.update.install_target_version {
            update.insert("install_target_version".to_string(), self.update.install_target_version.clone());
        }
        if !update.is_empty() {
            data.insert("Update".to_string(), update);
        }

        // ── Experimental section ──
        let mut experimental = SectionData::new();
        if self.experimental.timer_start_delay != defaults.experimental.timer_start_delay {
            experimental.insert("timer_start_delay".to_string(), self.experimental.timer_start_delay.to_string());
        }
        if self.experimental.timer_interval != defaults.experimental.timer_interval {
            experimental.insert("timer_interval".to_string(), self.experimental.timer_interval.to_string());
        }
        if self.experimental.timer_only_receive_folders != defaults.experimental.timer_only_receive_folders {
            experimental.insert("timer_only_receive_folders".to_string(), format_bool(self.experimental.timer_only_receive_folders).to_string());
        }
        if !experimental.is_empty() {
            data.insert("Experimental".to_string(), experimental);
        }

        data
    }

    /// Generate INI-formatted string containing only settings that differ from defaults.
    ///
    /// This is a convenience wrapper around `to_sparse_ini_data()` that produces
    /// a ready-to-write INI string.
    #[must_use]
    pub fn to_sparse_ini(&self) -> String {
        let data = self.to_sparse_ini_data();
        let mut output = String::new();
        let mut first_section = true;

        for (section_name, section_data) in &data {
            // Blank line between sections (not before the first)
            if !first_section {
                output.push('\n');
            }
            first_section = false;

            // Write section header
            output.push('[');
            output.push_str(section_name);
            output.push_str("]\n");

            // Write key-value pairs
            for (key, value) in section_data {
                if value.contains('\n') {
                    // Multi-line value: first line after =, continuation lines tab-indented
                    let mut lines = value.lines();
                    if let Some(first_line) = lines.next() {
                        output.push_str(key);
                        output.push_str(" = ");
                        output.push_str(first_line);
                        output.push('\n');
                    }
                    for continuation in lines {
                        output.push('\t');
                        output.push_str(continuation);
                        output.push('\n');
                    }
                } else {
                    output.push_str(key);
                    output.push_str(" = ");
                    output.push_str(value);
                    output.push('\n');
                }
            }
        }

        output
    }

    /// Serialize all config values to `IniData` for writing.
    fn to_ini_data(&self) -> IniData {
        let mut data = IniData::new();

        // ── General section ──
        let mut general = SectionData::new();
        general.insert("field_score_name".to_string(), self.general.field_score_name.clone());
        general.insert("data_directory".to_string(), self.general.data_directory.clone());
        general.insert(
            "delete_as_spam_message_state".to_string(),
            self.general.delete_as_spam_message_state.to_ini_str().to_string(),
        );
        general.insert(
            "recover_from_spam_message_state".to_string(),
            self.general.recover_from_spam_message_state.to_ini_str().to_string(),
        );
        general.insert("verbose".to_string(), self.general.verbose.to_string());
        data.insert("General".to_string(), general);

        // ── Filter section ──
        let mut filter = SectionData::new();
        filter.insert("enabled".to_string(), format_bool(self.filter.enabled).to_string());
        filter.insert("spam_threshold".to_string(), format!("{:.1}", self.filter.spam_threshold));
        filter.insert("unsure_threshold".to_string(), format!("{:.1}", self.filter.unsure_threshold));
        filter.insert(
            "spam_folder_id".to_string(),
            self.filter.spam_folder_id.as_ref().map_or_else(String::new, super::folder_id::FolderId::to_ini_str),
        );
        filter.insert(
            "unsure_folder_id".to_string(),
            self.filter.unsure_folder_id.as_ref().map_or_else(String::new, super::folder_id::FolderId::to_ini_str),
        );
        filter.insert(
            "ham_folder_id".to_string(),
            self.filter.ham_folder_id.as_ref().map_or_else(String::new, super::folder_id::FolderId::to_ini_str),
        );
        filter.insert("spam_action".to_string(), self.filter.spam_action.to_ini_str().to_string());
        filter.insert("unsure_action".to_string(), self.filter.unsure_action.to_ini_str().to_string());
        filter.insert("ham_action".to_string(), self.filter.ham_action.to_ini_str().to_string());
        filter.insert("spam_mark_as_read".to_string(), format_bool(self.filter.spam_mark_as_read).to_string());
        filter.insert("unsure_mark_as_read".to_string(), format_bool(self.filter.unsure_mark_as_read).to_string());
        filter.insert("ham_mark_as_read".to_string(), format_bool(self.filter.ham_mark_as_read).to_string());
        filter.insert("save_spam_info".to_string(), format_bool(self.filter.save_spam_info).to_string());
        filter.insert("watch_folder_ids".to_string(), format_folder_id_list(&self.filter.watch_folder_ids));
        filter.insert("timer_enabled".to_string(), format_bool(self.filter.timer_enabled).to_string());
        filter.insert("timer_start_delay".to_string(), format!("{:.1}", self.filter.timer_start_delay));
        filter.insert("timer_interval".to_string(), format!("{:.1}", self.filter.timer_interval));
        filter.insert("timer_only_receive_folders".to_string(), format_bool(self.filter.timer_only_receive_folders).to_string());
        filter.insert("spam_auto_cleanup_enabled".to_string(), format_bool(self.filter.spam_auto_cleanup_enabled).to_string());
        filter.insert("spam_auto_cleanup_days".to_string(), self.filter.spam_auto_cleanup_days.to_string());
        filter.insert("use_cached_scores".to_string(), format_bool(self.filter.use_cached_scores).to_string());
        filter.insert("clear_exchange_scl".to_string(), format_bool(self.filter.clear_exchange_scl).to_string());
        filter.insert("timer_wait_for_sync".to_string(), format_bool(self.filter.timer_wait_for_sync).to_string());
        filter.insert("startup_scan_max_items".to_string(), self.filter.startup_scan_max_items.to_string());
        filter.insert("fast_batch_enabled".to_string(), format_bool(self.filter.fast_batch_enabled).to_string());
        filter.insert("fast_batch_threshold".to_string(), self.filter.fast_batch_threshold.to_string());
        filter.insert("fast_batch_size".to_string(), self.filter.fast_batch_size.to_string());
        filter.insert("fast_batch_pause".to_string(), format!("{:.1}", self.filter.fast_batch_pause));
        filter.insert("startup_settle_seconds".to_string(), self.filter.startup_settle_seconds.to_string());
        filter.insert("startup_settle_max_minutes".to_string(), self.filter.startup_settle_max_minutes.to_string());
        data.insert("Filter".to_string(), filter);

        // ── Filter_Now section ──
        let mut filter_now = SectionData::new();
        filter_now.insert("folder_ids".to_string(), format_folder_id_list(&self.filter_now.folder_ids));
        filter_now.insert("include_sub".to_string(), format_bool(self.filter_now.include_sub).to_string());
        filter_now.insert("only_unread".to_string(), format_bool(self.filter_now.only_unread).to_string());
        filter_now.insert("only_unseen".to_string(), format_bool(self.filter_now.only_unseen).to_string());
        filter_now.insert("action_all".to_string(), format_bool(self.filter_now.action_all).to_string());
        data.insert("Filter_Now".to_string(), filter_now);

        // ── Training section ──
        let mut training = SectionData::new();
        training.insert("ham_folder_ids".to_string(), format_folder_id_list(&self.training.ham_folder_ids));
        training.insert("ham_include_sub".to_string(), format_bool(self.training.ham_include_sub).to_string());
        training.insert("spam_folder_ids".to_string(), format_folder_id_list(&self.training.spam_folder_ids));
        training.insert("spam_include_sub".to_string(), format_bool(self.training.spam_include_sub).to_string());
        training.insert("train_recovered_spam".to_string(), format_bool(self.training.train_recovered_spam).to_string());
        training.insert("train_manual_spam".to_string(), format_bool(self.training.train_manual_spam).to_string());
        training.insert("rescore".to_string(), format_bool(self.training.rescore).to_string());
        training.insert("rebuild".to_string(), format_bool(self.training.rebuild).to_string());
        training.insert("roni_mode".to_string(), self.training.roni_mode.as_str().to_string());
        data.insert("Training".to_string(), training);

        // ── Notification section ──
        let mut notification = SectionData::new();
        notification.insert("notify_sound_enabled".to_string(), format_bool(self.notification.notify_sound_enabled).to_string());
        notification.insert("notify_ham_sound".to_string(), self.notification.notify_ham_sound.clone());
        notification.insert("notify_unsure_sound".to_string(), self.notification.notify_unsure_sound.clone());
        notification.insert("notify_spam_sound".to_string(), self.notification.notify_spam_sound.clone());
        notification.insert("notify_accumulate_delay".to_string(), format!("{:.1}", self.notification.notify_accumulate_delay));
        data.insert("Notification".to_string(), notification);

        // ── Calendar section ──
        let mut calendar = SectionData::new();
        calendar.insert("calendar_filtering_enabled".to_string(), format_bool(self.calendar.calendar_filtering_enabled).to_string());
        calendar.insert("calendar_spam_action".to_string(), self.calendar.calendar_spam_action.to_ini_str().to_string());
        data.insert("Calendar".to_string(), calendar);

        // ── Update section ──
        let mut update = SectionData::new();
        update.insert("enabled".to_string(), format_bool(self.update.enabled).to_string());
        update.insert("update_url".to_string(), self.update.update_url.clone());
        update.insert("check_interval".to_string(), self.update.check_interval.to_ini_str().to_string());
        update.insert("last_check_timestamp".to_string(), self.update.last_check_timestamp.to_string());
        update.insert("update_notified".to_string(), format_bool(self.update.update_notified).to_string());
        update.insert("latest_known_version".to_string(), self.update.latest_known_version.clone());
        update.insert("latest_download_url".to_string(), self.update.latest_download_url.clone());
        update.insert("installed_version".to_string(), self.update.installed_version.clone());
        update.insert("install_target_version".to_string(), self.update.install_target_version.clone());
        data.insert("Update".to_string(), update);

        // ── Experimental section ──
        let mut experimental = SectionData::new();
        experimental.insert("timer_start_delay".to_string(), self.experimental.timer_start_delay.to_string());
        experimental.insert("timer_interval".to_string(), self.experimental.timer_interval.to_string());
        experimental.insert("timer_only_receive_folders".to_string(), format_bool(self.experimental.timer_only_receive_folders).to_string());
        data.insert("Experimental".to_string(), experimental);

        data
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    #[test]
    fn test_app_config_defaults() {
        let config = AppConfig::default();
        assert_eq!(config.general.field_score_name, "Spam");
        assert!(!config.filter.enabled);
        assert_eq!(config.filter.spam_threshold, 90.0);
        assert_eq!(config.filter.unsure_threshold, 15.0);
        assert_eq!(config.filter.spam_action, FilterAction::Move);
        assert_eq!(config.filter.unsure_action, FilterAction::Move);
        assert_eq!(config.filter.ham_action, FilterAction::Untouched);
        assert!(!config.filter.save_spam_info);
        assert!(config.filter.timer_enabled);
        assert_eq!(config.filter.timer_start_delay, 10.0);
        assert_eq!(config.filter.timer_interval, 4.0);
        assert!(config.filter.timer_only_receive_folders);
        assert_eq!(config.filter.spam_auto_cleanup_days, 30);
        assert!(!config.filter.spam_auto_cleanup_enabled);
    }

    #[test]
    fn test_filter_now_defaults() {
        let config = FilterNowConfig::default();
        assert!(config.folder_ids.is_empty());
        assert!(!config.include_sub);
        assert!(!config.only_unread);
        assert!(!config.only_unseen);
        assert!(config.action_all);
    }

    #[test]
    fn test_training_defaults() {
        let config = TrainingConfig::default();
        assert!(config.ham_folder_ids.is_empty());
        assert!(config.spam_folder_ids.is_empty());
        assert!(config.train_recovered_spam);
        assert!(config.train_manual_spam);
        assert!(config.rescore);
        assert!(config.rebuild);
    }

    #[test]
    fn test_notification_defaults() {
        let config = NotificationConfig::default();
        assert!(!config.notify_sound_enabled);
        assert!(config.notify_ham_sound.is_empty());
        assert_eq!(config.notify_accumulate_delay, 10.0);
    }

    #[test]
    fn test_filter_action_ini_roundtrip() {
        assert_eq!(FilterAction::from_ini_str("Moved"), Some(FilterAction::Move));
        assert_eq!(FilterAction::from_ini_str("Copied"), Some(FilterAction::Copy));
        assert_eq!(FilterAction::from_ini_str("Untouched"), Some(FilterAction::Untouched));
        assert_eq!(FilterAction::from_ini_str("Invalid"), None);

        assert_eq!(FilterAction::Move.to_ini_str(), "Moved");
        assert_eq!(FilterAction::Copy.to_ini_str(), "Copied");
        assert_eq!(FilterAction::Untouched.to_ini_str(), "Untouched");
    }

    #[test]
    fn test_message_read_state_ini_roundtrip() {
        assert_eq!(MessageReadState::from_ini_str("None"), Some(MessageReadState::None));
        assert_eq!(MessageReadState::from_ini_str("Read"), Some(MessageReadState::Read));
        assert_eq!(MessageReadState::from_ini_str("Unread"), Some(MessageReadState::Unread));
        assert_eq!(MessageReadState::from_ini_str("Invalid"), None);

        assert_eq!(MessageReadState::None.to_ini_str(), "None");
        assert_eq!(MessageReadState::Read.to_ini_str(), "Read");
        assert_eq!(MessageReadState::Unread.to_ini_str(), "Unread");
    }

    #[test]
    fn test_load_missing_file_returns_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = AppConfig::load(dir.path(), "nonexistent_profile").unwrap();
        let default = AppConfig::default();
        assert_eq!(config.general.field_score_name, default.general.field_score_name);
        assert_eq!(config.filter.spam_threshold, default.filter.spam_threshold);
        assert_eq!(config.filter.enabled, default.filter.enabled);
    }

    #[test]
    fn test_save_and_load_roundtrip() {
        use crate::folder_id::{EntryId, StoreId};

        let dir = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.general.field_score_name = "MyScore".to_string();
        config.general.verbose = 2;
        config.filter.enabled = true;
        config.filter.spam_threshold = 85.0;
        config.filter.unsure_threshold = 20.0;
        config.filter.spam_action = FilterAction::Copy;
        config.filter.spam_mark_as_read = true;
        config.filter.watch_folder_ids = vec![
            FolderId::new(StoreId::new("AABB"), EntryId::new("CCDD")),
        ];
        config.filter.spam_folder_id = Some(FolderId::new(
            StoreId::new("1122"),
            EntryId::new("3344"),
        ));
        config.training.rebuild = false;
        config.notification.notify_sound_enabled = true;
        config.notification.notify_ham_sound = "C:\\sounds\\ham.wav".to_string();

        config.save(dir.path(), "test_profile").unwrap();
        let loaded = AppConfig::load(dir.path(), "test_profile").unwrap();

        assert_eq!(loaded.general.field_score_name, "MyScore");
        assert_eq!(loaded.general.verbose, 2);
        assert!(loaded.filter.enabled);
        assert_eq!(loaded.filter.spam_threshold, 85.0);
        assert_eq!(loaded.filter.unsure_threshold, 20.0);
        assert_eq!(loaded.filter.spam_action, FilterAction::Copy);
        assert!(loaded.filter.spam_mark_as_read);
        assert_eq!(loaded.filter.watch_folder_ids.len(), 1);
        assert_eq!(loaded.filter.watch_folder_ids[0].store_id.0, "AABB");
        assert!(loaded.filter.spam_folder_id.is_some());
        let spam_fid = loaded.filter.spam_folder_id.unwrap();
        assert_eq!(spam_fid.store_id.0, "1122");
        assert_eq!(spam_fid.entry_id.0, "3344");
        assert!(!loaded.training.rebuild);
        assert!(loaded.notification.notify_sound_enabled);
        assert_eq!(loaded.notification.notify_ham_sound, "C:\\sounds\\ham.wav");
    }

    #[test]
    fn test_load_with_invalid_values_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let ini_content = "\
[General]
verbose = not_a_number
field_score_name = CustomField

[Filter]
enabled = maybe
spam_threshold = abc
unsure_threshold = 25.0
spam_action = InvalidAction
";
        std::fs::write(dir.path().join("bad_profile.ini"), ini_content).unwrap();
        let config = AppConfig::load(dir.path(), "bad_profile").unwrap();

        // Valid values should be loaded
        assert_eq!(config.general.field_score_name, "CustomField");
        assert_eq!(config.filter.unsure_threshold, 25.0);

        // Invalid values should fall back to defaults
        assert_eq!(config.general.verbose, 0); // default
        assert!(!config.filter.enabled); // default (parse failed)
        assert_eq!(config.filter.spam_threshold, 90.0); // default
        assert_eq!(config.filter.spam_action, FilterAction::Move); // default
    }

    #[test]
    fn test_load_overlay_overrides_main() {
        let dir = tempfile::tempdir().unwrap();
        let main_content = "\
[Filter]
spam_threshold = 85.0
unsure_threshold = 20.0
enabled = True
";
        let overlay_content = "\
[Filter]
spam_threshold = 95.0
";
        std::fs::write(dir.path().join("overlay_test.ini"), main_content).unwrap();
        std::fs::write(dir.path().join("bayes_customize.ini"), overlay_content).unwrap();

        let config = AppConfig::load(dir.path(), "overlay_test").unwrap();

        // Overlay value takes precedence
        assert_eq!(config.filter.spam_threshold, 95.0);
        // Main values still loaded for non-overlay keys
        assert_eq!(config.filter.unsure_threshold, 20.0);
        assert!(config.filter.enabled);
    }

    // ── FilterConfig helper method tests ──

    #[test]
    fn test_has_unsure_folder_configured_returns_false_when_none() {
        let config = FilterConfig::default();
        assert!(!config.has_unsure_folder_configured());
    }

    #[test]
    fn test_has_unsure_folder_configured_returns_true_when_some_valid() {
        use crate::folder_id::{EntryId, StoreId};

        let mut config = FilterConfig::default();
        config.unsure_folder_id = Some(FolderId::new(
            StoreId::new("AABB1122"),
            EntryId::new("CCDD3344"),
        ));
        assert!(config.has_unsure_folder_configured());
    }

    #[test]
    fn test_has_unsure_folder_configured_returns_true_with_empty_entry_id() {
        use crate::folder_id::{EntryId, StoreId};

        let mut config = FilterConfig::default();
        config.unsure_folder_id = Some(FolderId::new(
            StoreId::new("AABB1122"),
            EntryId::new(""), // empty entry_id — corrupted state
        ));
        // Still returns true (it IS configured, just in a bad state)
        assert!(config.has_unsure_folder_configured());
    }

    #[test]
    fn test_has_spam_folder_configured_returns_false_when_none() {
        let config = FilterConfig::default();
        assert!(!config.has_spam_folder_configured());
    }

    #[test]
    fn test_has_spam_folder_configured_returns_true_when_some_valid() {
        use crate::folder_id::{EntryId, StoreId};

        let mut config = FilterConfig::default();
        config.spam_folder_id = Some(FolderId::new(
            StoreId::new("1122AABB"),
            EntryId::new("3344CCDD"),
        ));
        assert!(config.has_spam_folder_configured());
    }

    // ── Spam Auto-Cleanup INI Roundtrip Tests ────────────────────────────

    #[test]
    fn test_save_and_load_roundtrip_cleanup_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.filter.spam_auto_cleanup_enabled = true;
        config.filter.spam_auto_cleanup_days = 14;

        config.save(dir.path(), "cleanup_test").unwrap();
        let loaded = AppConfig::load(dir.path(), "cleanup_test").unwrap();

        assert!(loaded.filter.spam_auto_cleanup_enabled);
        assert_eq!(loaded.filter.spam_auto_cleanup_days, 14);
    }

    #[test]
    fn test_save_and_load_roundtrip_cleanup_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.filter.spam_auto_cleanup_enabled = false;
        config.filter.spam_auto_cleanup_days = 30;

        config.save(dir.path(), "cleanup_disabled_test").unwrap();
        let loaded = AppConfig::load(dir.path(), "cleanup_disabled_test").unwrap();

        assert!(!loaded.filter.spam_auto_cleanup_enabled);
        assert_eq!(loaded.filter.spam_auto_cleanup_days, 30);
    }

    #[test]
    fn test_sparse_save_includes_cleanup_when_non_default() {
        let mut config = AppConfig::default();
        config.filter.spam_auto_cleanup_enabled = true;
        config.filter.spam_auto_cleanup_days = 7;

        let sparse = config.to_sparse_ini_data();
        let filter_section = sparse.get("Filter").expect("Filter section should exist");

        assert_eq!(
            filter_section.get("spam_auto_cleanup_enabled"),
            Some(&"True".to_string())
        );
        assert_eq!(
            filter_section.get("spam_auto_cleanup_days"),
            Some(&"7".to_string())
        );
    }

    #[test]
    fn test_sparse_save_excludes_cleanup_when_default() {
        let config = AppConfig::default();
        let sparse = config.to_sparse_ini_data();

        // No Filter section at all if everything is default
        if let Some(filter_section) = sparse.get("Filter") {
            assert!(
                filter_section.get("spam_auto_cleanup_enabled").is_none(),
                "default cleanup_enabled should not appear in sparse INI"
            );
            assert!(
                filter_section.get("spam_auto_cleanup_days").is_none(),
                "default cleanup_days should not appear in sparse INI"
            );
        }
    }

    #[test]
    fn test_load_cleanup_from_ini_string() {
        let dir = tempfile::tempdir().unwrap();
        let ini_content = "\
[Filter]
spam_auto_cleanup_enabled = True
spam_auto_cleanup_days = 60
";
        std::fs::write(dir.path().join("cleanup_ini.ini"), ini_content).unwrap();
        let config = AppConfig::load(dir.path(), "cleanup_ini").unwrap();

        assert!(config.filter.spam_auto_cleanup_enabled);
        assert_eq!(config.filter.spam_auto_cleanup_days, 60);
    }

    #[test]
    fn test_load_cleanup_invalid_days_uses_default() {
        let dir = tempfile::tempdir().unwrap();
        let ini_content = "\
[Filter]
spam_auto_cleanup_enabled = True
spam_auto_cleanup_days = not_a_number
";
        std::fs::write(dir.path().join("bad_days.ini"), ini_content).unwrap();
        let config = AppConfig::load(dir.path(), "bad_days").unwrap();

        assert!(config.filter.spam_auto_cleanup_enabled);
        assert_eq!(config.filter.spam_auto_cleanup_days, 30); // default
    }

    #[test]
    fn test_load_cleanup_invalid_enabled_uses_default() {
        let dir = tempfile::tempdir().unwrap();
        let ini_content = "\
[Filter]
spam_auto_cleanup_enabled = maybe
spam_auto_cleanup_days = 7
";
        std::fs::write(dir.path().join("bad_enabled.ini"), ini_content).unwrap();
        let config = AppConfig::load(dir.path(), "bad_enabled").unwrap();

        assert!(!config.filter.spam_auto_cleanup_enabled); // default
        assert_eq!(config.filter.spam_auto_cleanup_days, 7);
    }

    #[test]
    fn test_from_ini_data_loads_cleanup_fields() {
        let mut data = IniData::new();
        let mut filter = SectionData::new();
        filter.insert("spam_auto_cleanup_enabled".to_string(), "True".to_string());
        filter.insert("spam_auto_cleanup_days".to_string(), "21".to_string());
        data.insert("Filter".to_string(), filter);

        let config = AppConfig::from_ini_data(&data);
        assert!(config.filter.spam_auto_cleanup_enabled);
        assert_eq!(config.filter.spam_auto_cleanup_days, 21);
    }

    // ─── RoniMode ([Training] roni_mode) ────────────────────────────────

    fn roni_data(value: &str) -> IniData {
        let mut data = IniData::new();
        let mut training = SectionData::new();
        training.insert("roni_mode".to_string(), value.to_string());
        data.insert("Training".to_string(), training);
        data
    }

    #[test]
    fn test_roni_mode_default_is_lenient() {
        assert_eq!(RoniMode::default(), RoniMode::Lenient);
        assert_eq!(TrainingConfig::default().roni_mode, RoniMode::Lenient);
        assert_eq!(AppConfig::default().training.roni_mode, RoniMode::Lenient);
        // Missing key keeps the default.
        let config = AppConfig::from_ini_data(&IniData::new());
        assert_eq!(config.training.roni_mode, RoniMode::Lenient);
    }

    #[test]
    fn test_roni_mode_parse_roundtrip_all_values() {
        for mode in [RoniMode::Disabled, RoniMode::Lenient, RoniMode::Strict] {
            assert_eq!(RoniMode::parse(mode.as_str()), Some(mode));
            let config = AppConfig::from_ini_data(&roni_data(mode.as_str()));
            assert_eq!(config.training.roni_mode, mode);
        }
    }

    #[test]
    fn test_roni_mode_parse_case_and_whitespace() {
        assert_eq!(RoniMode::parse("DISABLED"), Some(RoniMode::Disabled));
        assert_eq!(RoniMode::parse("  Strict  "), Some(RoniMode::Strict));
        assert_eq!(RoniMode::parse("\tLeNiEnT\t"), Some(RoniMode::Lenient));
        let config = AppConfig::from_ini_data(&roni_data("  STRICT "));
        assert_eq!(config.training.roni_mode, RoniMode::Strict);
        let config = AppConfig::from_ini_data(&roni_data("Disabled"));
        assert_eq!(config.training.roni_mode, RoniMode::Disabled);
    }

    #[test]
    fn test_roni_mode_invalid_falls_back_to_default() {
        assert_eq!(RoniMode::parse("bogus"), None);
        assert_eq!(RoniMode::parse(""), None);
        for bad in ["bogus", "", "   ", "1", "len ient"] {
            let config = AppConfig::from_ini_data(&roni_data(bad));
            assert_eq!(config.training.roni_mode, RoniMode::Lenient, "value {bad:?}");
        }
    }

    #[test]
    fn test_roni_mode_sparse_save() {
        // Default value is omitted.
        let config = AppConfig::default();
        let data = config.to_sparse_ini_data();
        assert!(data.get("Training").is_none_or(|t| !t.contains_key("roni_mode")));
        assert!(!config.to_sparse_ini().contains("roni_mode"));

        // Non-default values are written and reload identically.
        for (mode, text) in [(RoniMode::Disabled, "disabled"), (RoniMode::Strict, "strict")] {
            let mut config = AppConfig::default();
            config.training.roni_mode = mode;
            let data = config.to_sparse_ini_data();
            assert_eq!(data["Training"]["roni_mode"], text);
            assert_eq!(AppConfig::from_ini_data(&data).training.roni_mode, mode);
        }
    }
}
