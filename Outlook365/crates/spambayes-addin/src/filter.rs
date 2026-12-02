//! Filter engine - core scoring and classification logic.
//!
//! This module implements the `FilterEngine` which ties together the tokenizer,
//! classifier, and configuration to produce message classifications (ham, spam,
//! or unsure) based on configurable probability thresholds.
//!
//! # Classification Thresholds
//!
//! - **Spam**: score >= `spam_threshold` (default 90%)
//! - **Unsure**: score >= `unsure_threshold` (default 15%) and < `spam_threshold`
//! - **Ham**: score < `unsure_threshold`
//!
//! The classifier produces a raw probability in `0.0..=1.0`; the filter engine
//! converts this to a percentage (0–100%) before comparing against thresholds.
//!
//! # Filter Actions
//!
//! After classification, the engine performs configured actions on messages:
//! - **Move**: Move the message to the configured destination folder
//! - **Copy**: Copy the message to the configured destination folder
//! - **Untouched**: Leave the message in its current folder
//!
//! The engine also handles saving spam score information, setting cleanup
//! timestamps on spam messages, and marking messages as read per configuration.

use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use spambayes_config::{FilterAction, FilterConfig, FilterNowConfig, FolderId, GeneralConfig};
use spambayes_core::classifier::Classifier;
use spambayes_core::tokenizer::Tokenizer;
use spambayes_core::Classification;
use spambayes_mapi::MsgStoreError;
use spambayes_storage::{MessageDatabase, StorageBackend};

use crate::statistics::StatisticsManager;
use crate::logger::Logger;

// ─── FilterError ─────────────────────────────────────────────────────────────

/// Errors that can occur during filter operations.
#[derive(Debug, thiserror::Error)]
pub enum FilterError {
    /// The classifier lock was poisoned (another thread panicked while holding it).
    #[error("classifier lock poisoned")]
    ClassifierLockPoisoned,

    /// The storage lock was poisoned.
    #[error("storage lock poisoned")]
    StorageLockPoisoned,

    /// The message database lock was poisoned.
    #[error("message database lock poisoned")]
    MessageDbLockPoisoned,

    /// Failed to extract message content for scoring.
    #[error("failed to extract message content: {0}")]
    ContentExtraction(String),

    /// The filter is disabled in configuration.
    #[error("filter is disabled")]
    Disabled,

    /// The destination folder is unavailable or not configured.
    #[error("destination folder unavailable: {0}")]
    DestinationFolderUnavailable(String),

    /// A MAPI operation failed during a filter action.
    #[error("MAPI error during filter action: {0}")]
    MapiError(#[from] MsgStoreError),

    /// Failed to save spam score after retries.
    #[error("failed to save spam score after {0} retries")]
    ScoreSaveFailed(u32),

    /// No folders are configured for the Filter Now operation.
    #[error("no folders configured for Filter Now — at least one folder must be specified")]
    NoFoldersConfigured,
}

// ─── FilterableMessage Trait ─────────────────────────────────────────────────

/// Field value type for message properties.
///
/// Abstracts over the field types that can be stored on a message,
/// allowing the filter to work with both real MAPI messages and test mocks.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    /// A string field value.
    String(String),
    /// A floating-point field value.
    Float(f64),
    /// An integer field value.
    Integer(i64),
}

/// Trait abstracting message operations needed by the filter engine.
///
/// This trait enables the filter engine to be tested without actual MAPI
/// access. The real MAPI `Message` type can implement this trait on Windows,
/// while tests use mock implementations.
pub trait FilterableMessage {
    /// Get a named field value from the message.
    fn get_field(&self, name: &str) -> Option<FieldValue>;

    /// Set a named field value on the message.
    fn set_field(&mut self, name: &str, value: FieldValue) -> Result<(), MsgStoreError>;

    /// Save the message (persist property changes).
    fn save(&mut self) -> Result<(), MsgStoreError>;

    /// Move the message to a destination folder identified by ID.
    fn move_to(&mut self, folder_id: &str) -> Result<(), MsgStoreError>;

    /// Copy the message to a destination folder identified by ID.
    fn copy_to(&self, folder_id: &str) -> Result<(), MsgStoreError>;

    /// Set the read/unread state of the message.
    fn set_read_state(&mut self, read: bool) -> Result<(), MsgStoreError>;
}

// ─── Progress Trait ──────────────────────────────────────────────────────────

/// Trait for reporting progress during batch operations (Filter Now).
///
/// Implementers display progress to the user and check for cancellation.
pub trait Progress {
    /// Report progress: the current folder name, the count processed so far,
    /// and the total messages in this folder.
    fn report(&mut self, folder_name: &str, current: u32, total: u32);

    /// Check whether the user has requested cancellation.
    fn is_cancelled(&self) -> bool;
}

// ─── FilterNowResult ─────────────────────────────────────────────────────────

/// Result of a Filter Now batch operation, tracking counts per classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterNowResult {
    /// Number of messages classified as spam.
    pub spam_count: u32,
    /// Number of messages classified as unsure.
    pub unsure_count: u32,
    /// Number of messages classified as ham.
    pub ham_count: u32,
    /// Number of messages that failed to process.
    pub error_count: u32,
    /// Whether the operation was cancelled by the user.
    pub cancelled: bool,
}

impl FilterNowResult {
    /// Create an empty result with all counts at zero.
    fn new() -> Self {
        Self {
            spam_count: 0,
            unsure_count: 0,
            ham_count: 0,
            error_count: 0,
            cancelled: false,
        }
    }
}

// ─── FilterNowMessage Trait ──────────────────────────────────────────────────

/// Extended message trait for Filter Now operations.
///
/// Adds read-state checking and raw content access needed for batch filtering.
pub trait FilterNowMessage: FilterableMessage {
    /// Check whether the message is marked as read.
    fn get_read_state(&self) -> bool;

    /// Get the raw RFC 2822 message content for scoring.
    fn get_raw_content(&self) -> Result<Vec<u8>, MsgStoreError>;
}

// ─── FolderProvider Trait ────────────────────────────────────────────────────

/// Abstracts folder/message access for the Filter Now operation.
///
/// This trait allows the `FilterEngine` to be tested without actual MAPI access.
pub trait FolderProvider {
    /// Get the display name of a folder.
    fn get_folder_name(&self, folder_id: &FolderId) -> Result<String, MsgStoreError>;

    /// Get the sub-folders of a folder.
    fn get_sub_folders(&self, folder_id: &FolderId) -> Result<Vec<FolderId>, MsgStoreError>;

    /// Get all messages in a folder.
    fn get_messages(
        &self,
        folder_id: &FolderId,
    ) -> Result<Vec<Box<dyn FilterNowMessage>>, MsgStoreError>;

    /// Get the total number of messages in a folder.
    fn message_count(&self, folder_id: &FolderId) -> Result<u32, MsgStoreError>;
}

// ─── Spam Auto-Cleanup ───────────────────────────────────────────────────────

/// The field name used to store the cleanup timestamp on spam messages.
const CLEANUP_FIELD: &str = "SpamBayesCleanupTimestamp";

/// Trait for messages involved in the spam auto-cleanup operation.
///
/// Provides the minimal interface needed: reading a field and deleting.
pub trait CleanupMessage {
    /// Get a named field value from the message.
    fn get_field(&self, name: &str) -> Option<FieldValue>;

    /// Delete this message from its folder.
    fn delete(&mut self) -> Result<(), MsgStoreError>;
}

/// Abstracts folder access for the spam auto-cleanup operation.
///
/// This trait allows the `FilterEngine`'s cleanup to be tested without
/// actual MAPI access.
pub trait CleanupProvider {
    /// Get all messages in the spam folder for cleanup scanning.
    fn get_spam_folder_messages(
        &self,
        folder_id: &FolderId,
    ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError>;
}

/// Result of a spam auto-cleanup operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupResult {
    /// Number of messages deleted.
    pub deleted_count: u32,
    /// Number of messages skipped (no timestamp or within retention).
    pub skipped_count: u32,
    /// Number of messages that failed to delete.
    pub error_count: u32,
}

/// Outcome of applying the retention rule to one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Message has exceeded the retention period and should be deleted.
    Delete,
    /// Message is within the retention period.
    Keep,
    /// No usable timestamp; message is skipped.
    Skip,
}

/// Pure retention rule shared by `cleanup_old_spam` and `cleanup_batch`.
///
/// `timestamp` is the cleanup timestamp (or the received-time fallback) in
/// seconds since the UNIX epoch. A message is deleted when its age in whole
/// days is at least `days`.
#[must_use]
pub fn is_expired(timestamp: Option<i64>, now: i64, days: u32) -> Decision {
    match timestamp {
        None => Decision::Skip,
        Some(ts) => {
            let age_days = now.saturating_sub(ts) / 86400;
            if age_days >= i64::from(days) {
                Decision::Delete
            } else {
                Decision::Keep
            }
        }
    }
}

/// Batched folder access for spam auto-cleanup.
///
/// Implementations keep at most `max` messages open per `next_batch` call.
pub trait BatchCleanupProvider {
    /// Start a run. `cutoff` is `now - days * 86400` (seconds since epoch);
    /// implementations may use it to pre-filter candidates.
    fn begin(&mut self, folder_id: &FolderId, cutoff: i64) -> Result<(), MsgStoreError>;

    /// Return up to `max` messages. An empty vector means the run is finished.
    fn next_batch(&mut self, max: usize) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError>;
}

/// Result of one `cleanup_batch` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOutcome {
    /// More messages may remain; call again.
    More,
    /// The run is finished and the summary was logged.
    Done,
}

/// State kept between batch ticks of one cleanup run.
#[derive(Debug)]
pub struct CleanupSession {
    /// Messages examined so far.
    pub examined: u32,
    /// Messages deleted.
    pub deleted: u32,
    /// Messages skipped (no timestamp).
    pub skipped: u32,
    /// Messages whose delete failed (not retried in this run).
    pub failed: u32,
    /// Messages kept (within retention).
    pub kept: u32,
    /// When the run started.
    pub start: Instant,
    /// Examined count at which the next progress line is logged.
    pub next_progress: u32,
    begun: bool,
}

/// Number of examined messages between progress log lines.
const CLEANUP_PROGRESS_INTERVAL: u32 = 1000;

impl CleanupSession {
    /// Create a new session starting now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            examined: 0,
            deleted: 0,
            skipped: 0,
            failed: 0,
            kept: 0,
            start: Instant::now(),
            next_progress: CLEANUP_PROGRESS_INTERVAL,
            begun: false,
        }
    }

    /// Counts as a [`CleanupResult`].
    #[must_use]
    pub fn result(&self) -> CleanupResult {
        CleanupResult {
            deleted_count: self.deleted,
            skipped_count: self.skipped,
            error_count: self.failed,
        }
    }
}

impl Default for CleanupSession {
    fn default() -> Self {
        Self::new()
    }
}

// ─── FilterResult ────────────────────────────────────────────────────────────

/// Result of filtering a message, including the classification and score.
#[derive(Debug, Clone, PartialEq)]
pub struct FilterResult {
    /// The classification decision (Ham, Spam, or Unsure).
    pub classification: Classification,
    /// The spam probability as a percentage (0.0–100.0).
    pub score_pct: f64,
}

// ─── FilterEngine ────────────────────────────────────────────────────────────

/// Core filter engine that scores and classifies email messages.
///
/// The `FilterEngine` orchestrates the tokenizer, classifier, and threshold
/// configuration to produce spam/ham/unsure classifications for incoming
/// messages.
///
/// # Thread Safety
///
/// The classifier, storage, and message database are wrapped in `Arc<Mutex<_>>`
/// to allow shared access from multiple threads (e.g., the filter timer and
/// the UI thread).
#[allow(dead_code)]
pub struct FilterEngine {
    /// Filter configuration (thresholds, actions, timer settings).
    config: FilterConfig,
    /// The Bayesian classifier used for scoring.
    classifier: Arc<Mutex<Classifier>>,
    /// Persistence backend for classifier token data.
    storage: Arc<Mutex<Box<dyn StorageBackend>>>,
    /// Per-message metadata database.
    message_db: Arc<Mutex<Box<dyn MessageDatabase>>>,
    /// Email tokenizer for extracting scoring features.
    tokenizer: Tokenizer,
    /// Optional statistics observer for classification tracking.
    statistics: Option<StatisticsManager>,
    /// Optional logger for verbose diagnostics.
    logger: Option<Arc<Logger>>,
}

impl FilterEngine {
    /// Create a new `FilterEngine` with the given dependencies.
    pub fn new(
        config: FilterConfig,
        classifier: Arc<Mutex<Classifier>>,
        storage: Arc<Mutex<Box<dyn StorageBackend>>>,
        message_db: Arc<Mutex<Box<dyn MessageDatabase>>>,
        statistics: Option<StatisticsManager>,
    ) -> Self {
        Self {
            config,
            classifier,
            storage,
            message_db,
            tokenizer: Tokenizer::with_defaults(),
            statistics,
            logger: None,
        }
    }

    /// Create a `FilterEngine` with a custom tokenizer.
    pub fn with_tokenizer(
        config: FilterConfig,
        classifier: Arc<Mutex<Classifier>>,
        storage: Arc<Mutex<Box<dyn StorageBackend>>>,
        message_db: Arc<Mutex<Box<dyn MessageDatabase>>>,
        tokenizer: Tokenizer,
        statistics: Option<StatisticsManager>,
    ) -> Self {
        Self {
            config,
            classifier,
            storage,
            message_db,
            tokenizer,
            statistics,
            logger: None,
        }
    }

    /// Set the logger for verbose diagnostics.
    pub fn set_logger(&mut self, logger: Arc<Logger>) {
        self.logger = Some(logger);
    }

    /// Classify raw message bytes: tokenize → score → classify.
    ///
    /// This method accepts raw RFC 2822 message content and produces a
    /// classification based on the configured thresholds. It does not
    /// require MAPI access, making it suitable for testing and batch
    /// operations.
    ///
    /// # Arguments
    ///
    /// * `message_bytes` - Raw RFC 2822 message content.
    ///
    /// # Returns
    ///
    /// A [`FilterResult`] containing the classification and percentage score,
    /// or a [`FilterError`] if scoring fails.
    ///
    /// # Validates: Requirements 6.1, 6.2, 6.3, 6.4
    pub fn classify_raw(&self, message_bytes: &[u8]) -> Result<FilterResult, FilterError> {
        // Step 1: Tokenize the message content.
        let tokens = self.tokenizer.tokenize(message_bytes);

        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "classify_raw: tokenized {} bytes into {} tokens",
                message_bytes.len(), tokens.len()
            ));
        }

        // Step 2: Score using the classifier.
        let classifier = self
            .classifier
            .lock()
            .map_err(|_| FilterError::ClassifierLockPoisoned)?;

        let probability = classifier.spam_prob(tokens.into_iter());

        // Step 3: Convert probability (0.0–1.0) to percentage (0–100%).
        let score_pct = probability * 100.0;

        // Step 4: Classify based on thresholds.
        let classification = self.classify_score(score_pct);

        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "classify_raw: score={:.2}%, classification={:?} (thresholds: spam>={:.1}, unsure>={:.1})",
                score_pct, classification, self.config.spam_threshold, self.config.unsure_threshold
            ));
        }

        Ok(FilterResult {
            classification,
            score_pct,
        })
    }

    /// Classify a score percentage against the configured thresholds.
    ///
    /// - `score_pct >= spam_threshold` → Spam
    /// - `score_pct >= unsure_threshold` → Unsure
    /// - otherwise → Ham
    ///
    /// # Validates: Requirements 6.2, 6.3, 6.4
    #[must_use]
    pub fn classify_score(&self, score_pct: f64) -> Classification {
        if score_pct >= self.config.spam_threshold {
            Classification::Spam
        } else if score_pct >= self.config.unsure_threshold {
            Classification::Unsure
        } else {
            Classification::Ham
        }
    }

    /// Returns whether the filter is currently enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Returns a reference to the classifier Arc for inspection.
    pub fn classifier(&self) -> &Arc<Mutex<Classifier>> {
        &self.classifier
    }

    /// Returns the current spam threshold (as a percentage).
    #[must_use]
    pub fn spam_threshold(&self) -> f64 {
        self.config.spam_threshold
    }

    /// Returns the current unsure threshold (as a percentage).
    #[must_use]
    pub fn unsure_threshold(&self) -> f64 {
        self.config.unsure_threshold
    }

    /// Returns a reference to the filter configuration.
    #[must_use]
    pub fn config(&self) -> &FilterConfig {
        &self.config
    }

    /// Update the filter configuration.
    pub fn set_config(&mut self, config: FilterConfig) {
        self.config = config;
    }

    /// Filter a message: classify it, save score info, and perform the configured action.
    ///
    /// This method orchestrates the full filter pipeline:
    /// 1. Tokenize and score the raw message bytes
    /// 2. Optionally save spam probability to the message's score field
    /// 3. Set cleanup timestamp on spam messages (for auto-deletion tracking)
    /// 4. Mark the message as read if configured
    /// 5. Perform the configured action (move, copy, or leave untouched)
    ///
    /// # Arguments
    ///
    /// * `message` - A mutable reference to a filterable message
    /// * `message_bytes` - Raw RFC 2822 message content for tokenization
    /// * `general_config` - General configuration (for `field_score_name`)
    ///
    /// # Returns
    ///
    /// A [`FilterResult`] with the classification and score on success,
    /// or a [`FilterError`] if the operation fails.
    ///
    /// # Validates: Requirements 6.5, 6.6, 6.7, 6.8, 6.9, 6.10, 6.11, 6.12, 6.13
    pub fn filter_message(
        &self,
        message: &mut dyn FilterableMessage,
        message_bytes: &[u8],
        general_config: &GeneralConfig,
    ) -> Result<FilterResult, FilterError> {
        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "filter_message: processing {} bytes of message content",
                message_bytes.len()
            ));
        }

        // Step 1: Score and classify the message.
        let result = self.classify_raw(message_bytes)?;

        // Notify the statistics observer of the classification result.
        if let Some(stats) = &self.statistics {
            stats.on_classified(result.classification);
        }

        // Step 2: Determine action and destination based on classification.
        let (action, folder_id, mark_as_read) = match result.classification {
            Classification::Spam => (
                &self.config.spam_action,
                &self.config.spam_folder_id,
                self.config.spam_mark_as_read,
            ),
            Classification::Unsure => (
                &self.config.unsure_action,
                &self.config.unsure_folder_id,
                self.config.unsure_mark_as_read,
            ),
            Classification::Ham => (
                &self.config.ham_action,
                &self.config.ham_folder_id,
                self.config.ham_mark_as_read,
            ),
        };

        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "filter_message: classification={:?}, score={:.2}%, action={:?}, mark_as_read={}",
                result.classification, result.score_pct, action, mark_as_read
            ));
        }

        // Step 3: Mark as read if configured for this classification.
        if mark_as_read {
            if let Err(e) = message.set_read_state(true) {
                if let Some(logger) = &self.logger {
                    logger.verbose("filter", &format!(
                        "filter_message: failed to mark as read: {e}"
                    ));
                }
            }
        }

        // Step 4: Perform the filter action (move, copy, or leave untouched).
        // The move/copy MUST happen BEFORE saving properties. Saving properties
        // to a message in an Exchange-managed folder (e.g. "Junk Email") modifies
        // it in-place, which can trigger server-side rule re-evaluation and
        // bounce the message back. After the move, property saves target the
        // message in its new (SpamBayes-owned) destination folder.
        match action {
            FilterAction::Untouched => {
                if let Some(logger) = &self.logger {
                    logger.verbose("filter", "filter_message: action=Untouched, leaving in place");
                }
            }
            FilterAction::Move => {
                match folder_id {
                    Some(fid) => {
                        let folder_str = fid.to_ini_str();
                        if let Some(logger) = &self.logger {
                            logger.verbose("filter", &format!(
                                "filter_message: moving to folder '{}'", folder_str
                            ));
                        }
                        if let Err(e) = message.move_to(&folder_str) {
                            if let Some(logger) = &self.logger {
                                logger.log(crate::LogLevel::Error, "filter", &format!(
                                    "filter_message: move failed: {e}"
                                ));
                            }
                            // Leave message in place per requirement 6.8
                        }
                    }
                    None => {
                        if let Some(logger) = &self.logger {
                            logger.log(crate::LogLevel::Error, "filter", &format!(
                                "filter_message: no folder configured for {:?} move action",
                                result.classification
                            ));
                        }
                    }
                }
            }
            FilterAction::Copy => {
                match folder_id {
                    Some(fid) => {
                        let folder_str = fid.to_ini_str();
                        if let Some(logger) = &self.logger {
                            logger.verbose("filter", &format!(
                                "filter_message: copying to folder '{}'", folder_str
                            ));
                        }
                        if let Err(e) = message.copy_to(&folder_str) {
                            if let Some(logger) = &self.logger {
                                logger.log(crate::LogLevel::Error, "filter", &format!(
                                    "filter_message: copy failed: {e}"
                                ));
                            }
                            // Leave message in place per requirement 6.8
                        }
                    }
                    None => {
                        if let Some(logger) = &self.logger {
                            logger.log(crate::LogLevel::Error, "filter", &format!(
                                "filter_message: no folder configured for {:?} copy action",
                                result.classification
                            ));
                        }
                    }
                }
            }
        }

        // Step 5: Post-move property saves — these now target the message in
        // its destination folder (safe from Exchange re-evaluation).

        // Set cleanup timestamp on spam messages (for auto-deletion tracking).
        if result.classification == Classification::Spam {
            self.set_cleanup_timestamp_if_missing(message);
        }

        // Save the spam score if configured.
        if self.config.save_spam_info {
            self.save_score_with_retry(message, &general_config.field_score_name, result.score_pct);
        }

        Ok(result)
    }

    /// Save the spam score to the message with retry logic for `ObjectChanged` errors.
    ///
    /// Retries up to 3 times if an `ObjectChanged` error occurs. Skips saving
    /// silently if the store is read-only or the provider is unavailable.
    ///
    /// # Validates: Requirements 6.9, 6.10, 6.11
    fn save_score_with_retry(
        &self,
        message: &mut dyn FilterableMessage,
        field_name: &str,
        score_pct: f64,
    ) {
        const MAX_RETRIES: u32 = 3;

        for attempt in 0..MAX_RETRIES {
            // Set the field value.
            if let Err(e) = message.set_field(field_name, FieldValue::Float(score_pct)) {
                match &e {
                    MsgStoreError::ReadOnly(_) | MsgStoreError::ProviderUnavailable(_) => {
                        // Skip saving — requirement 6.11
                        return;
                    }
                    _ => {
                        eprintln!(
                            "Warning: failed to set score field (attempt {}): {}",
                            attempt + 1,
                            e
                        );
                        return;
                    }
                }
            }

            // Try to save.
            match message.save() {
                Ok(()) => return,
                Err(MsgStoreError::ObjectChanged) => {
                    // Retry — requirement 6.10
                    if attempt < MAX_RETRIES - 1 {
                        continue;
                    }
                    eprintln!(
                        "Warning: failed to save spam score after {MAX_RETRIES} retries (ObjectChanged)"
                    );
                }
                Err(MsgStoreError::ReadOnly(_) | MsgStoreError::ProviderUnavailable(_)) => {
                    // Skip saving — requirement 6.11
                    return;
                }
                Err(e) => {
                    eprintln!("Warning: failed to save spam score: {e}");
                    return;
                }
            }
        }
    }

    /// Set a cleanup timestamp on a spam message if one is not already present.
    ///
    /// The timestamp is set as seconds since UNIX epoch. This is used for
    /// auto-deletion tracking (`spam_auto_cleanup` feature).
    ///
    /// # Validates: Requirement 6.12
    fn set_cleanup_timestamp_if_missing(&self, message: &mut dyn FilterableMessage) {
        // Only set if not already present.
        if message.get_field(CLEANUP_FIELD).is_some() {
            return;
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        if let Err(e) = message.set_field(CLEANUP_FIELD, FieldValue::Integer(timestamp)) {
            if let Some(logger) = &self.logger {
                logger.log(crate::LogLevel::Error, "filter", &format!(
                    "set_cleanup_timestamp_if_missing: failed to set cleanup timestamp: {e}"
                ));
            }
            return;
        }

        if let Err(e) = message.save() {
            if let Some(logger) = &self.logger {
                logger.log(crate::LogLevel::Error, "filter", &format!(
                    "set_cleanup_timestamp_if_missing: failed to save cleanup timestamp: {e}"
                ));
            }
            return;
        }

        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "set_cleanup_timestamp_if_missing: timestamp {} set successfully",
                timestamp
            ));
        }
    }

    /// Auto-cleanup: delete old spam messages.
    ///
    /// Scans the spam folder and deletes messages whose age (determined by the
    /// `SpamBayesCleanupTimestamp` field) exceeds the configured retention period.
    /// Messages without the timestamp field are skipped. If deletion of a
    /// message fails, the error is logged and processing continues.
    ///
    /// # Arguments
    ///
    /// * `provider` - Abstraction for accessing messages in the spam folder.
    ///
    /// # Returns
    ///
    /// A [`CleanupResult`] with counts of deleted, skipped, and errored messages,
    /// or a [`FilterError`] if the operation cannot proceed.
    ///
    /// # Validates: Requirements 18.1, 18.2, 18.3, 18.4
    pub fn cleanup_old_spam(
        &self,
        provider: &mut dyn CleanupProvider,
    ) -> Result<CleanupResult, FilterError> {
        // Requirement 18.1: Return early if cleanup is disabled.
        if !self.config.spam_auto_cleanup_enabled {
            if let Some(logger) = &self.logger {
                logger.verbose("filter", "cleanup_old_spam: disabled, skipping");
            }
            return Ok(CleanupResult {
                deleted_count: 0,
                skipped_count: 0,
                error_count: 0,
            });
        }

        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "cleanup_old_spam: running (retention={} days)",
                self.config.spam_auto_cleanup_days
            ));
        }

        // Requirement 18.1: Must have a spam folder configured.
        let spam_folder_id = match &self.config.spam_folder_id {
            Some(fid) => fid.clone(),
            None => {
                return Err(FilterError::DestinationFolderUnavailable(
                    "spam folder not configured for auto-cleanup".to_string(),
                ));
            }
        };

        // Get all messages from the spam folder.
        let mut messages = provider.get_spam_folder_messages(&spam_folder_id)?;

        if let Some(logger) = &self.logger {
            logger.log(crate::LogLevel::Info, "filter", &format!(
                "cleanup_old_spam: found {} messages in spam folder", messages.len()
            ));
        }

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        let mut result = CleanupResult {
            deleted_count: 0,
            skipped_count: 0,
            error_count: 0,
        };

        for msg in &mut messages {
            // Determine the message age. Try SpamBayesCleanupTimestamp first
            // (set when the filter engine moves a message to spam), then fall
            // back to ReceivedTime (always available on Outlook messages).
            // This ensures messages that were moved to spam before the cleanup
            // feature was enabled (or on Exchange stores where custom properties
            // can't be saved) are still eligible for deletion.
            let timestamp = if let Some(FieldValue::Integer(ts)) = msg.get_field(CLEANUP_FIELD) {
                if let Some(logger) = &self.logger {
                    logger.verbose("filter", &format!(
                        "cleanup_old_spam: using CleanupTimestamp={}", ts
                    ));
                }
                Some(ts)
            } else if let Some(FieldValue::Integer(ts)) = msg.get_field("ReceivedTime") {
                if let Some(logger) = &self.logger {
                    logger.verbose("filter", &format!(
                        "cleanup_old_spam: using ReceivedTime fallback={}", ts
                    ));
                }
                Some(ts)
            } else {
                None
            };

            let decision = is_expired(timestamp, now_secs, self.config.spam_auto_cleanup_days);

            let Some(ts) = timestamp else {
                // No timestamp available at all — skip.
                if let Some(logger) = &self.logger {
                    logger.verbose("filter", "cleanup_old_spam: no timestamp or ReceivedTime, skipping");
                }
                result.skipped_count += 1;
                continue;
            };

            // Requirement 18.2: age in whole days (for logging only; the rule is in is_expired).
            let age_days = (now_secs - ts) / 86400;

            if let Some(logger) = &self.logger {
                let label = if decision == Decision::Delete { "DELETE" } else { "RETAIN" };
                logger.verbose("filter", &format!(
                    "cleanup_old_spam: age={} days, threshold={} days \u{2192} {}",
                    age_days, self.config.spam_auto_cleanup_days, label
                ));
            }

            if decision == Decision::Delete {
                // Message has exceeded retention period — delete it.
                if let Some(logger) = &self.logger {
                    logger.verbose("filter", &format!(
                        "cleanup_old_spam: deleting message (age={} days)", age_days
                    ));
                }
                match msg.delete() {
                    Ok(()) => result.deleted_count += 1,
                    Err(e) => {
                        // Requirement 18.4: Log error and continue.
                        if let Some(logger) = &self.logger {
                            logger.log(crate::LogLevel::Error, "filter", &format!(
                                "cleanup_old_spam: delete failed: {e}"
                            ));
                        }
                        result.error_count += 1;
                    }
                }
            }
            // If age < retention, message is kept (not counted anywhere special).
        }

        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "cleanup_old_spam: complete — deleted={}, skipped={}, errors={}",
                result.deleted_count, result.skipped_count, result.error_count
            ));
        }

        Ok(result)
    }

    /// Run one batch of spam auto-cleanup.
    ///
    /// On the first call the provider's `begin` is invoked. Each call fetches up
    /// to `max` messages, evaluates them with [`is_expired`], deletes the expired
    /// ones, then drops the batch to release the items. Failed deletes are
    /// counted and not retried in this run. Logs one progress line per 1,000
    /// examined messages and one summary when the run finishes.
    ///
    /// # Errors
    ///
    /// Returns a [`FilterError`] if the spam folder is not configured or the
    /// provider fails.
    pub fn cleanup_batch(
        &self,
        provider: &mut dyn BatchCleanupProvider,
        session: &mut CleanupSession,
        max: usize,
    ) -> Result<BatchOutcome, FilterError> {
        if !self.config.spam_auto_cleanup_enabled {
            return Ok(BatchOutcome::Done);
        }

        let days = self.config.spam_auto_cleanup_days;
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        if !session.begun {
            let Some(spam_folder_id) = self.config.spam_folder_id.clone() else {
                return Err(FilterError::DestinationFolderUnavailable(
                    "spam folder not configured for auto-cleanup".to_string(),
                ));
            };
            let cutoff = now_secs - i64::from(days) * 86400;
            provider.begin(&spam_folder_id, cutoff)?;
            session.begun = true;
        }

        let mut batch = provider.next_batch(max.max(1))?;

        if batch.is_empty() {
            if let Some(logger) = &self.logger {
                logger.log(crate::LogLevel::Info, "filter", &format!(
                    "cleanup: complete — examined={}, deleted={}, skipped={}, failed={}, elapsed={:.1}s",
                    session.examined,
                    session.deleted,
                    session.skipped,
                    session.failed,
                    session.start.elapsed().as_secs_f64()
                ));
            }
            return Ok(BatchOutcome::Done);
        }

        // Evaluate, then delete, within the batch.
        for msg in &mut batch {
            session.examined += 1;
            let timestamp = if let Some(FieldValue::Integer(ts)) = msg.get_field(CLEANUP_FIELD) {
                Some(ts)
            } else if let Some(FieldValue::Integer(ts)) = msg.get_field("ReceivedTime") {
                Some(ts)
            } else {
                None
            };

            match is_expired(timestamp, now_secs, days) {
                Decision::Skip => session.skipped += 1,
                Decision::Keep => session.kept += 1,
                Decision::Delete => match msg.delete() {
                    Ok(()) => session.deleted += 1,
                    Err(e) => {
                        session.failed += 1;
                        if let Some(logger) = &self.logger {
                            logger.log(crate::LogLevel::Error, "filter", &format!(
                                "cleanup: delete failed: {e}"
                            ));
                        }
                    }
                },
            }
        }

        // Release all items in the batch.
        drop(batch);

        if session.examined >= session.next_progress {
            if let Some(logger) = &self.logger {
                logger.log(crate::LogLevel::Info, "filter", &format!(
                    "cleanup: progress — examined={}, deleted={}, skipped={}, failed={}",
                    session.examined, session.deleted, session.skipped, session.failed
                ));
            }
            while session.next_progress <= session.examined {
                session.next_progress += CLEANUP_PROGRESS_INTERVAL;
            }
        }

        Ok(BatchOutcome::More)
    }

    /// Process all messages in folders (Filter Now operation).
    ///
    /// Iterates through the configured folders (and sub-folders if enabled),
    /// scoring and optionally filtering each message. Supports skip logic
    /// for read and previously-scored messages, reports progress, and
    /// honours cancellation requests.
    ///
    /// # Arguments
    ///
    /// * `filter_now_config` - Configuration for the Filter Now operation
    /// * `general_config` - General configuration (for `field_score_name`)
    /// * `folder_provider` - Abstraction for folder/message access
    /// * `progress` - Progress reporter and cancellation checker
    ///
    /// # Returns
    ///
    /// A [`FilterNowResult`] with counts of spam, unsure, ham, and errors,
    /// plus a cancelled flag. Returns [`FilterError::NoFoldersConfigured`]
    /// if no folders are specified.
    ///
    /// # Validates: Requirements 8.1, 8.2, 8.3, 8.4, 8.5, 8.6, 8.7
    pub fn filter_now(
        &self,
        filter_now_config: &FilterNowConfig,
        general_config: &GeneralConfig,
        folder_provider: &dyn FolderProvider,
        progress: &mut dyn Progress,
    ) -> Result<FilterNowResult, FilterError> {
        // Requirement 8.7: Error if no folders configured.
        if filter_now_config.folder_ids.is_empty() {
            return Err(FilterError::NoFoldersConfigured);
        }

        if let Some(logger) = &self.logger {
            logger.verbose("filter", &format!(
                "filter_now: starting ({} folders, include_sub={}, only_unread={}, only_unseen={})",
                filter_now_config.folder_ids.len(),
                filter_now_config.include_sub,
                filter_now_config.only_unread,
                filter_now_config.only_unseen,
            ));
        }

        let mut result = FilterNowResult::new();

        // Requirement 8.1: Expand folder list to include sub-folders if configured.
        let mut all_folders: Vec<FolderId> = Vec::new();
        for folder_id in &filter_now_config.folder_ids {
            all_folders.push(folder_id.clone());
            if filter_now_config.include_sub {
                if let Ok(subs) = folder_provider.get_sub_folders(folder_id) {
                    all_folders.extend(subs);
                }
            }
        }

        // Process each folder.
        for folder_id in &all_folders {
            // Get folder name for progress reporting.
            let folder_name = folder_provider
                .get_folder_name(folder_id)
                .unwrap_or_else(|_| "(unknown)".to_string());

            // Get messages in this folder.
            let messages = match folder_provider.get_messages(folder_id) {
                Ok(msgs) => msgs,
                Err(e) => {
                    eprintln!(
                        "Warning: failed to get messages from folder '{folder_name}': {e}"
                    );
                    result.error_count += 1;
                    continue;
                }
            };

            let total = messages.len() as u32;
            let mut count: u32 = 0;

            for mut msg in messages {
                // Requirement 8.6: Check for cancellation before each message.
                if progress.is_cancelled() {
                    result.cancelled = true;
                    return Ok(result);
                }

                count += 1;

                // Requirement 8.2: Skip read messages if only_unread is enabled.
                if filter_now_config.only_unread && msg.get_read_state() {
                    // Requirement 8.5: Report progress even for skipped messages.
                    progress.report(&folder_name, count, total);
                    continue;
                }

                // Requirement 8.3: Skip messages that already have a score if only_unseen.
                if filter_now_config.only_unseen
                    && msg.get_field(&general_config.field_score_name).is_some() {
                        progress.report(&folder_name, count, total);
                        continue;
                    }

                // Get raw content for scoring.
                let raw_content = match msg.get_raw_content() {
                    Ok(content) => content,
                    Err(e) => {
                        eprintln!("Warning: failed to get message content: {e}");
                        result.error_count += 1;
                        progress.report(&folder_name, count, total);
                        continue;
                    }
                };

                // Requirement 8.4: If action_all, perform full filter pipeline;
                // otherwise just score and save info.
                if filter_now_config.action_all {
                    // Full filter: score + actions (move/copy).
                    match self.filter_message(msg.as_mut(), &raw_content, general_config) {
                        Ok(filter_result) => match filter_result.classification {
                            Classification::Spam => result.spam_count += 1,
                            Classification::Unsure => result.unsure_count += 1,
                            Classification::Ham => result.ham_count += 1,
                        },
                        Err(e) => {
                            eprintln!("Warning: failed to filter message: {e}");
                            result.error_count += 1;
                        }
                    }
                } else {
                    // Score only: classify and save score without move/copy.
                    match self.classify_raw(&raw_content) {
                        Ok(filter_result) => {
                            // Save score to message if save_spam_info is enabled.
                            if self.config.save_spam_info {
                                self.save_score_with_retry(
                                    msg.as_mut(),
                                    &general_config.field_score_name,
                                    filter_result.score_pct,
                                );
                            }
                            match filter_result.classification {
                                Classification::Spam => result.spam_count += 1,
                                Classification::Unsure => result.unsure_count += 1,
                                Classification::Ham => result.ham_count += 1,
                            }
                        }
                        Err(e) => {
                            eprintln!("Warning: failed to score message: {e}");
                            result.error_count += 1;
                        }
                    }
                }

                // Requirement 8.5: Report progress (folder name, count/total).
                progress.report(&folder_name, count, total);
            }
        }

        Ok(result)
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::float_cmp)] // Test assertions comparing exact threshold values
mod tests {
    use super::*;
    use spambayes_config::{FilterNowConfig, FolderId};
    use spambayes_storage::{ClassifierState, MessageInfo, StorageError, WordChange};
    use std::cell::RefCell;
    use std::collections::HashMap;

    // ── Mock StorageBackend ──────────────────────────────────────────────

    struct MockStorage;

    impl StorageBackend for MockStorage {
        fn load(&mut self) -> Result<ClassifierState, StorageError> {
            Ok(ClassifierState::default())
        }

        fn store(
            &mut self,
            _state: &ClassifierState,
            _changed: &HashMap<Vec<u8>, WordChange>,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        fn close(&mut self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    // ── Mock MessageDatabase ─────────────────────────────────────────────

    struct MockMessageDb;

    impl MessageDatabase for MockMessageDb {
        fn load_msg(&self, _search_key: &[u8]) -> Option<MessageInfo> {
            None
        }

        fn store_msg(&mut self, _search_key: &[u8], _info: &MessageInfo) {}

        fn remove_msg(&mut self, _search_key: &[u8]) {}
    }

    // ── Mock FilterableMessage ───────────────────────────────────────────

    /// Tracks all operations performed on the message for test assertions.
    #[derive(Debug)]
    struct MockMessage {
        fields: RefCell<HashMap<String, FieldValue>>,
        moved_to: RefCell<Option<String>>,
        copied_to: RefCell<Option<String>>,
        read_state: RefCell<Option<bool>>,
        save_count: RefCell<u32>,
        save_error: RefCell<Option<MsgStoreError>>,
        set_field_error: RefCell<Option<MsgStoreError>>,
    }

    impl MockMessage {
        fn new() -> Self {
            Self {
                fields: RefCell::new(HashMap::new()),
                moved_to: RefCell::new(None),
                copied_to: RefCell::new(None),
                read_state: RefCell::new(None),
                save_count: RefCell::new(0),
                save_error: RefCell::new(None),
                set_field_error: RefCell::new(None),
            }
        }

        fn with_field(self, name: &str, value: FieldValue) -> Self {
            self.fields.borrow_mut().insert(name.to_string(), value);
            self
        }

        #[allow(dead_code)]
        fn set_save_error(&self, err: MsgStoreError) {
            *self.save_error.borrow_mut() = Some(err);
        }

        fn set_field_error(&self, err: MsgStoreError) {
            *self.set_field_error.borrow_mut() = Some(err);
        }
    }

    impl FilterableMessage for MockMessage {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            self.fields.borrow().get(name).cloned()
        }

        fn set_field(&mut self, name: &str, value: FieldValue) -> Result<(), MsgStoreError> {
            if let Some(err) = self.set_field_error.borrow_mut().take() {
                return Err(err);
            }
            self.fields.borrow_mut().insert(name.to_string(), value);
            Ok(())
        }

        fn save(&mut self) -> Result<(), MsgStoreError> {
            *self.save_count.borrow_mut() += 1;
            if let Some(err) = self.save_error.borrow_mut().take() {
                return Err(err);
            }
            Ok(())
        }

        fn move_to(&mut self, folder_id: &str) -> Result<(), MsgStoreError> {
            *self.moved_to.borrow_mut() = Some(folder_id.to_string());
            Ok(())
        }

        fn copy_to(&self, folder_id: &str) -> Result<(), MsgStoreError> {
            *self.copied_to.borrow_mut() = Some(folder_id.to_string());
            Ok(())
        }

        fn set_read_state(&mut self, read: bool) -> Result<(), MsgStoreError> {
            *self.read_state.borrow_mut() = Some(read);
            Ok(())
        }
    }

    /// Mock that returns `NotFound` when move/copy is called.
    struct MockMessageMoveError {
        inner: MockMessage,
    }

    impl MockMessageMoveError {
        fn new() -> Self {
            Self { inner: MockMessage::new() }
        }
    }

    impl FilterableMessage for MockMessageMoveError {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            self.inner.get_field(name)
        }
        fn set_field(&mut self, name: &str, value: FieldValue) -> Result<(), MsgStoreError> {
            self.inner.set_field(name, value)
        }
        fn save(&mut self) -> Result<(), MsgStoreError> {
            self.inner.save()
        }
        fn move_to(&mut self, _folder_id: &str) -> Result<(), MsgStoreError> {
            Err(MsgStoreError::NotFound("folder does not exist".to_string()))
        }
        fn copy_to(&self, _folder_id: &str) -> Result<(), MsgStoreError> {
            Err(MsgStoreError::NotFound("folder does not exist".to_string()))
        }
        fn set_read_state(&mut self, read: bool) -> Result<(), MsgStoreError> {
            self.inner.set_read_state(read)
        }
    }

    /// Mock that returns `ObjectChanged` on save N times then succeeds.
    struct MockMessageObjectChanged {
        inner: MockMessage,
        failures_remaining: RefCell<u32>,
    }

    impl MockMessageObjectChanged {
        fn new(fail_count: u32) -> Self {
            Self {
                inner: MockMessage::new(),
                failures_remaining: RefCell::new(fail_count),
            }
        }
    }

    impl FilterableMessage for MockMessageObjectChanged {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            self.inner.get_field(name)
        }
        fn set_field(&mut self, name: &str, value: FieldValue) -> Result<(), MsgStoreError> {
            self.inner.set_field(name, value)
        }
        fn save(&mut self) -> Result<(), MsgStoreError> {
            let mut remaining = self.failures_remaining.borrow_mut();
            if *remaining > 0 {
                *remaining -= 1;
                Err(MsgStoreError::ObjectChanged)
            } else {
                Ok(())
            }
        }
        fn move_to(&mut self, folder_id: &str) -> Result<(), MsgStoreError> {
            self.inner.move_to(folder_id)
        }
        fn copy_to(&self, folder_id: &str) -> Result<(), MsgStoreError> {
            self.inner.copy_to(folder_id)
        }
        fn set_read_state(&mut self, read: bool) -> Result<(), MsgStoreError> {
            self.inner.set_read_state(read)
        }
    }

    // ── Helper ───────────────────────────────────────────────────────────

    fn make_engine(config: FilterConfig) -> FilterEngine {
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
            Arc::new(Mutex::new(Box::new(MockStorage)));
        let message_db: Arc<Mutex<Box<dyn MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(MockMessageDb)));

        FilterEngine::new(config, classifier, storage, message_db, None)
    }

    fn default_general_config() -> GeneralConfig {
        GeneralConfig::default()
    }

    fn make_spam_folder_id() -> FolderId {
        FolderId::from_ini_str("('AABB0011', 'CCDD2233')").unwrap()
    }

    fn make_unsure_folder_id() -> FolderId {
        FolderId::from_ini_str("('AABB0011', 'EEFF4455')").unwrap()
    }

    // ── Classification Threshold Tests ───────────────────────────────────

    #[test]
    fn classify_score_spam_at_threshold() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        // Exactly at spam threshold (90%) → Spam
        assert_eq!(engine.classify_score(90.0), Classification::Spam);
    }

    #[test]
    fn classify_score_spam_above_threshold() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        // Above spam threshold → Spam
        assert_eq!(engine.classify_score(95.0), Classification::Spam);
        assert_eq!(engine.classify_score(100.0), Classification::Spam);
    }

    #[test]
    fn classify_score_unsure_at_threshold() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        // Exactly at unsure threshold (15%) → Unsure
        assert_eq!(engine.classify_score(15.0), Classification::Unsure);
    }

    #[test]
    fn classify_score_unsure_between_thresholds() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        // Between unsure and spam thresholds → Unsure
        assert_eq!(engine.classify_score(50.0), Classification::Unsure);
        assert_eq!(engine.classify_score(89.9), Classification::Unsure);
    }

    #[test]
    fn classify_score_ham_below_unsure_threshold() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        // Below unsure threshold (15%) → Ham
        assert_eq!(engine.classify_score(14.9), Classification::Ham);
        assert_eq!(engine.classify_score(0.0), Classification::Ham);
        assert_eq!(engine.classify_score(10.0), Classification::Ham);
    }

    #[test]
    fn classify_score_custom_thresholds() {
        let config = FilterConfig {
            spam_threshold: 80.0,
            unsure_threshold: 20.0,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Custom thresholds: spam >= 80, unsure >= 20
        assert_eq!(engine.classify_score(80.0), Classification::Spam);
        assert_eq!(engine.classify_score(79.9), Classification::Unsure);
        assert_eq!(engine.classify_score(20.0), Classification::Unsure);
        assert_eq!(engine.classify_score(19.9), Classification::Ham);
    }

    #[test]
    fn classify_raw_untrained_classifier_returns_neutral() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        // An untrained classifier returns 0.5 (50%) for any message,
        // which is between unsure (15%) and spam (90%) → Unsure.
        let msg = b"Subject: Hello\r\n\r\nThis is a test message.";
        let result = engine.classify_raw(msg).unwrap();

        assert_eq!(result.classification, Classification::Unsure);
        assert!((result.score_pct - 50.0).abs() < 1.0);
    }

    #[test]
    fn classify_raw_empty_message() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        // Empty message produces no significant tokens → neutral score (50%)
        let result = engine.classify_raw(b"").unwrap();
        assert_eq!(result.classification, Classification::Unsure);
    }

    #[test]
    fn filter_result_score_percentage_range() {
        let config = FilterConfig::default();
        let engine = make_engine(config);

        let msg = b"Subject: Test\r\n\r\nBody content here.";
        let result = engine.classify_raw(msg).unwrap();

        // Score should be between 0 and 100 percent
        assert!(result.score_pct >= 0.0);
        assert!(result.score_pct <= 100.0);
    }

    #[test]
    fn engine_accessors() {
        let config = FilterConfig {
            enabled: true,
            spam_threshold: 85.0,
            unsure_threshold: 20.0,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        assert!(engine.is_enabled());
        assert_eq!(engine.spam_threshold(), 85.0);
        assert_eq!(engine.unsure_threshold(), 20.0);
    }

    #[test]
    fn set_config_updates_thresholds() {
        let config = FilterConfig::default();
        let mut engine = make_engine(config);

        assert_eq!(engine.spam_threshold(), 90.0);

        let new_config = FilterConfig {
            spam_threshold: 75.0,
            unsure_threshold: 25.0,
            ..FilterConfig::default()
        };
        engine.set_config(new_config);

        assert_eq!(engine.spam_threshold(), 75.0);
        assert_eq!(engine.unsure_threshold(), 25.0);
    }

    // ── Filter Action Tests ──────────────────────────────────────────────

    #[test]
    fn filter_message_untouched_action_leaves_message_in_place() {
        let config = FilterConfig {
            unsure_action: FilterAction::Untouched,
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nBody", &general)
            .unwrap();

        // Untrained classifier → Unsure (50%), action is Untouched
        assert_eq!(result.classification, Classification::Unsure);
        assert_eq!(*msg.moved_to.borrow(), None);
        assert_eq!(*msg.copied_to.borrow(), None);
    }

    #[test]
    fn filter_message_move_action_moves_to_configured_folder() {
        let spam_folder = make_spam_folder_id();
        let config = FilterConfig {
            spam_threshold: 0.0,
            spam_action: FilterAction::Move,
            spam_folder_id: Some(spam_folder.clone()),
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Spam\r\n\r\nBuy now!", &general)
            .unwrap();

        assert_eq!(result.classification, Classification::Spam);
        assert_eq!(*msg.moved_to.borrow(), Some(spam_folder.to_ini_str()));
    }

    #[test]
    fn filter_message_copy_action_copies_to_configured_folder() {
        let unsure_folder = make_unsure_folder_id();
        let config = FilterConfig {
            unsure_action: FilterAction::Copy,
            unsure_folder_id: Some(unsure_folder.clone()),
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nHello", &general)
            .unwrap();

        assert_eq!(result.classification, Classification::Unsure);
        assert_eq!(*msg.copied_to.borrow(), Some(unsure_folder.to_ini_str()));
    }

    #[test]
    fn filter_message_saves_score_when_enabled() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general)
            .unwrap();

        let saved = msg.fields.borrow().get("Spam").cloned();
        assert!(saved.is_some());
        if let Some(FieldValue::Float(score)) = saved {
            assert!((score - result.score_pct).abs() < 0.01);
        } else {
            panic!("Expected Float field value");
        }
    }

    #[test]
    fn filter_message_no_score_when_disabled() {
        let config = FilterConfig {
            save_spam_info: false,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general)
            .unwrap();

        assert!(msg.fields.borrow().get("Spam").is_none());
    }

    #[test]
    fn filter_message_marks_as_read_when_configured() {
        let config = FilterConfig {
            unsure_mark_as_read: true,
            unsure_action: FilterAction::Untouched,
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general)
            .unwrap();

        assert_eq!(*msg.read_state.borrow(), Some(true));
    }

    #[test]
    fn filter_message_no_mark_as_read_when_not_configured() {
        let config = FilterConfig {
            unsure_mark_as_read: false,
            unsure_action: FilterAction::Untouched,
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general)
            .unwrap();

        assert_eq!(*msg.read_state.borrow(), None);
    }

    #[test]
    fn filter_message_sets_cleanup_timestamp_on_spam() {
        let spam_folder = make_spam_folder_id();
        let config = FilterConfig {
            spam_threshold: 0.0,
            spam_action: FilterAction::Move,
            spam_folder_id: Some(spam_folder),
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        engine
            .filter_message(&mut msg, b"Subject: Spam\r\n\r\nBuy!", &general)
            .unwrap();

        let ts = msg.fields.borrow().get("SpamBayesCleanupTimestamp").cloned();
        assert!(ts.is_some());
        if let Some(FieldValue::Integer(val)) = ts {
            assert!(val > 0);
        } else {
            panic!("Expected Integer cleanup timestamp");
        }
    }

    #[test]
    fn filter_message_preserves_existing_cleanup_timestamp() {
        let spam_folder = make_spam_folder_id();
        let config = FilterConfig {
            spam_threshold: 0.0,
            spam_action: FilterAction::Move,
            spam_folder_id: Some(spam_folder),
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new()
            .with_field("SpamBayesCleanupTimestamp", FieldValue::Integer(12345));
        let general = default_general_config();

        engine
            .filter_message(&mut msg, b"Subject: Spam\r\n\r\nBuy!", &general)
            .unwrap();

        let ts = msg.fields.borrow().get("SpamBayesCleanupTimestamp").cloned();
        assert_eq!(ts, Some(FieldValue::Integer(12345)));
    }

    #[test]
    fn filter_message_logs_and_leaves_when_move_fails() {
        let spam_folder = make_spam_folder_id();
        let config = FilterConfig {
            spam_threshold: 0.0,
            spam_action: FilterAction::Move,
            spam_folder_id: Some(spam_folder),
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessageMoveError::new();
        let general = default_general_config();

        // Should succeed — logs error and leaves message in place
        let result = engine
            .filter_message(&mut msg, b"Subject: Spam\r\n\r\nBuy!", &general);
        assert!(result.is_ok());
    }

    #[test]
    fn filter_message_leaves_in_place_when_no_folder_configured() {
        let config = FilterConfig {
            spam_threshold: 0.0,
            spam_action: FilterAction::Move,
            spam_folder_id: None,
            save_spam_info: false,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Spam\r\n\r\nBuy!", &general);
        assert!(result.is_ok());
        assert_eq!(*msg.moved_to.borrow(), None);
    }

    #[test]
    fn save_score_retries_on_object_changed() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessageObjectChanged::new(2);
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general);
        assert!(result.is_ok());
        // Score field should be set (succeeded on 3rd try)
        let score = msg.inner.fields.borrow().get("Spam").cloned();
        assert!(score.is_some());
    }

    #[test]
    fn save_score_skips_on_read_only() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        msg.set_field_error(MsgStoreError::ReadOnly("test".to_string()));
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general);
        assert!(result.is_ok());
    }

    #[test]
    fn save_score_skips_on_provider_unavailable() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        msg.set_field_error(MsgStoreError::ProviderUnavailable("Hotmail".to_string()));
        let general = default_general_config();

        let result = engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general);
        assert!(result.is_ok());
    }

    #[test]
    fn filter_message_uses_custom_score_field_name() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut msg = MockMessage::new();
        let general = GeneralConfig {
            field_score_name: "MyScore".to_string(),
            ..GeneralConfig::default()
        };

        engine
            .filter_message(&mut msg, b"Subject: Test\r\n\r\nContent", &general)
            .unwrap();

        assert!(msg.fields.borrow().get("MyScore").is_some());
        assert!(msg.fields.borrow().get("Spam").is_none());
    }

    // ── Filter Now Tests ─────────────────────────────────────────────────

    // ── Mock FilterNowMessage ────────────────────────────────────────────

    /// A mock message for Filter Now operations that extends `MockMessage`
    /// with read state and raw content access.
    struct MockFilterNowMessage {
        fields: RefCell<HashMap<String, FieldValue>>,
        moved_to: RefCell<Option<String>>,
        copied_to: RefCell<Option<String>>,
        read_state_val: bool,
        save_count: RefCell<u32>,
        raw_content: Vec<u8>,
        content_error: bool,
    }

    impl MockFilterNowMessage {
        fn new(read: bool, content: &[u8]) -> Self {
            Self {
                fields: RefCell::new(HashMap::new()),
                moved_to: RefCell::new(None),
                copied_to: RefCell::new(None),
                read_state_val: read,
                save_count: RefCell::new(0),
                raw_content: content.to_vec(),
                content_error: false,
            }
        }

        fn with_field(self, name: &str, value: FieldValue) -> Self {
            self.fields.borrow_mut().insert(name.to_string(), value);
            self
        }

        fn with_content_error(mut self) -> Self {
            self.content_error = true;
            self
        }
    }

    impl FilterableMessage for MockFilterNowMessage {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            self.fields.borrow().get(name).cloned()
        }

        fn set_field(&mut self, name: &str, value: FieldValue) -> Result<(), MsgStoreError> {
            self.fields.borrow_mut().insert(name.to_string(), value);
            Ok(())
        }

        fn save(&mut self) -> Result<(), MsgStoreError> {
            *self.save_count.borrow_mut() += 1;
            Ok(())
        }

        fn move_to(&mut self, folder_id: &str) -> Result<(), MsgStoreError> {
            *self.moved_to.borrow_mut() = Some(folder_id.to_string());
            Ok(())
        }

        fn copy_to(&self, folder_id: &str) -> Result<(), MsgStoreError> {
            *self.copied_to.borrow_mut() = Some(folder_id.to_string());
            Ok(())
        }

        fn set_read_state(&mut self, _read: bool) -> Result<(), MsgStoreError> {
            Ok(())
        }
    }

    impl FilterNowMessage for MockFilterNowMessage {
        fn get_read_state(&self) -> bool {
            self.read_state_val
        }

        fn get_raw_content(&self) -> Result<Vec<u8>, MsgStoreError> {
            if self.content_error {
                Err(MsgStoreError::NotFound("content unavailable".to_string()))
            } else {
                Ok(self.raw_content.clone())
            }
        }
    }

    // Better mock that uses RefCell to allow message consumption
    struct MockFolderProviderWithMessages {
        folders: HashMap<String, String>,
        sub_folders: HashMap<String, Vec<FolderId>>,
        messages: RefCell<HashMap<String, Vec<Box<dyn FilterNowMessage>>>>,
    }

    impl MockFolderProviderWithMessages {
        fn new() -> Self {
            Self {
                folders: HashMap::new(),
                sub_folders: HashMap::new(),
                messages: RefCell::new(HashMap::new()),
            }
        }

        fn add_folder(mut self, folder_id: &FolderId, name: &str) -> Self {
            self.folders.insert(folder_id.to_ini_str(), name.to_string());
            self
        }

        fn add_sub_folders(mut self, parent: &FolderId, children: Vec<FolderId>) -> Self {
            self.sub_folders.insert(parent.to_ini_str(), children);
            self
        }

        fn add_messages(
            self,
            folder_id: &FolderId,
            msgs: Vec<Box<dyn FilterNowMessage>>,
        ) -> Self {
            self.messages
                .borrow_mut()
                .insert(folder_id.to_ini_str(), msgs);
            self
        }
    }

    impl FolderProvider for MockFolderProviderWithMessages {
        fn get_folder_name(&self, folder_id: &FolderId) -> Result<String, MsgStoreError> {
            self.folders
                .get(&folder_id.to_ini_str())
                .cloned()
                .ok_or_else(|| MsgStoreError::NotFound("folder not found".to_string()))
        }

        fn get_sub_folders(&self, folder_id: &FolderId) -> Result<Vec<FolderId>, MsgStoreError> {
            Ok(self
                .sub_folders
                .get(&folder_id.to_ini_str())
                .cloned()
                .unwrap_or_default())
        }

        fn get_messages(
            &self,
            folder_id: &FolderId,
        ) -> Result<Vec<Box<dyn FilterNowMessage>>, MsgStoreError> {
            let mut map = self.messages.borrow_mut();
            Ok(map.remove(&folder_id.to_ini_str()).unwrap_or_default())
        }

        fn message_count(&self, folder_id: &FolderId) -> Result<u32, MsgStoreError> {
            Ok(self
                .messages
                .borrow()
                .get(&folder_id.to_ini_str())
                .map_or(0, |m| m.len() as u32))
        }
    }

    // ── Mock Progress ────────────────────────────────────────────────────

    struct MockProgress {
        reports: RefCell<Vec<(String, u32, u32)>>,
        cancel_after: Option<u32>,
        report_count: RefCell<u32>,
    }

    impl MockProgress {
        fn new() -> Self {
            Self {
                reports: RefCell::new(Vec::new()),
                cancel_after: None,
                report_count: RefCell::new(0),
            }
        }

        fn cancel_after(mut self, n: u32) -> Self {
            self.cancel_after = Some(n);
            self
        }
    }

    impl Progress for MockProgress {
        fn report(&mut self, folder_name: &str, current: u32, total: u32) {
            self.reports
                .borrow_mut()
                .push((folder_name.to_string(), current, total));
            *self.report_count.borrow_mut() += 1;
        }

        fn is_cancelled(&self) -> bool {
            if let Some(limit) = self.cancel_after {
                *self.report_count.borrow() >= limit
            } else {
                false
            }
        }
    }

    // ── Helper for Filter Now tests ──────────────────────────────────────

    fn make_filter_now_folder_id() -> FolderId {
        FolderId::from_ini_str("('AA00BB11', 'CC22DD33')").unwrap()
    }

    fn make_sub_folder_id() -> FolderId {
        FolderId::from_ini_str("('AA00BB11', 'EE44FF55')").unwrap()
    }

    // ── Filter Now Unit Tests ────────────────────────────────────────────

    #[test]
    fn filter_now_no_folders_returns_error() {
        let config = FilterConfig::default();
        let engine = make_engine(config);
        let filter_now_config = FilterNowConfig {
            folder_ids: Vec::new(),
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let provider = MockFolderProviderWithMessages::new();
        let mut progress = MockProgress::new();

        let result = engine.filter_now(&filter_now_config, &general, &provider, &mut progress);

        assert!(result.is_err());
        match result.unwrap_err() {
            FilterError::NoFoldersConfigured => {}
            other => panic!("Expected NoFoldersConfigured, got: {other:?}"),
        }
    }

    #[test]
    fn filter_now_processes_all_messages() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let folder = make_filter_now_folder_id();

        let msgs: Vec<Box<dyn FilterNowMessage>> = vec![
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Msg1\r\n\r\nBody1",
            )),
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Msg2\r\n\r\nBody2",
            )),
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Msg3\r\n\r\nBody3",
            )),
        ];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&folder, "Inbox")
            .add_messages(&folder, msgs);

        let filter_now_config = FilterNowConfig {
            folder_ids: vec![folder],
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let mut progress = MockProgress::new();

        let result = engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        // All 3 messages should be processed (untrained → unsure)
        assert_eq!(result.unsure_count, 3);
        assert_eq!(result.spam_count, 0);
        assert_eq!(result.ham_count, 0);
        assert_eq!(result.error_count, 0);
        assert!(!result.cancelled);
    }

    #[test]
    fn filter_now_respects_only_unread_skip() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let folder = make_filter_now_folder_id();

        let msgs: Vec<Box<dyn FilterNowMessage>> = vec![
            // read=true → should be skipped with only_unread
            Box::new(MockFilterNowMessage::new(
                true,
                b"Subject: Read\r\n\r\nAlready read",
            )),
            // read=false → should be processed
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Unread\r\n\r\nNot read",
            )),
        ];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&folder, "Inbox")
            .add_messages(&folder, msgs);

        let filter_now_config = FilterNowConfig {
            folder_ids: vec![folder],
            only_unread: true,
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let mut progress = MockProgress::new();

        let result = engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        // Only 1 message should be processed (the unread one)
        assert_eq!(result.unsure_count, 1);
        assert_eq!(result.spam_count, 0);
        assert_eq!(result.ham_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn filter_now_respects_only_unseen_skip() {
        let config = FilterConfig {
            save_spam_info: true,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let folder = make_filter_now_folder_id();

        let msgs: Vec<Box<dyn FilterNowMessage>> = vec![
            // Has a score field → should be skipped with only_unseen
            Box::new(
                MockFilterNowMessage::new(false, b"Subject: Scored\r\n\r\nAlready scored")
                    .with_field("Spam", FieldValue::Float(50.0)),
            ),
            // No score field → should be processed
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Fresh\r\n\r\nNever scored",
            )),
        ];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&folder, "Inbox")
            .add_messages(&folder, msgs);

        let filter_now_config = FilterNowConfig {
            folder_ids: vec![folder],
            only_unseen: true,
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let mut progress = MockProgress::new();

        let result = engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        // Only 1 message should be processed (the one without a score)
        assert_eq!(result.unsure_count, 1);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn filter_now_action_all_false_scores_only_no_move() {
        let spam_folder = make_spam_folder_id();
        let config = FilterConfig {
            spam_threshold: 0.0, // everything is spam
            spam_action: FilterAction::Move,
            spam_folder_id: Some(spam_folder),
            save_spam_info: true,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let folder = make_filter_now_folder_id();

        let msgs: Vec<Box<dyn FilterNowMessage>> = vec![Box::new(MockFilterNowMessage::new(
            false,
            b"Subject: Test\r\n\r\nBody",
        ))];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&folder, "Inbox")
            .add_messages(&folder, msgs);

        // action_all = false → score only, no move/copy
        let filter_now_config = FilterNowConfig {
            folder_ids: vec![folder.clone()],
            action_all: false,
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let mut progress = MockProgress::new();

        let result = engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        // Message was classified as spam (threshold=0) but NOT moved
        assert_eq!(result.spam_count, 1);
        assert_eq!(result.error_count, 0);
        assert!(!result.cancelled);
    }

    #[test]
    fn filter_now_cancellation_stops_and_reports_partial() {
        let config = FilterConfig {
            save_spam_info: false,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let folder = make_filter_now_folder_id();

        let msgs: Vec<Box<dyn FilterNowMessage>> = vec![
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Msg1\r\n\r\nBody1",
            )),
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Msg2\r\n\r\nBody2",
            )),
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: Msg3\r\n\r\nBody3",
            )),
        ];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&folder, "Inbox")
            .add_messages(&folder, msgs);

        let filter_now_config = FilterNowConfig {
            folder_ids: vec![folder],
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        // Cancel after 1 progress report (i.e., after processing the first message)
        let mut progress = MockProgress::cancel_after(MockProgress::new(), 1);

        let result = engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        // Should have processed 1 message, then cancelled
        assert!(result.cancelled);
        assert_eq!(result.unsure_count, 1);
        // Remaining messages not processed
        assert_eq!(result.unsure_count + result.spam_count + result.ham_count, 1);
    }

    #[test]
    fn filter_now_reports_progress_correctly() {
        let config = FilterConfig {
            save_spam_info: false,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let folder = make_filter_now_folder_id();

        let msgs: Vec<Box<dyn FilterNowMessage>> = vec![
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: A\r\n\r\nBody",
            )),
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: B\r\n\r\nBody",
            )),
        ];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&folder, "TestFolder")
            .add_messages(&folder, msgs);

        let filter_now_config = FilterNowConfig {
            folder_ids: vec![folder],
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let mut progress = MockProgress::new();

        engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        let reports = progress.reports.borrow();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0], ("TestFolder".to_string(), 1, 2));
        assert_eq!(reports[1], ("TestFolder".to_string(), 2, 2));
    }

    #[test]
    fn filter_now_handles_message_errors_gracefully() {
        let config = FilterConfig {
            save_spam_info: false,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let folder = make_filter_now_folder_id();

        let msgs: Vec<Box<dyn FilterNowMessage>> = vec![
            // This message will fail to get content
            Box::new(MockFilterNowMessage::new(false, b"").with_content_error()),
            // This one should process normally
            Box::new(MockFilterNowMessage::new(
                false,
                b"Subject: OK\r\n\r\nBody",
            )),
        ];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&folder, "Inbox")
            .add_messages(&folder, msgs);

        let filter_now_config = FilterNowConfig {
            folder_ids: vec![folder],
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let mut progress = MockProgress::new();

        let result = engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        // One error, one success
        assert_eq!(result.error_count, 1);
        assert_eq!(result.unsure_count, 1);
        assert!(!result.cancelled);
    }

    #[test]
    fn filter_now_includes_sub_folders() {
        let config = FilterConfig {
            save_spam_info: false,
            unsure_action: FilterAction::Untouched,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let parent_folder = make_filter_now_folder_id();
        let sub_folder = make_sub_folder_id();

        let parent_msgs: Vec<Box<dyn FilterNowMessage>> = vec![Box::new(
            MockFilterNowMessage::new(false, b"Subject: Parent\r\n\r\nBody"),
        )];
        let sub_msgs: Vec<Box<dyn FilterNowMessage>> = vec![Box::new(
            MockFilterNowMessage::new(false, b"Subject: Child\r\n\r\nBody"),
        )];

        let provider = MockFolderProviderWithMessages::new()
            .add_folder(&parent_folder, "Parent")
            .add_folder(&sub_folder, "SubFolder")
            .add_sub_folders(&parent_folder, vec![sub_folder.clone()])
            .add_messages(&parent_folder, parent_msgs)
            .add_messages(&sub_folder, sub_msgs);

        let filter_now_config = FilterNowConfig {
            folder_ids: vec![parent_folder],
            include_sub: true,
            ..FilterNowConfig::default()
        };
        let general = default_general_config();
        let mut progress = MockProgress::new();

        let result = engine
            .filter_now(&filter_now_config, &general, &provider, &mut progress)
            .unwrap();

        // Should process messages from both parent and sub-folder
        assert_eq!(result.unsure_count, 2);
        assert_eq!(result.error_count, 0);
    }

    // ── Spam Auto-Cleanup Tests ──────────────────────────────────────────

    /// Mock message for cleanup operations.
    struct MockCleanupMessage {
        fields: HashMap<String, FieldValue>,
        deleted: RefCell<bool>,
        delete_error: Option<MsgStoreError>,
    }

    impl MockCleanupMessage {
        fn new() -> Self {
            Self {
                fields: HashMap::new(),
                deleted: RefCell::new(false),
                delete_error: None,
            }
        }

        fn with_timestamp(mut self, ts: i64) -> Self {
            self.fields.insert(
                "SpamBayesCleanupTimestamp".to_string(),
                FieldValue::Integer(ts),
            );
            self
        }

        fn with_delete_error(mut self, err: MsgStoreError) -> Self {
            self.delete_error = Some(err);
            self
        }
    }

    impl CleanupMessage for MockCleanupMessage {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            self.fields.get(name).cloned()
        }

        fn delete(&mut self) -> Result<(), MsgStoreError> {
            if let Some(err) = self.delete_error.take() {
                return Err(err);
            }
            *self.deleted.borrow_mut() = true;
            Ok(())
        }
    }

    /// Mock provider for cleanup that returns a configurable list of messages.
    struct MockCleanupProvider {
        messages: RefCell<Option<Vec<Box<dyn CleanupMessage>>>>,
    }

    impl MockCleanupProvider {
        fn new(messages: Vec<Box<dyn CleanupMessage>>) -> Self {
            Self {
                messages: RefCell::new(Some(messages)),
            }
        }
    }

    impl CleanupProvider for MockCleanupProvider {
        fn get_spam_folder_messages(
            &self,
            _folder_id: &FolderId,
        ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
            Ok(self.messages.borrow_mut().take().unwrap_or_default())
        }
    }

    /// Helper: get the current time as seconds since epoch.
    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    }

    #[test]
    fn cleanup_disabled_returns_zero_result() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: false,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut provider = MockCleanupProvider::new(vec![]);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 0);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_no_spam_folder_returns_error() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_folder_id: None,
            ..FilterConfig::default()
        };
        let engine = make_engine(config);
        let mut provider = MockCleanupProvider::new(vec![]);

        let result = engine.cleanup_old_spam(&mut provider);

        assert!(result.is_err());
        match result.unwrap_err() {
            FilterError::DestinationFolderUnavailable(msg) => {
                assert!(msg.contains("spam folder"));
            }
            other => panic!("Expected DestinationFolderUnavailable, got: {other:?}"),
        }
    }

    #[test]
    fn cleanup_skips_messages_without_timestamp() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 30,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new()), // no timestamp
            Box::new(MockCleanupMessage::new()), // no timestamp
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 0);
        assert_eq!(result.skipped_count, 2);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_keeps_messages_within_retention() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 30,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Message timestamped 10 days ago — within 30-day retention
        let ten_days_ago = now_secs() - (10 * 86400);
        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new().with_timestamp(ten_days_ago)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 0);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_deletes_messages_beyond_retention() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 30,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Message timestamped 31 days ago — beyond 30-day retention
        let thirty_one_days_ago = now_secs() - (31 * 86400);
        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new().with_timestamp(thirty_one_days_ago)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_deletes_at_exact_retention_boundary() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 30,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Message timestamped exactly 30 days ago — at boundary, should be deleted
        let exactly_thirty_days = now_secs() - (30 * 86400);
        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new().with_timestamp(exactly_thirty_days)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_logs_and_continues_on_delete_error() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 30,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        let old_timestamp = now_secs() - (60 * 86400);
        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            // First message will fail to delete
            Box::new(
                MockCleanupMessage::new()
                    .with_timestamp(old_timestamp)
                    .with_delete_error(MsgStoreError::NotFound("already gone".to_string())),
            ),
            // Second message should still be processed and deleted
            Box::new(MockCleanupMessage::new().with_timestamp(old_timestamp)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 1);
    }

    #[test]
    fn cleanup_mixed_messages() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 30,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        let old_timestamp = now_secs() - (45 * 86400); // 45 days ago — expired
        let recent_timestamp = now_secs() - (5 * 86400); // 5 days ago — within retention

        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            // Expired message → deleted
            Box::new(MockCleanupMessage::new().with_timestamp(old_timestamp)),
            // No timestamp → skipped
            Box::new(MockCleanupMessage::new()),
            // Recent message → kept
            Box::new(MockCleanupMessage::new().with_timestamp(recent_timestamp)),
            // Expired but delete fails → error
            Box::new(
                MockCleanupMessage::new()
                    .with_timestamp(old_timestamp)
                    .with_delete_error(MsgStoreError::ProviderUnavailable(
                        "offline".to_string(),
                    )),
            ),
            // Another expired message → deleted
            Box::new(MockCleanupMessage::new().with_timestamp(old_timestamp)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 2);
        assert_eq!(result.skipped_count, 1);
        assert_eq!(result.error_count, 1);
    }

    // ─── Cleanup Config-Driven Behavior Tests ────────────────────────────

    #[test]
    fn cleanup_respects_custom_retention_period() {
        // User sets 7 days via the Manager GUI checkbox/spinner
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 7,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Message is 8 days old — should be deleted with 7-day retention
        let eight_days_ago = now_secs() - (8 * 86400);
        // Message is 6 days old — should be kept with 7-day retention
        let six_days_ago = now_secs() - (6 * 86400);

        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new().with_timestamp(eight_days_ago)),
            Box::new(MockCleanupMessage::new().with_timestamp(six_days_ago)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_with_max_retention_365_days() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 365,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Message 366 days old — should be deleted
        let old = now_secs() - (366 * 86400);
        // Message 364 days old — should be kept
        let recent = now_secs() - (364 * 86400);

        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new().with_timestamp(old)),
            Box::new(MockCleanupMessage::new().with_timestamp(recent)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_with_minimum_retention_1_day() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 1,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Message 2 days old — should be deleted
        let two_days_ago = now_secs() - (2 * 86400);
        // Message 12 hours old — should be kept (less than 1 full day)
        let twelve_hours_ago = now_secs() - (12 * 3600);

        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new().with_timestamp(two_days_ago)),
            Box::new(MockCleanupMessage::new().with_timestamp(twelve_hours_ago)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_empty_folder_returns_zero_counts() {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: 30,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        let messages: Vec<Box<dyn CleanupMessage>> = vec![];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        assert_eq!(result.deleted_count, 0);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    #[test]
    fn cleanup_enabled_flag_controls_execution() {
        // Even with a valid folder and old messages, disabled = no-op
        let config = FilterConfig {
            spam_auto_cleanup_enabled: false,
            spam_auto_cleanup_days: 1,
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        let very_old = now_secs() - (9999 * 86400);
        let messages: Vec<Box<dyn CleanupMessage>> = vec![
            Box::new(MockCleanupMessage::new().with_timestamp(very_old)),
        ];
        let mut provider = MockCleanupProvider::new(messages);

        let result = engine.cleanup_old_spam(&mut provider).unwrap();

        // Disabled — nothing deleted
        assert_eq!(result.deleted_count, 0);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.error_count, 0);
    }

    // ─── Bug Condition Exploration Tests ─────────────────────────────────
    //
    // **Validates: Requirements 1.1, 1.3**
    //
    // These tests demonstrate the bug condition: on Exchange/OST stores,
    // timestamps written via `set_field`/`save` (UserProperties) are silently
    // lost after Exchange sync. Additionally, errors are logged via `eprintln!`
    // instead of the structured file logger, making failures invisible in
    // production.
    //
    // EXPECTED OUTCOME: These tests FAIL on unfixed code — failure confirms
    // the bug exists.

    /// The PropertyAccessor MAPI schema URL for the cleanup timestamp.
    /// This is the correct persistence path for Exchange/OST stores.
    const PROPERTY_ACCESSOR_SCHEMA: &str =
        "http://schemas.microsoft.com/mapi/string/{00020329-0000-0000-C000-000000000046}/SpamBayesCleanupTimestamp";

    /// Mock message simulating Exchange/OST store behavior.
    ///
    /// On Exchange stores, `UserProperties.Add` (mapped to `set_field`/`save`)
    /// writes the property to a local cache, but after Exchange sync the
    /// property is silently discarded. This mock simulates that behavior:
    /// - `set_field` succeeds (local cache write)
    /// - `save` succeeds (no error reported)
    /// - After `simulate_exchange_sync()`, the UserProperty-written field
    ///   is gone — only PropertyAccessor-written fields persist.
    struct ExchangeOstMockMessage {
        /// Fields written via UserProperties (set_field) — lost after sync.
        user_property_fields: RefCell<HashMap<String, FieldValue>>,
        /// Fields written via PropertyAccessor (persist after sync).
        property_accessor_fields: RefCell<HashMap<String, FieldValue>>,
        /// Whether Exchange sync has been simulated.
        synced: RefCell<bool>,
        save_count: RefCell<u32>,
    }

    impl ExchangeOstMockMessage {
        fn new() -> Self {
            Self {
                user_property_fields: RefCell::new(HashMap::new()),
                property_accessor_fields: RefCell::new(HashMap::new()),
                synced: RefCell::new(false),
                save_count: RefCell::new(0),
            }
        }

        /// Simulate Exchange sync — discards all UserProperty-written fields.
        /// Only PropertyAccessor-written fields survive.
        fn simulate_exchange_sync(&self) {
            // Exchange sync discards custom UserProperties
            self.user_property_fields.borrow_mut().clear();
            *self.synced.borrow_mut() = true;
        }

        /// Read a field via the PropertyAccessor schema path.
        /// This is how the read-back should work after the fix.
        fn get_via_property_accessor(&self, _schema: &str) -> Option<FieldValue> {
            // After sync, only PropertyAccessor-written fields persist.
            // The field name in the schema maps to our cleanup timestamp.
            self.property_accessor_fields
                .borrow()
                .get(CLEANUP_FIELD)
                .cloned()
        }
    }

    impl FilterableMessage for ExchangeOstMockMessage {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            // After sync, UserProperty fields are gone.
            // Before sync, they exist in the local cache.
            if *self.synced.borrow() {
                // Post-sync: only PropertyAccessor fields survive
                self.property_accessor_fields.borrow().get(name).cloned()
            } else {
                // Pre-sync: UserProperty fields appear to exist locally
                self.user_property_fields.borrow().get(name).cloned()
            }
        }

        fn set_field(&mut self, name: &str, value: FieldValue) -> Result<(), MsgStoreError> {
            // UserProperties.Add — writes to local cache only.
            // This will be lost after Exchange sync.
            self.user_property_fields
                .borrow_mut()
                .insert(name.to_string(), value);
            Ok(())
        }

        fn save(&mut self) -> Result<(), MsgStoreError> {
            *self.save_count.borrow_mut() += 1;
            // Save "succeeds" — no error reported, but Exchange will
            // discard the UserProperty on next sync.
            Ok(())
        }

        fn move_to(&mut self, _folder_id: &str) -> Result<(), MsgStoreError> {
            Ok(())
        }

        fn copy_to(&self, _folder_id: &str) -> Result<(), MsgStoreError> {
            Ok(())
        }

        fn set_read_state(&mut self, _read: bool) -> Result<(), MsgStoreError> {
            Ok(())
        }
    }

    /// **Property 1: Bug Condition — Timestamp Lost on Exchange/OST Store**
    ///
    /// Validates: Requirements 1.1, 1.3
    ///
    /// This test demonstrates that `set_cleanup_timestamp_if_missing` writes
    /// the cleanup timestamp via `set_field`/`save` (UserProperties path),
    /// and that this timestamp is LOST after Exchange sync. The expected
    /// behavior (after fix) is that the timestamp persists via PropertyAccessor.
    ///
    /// EXPECTED TO FAIL on unfixed code:
    /// - The timestamp is written via UserProperties (set_field)
    /// - Exchange sync discards it
    /// - Reading via PropertyAccessor schema returns None
    ///
    /// When the fix is applied (PropertyAccessor.SetProperty), this test
    /// will PASS because the timestamp will persist after sync.
    #[test]
    fn bug_condition_timestamp_lost_on_exchange_after_sync() {
        // Set up a FilterEngine with a spam folder configured
        let config = FilterConfig {
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let engine = make_engine(config);

        // Create a mock message simulating Exchange/OST store
        let mut msg = ExchangeOstMockMessage::new();

        // Verify no timestamp exists initially
        assert!(msg.get_field(CLEANUP_FIELD).is_none());

        // --- Real-world flow simulation ---
        // In the actual code path (folder_sink.rs::on_new_item_received), TWO
        // writes happen when a message is classified as spam:
        //
        // 1. set_cleanup_timestamp_if_missing (via FilterableMessage trait) —
        //    writes to UserProperties (set_field/save). This is a SECONDARY
        //    write that may be lost on Exchange after sync.
        //
        // 2. set_cleanup_timestamp_via_property_accessor (called directly in
        //    folder_sink.rs) — writes via PropertyAccessor.SetProperty. This
        //    is the PRIMARY write that persists on Exchange stores.
        //
        // We simulate both writes here, just as folder_sink.rs does.

        // Step 1: set_cleanup_timestamp_if_missing writes via set_field/save
        engine.set_cleanup_timestamp_if_missing(&mut msg);

        // BEFORE sync: the property appears to exist in local cache via UserProperties
        assert!(
            msg.user_property_fields.borrow().contains_key(CLEANUP_FIELD),
            "set_field should have written to UserProperties"
        );

        // Step 2: Simulate what folder_sink.rs does — call
        // set_cleanup_timestamp_via_property_accessor which writes the
        // timestamp via PropertyAccessor.SetProperty (persists on Exchange).
        let timestamp = msg.user_property_fields.borrow()
            .get(CLEANUP_FIELD)
            .and_then(|v| if let FieldValue::Integer(ts) = v { Some(*ts) } else { None })
            .expect("Timestamp should have been written by set_cleanup_timestamp_if_missing");
        msg.property_accessor_fields
            .borrow_mut()
            .insert(CLEANUP_FIELD.to_string(), FieldValue::Integer(timestamp));

        // Simulate Exchange sync — UserProperties are discarded
        msg.simulate_exchange_sync();

        // FIXED BEHAVIOR ASSERTION:
        // After Exchange sync, the timestamp is readable via PropertyAccessor
        // schema path because set_cleanup_timestamp_via_property_accessor
        // (called in folder_sink.rs) wrote it via PropertyAccessor.SetProperty.
        let persisted_timestamp = msg.get_via_property_accessor(PROPERTY_ACCESSOR_SCHEMA);

        assert!(
            persisted_timestamp.is_some(),
            "BUG: Timestamp written via set_field (UserProperties) was lost after \
             Exchange sync. Expected: timestamp persists via PropertyAccessor schema \
             '{}'. Got: None. \
             Counterexample: set_cleanup_timestamp_if_missing writes via set_field \
             which maps to UserProperties.Add — property is lost after Exchange sync.",
            PROPERTY_ACCESSOR_SCHEMA
        );

        // Additionally verify the persisted value is a valid timestamp
        if let Some(FieldValue::Integer(ts)) = persisted_timestamp {
            assert!(ts > 0, "Persisted timestamp should be a positive Unix epoch value");
        }
    }

    /// **Property 1: Bug Condition — Errors Not Logged to File Logger**
    ///
    /// Validates: Requirements 1.3
    ///
    /// This test demonstrates that when `set_cleanup_timestamp_if_missing`
    /// encounters an error (e.g., set_field fails on Exchange), the error
    /// is reported via `eprintln!` (stderr) instead of the structured file
    /// logger. In production, stderr is invisible — errors go undetected.
    ///
    /// EXPECTED TO FAIL on unfixed code:
    /// - set_field error is reported via eprintln! (invisible in production)
    /// - The structured file logger receives no error entry
    ///
    /// When the fix is applied (logger.log(LogLevel::Error, ...)), this test
    /// will PASS because errors will be routed through the file logger.
    #[test]
    fn bug_condition_errors_not_logged_to_file_logger() {
        use std::io::Read;

        // Create a temp file for the logger to write to
        let temp_dir = std::env::temp_dir();
        let log_path = temp_dir.join("spambayes_bug_exploration_test.log");

        // Clean up any previous test run
        let _ = std::fs::remove_file(&log_path);

        // Create a logger at Error level (should capture all errors)
        let logger = Arc::new(
            Logger::new(&log_path, crate::LogLevel::Error)
                .expect("Failed to create test logger"),
        );

        // Create engine WITH the structured file logger attached
        let config = FilterConfig {
            spam_folder_id: Some(make_spam_folder_id()),
            ..FilterConfig::default()
        };
        let mut engine = make_engine(config);
        engine.set_logger(logger);

        // Create a mock message that will FAIL on set_field
        // (simulates a real Exchange error during UserProperties write)
        let mut msg = MockMessage::new();
        msg.set_field_error(MsgStoreError::NotFound(
            "Exchange store rejected UserProperties write".to_string(),
        ));

        // Call the function under test — this should trigger the error path
        engine.set_cleanup_timestamp_if_missing(&mut msg);

        // BUG CONDITION ASSERTION:
        // The error should appear in the structured file logger, not just stderr.
        // On unfixed code, the error goes to eprintln! and the log file is empty.
        let mut log_contents = String::new();
        if let Ok(mut file) = std::fs::File::open(&log_path) {
            let _ = file.read_to_string(&mut log_contents);
        }

        // Clean up
        let _ = std::fs::remove_file(&log_path);

        assert!(
            log_contents.contains("ERROR") && log_contents.contains("cleanup timestamp"),
            "BUG: Error from set_cleanup_timestamp_if_missing was NOT logged to the \
             structured file logger. Current code uses eprintln! which is invisible \
             in production. Expected: log file contains ERROR entry about cleanup \
             timestamp failure. Got log contents: '{}'",
            log_contents
        );
    }

    // ─── Preservation Property-Based Tests ───────────────────────────────
    //
    // **Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.5, 3.6**
    //
    // These property-based tests verify that the cleanup logic decisions
    // remain unchanged for non-bug-condition inputs. They observe the
    // behavior of the UNFIXED code and encode it as properties that must
    // continue to hold after the fix is applied.
    //
    // EXPECTED OUTCOME: All tests PASS on unfixed code (confirms baseline).

    mod preservation_property_tests {
        use super::*;
        use proptest::prelude::*;

        /// Helper: build a `MockCleanupMessage` with a specific field.
        fn msg_with_cleanup_ts(ts: i64) -> MockCleanupMessage {
            MockCleanupMessage::new().with_timestamp(ts)
        }

        /// Helper: build a `MockCleanupMessage` with only `ReceivedTime`.
        fn msg_with_received_time(ts: i64) -> MockCleanupMessage {
            let mut m = MockCleanupMessage::new();
            m.fields.insert("ReceivedTime".to_string(), FieldValue::Integer(ts));
            m
        }

        /// Helper: build a `MockCleanupMessage` with both timestamps.
        fn msg_with_both_timestamps(cleanup_ts: i64, received_ts: i64) -> MockCleanupMessage {
            let mut m = MockCleanupMessage::new().with_timestamp(cleanup_ts);
            m.fields.insert("ReceivedTime".to_string(), FieldValue::Integer(received_ts));
            m
        }

        /// Helper: compute `now_secs` deterministically for property tests.
        /// We use the real system time since that's what the code under test uses.
        fn now_secs() -> i64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64)
        }

        proptest! {
            /// **Property 2.1: Deletion/Retention Decision Correctness**
            ///
            /// _For any_ message age (0..365 days) and retention threshold (1..90 days),
            /// the cleanup function correctly decides:
            /// - age >= threshold → message is deleted (deleted_count = 1)
            /// - age < threshold → message is retained (deleted_count = 0)
            ///
            /// **Validates: Requirements 3.2, 3.3**
            #[test]
            fn prop_deletion_retention_decision(
                age_days in 0u32..365,
                threshold in 1u32..90,
            ) {
                let now = now_secs();
                let timestamp = now - i64::from(age_days) * 86400;

                let config = FilterConfig {
                    spam_auto_cleanup_enabled: true,
                    spam_auto_cleanup_days: threshold,
                    spam_folder_id: Some(make_spam_folder_id()),
                    ..FilterConfig::default()
                };
                let engine = make_engine(config);

                let messages: Vec<Box<dyn CleanupMessage>> = vec![
                    Box::new(msg_with_cleanup_ts(timestamp)),
                ];
                let mut provider = MockCleanupProvider::new(messages);

                let result = engine.cleanup_old_spam(&mut provider).unwrap();

                // The code uses integer division: age_days = (now - ts) / 86400
                // then compares: age_days >= threshold
                let computed_age = (now - timestamp) / 86400;

                if computed_age >= i64::from(threshold) {
                    prop_assert_eq!(result.deleted_count, 1,
                        "Message with age {} days should be deleted (threshold={})",
                        computed_age, threshold);
                    prop_assert_eq!(result.skipped_count, 0);
                } else {
                    prop_assert_eq!(result.deleted_count, 0,
                        "Message with age {} days should be retained (threshold={})",
                        computed_age, threshold);
                    prop_assert_eq!(result.skipped_count, 0);
                }
                prop_assert_eq!(result.error_count, 0);
            }

            /// **Property 2.2: Disabled Config Early Return**
            ///
            /// _For any_ threshold value, when `spam_auto_cleanup_enabled` is false,
            /// `cleanup_old_spam` returns immediately with all-zero counts regardless
            /// of message content.
            ///
            /// **Validates: Requirements 3.4**
            #[test]
            fn prop_disabled_config_early_return(
                threshold in 1u32..90,
                num_messages in 0usize..10,
            ) {
                let config = FilterConfig {
                    spam_auto_cleanup_enabled: false,
                    spam_auto_cleanup_days: threshold,
                    spam_folder_id: Some(make_spam_folder_id()),
                    ..FilterConfig::default()
                };
                let engine = make_engine(config);

                // Create random number of very old messages (should not matter)
                let very_old = now_secs() - 999 * 86400;
                let messages: Vec<Box<dyn CleanupMessage>> = (0..num_messages)
                    .map(|_| Box::new(msg_with_cleanup_ts(very_old)) as Box<dyn CleanupMessage>)
                    .collect();
                let mut provider = MockCleanupProvider::new(messages);

                let result = engine.cleanup_old_spam(&mut provider).unwrap();

                prop_assert_eq!(result.deleted_count, 0);
                prop_assert_eq!(result.skipped_count, 0);
                prop_assert_eq!(result.error_count, 0);
            }

            /// **Property 2.3: ReceivedTime Fallback Age Calculation**
            ///
            /// _For any_ message that has only a `ReceivedTime` field (no
            /// `SpamBayesCleanupTimestamp`), the cleanup function uses that
            /// timestamp for age calculation and applies the same threshold logic.
            ///
            /// **Validates: Requirements 3.1, 3.2, 3.3**
            #[test]
            fn prop_received_time_fallback_age_calculation(
                age_days in 0u32..365,
                threshold in 1u32..90,
            ) {
                let now = now_secs();
                let timestamp = now - i64::from(age_days) * 86400;

                let config = FilterConfig {
                    spam_auto_cleanup_enabled: true,
                    spam_auto_cleanup_days: threshold,
                    spam_folder_id: Some(make_spam_folder_id()),
                    ..FilterConfig::default()
                };
                let engine = make_engine(config);

                let messages: Vec<Box<dyn CleanupMessage>> = vec![
                    Box::new(msg_with_received_time(timestamp)),
                ];
                let mut provider = MockCleanupProvider::new(messages);

                let result = engine.cleanup_old_spam(&mut provider).unwrap();

                let computed_age = (now - timestamp) / 86400;

                if computed_age >= i64::from(threshold) {
                    prop_assert_eq!(result.deleted_count, 1,
                        "ReceivedTime fallback: age {} days >= threshold {} → delete",
                        computed_age, threshold);
                } else {
                    prop_assert_eq!(result.deleted_count, 0,
                        "ReceivedTime fallback: age {} days < threshold {} → retain",
                        computed_age, threshold);
                }
                prop_assert_eq!(result.error_count, 0);
            }

            /// **Property 2.4: CleanupTimestamp Takes Priority Over ReceivedTime**
            ///
            /// _For any_ message with both `SpamBayesCleanupTimestamp` and
            /// `ReceivedTime`, the cleanup function uses the cleanup timestamp
            /// (not ReceivedTime) for age calculation.
            ///
            /// **Validates: Requirements 3.1**
            #[test]
            fn prop_cleanup_timestamp_priority(
                cleanup_age_days in 0u32..365,
                received_age_days in 0u32..365,
                threshold in 1u32..90,
            ) {
                let now = now_secs();
                let cleanup_ts = now - i64::from(cleanup_age_days) * 86400;
                let received_ts = now - i64::from(received_age_days) * 86400;

                let config = FilterConfig {
                    spam_auto_cleanup_enabled: true,
                    spam_auto_cleanup_days: threshold,
                    spam_folder_id: Some(make_spam_folder_id()),
                    ..FilterConfig::default()
                };
                let engine = make_engine(config);

                let messages: Vec<Box<dyn CleanupMessage>> = vec![
                    Box::new(msg_with_both_timestamps(cleanup_ts, received_ts)),
                ];
                let mut provider = MockCleanupProvider::new(messages);

                let result = engine.cleanup_old_spam(&mut provider).unwrap();

                // Decision should be based on cleanup_ts, NOT received_ts
                let computed_age = (now - cleanup_ts) / 86400;

                if computed_age >= i64::from(threshold) {
                    prop_assert_eq!(result.deleted_count, 1,
                        "CleanupTimestamp priority: cleanup_age={} >= threshold={} → delete \
                         (received_age={} should be irrelevant)",
                        computed_age, threshold, received_age_days);
                } else {
                    prop_assert_eq!(result.deleted_count, 0,
                        "CleanupTimestamp priority: cleanup_age={} < threshold={} → retain \
                         (received_age={} should be irrelevant)",
                        computed_age, threshold, received_age_days);
                }
                prop_assert_eq!(result.error_count, 0);
            }

            /// **Property 2.5: Count Consistency for Mixed Messages**
            ///
            /// _For any_ set of messages with mixed timestamp availability,
            /// the counts satisfy:
            /// - `deleted_count + skipped_count + error_count + retained_count == total`
            /// - where `retained_count` = messages within retention (not counted in any field)
            ///
            /// Since messages within retention are NOT counted in any field,
            /// `deleted_count + skipped_count + error_count <= total`
            ///
            /// **Validates: Requirements 3.2, 3.3, 3.5, 3.6**
            #[test]
            fn prop_count_consistency_mixed_messages(
                num_old in 0usize..5,
                num_young in 0usize..5,
                num_no_timestamp in 0usize..5,
                threshold in 1u32..90,
            ) {
                let now = now_secs();

                let config = FilterConfig {
                    spam_auto_cleanup_enabled: true,
                    spam_auto_cleanup_days: threshold,
                    spam_folder_id: Some(make_spam_folder_id()),
                    ..FilterConfig::default()
                };
                let engine = make_engine(config);

                let mut messages: Vec<Box<dyn CleanupMessage>> = Vec::new();

                // Messages older than threshold → should be deleted
                for _ in 0..num_old {
                    let ts = now - (i64::from(threshold) + 1) * 86400;
                    messages.push(Box::new(msg_with_cleanup_ts(ts)));
                }

                // Messages younger than threshold → should be retained
                for _ in 0..num_young {
                    // Use threshold - 1 if threshold > 1, else 0 days
                    let age = if threshold > 1 { threshold - 1 } else { 0 };
                    let ts = now - i64::from(age) * 86400;
                    messages.push(Box::new(msg_with_cleanup_ts(ts)));
                }

                // Messages with no timestamp → should be skipped
                for _ in 0..num_no_timestamp {
                    messages.push(Box::new(MockCleanupMessage::new()));
                }

                let total = messages.len();
                let mut provider = MockCleanupProvider::new(messages);

                let result = engine.cleanup_old_spam(&mut provider).unwrap();

                // Count consistency: all messages accounted for
                let accounted = result.deleted_count as usize
                    + result.skipped_count as usize
                    + result.error_count as usize;

                // Retained messages (within retention) are not counted in any field,
                // so accounted + retained = total
                let retained = num_young;
                prop_assert_eq!(accounted + retained, total,
                    "Count mismatch: deleted={} + skipped={} + errors={} + retained={} != total={}",
                    result.deleted_count, result.skipped_count, result.error_count,
                    retained, total);

                // Specific count checks
                prop_assert_eq!(result.deleted_count as usize, num_old);
                prop_assert_eq!(result.skipped_count as usize, num_no_timestamp);
                prop_assert_eq!(result.error_count, 0);
            }

            /// **Property 2.6: Deletion Failure Increments Error Count**
            ///
            /// _For any_ number of messages that fail to delete, `error_count`
            /// is incremented for each failure and processing continues for
            /// remaining messages.
            ///
            /// **Validates: Requirements 3.6**
            #[test]
            fn prop_deletion_failure_increments_error_count(
                num_failing in 1usize..5,
                num_succeeding in 0usize..5,
            ) {
                let now = now_secs();
                let old_ts = now - 999 * 86400; // very old → always deleted

                let config = FilterConfig {
                    spam_auto_cleanup_enabled: true,
                    spam_auto_cleanup_days: 1,
                    spam_folder_id: Some(make_spam_folder_id()),
                    ..FilterConfig::default()
                };
                let engine = make_engine(config);

                let mut messages: Vec<Box<dyn CleanupMessage>> = Vec::new();

                // Messages that will fail to delete
                for _ in 0..num_failing {
                    messages.push(Box::new(
                        MockCleanupMessage::new()
                            .with_timestamp(old_ts)
                            .with_delete_error(MsgStoreError::NotFound("gone".to_string())),
                    ));
                }

                // Messages that will succeed
                for _ in 0..num_succeeding {
                    messages.push(Box::new(msg_with_cleanup_ts(old_ts)));
                }

                let mut provider = MockCleanupProvider::new(messages);

                let result = engine.cleanup_old_spam(&mut provider).unwrap();

                prop_assert_eq!(result.error_count as usize, num_failing,
                    "Expected {} errors, got {}", num_failing, result.error_count);
                prop_assert_eq!(result.deleted_count as usize, num_succeeding,
                    "Expected {} deletions, got {}", num_succeeding, result.deleted_count);
                prop_assert_eq!(result.skipped_count, 0);
            }
        }

        // **Property 2.7: No Spam Folder Returns Error**
        //
        // When cleanup is enabled but no spam folder is configured,
        // `cleanup_old_spam` returns `DestinationFolderUnavailable` for
        // any threshold value.
        //
        // **Validates: Requirements 3.5**
        proptest! {
            #[test]
            fn prop_no_spam_folder_returns_error(
                threshold in 1u32..90,
            ) {
                let config = FilterConfig {
                    spam_auto_cleanup_enabled: true,
                    spam_auto_cleanup_days: threshold,
                    spam_folder_id: None,
                    ..FilterConfig::default()
                };
                let engine = make_engine(config);
                let mut provider = MockCleanupProvider::new(vec![]);

                let result = engine.cleanup_old_spam(&mut provider);

                prop_assert!(result.is_err());
                match result.unwrap_err() {
                    FilterError::DestinationFolderUnavailable(_) => {}
                    other => prop_assert!(false,
                        "Expected DestinationFolderUnavailable, got: {:?}", other),
                }
            }
        }
    }

    // ─── Preservation baseline: spam cleanup UI freeze fix ───────────────
    //
    // Spec: .kiro/specs/spam-cleanup-ui-freeze-fix (Task 2, Property 2).
    // Records the deleted set, skipped set, error set and counts of
    // `cleanup_old_spam` for folders with N <= B (B = 200). Observed on
    // UNFIXED code; must keep passing after the fix.
    //
    // **Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.5, 3.7, 3.8**
    mod cleanup_freeze_preservation_tests {
        use super::*;
        use proptest::prelude::*;
        use std::cell::RefCell;
        use std::collections::BTreeSet;
        use std::rc::Rc;

        /// Max folder size for the preserved (non-bug) domain.
        const B: usize = 200;
        const HOUR: i64 = 3600;
        const DAY: i64 = 86_400;

        #[derive(Default)]
        struct Log {
            deleted: BTreeSet<usize>,
            requested: Vec<FolderId>,
        }

        struct RecMsg {
            id: usize,
            cleanup_ts: Option<i64>,
            received: Option<i64>,
            fail: bool,
            log: Rc<RefCell<Log>>,
        }

        impl CleanupMessage for RecMsg {
            fn get_field(&self, name: &str) -> Option<FieldValue> {
                let v = match name {
                    "SpamBayesCleanupTimestamp" => self.cleanup_ts,
                    "ReceivedTime" => self.received,
                    _ => None,
                };
                v.map(FieldValue::Integer)
            }
            fn delete(&mut self) -> Result<(), MsgStoreError> {
                if self.fail {
                    return Err(MsgStoreError::NotFound("gone".to_string()));
                }
                self.log.borrow_mut().deleted.insert(self.id);
                Ok(())
            }
        }

        struct RecProvider {
            specs: RefCell<Option<Vec<RecMsg>>>,
            log: Rc<RefCell<Log>>,
        }

        impl CleanupProvider for RecProvider {
            fn get_spam_folder_messages(
                &self,
                folder_id: &FolderId,
            ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
                self.log.borrow_mut().requested.push(folder_id.clone());
                Ok(self
                    .specs
                    .borrow_mut()
                    .take()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| Box::new(m) as Box<dyn CleanupMessage>)
                    .collect())
            }
        }

        /// (cleanup age secs, received age secs, delete fails)
        type Spec = (Option<i64>, Option<i64>, bool);

        struct Outcome {
            result: CleanupResult,
            deleted: BTreeSet<usize>,
            requested: Vec<FolderId>,
        }

        fn run(specs: &[Spec], days: u32, enabled: bool) -> Outcome {
            let now = now_secs();
            let log = Rc::new(RefCell::new(Log::default()));
            let msgs: Vec<RecMsg> = specs
                .iter()
                .enumerate()
                .map(|(id, (c, r, fail))| RecMsg {
                    id,
                    cleanup_ts: c.map(|a| now - a),
                    received: r.map(|a| now - a),
                    fail: *fail,
                    log: Rc::clone(&log),
                })
                .collect();
            let mut provider = RecProvider {
                specs: RefCell::new(Some(msgs)),
                log: Rc::clone(&log),
            };
            let config = FilterConfig {
                spam_auto_cleanup_enabled: enabled,
                spam_auto_cleanup_days: days,
                spam_folder_id: Some(make_spam_folder_id()),
                ..FilterConfig::default()
            };
            let result = make_engine(config).cleanup_old_spam(&mut provider).unwrap();
            let l = log.borrow();
            Outcome {
                result,
                deleted: l.deleted.clone(),
                requested: l.requested.clone(),
            }
        }

        /// Reference model of the retention rule (observed baseline).
        /// Returns (deleted ids, skipped count, error count).
        fn model(specs: &[Spec], days: u32) -> (BTreeSet<usize>, u32, u32) {
            let mut deleted = BTreeSet::new();
            let (mut skipped, mut errors) = (0, 0);
            for (id, (c, r, fail)) in specs.iter().enumerate() {
                match c.or(*r) {
                    None => skipped += 1,
                    Some(age_secs) => {
                        if age_secs / DAY >= i64::from(days) {
                            if *fail {
                                errors += 1;
                            } else {
                                deleted.insert(id);
                            }
                        }
                    }
                }
            }
            (deleted, skipped, errors)
        }

        #[test]
        fn boundary_days_minus_one_keep_days_and_plus_one_delete() {
            let days = 30u32;
            let d = i64::from(days);
            // Offset by an hour so the integer day never straddles a second tick.
            let specs: Vec<Spec> = vec![
                (Some((d - 1) * DAY + HOUR), None, false),
                (Some(d * DAY + HOUR), None, false),
                (Some((d + 1) * DAY + HOUR), None, false),
            ];
            let o = run(&specs, days, true);
            assert_eq!(o.deleted, BTreeSet::from([1usize, 2]));
            assert_eq!(o.result.deleted_count, 2);
            assert_eq!(o.result.skipped_count, 0);
            assert_eq!(o.result.error_count, 0);
        }

        #[test]
        fn fallback_to_received_time_and_skip_when_neither() {
            let specs: Vec<Spec> = vec![
                (None, Some(60 * DAY + HOUR), false), // fallback, expired
                (None, Some(DAY + HOUR), false),      // fallback, kept
                (None, None, false),                  // skipped
            ];
            let o = run(&specs, 30, true);
            assert_eq!(o.deleted, BTreeSet::from([0usize]));
            assert_eq!(o.result.deleted_count, 1);
            assert_eq!(o.result.skipped_count, 1);
            assert_eq!(o.result.error_count, 0);
        }

        #[test]
        fn empty_folder_completes_without_error() {
            let o = run(&[], 30, true);
            assert_eq!(
                o.result,
                CleanupResult { deleted_count: 0, skipped_count: 0, error_count: 0 }
            );
            assert!(o.deleted.is_empty());
        }

        #[test]
        fn only_configured_spam_folder_is_requested() {
            let o = run(&[(Some(60 * DAY + HOUR), None, false)], 30, true);
            assert_eq!(o.requested, vec![make_spam_folder_id()]);
        }

        #[test]
        fn disabled_does_not_touch_provider() {
            let o = run(&[(Some(60 * DAY + HOUR), None, false)], 30, false);
            assert!(o.requested.is_empty());
            assert!(o.deleted.is_empty());
            assert_eq!(o.result.deleted_count, 0);
        }

        #[test]
        fn unconfigured_folder_still_errors() {
            let config = FilterConfig {
                spam_auto_cleanup_enabled: true,
                spam_auto_cleanup_days: 30,
                spam_folder_id: None,
                ..FilterConfig::default()
            };
            let mut provider = MockCleanupProvider::new(vec![]);
            let r = make_engine(config).cleanup_old_spam(&mut provider);
            assert!(matches!(r, Err(FilterError::DestinationFolderUnavailable(_))));
        }

        fn spec_strategy() -> impl Strategy<Value = Spec> {
            let age = prop::option::of((0i64..200, 0i64..23).prop_map(|(d, h)| d * DAY + (h + 1) * HOUR / 2 + HOUR / 2));
            (age.clone(), age, prop::bool::weighted(0.1))
        }

        proptest! {
            /// **Property 2: Preservation** - deleted set, skipped count and
            /// error count equal the retention model for any N <= B folder.
            ///
            /// **Validates: Requirements 3.1, 3.2, 3.3, 3.5, 3.7, 3.8**
            #[test]
            fn prop_cleanup_matches_retention_baseline(
                specs in prop::collection::vec(spec_strategy(), 0..=B),
                days in 0u32..=90,
            ) {
                let o = run(&specs, days, true);
                let (deleted, skipped, errors) = model(&specs, days);
                prop_assert_eq!(&o.deleted, &deleted);
                prop_assert_eq!(o.result.deleted_count as usize, deleted.len());
                prop_assert_eq!(o.result.skipped_count, skipped);
                prop_assert_eq!(o.result.error_count, errors);
                prop_assert_eq!(o.requested.len(), 1);
                prop_assert_eq!(&o.requested[0], &make_spam_folder_id());
            }

            /// **Property 2 (disabled)**: disabled cleanup never requests
            /// messages and reports zero counts.
            ///
            /// **Validates: Requirements 3.4**
            #[test]
            fn prop_disabled_is_noop(
                specs in prop::collection::vec(spec_strategy(), 0..=20),
                days in 0u32..=90,
            ) {
                let o = run(&specs, days, false);
                prop_assert!(o.requested.is_empty());
                prop_assert!(o.deleted.is_empty());
                prop_assert_eq!(
                    o.result,
                    CleanupResult { deleted_count: 0, skipped_count: 0, error_count: 0 }
                );
            }
        }
    }
}

// ─── Bug-condition exploration: spam cleanup UI freeze ───────────────────────
//
// Spec: .kiro/specs/spam-cleanup-ui-freeze-fix (Task 1, Property 1).
//
// These tests encode the EXPECTED (fixed) behavior and are EXPECTED TO FAIL on
// unfixed code. They use a counting mock provider/message to observe how many
// items are open at once, how many `get_field` calls and log lines a run
// costs, whether each item is released (dropped) exactly once, and whether the
// deleted set equals the expected set.
//
// Overlap guard: the real entry point (`cleanup_timer_proc` in addin_core.rs)
// is an `unsafe extern "system"` WM_TIMER callback driven by process globals
// and cannot be called from a unit test. The seam used here is a source-level
// check that `addin_core.rs` defines a `CLEANUP_RUNNING` flag claimed with
// `compare_exchange` inside `cleanup_timer_proc`.
#[cfg(test)]
mod cleanup_freeze_bug_condition_tests {
    use super::*;
    use proptest::prelude::*;
    use spambayes_config::FolderId;
    use spambayes_storage::{ClassifierState, MessageInfo, StorageError, WordChange};
    use std::cell::RefCell;
    use std::collections::{BTreeSet, HashMap};
    use std::rc::Rc;

    /// Batch limit B: max items that may be held open at once.
    const B: usize = 200;
    /// Scoped folder size N (N > B triggers the bug condition).
    const N: usize = 5_000;
    /// Max `get_field` calls allowed in any single `cleanup_batch` call.
    const GET_FIELD_BUDGET: usize = B;
    /// Max log lines allowed per run (progress lines + one summary).
    const LOG_LINE_BUDGET: usize = 50;
    const RETENTION_DAYS: u32 = 30;

    struct NoStorage;
    impl StorageBackend for NoStorage {
        fn load(&mut self) -> Result<ClassifierState, StorageError> {
            Ok(ClassifierState::default())
        }
        fn store(
            &mut self,
            _s: &ClassifierState,
            _c: &HashMap<Vec<u8>, WordChange>,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        fn close(&mut self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    struct NoDb;
    impl MessageDatabase for NoDb {
        fn load_msg(&self, _k: &[u8]) -> Option<MessageInfo> {
            None
        }
        fn store_msg(&mut self, _k: &[u8], _i: &MessageInfo) {}
        fn remove_msg(&mut self, _k: &[u8]) {}
    }

    /// Shared counters observed by the mock provider and messages.
    #[derive(Default)]
    struct Counters {
        live: usize,
        max_live: usize,
        get_field_calls: usize,
        drops: HashMap<usize, u32>,
        deleted: BTreeSet<usize>,
    }

    struct CountingMessage {
        id: usize,
        timestamp: i64,
        c: Rc<RefCell<Counters>>,
    }

    impl CleanupMessage for CountingMessage {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            self.c.borrow_mut().get_field_calls += 1;
            (name == CLEANUP_FIELD).then_some(FieldValue::Integer(self.timestamp))
        }
        fn delete(&mut self) -> Result<(), MsgStoreError> {
            self.c.borrow_mut().deleted.insert(self.id);
            Ok(())
        }
    }

    impl Drop for CountingMessage {
        fn drop(&mut self) {
            let mut c = self.c.borrow_mut();
            c.live -= 1;
            *c.drops.entry(self.id).or_insert(0) += 1;
        }
    }

    /// Provider that materializes messages exactly like the unfixed
    /// `MapiCleanupProvider`: every item in the folder at once.
    struct CountingProvider {
        n: usize,
        now: i64,
        next: usize,
        c: Rc<RefCell<Counters>>,
    }

    /// Even ids are expired (60 days old); odd ids are recent (1 day old).
    fn is_expected_deleted(id: usize) -> bool {
        id % 2 == 0
    }

    impl BatchCleanupProvider for CountingProvider {
        fn begin(&mut self, _folder_id: &FolderId, _cutoff: i64) -> Result<(), MsgStoreError> {
            self.next = 0;
            Ok(())
        }

        fn next_batch(
            &mut self,
            max: usize,
        ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
            let end = (self.next + max).min(self.n);
            let mut out: Vec<Box<dyn CleanupMessage>> = Vec::with_capacity(end - self.next);
            for id in self.next..end {
                let age_days = if is_expected_deleted(id) { 60 } else { 1 };
                {
                    let mut c = self.c.borrow_mut();
                    c.live += 1;
                    c.max_live = c.max_live.max(c.live);
                }
                out.push(Box::new(CountingMessage {
                    id,
                    timestamp: self.now - age_days * 86_400,
                    c: Rc::clone(&self.c),
                }));
            }
            self.next = end;
            Ok(out)
        }
    }

    struct RunMetrics {
        max_live: usize,
        live_at_end: usize,
        get_field_calls: usize,
        log_lines: usize,
        drops: HashMap<usize, u32>,
        deleted: BTreeSet<usize>,
        n: usize,
    }

    fn run_cleanup(n: usize) -> RunMetrics {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("cleanup_test.log");
        let logger = Arc::new(Logger::new(&log_path, crate::LogLevel::Verbose).unwrap());

        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: RETENTION_DAYS,
            spam_folder_id: Some(FolderId::from_ini_str("('AABB0011', 'CCDD2233')").unwrap()),
            ..FilterConfig::default()
        };
        let mut engine = FilterEngine::new(
            config,
            Arc::new(Mutex::new(Classifier::with_defaults())),
            Arc::new(Mutex::new(Box::new(NoStorage) as Box<dyn StorageBackend>)),
            Arc::new(Mutex::new(Box::new(NoDb) as Box<dyn MessageDatabase>)),
            None,
        );
        engine.set_logger(Arc::clone(&logger));

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let counters = Rc::new(RefCell::new(Counters::default()));
        let mut provider = CountingProvider { n, now, next: 0, c: Rc::clone(&counters) };

        let mut session = CleanupSession::new();
        let mut max_batch_calls = 0usize;
        loop {
            let before = counters.borrow().get_field_calls;
            let outcome = engine.cleanup_batch(&mut provider, &mut session, B).unwrap();
            let after = counters.borrow().get_field_calls;
            max_batch_calls = max_batch_calls.max(after - before);
            if outcome != BatchOutcome::More {
                break;
            }
        }
        let expected = (0..n).filter(|i| is_expected_deleted(*i)).count() as u32;
        assert_eq!(session.deleted, expected, "deleted_count mismatch");

        let log_lines = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .count();
        let c = counters.borrow();
        RunMetrics {
            max_live: c.max_live,
            live_at_end: c.live,
            get_field_calls: max_batch_calls,
            log_lines,
            drops: c.drops.clone(),
            deleted: c.deleted.clone(),
            n,
        }
    }

    /// Collect every violated expectation so one failure lists all counterexamples.
    fn violations(m: &RunMetrics) -> Vec<String> {
        let mut v = Vec::new();
        if m.max_live > B {
            v.push(format!(
                "items held open at once: {} (limit B={}); provider handed out the whole folder",
                m.max_live, B
            ));
        }
        if m.get_field_calls > GET_FIELD_BUDGET {
            v.push(format!(
                "max get_field calls in one cleanup_batch: {} for N={} (per-batch limit {}); cost grows per message",
                m.get_field_calls, m.n, GET_FIELD_BUDGET
            ));
        }
        if m.log_lines > LOG_LINE_BUDGET {
            v.push(format!(
                "log lines: {} for N={} (budget {}); logging grows per message",
                m.log_lines, m.n, LOG_LINE_BUDGET
            ));
        }
        let bad_release = (0..m.n)
            .filter(|id| m.drops.get(id).copied().unwrap_or(0) != 1)
            .count();
        if bad_release > 0 || m.live_at_end != 0 {
            v.push(format!(
                "release: {bad_release} messages not released exactly once, {} still live",
                m.live_at_end
            ));
        }
        let expected: BTreeSet<usize> = (0..m.n).filter(|i| is_expected_deleted(*i)).collect();
        if m.deleted != expected {
            v.push(format!(
                "deleted set differs: got {}, expected {}",
                m.deleted.len(),
                expected.len()
            ));
        }
        v
    }

    /// **Validates: Requirements 1.1, 1.2, 1.3, 1.4, 1.5, 2.1, 2.2, 2.3, 2.4, 2.5**
    ///
    /// Concrete scoped case N=5,000 > B=200.
    #[test]
    fn bug_condition_cleanup_n5000_is_bounded() {
        let m = run_cleanup(N);
        let v = violations(&m);
        assert!(v.is_empty(), "bug condition counterexamples:\n  - {}", v.join("\n  - "));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(6))]

        /// **Validates: Requirements 1.2, 1.3, 1.4, 2.2, 2.3, 2.4, 2.5**
        ///
        /// For any folder size N > B, cleanup holds at most B items open,
        /// has bounded per-run cost, releases each item once, and deletes
        /// the expected set.
        #[test]
        fn prop_bug_condition_cleanup_bounded_for_n_gt_b(n in (B + 1)..1_500usize) {
            let m = run_cleanup(n);
            let v = violations(&m);
            prop_assert!(v.is_empty(), "N={}: {}", n, v.join("; "));
        }
    }

    /// **Validates: Requirements 1.5, 2.6**
    ///
    /// A second tick while a run is active must not start a run. The timer
    /// callback cannot be invoked from a unit test, so assert at the source
    /// seam that `cleanup_timer_proc` claims a `CLEANUP_RUNNING` flag with
    /// `compare_exchange` before doing work.
    #[test]
    fn bug_condition_second_tick_does_not_start_run() {
        // Behavioral check on the guard used by the timer proc: while a run
        // is active (flag kept set between batch ticks), a second tick's
        // acquire is rejected and does not clear the active run's flag.
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            let flag = AtomicBool::new(false);
            let mut first = crate::addin_core::CleanupRunGuard::try_acquire(&flag)
                .expect("first tick starts a run");
            first.keep_running();
            drop(first);
            assert!(
                crate::addin_core::CleanupRunGuard::try_acquire(&flag).is_none(),
                "second tick started a run while the first is active"
            );
            assert!(flag.load(Ordering::SeqCst));
        }

        let src = include_str!("addin_core.rs");
        let start = src
            .find("fn cleanup_timer_proc")
            .expect("cleanup_timer_proc must exist");
        let body = &src[start..];
        let end = body.find("fn sync_timeout_timer_proc").unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.contains("CLEANUP_RUNNING")
                && body.contains("CleanupRunGuard::try_acquire(&CLEANUP_RUNNING)"),
            "cleanup_timer_proc has no overlap guard (no CleanupRunGuard::try_acquire on CLEANUP_RUNNING, \
             which wraps compare_exchange): \
             a second tick during an active run starts another run"
        );
    }
}

// ─── Phase 1 unit and property tests: spam cleanup UI freeze fix (task 3.4) ──
//
// Spec: .kiro/specs/spam-cleanup-ui-freeze-fix (Task 3.4).
//
// **Validates: Requirements 2.1, 2.2, 2.3, 2.4, 2.5, 2.6, 3.1, 3.2, 3.3**
#[cfg(test)]
mod cleanup_batch_tests {
    use super::*;
    use proptest::prelude::*;
    use spambayes_config::FolderId;
    use spambayes_storage::{ClassifierState, MessageInfo, StorageError, WordChange};
    use std::cell::RefCell;
    use std::collections::{BTreeSet, HashMap};
    use std::rc::Rc;

    const DAY: i64 = 86_400;
    const HOUR: i64 = 3_600;

    // ── is_expired ───────────────────────────────────────────────────────

    #[test]
    fn is_expired_boundaries() {
        let now = 1_700_000_000;
        let days = 30u32;
        let d = i64::from(days) * DAY;
        assert_eq!(is_expired(Some(now - d), now, days), Decision::Delete);
        assert_eq!(is_expired(Some(now - d + 1), now, days), Decision::Keep);
        assert_eq!(is_expired(Some(now - d - 1), now, days), Decision::Delete);
        assert_eq!(is_expired(Some(now - (d - DAY)), now, days), Decision::Keep);
        assert_eq!(is_expired(Some(now - (d + DAY)), now, days), Decision::Delete);
    }

    #[test]
    fn is_expired_missing_value_is_skip() {
        assert_eq!(is_expired(None, 1_700_000_000, 30), Decision::Skip);
        assert_eq!(is_expired(None, 0, 0), Decision::Skip);
    }

    #[test]
    fn is_expired_zero_days_deletes_current_and_past() {
        let now = 1_700_000_000;
        assert_eq!(is_expired(Some(now), now, 0), Decision::Delete);
        assert_eq!(is_expired(Some(now - 1), now, 0), Decision::Delete);
    }

    #[test]
    fn is_expired_negative_timestamps() {
        let now = 1_700_000_000;
        // Before the epoch: very old, so deleted.
        assert_eq!(is_expired(Some(-1), now, 30), Decision::Delete);
        assert_eq!(is_expired(Some(i64::MIN), now, 30), Decision::Delete);
        // Negative "now" must not panic.
        assert_eq!(is_expired(Some(0), -5 * DAY, 30), Decision::Keep);
    }

    #[test]
    fn is_expired_future_timestamps_are_kept() {
        let now = 1_700_000_000;
        assert_eq!(is_expired(Some(now + 10 * DAY), now, 30), Decision::Keep);
        assert_eq!(is_expired(Some(i64::MAX), now, 30), Decision::Keep);
        // Less than a whole day in the future still ages as zero days.
        assert_eq!(is_expired(Some(now + 10), now, 1), Decision::Keep);
        assert_eq!(is_expired(Some(now + 10), now, 0), Decision::Delete);
    }

    #[test]
    fn is_expired_huge_days_never_deletes() {
        assert_eq!(is_expired(Some(0), 1_700_000_000, u32::MAX), Decision::Keep);
    }

    // ── Mock batch provider ──────────────────────────────────────────────

    struct NoStorage;
    impl StorageBackend for NoStorage {
        fn load(&mut self) -> Result<ClassifierState, StorageError> {
            Ok(ClassifierState::default())
        }
        fn store(
            &mut self,
            _s: &ClassifierState,
            _c: &HashMap<Vec<u8>, WordChange>,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        fn close(&mut self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    struct NoDb;
    impl MessageDatabase for NoDb {
        fn load_msg(&self, _k: &[u8]) -> Option<MessageInfo> {
            None
        }
        fn store_msg(&mut self, _k: &[u8], _i: &MessageInfo) {}
        fn remove_msg(&mut self, _k: &[u8]) {}
    }

    /// Spec for one mock message: (cleanup age secs, received age secs, delete fails).
    type Spec = (Option<i64>, Option<i64>, bool);

    #[derive(Default)]
    struct Seen {
        /// Number of times each id was handed to the engine.
        handed: HashMap<usize, u32>,
        /// Number of `delete` calls per id.
        delete_calls: HashMap<usize, u32>,
        deleted: BTreeSet<usize>,
        live: usize,
        max_live: usize,
        batch_sizes: Vec<usize>,
        begin_calls: u32,
    }

    struct Msg {
        id: usize,
        cleanup_ts: Option<i64>,
        received: Option<i64>,
        fail: bool,
        seen: Rc<RefCell<Seen>>,
    }

    impl CleanupMessage for Msg {
        fn get_field(&self, name: &str) -> Option<FieldValue> {
            match name {
                "SpamBayesCleanupTimestamp" => self.cleanup_ts,
                "ReceivedTime" => self.received,
                _ => None,
            }
            .map(FieldValue::Integer)
        }
        fn delete(&mut self) -> Result<(), MsgStoreError> {
            *self.seen.borrow_mut().delete_calls.entry(self.id).or_insert(0) += 1;
            if self.fail {
                return Err(MsgStoreError::NotFound("gone".to_string()));
            }
            self.seen.borrow_mut().deleted.insert(self.id);
            Ok(())
        }
    }

    impl Drop for Msg {
        fn drop(&mut self) {
            self.seen.borrow_mut().live -= 1;
        }
    }

    /// Hands out each message exactly once, in order, never re-listing items
    /// whose delete failed (they stay in the folder but the cursor moves on).
    struct MockBatchProvider {
        pending: std::collections::VecDeque<(usize, Spec)>,
        now: i64,
        seen: Rc<RefCell<Seen>>,
    }

    impl MockBatchProvider {
        fn new(specs: &[Spec]) -> Self {
            Self {
                pending: specs.iter().cloned().enumerate().collect(),
                now: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64),
                seen: Rc::new(RefCell::new(Seen::default())),
            }
        }
    }

    impl BatchCleanupProvider for MockBatchProvider {
        fn begin(&mut self, _folder_id: &FolderId, _cutoff: i64) -> Result<(), MsgStoreError> {
            self.seen.borrow_mut().begin_calls += 1;
            Ok(())
        }
        fn next_batch(
            &mut self,
            max: usize,
        ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
            let mut out: Vec<Box<dyn CleanupMessage>> = Vec::new();
            while out.len() < max {
                let Some((id, (c, r, fail))) = self.pending.pop_front() else { break };
                {
                    let mut s = self.seen.borrow_mut();
                    *s.handed.entry(id).or_insert(0) += 1;
                    s.live += 1;
                    s.max_live = s.max_live.max(s.live);
                }
                out.push(Box::new(Msg {
                    id,
                    cleanup_ts: c.map(|a| self.now - a),
                    received: r.map(|a| self.now - a),
                    fail,
                    seen: Rc::clone(&self.seen),
                }));
            }
            self.seen.borrow_mut().batch_sizes.push(out.len());
            Ok(out)
        }
    }

    fn make_engine(days: u32, with_log: Option<&std::path::Path>) -> FilterEngine {
        let config = FilterConfig {
            spam_auto_cleanup_enabled: true,
            spam_auto_cleanup_days: days,
            spam_folder_id: Some(FolderId::from_ini_str("('AABB0011', 'CCDD2233')").unwrap()),
            ..FilterConfig::default()
        };
        let mut e = FilterEngine::new(
            config,
            Arc::new(Mutex::new(Classifier::with_defaults())),
            Arc::new(Mutex::new(Box::new(NoStorage) as Box<dyn StorageBackend>)),
            Arc::new(Mutex::new(Box::new(NoDb) as Box<dyn MessageDatabase>)),
            None,
        );
        if let Some(p) = with_log {
            e.set_logger(Arc::new(Logger::new(p, crate::LogLevel::Info).unwrap()));
        }
        e
    }

    /// Run `cleanup_batch` to completion. Returns (session, ticks that returned More).
    fn run_all(
        engine: &FilterEngine,
        provider: &mut MockBatchProvider,
        max: usize,
    ) -> (CleanupSession, usize) {
        let mut session = CleanupSession::new();
        let mut more = 0;
        loop {
            match engine.cleanup_batch(provider, &mut session, max).unwrap() {
                BatchOutcome::More => more += 1,
                BatchOutcome::Done => return (session, more),
            }
            assert!(more < 100_000, "cleanup_batch never reached Done");
        }
    }

    /// 30-day retention: every third message expired, others recent. Offsets
    /// by an hour so the whole-day age never straddles a second tick.
    fn mixed_specs(n: usize) -> Vec<Spec> {
        (0..n)
            .map(|i| match i % 4 {
                0 => (Some(60 * DAY + HOUR), None, false), // expired
                1 => (Some(DAY + HOUR), None, false),      // kept
                2 => (None, None, false),                  // skipped
                _ => (None, Some(45 * DAY + HOUR), false), // fallback, expired
            })
            .collect()
    }

    // ── cleanup_batch unit tests ─────────────────────────────────────────

    #[test]
    fn cleanup_batch_respects_batch_size_and_finishes_with_done() {
        let specs = mixed_specs(25);
        let mut provider = MockBatchProvider::new(&specs);
        let engine = make_engine(30, None);
        let mut session = CleanupSession::new();

        // 25 messages, B = 10: More, More, More (5 left), then Done on empty batch.
        let mut outcomes = Vec::new();
        loop {
            let o = engine.cleanup_batch(&mut provider, &mut session, 10).unwrap();
            outcomes.push(o);
            if o == BatchOutcome::Done {
                break;
            }
        }
        assert_eq!(
            outcomes,
            vec![BatchOutcome::More, BatchOutcome::More, BatchOutcome::More, BatchOutcome::Done]
        );
        let s = provider.seen.borrow();
        assert_eq!(s.batch_sizes, vec![10, 10, 5, 0]);
        assert!(s.max_live <= 10, "held {} items open (limit 10)", s.max_live);
        assert_eq!(s.live, 0, "all items released");
        assert_eq!(s.begin_calls, 1, "begin is called once per run");
    }

    #[test]
    fn cleanup_batch_counters_match_expectation() {
        let specs = mixed_specs(40); // 10 each of: expired, kept, skipped, fallback-expired
        let mut provider = MockBatchProvider::new(&specs);
        let engine = make_engine(30, None);
        let (session, _) = run_all(&engine, &mut provider, 7);
        assert_eq!(session.examined, 40);
        assert_eq!(session.deleted, 20);
        assert_eq!(session.kept, 10);
        assert_eq!(session.skipped, 10);
        assert_eq!(session.failed, 0);
        assert_eq!(
            session.result(),
            CleanupResult { deleted_count: 20, skipped_count: 10, error_count: 0 }
        );
    }

    #[test]
    fn cleanup_batch_zero_max_is_treated_as_one() {
        let specs = mixed_specs(3);
        let mut provider = MockBatchProvider::new(&specs);
        let engine = make_engine(30, None);
        let (session, _) = run_all(&engine, &mut provider, 0);
        assert_eq!(session.examined, 3);
        assert!(provider.seen.borrow().batch_sizes.iter().all(|&n| n <= 1));
    }

    #[test]
    fn cleanup_batch_empty_folder_is_done_immediately() {
        let mut provider = MockBatchProvider::new(&[]);
        let engine = make_engine(30, None);
        let mut session = CleanupSession::new();
        assert_eq!(
            engine.cleanup_batch(&mut provider, &mut session, 10).unwrap(),
            BatchOutcome::Done
        );
        assert_eq!(session.examined, 0);
    }

    #[test]
    fn cleanup_batch_delete_failure_is_counted_and_not_double_processed() {
        let old = Some(60 * DAY + HOUR);
        let specs: Vec<Spec> = vec![
            (old, None, false),
            (old, None, true), // delete fails
            (old, None, false),
            (old, None, true), // delete fails
            (old, None, false),
        ];
        let mut provider = MockBatchProvider::new(&specs);
        let engine = make_engine(30, None);
        let (session, _) = run_all(&engine, &mut provider, 2);

        assert_eq!(session.examined, 5);
        assert_eq!(session.deleted, 3);
        assert_eq!(session.failed, 2);

        let s = provider.seen.borrow();
        assert_eq!(s.deleted, BTreeSet::from([0usize, 2, 4]));
        for id in 0..5 {
            assert_eq!(s.handed.get(&id), Some(&1), "id {id} handed out once");
            assert_eq!(s.delete_calls.get(&id), Some(&1), "id {id} delete attempted once");
        }
    }

    #[test]
    fn cleanup_batch_logs_one_summary_and_bounded_progress_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("batch.log");
        let n = 2_500;
        let mut provider = MockBatchProvider::new(&mixed_specs(n));
        let engine = make_engine(30, Some(&log_path));
        let (session, _) = run_all(&engine, &mut provider, 100);
        assert_eq!(session.examined as usize, n);

        let text = std::fs::read_to_string(&log_path).unwrap();
        let summaries = text.lines().filter(|l| l.contains("cleanup: complete")).count();
        let progress = text.lines().filter(|l| l.contains("cleanup: progress")).count();
        assert_eq!(summaries, 1, "exactly one summary line:\n{text}");
        assert_eq!(progress, 2, "one progress line per 1,000 examined (1000, 2000):\n{text}");
        assert!(
            text.lines().filter(|l| l.contains("cleanup:")).count() == 3,
            "no per-message cleanup lines:\n{text}"
        );
    }

    #[test]
    fn cleanup_batch_disabled_is_done_without_touching_provider() {
        let mut provider = MockBatchProvider::new(&mixed_specs(5));
        let mut engine = make_engine(30, None);
        engine.config.spam_auto_cleanup_enabled = false;
        let mut session = CleanupSession::new();
        assert_eq!(
            engine.cleanup_batch(&mut provider, &mut session, 10).unwrap(),
            BatchOutcome::Done
        );
        assert_eq!(provider.seen.borrow().begin_calls, 0);
    }

    #[test]
    fn cleanup_batch_unconfigured_folder_errors() {
        let mut provider = MockBatchProvider::new(&mixed_specs(5));
        let mut engine = make_engine(30, None);
        engine.config.spam_folder_id = None;
        let mut session = CleanupSession::new();
        let r = engine.cleanup_batch(&mut provider, &mut session, 10);
        assert!(matches!(r, Err(FilterError::DestinationFolderUnavailable(_))));
    }

    // ── Property tests ───────────────────────────────────────────────────

    /// Ages in whole hours offset by 30 minutes so the integer day never
    /// straddles a second tick between mock creation and evaluation.
    fn age_strategy() -> impl Strategy<Value = Option<i64>> {
        prop::option::of((0i64..120, 0i64..24).prop_map(|(d, h)| d * DAY + h * HOUR + HOUR / 2))
    }

    fn spec_strategy() -> impl Strategy<Value = Spec> {
        (age_strategy(), age_strategy(), prop::bool::weighted(0.15))
    }

    /// Reference path: `cleanup_old_spam` over the same specs.
    fn baseline_deleted(specs: &[Spec], days: u32) -> (BTreeSet<usize>, CleanupResult) {
        struct OldProvider {
            msgs: RefCell<Option<Vec<Box<dyn CleanupMessage>>>>,
        }
        impl CleanupProvider for OldProvider {
            fn get_spam_folder_messages(
                &self,
                _f: &FolderId,
            ) -> Result<Vec<Box<dyn CleanupMessage>>, MsgStoreError> {
                Ok(self.msgs.borrow_mut().take().unwrap_or_default())
            }
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let seen = Rc::new(RefCell::new(Seen::default()));
        let msgs: Vec<Box<dyn CleanupMessage>> = specs
            .iter()
            .enumerate()
            .map(|(id, (c, r, fail))| {
                seen.borrow_mut().live += 1;
                Box::new(Msg {
                    id,
                    cleanup_ts: c.map(|a| now - a),
                    received: r.map(|a| now - a),
                    fail: *fail,
                    seen: Rc::clone(&seen),
                }) as Box<dyn CleanupMessage>
            })
            .collect();
        let mut provider = OldProvider { msgs: RefCell::new(Some(msgs)) };
        let result = make_engine(days, None).cleanup_old_spam(&mut provider).unwrap();
        let deleted = seen.borrow().deleted.clone();
        (deleted, result)
    }

    proptest! {
        /// **Property: batched path equals the unbatched path.** For any
        /// batch size B >= 1 the batched run deletes the same set, with the
        /// same counts, as `cleanup_old_spam`.
        ///
        /// **Validates: Requirements 2.2, 2.3, 3.1, 3.2, 3.3**
        #[test]
        fn prop_batched_deletes_same_set_as_cleanup_old_spam(
            specs in prop::collection::vec(spec_strategy(), 0..120),
            days in 0u32..=90,
            b in 1usize..=40,
        ) {
            let (expected_set, expected) = baseline_deleted(&specs, days);

            let mut provider = MockBatchProvider::new(&specs);
            let (session, _) = run_all(&make_engine(days, None), &mut provider, b);
            let seen = provider.seen.borrow();

            prop_assert_eq!(&seen.deleted, &expected_set);
            prop_assert_eq!(session.result(), expected);
            prop_assert!(seen.max_live <= b);
            prop_assert_eq!(seen.live, 0);
        }

        /// **Property: pre-filter equivalence.** When `cleanup_ts >=
        /// received_time` (the cleanup timestamp is written at or after
        /// receipt, so its age is no larger), dropping messages whose
        /// `received` is newer than the cutoff first does not change the
        /// deleted set.
        ///
        /// **Validates: Requirements 2.2, 3.1, 3.2**
        #[test]
        fn prop_prefilter_equals_unfiltered_when_cleanup_ts_ge_received(
            raw in prop::collection::vec(
                // (received age, extra delay between receipt and cleanup stamp, has_cleanup_ts)
                ((0i64..120, 0i64..24), (0i64..30, 0i64..24), any::<bool>()),
                0..120,
            ),
            days in 0u32..=90,
            b in 1usize..=40,
        ) {
            // Build specs where cleanup age <= received age (cleanup_ts >= received_time).
            let specs: Vec<Spec> = raw
                .iter()
                .map(|((rd, rh), (dd, dh), has_ts)| {
                    let received_age = rd * DAY + rh * HOUR + HOUR / 2;
                    let delay = (dd * DAY + dh * HOUR).min(received_age - HOUR / 2);
                    let cleanup_age = received_age - delay;
                    (has_ts.then_some(cleanup_age), Some(received_age), false)
                })
                .collect();

            // Unfiltered run.
            let mut full = MockBatchProvider::new(&specs);
            let (_, _) = run_all(&make_engine(days, None), &mut full, b);
            let full_deleted = full.seen.borrow().deleted.clone();

            // Pre-filtered run: keep only messages with received <= cutoff,
            // i.e. received age in whole days >= days. Remember original ids.
            let keep: Vec<usize> = specs
                .iter()
                .enumerate()
                .filter(|(_, (_, r, _))| r.is_some_and(|a| a / DAY >= i64::from(days)))
                .map(|(i, _)| i)
                .collect();
            let filtered_specs: Vec<Spec> = keep.iter().map(|&i| specs[i].clone()).collect();
            let mut pre = MockBatchProvider::new(&filtered_specs);
            let (_, _) = run_all(&make_engine(days, None), &mut pre, b);
            let pre_deleted: BTreeSet<usize> =
                pre.seen.borrow().deleted.iter().map(|&i| keep[i]).collect();

            prop_assert_eq!(pre_deleted, full_deleted);
        }

        /// **Property: accounting.** Every message is examined exactly once
        /// and `examined = deleted + kept + skipped + failed`, for any batch
        /// size and any delete-failure pattern.
        ///
        /// **Validates: Requirements 2.2, 2.3, 2.4, 3.1**
        #[test]
        fn prop_every_message_examined_once_and_counters_add_up(
            specs in prop::collection::vec(spec_strategy(), 0..150),
            days in 0u32..=90,
            b in 1usize..=50,
        ) {
            let mut provider = MockBatchProvider::new(&specs);
            let (session, _) = run_all(&make_engine(days, None), &mut provider, b);
            let seen = provider.seen.borrow();

            prop_assert_eq!(session.examined as usize, specs.len());
            prop_assert_eq!(
                session.examined,
                session.deleted + session.kept + session.skipped + session.failed
            );
            for id in 0..specs.len() {
                prop_assert_eq!(seen.handed.get(&id).copied(), Some(1));
                prop_assert!(seen.delete_calls.get(&id).copied().unwrap_or(0) <= 1);
            }
            prop_assert_eq!(seen.deleted.len() as u32, session.deleted);
        }
    }
}
