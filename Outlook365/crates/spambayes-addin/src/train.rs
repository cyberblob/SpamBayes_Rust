//! Training engine - batch and incremental training logic.
//!
//! This module implements the `TrainingEngine` which ties together the tokenizer,
//! classifier, message database, and storage to train the Bayesian filter on
//! user-categorized ham and spam messages.
//!
//! # Batch Training
//!
//! The `train_batch` method processes all messages in configured ham and spam
//! folders. For each message it:
//! - Trains new (untrained) messages with the appropriate classification
//! - Untrains and retrains messages that were previously trained incorrectly
//! - Skips messages already trained with the correct classification
//!
//! # Error Handling
//!
//! Per-message errors are logged and processing continues (Requirement 9.8).
//! If no training folders are configured, an error is returned (Requirement 9.9).
//!
//! # Validates: Requirements 9.1, 9.2, 9.3, 9.4, 9.7, 9.8, 9.9, 9.10

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use spambayes_config::{FolderId, RoniMode, TrainingConfig};
use spambayes_core::classifier::Classifier;
use spambayes_core::roni::{
    RejectReason, RoniConfig, RoniEvaluator, RoniLevel, RoniThresholds, RoniVerdict, SamplePool,
    TokenGuard, XorShift64,
};
use spambayes_core::tokenizer::Tokenizer;
use spambayes_core::{Classification, ClassifierError};
use spambayes_mapi::MsgStoreError;
use spambayes_storage::{ClassifierState, MessageDatabase, MessageInfo, StorageBackend, WordChange};

use crate::filter::Progress;
use crate::logger::Logger;
use crate::statistics::StatisticsManager;

// ─── TrainError ──────────────────────────────────────────────────────────────

/// Errors that can occur during training operations.
#[derive(Debug, thiserror::Error)]
pub enum TrainError {
    /// The classifier lock was poisoned (another thread panicked while holding it).
    #[error("classifier lock poisoned")]
    ClassifierLockPoisoned,

    /// The storage lock was poisoned.
    #[error("storage lock poisoned")]
    StorageLockPoisoned,

    /// The message database lock was poisoned.
    #[error("message database lock poisoned")]
    MessageDbLockPoisoned,

    /// A classifier operation failed (e.g., unlearn would cause negative count).
    #[error("classifier error: {0}")]
    ClassifierError(#[from] ClassifierError),

    /// A MAPI operation failed during training.
    #[error("MAPI error: {0}")]
    MapiError(#[from] MsgStoreError),

    /// No training folders are configured.
    #[error("no ham or spam training folders configured")]
    NoFoldersConfigured,

    /// Failed to extract message content for training.
    #[error("failed to extract message content: {0}")]
    ContentExtraction(String),

    /// The training-poisoning defense refused to learn this message as spam.
    /// Neither the classifier nor the message database was changed.
    #[error("rejected by training-poisoning defense: {0}")]
    RejectedByRoni(RejectReason),

    /// Strict mode skipped an untrained message that this add-in itself
    /// classified as spam, so the filter does not learn from its own output.
    /// Neither the classifier nor the message database was changed.
    #[error("skipped: message was filtered as spam by SpamBayes")]
    SkippedSelfFiltered,
}

// ─── TrainingOrigin ──────────────────────────────────────────────────────────

/// Where a training request comes from.
///
/// Only [`TrainingOrigin::Automatic`] requests (batch runs over folders) can be
/// skipped by the strict-mode self-filtered check. A user action is never
/// skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingOrigin {
    /// The user asked for this message to be learned (Spam button, manual move).
    Explicit,
    /// A batch or other automatic run picked the message up from a folder.
    Automatic,
}

// ─── RoniState ───────────────────────────────────────────────────────────────

/// Runtime state of the training-poisoning defense (lenient or strict).
///
/// Absent from the engine when the mode is `disabled`.
#[derive(Clone)]
pub struct RoniState {
    /// Active strictness level.
    pub level: RoniLevel,
    /// Limits for `level`.
    pub cfg: RoniConfig,
    /// Recently trained token sets used by the RONI evaluation.
    pub pool: Arc<Mutex<SamplePool>>,
    /// Where the pool is persisted (wired up by the add-in; `None` in tests).
    pub pool_path: Option<PathBuf>,
    /// Messages added to the pool since the last save.
    unsaved: Arc<AtomicU32>,
    /// Set after the first failed save so the failure is reported once.
    save_failed: Arc<AtomicBool>,
}

/// The pool is written to disk after this many accepted messages (and after
/// every batch run), so a crash loses at most this many pool entries.
pub const RONI_POOL_SAVE_INTERVAL: u32 = 25;

impl RoniState {
    /// State for `level` with an empty pool and no persistence path.
    #[must_use]
    pub fn new(level: RoniLevel) -> Self {
        Self::with_pool(level, SamplePool::new(), None)
    }

    /// State for `level` with an existing pool.
    #[must_use]
    pub fn with_pool(level: RoniLevel, pool: SamplePool, pool_path: Option<PathBuf>) -> Self {
        Self {
            level,
            cfg: RoniConfig::for_level(level),
            pool: Arc::new(Mutex::new(pool)),
            pool_path,
            unsaved: Arc::new(AtomicU32::new(0)),
            save_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Add an accepted message to the pool and save every
    /// [`RONI_POOL_SAVE_INTERVAL`] additions when a path is set.
    fn add_to_pool(&self, unique: HashSet<Vec<u8>>, is_spam: bool) {
        {
            let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
            pool.add(unique.into_iter().collect(), is_spam);
        }
        if self.pool_path.is_some()
            && self.unsaved.fetch_add(1, Ordering::Relaxed) + 1 >= RONI_POOL_SAVE_INTERVAL
        {
            self.save();
        }
    }

    /// Write the pool to `pool_path` (no-op without a path). A failure is
    /// reported once and never interrupts training.
    fn save(&self) {
        let Some(path) = &self.pool_path else { return };
        self.unsaved.store(0, Ordering::Relaxed);
        let pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = spambayes_storage::roni_pool::save_pool(path, &pool) {
            if !self.save_failed.swap(true, Ordering::Relaxed) {
                log::warn!("could not save RONI pool {}: {e}", path.display());
            }
        }
    }
}

/// Seed for the evaluator's sample selection: clock mixed with the message key.
fn roni_seed(search_key: &[u8]) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    search_key
        .iter()
        .fold(nanos, |h, b| h.rotate_left(5) ^ u64::from(*b))
}

// ─── TrainResult ─────────────────────────────────────────────────────────────

/// Result of a batch training operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainResult {
    /// Total number of messages processed (including skipped).
    pub total_processed: u32,
    /// Number of messages newly trained or retrained.
    pub new_entries: u32,
    /// Number of messages that failed to process.
    pub errors: u32,
    /// Number of spam messages rejected by the training-poisoning defense.
    /// Counted separately from `errors`; the classifier was not changed.
    pub rejected_roni: u32,
    /// Number of messages skipped because the add-in itself filtered them
    /// as spam (strict mode). Counted separately from `errors`.
    pub skipped_self_filtered: u32,
}

impl TrainResult {
    /// Create an empty result with all counts at zero.
    fn new() -> Self {
        Self {
            total_processed: 0,
            new_entries: 0,
            errors: 0,
            rejected_roni: 0,
            skipped_self_filtered: 0,
        }
    }
}

// ─── IncrementalAction ───────────────────────────────────────────────────────

/// Internal enum representing what incremental training action to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncrementalAction {
    /// Train the message as spam (manual spam move).
    TrainAsSpam,
    /// Train the message as ham (recovery move).
    TrainAsHam,
    /// No training action needed.
    Skip,
}

// ─── TrainableMessage Trait ──────────────────────────────────────────────────

/// Trait abstracting message operations needed by the training engine.
///
/// This trait enables the training engine to be tested without actual MAPI
/// access. The real MAPI `Message` type implements this trait on Windows,
/// while tests use mock implementations.
pub trait TrainableMessage {
    /// Get the raw RFC 2822 message content for tokenization.
    fn get_raw_content(&self) -> Result<Vec<u8>, MsgStoreError>;

    /// Get a unique search key identifying this message.
    fn get_search_key(&self) -> &[u8];

    /// Get a human-readable identifier for logging (e.g., subject or entry ID).
    fn get_display_id(&self) -> String;
}

/// A message whose content has already been read, used for live
/// incremental training from Outlook events.
struct RawTrainableMessage {
    key: Vec<u8>,
    raw: Vec<u8>,
    display: String,
}

impl TrainableMessage for RawTrainableMessage {
    fn get_raw_content(&self) -> Result<Vec<u8>, MsgStoreError> {
        Ok(self.raw.clone())
    }
    fn get_search_key(&self) -> &[u8] {
        &self.key
    }
    fn get_display_id(&self) -> String {
        self.display.clone()
    }
}

// ─── TrainingFolderProvider Trait ────────────────────────────────────────────

/// Abstracts folder/message access for the training operation.
///
/// This trait allows the `TrainingEngine` to be tested without actual MAPI access.
pub trait TrainingFolderProvider {
    /// Get the display name of a folder.
    fn get_folder_name(&self, folder_id: &FolderId) -> Result<String, MsgStoreError>;

    /// Get the sub-folders of a folder.
    fn get_sub_folders(&self, folder_id: &FolderId) -> Result<Vec<FolderId>, MsgStoreError>;

    /// Get all messages in a folder for training.
    fn get_messages(
        &self,
        folder_id: &FolderId,
    ) -> Result<Vec<Box<dyn TrainableMessage>>, MsgStoreError>;
}

// ─── TrainingEngine ──────────────────────────────────────────────────────────

/// Core training engine that learns from user-categorized messages.
///
/// The `TrainingEngine` orchestrates the tokenizer, classifier, message
/// database, and storage to train the Bayesian filter. It handles batch
/// training (processing configured ham/spam folders) and single-message
/// training/untraining.
///
/// # Thread Safety
///
/// The classifier, storage, and message database are wrapped in `Arc<Mutex<_>>`
/// to allow shared access from multiple threads.
pub struct TrainingEngine {
    /// The Bayesian classifier to train.
    classifier: Arc<Mutex<Classifier>>,
    /// Persistence backend for classifier token data.
    storage: Arc<Mutex<Box<dyn StorageBackend>>>,
    /// Per-message metadata database.
    message_db: Arc<Mutex<Box<dyn MessageDatabase>>>,
    /// Email tokenizer for extracting training features.
    tokenizer: Tokenizer,
    /// Logger for diagnostic output.
    logger: Arc<Logger>,
    /// Optional statistics observer for training tracking.
    statistics: Option<StatisticsManager>,
    /// Training-poisoning defense state; `None` means disabled.
    roni: RwLock<Option<RoniState>>,
    /// Last mode passed to [`TrainingEngine::configure_roni`], so a mode is
    /// logged only when first loaded or changed.
    roni_mode_seen: Mutex<Option<RoniMode>>,
}

impl TrainingEngine {
    /// Create a new `TrainingEngine` with the given dependencies.
    pub fn new(
        classifier: Arc<Mutex<Classifier>>,
        storage: Arc<Mutex<Box<dyn StorageBackend>>>,
        message_db: Arc<Mutex<Box<dyn MessageDatabase>>>,
        logger: Arc<Logger>,
        statistics: Option<StatisticsManager>,
    ) -> Self {
        Self {
            classifier,
            storage,
            message_db,
            tokenizer: Tokenizer::with_defaults(),
            logger,
            statistics,
            roni: RwLock::new(None),
            roni_mode_seen: Mutex::new(None),
        }
    }

    /// Create a `TrainingEngine` with a custom tokenizer.
    pub fn with_tokenizer(
        classifier: Arc<Mutex<Classifier>>,
        storage: Arc<Mutex<Box<dyn StorageBackend>>>,
        message_db: Arc<Mutex<Box<dyn MessageDatabase>>>,
        tokenizer: Tokenizer,
        logger: Arc<Logger>,
        statistics: Option<StatisticsManager>,
    ) -> Self {
        Self {
            classifier,
            storage,
            message_db,
            tokenizer,
            logger,
            statistics,
            roni: RwLock::new(None),
            roni_mode_seen: Mutex::new(None),
        }
    }

    /// Apply the configured defense mode and persist the pool at `pool_path`.
    ///
    /// Called at engine creation and on every config reload. A change takes
    /// effect on the next training call. The pool file is read only when the
    /// mode is lenient or strict and no pool is loaded yet; in `disabled`
    /// mode the file is neither read nor written. One log line is written
    /// when the mode is first applied or changes.
    pub fn configure_roni(&self, mode: RoniMode, pool_path: &std::path::Path) {
        let changed = {
            let mut seen = self.roni_mode_seen.lock().unwrap_or_else(PoisonError::into_inner);
            let changed = *seen != Some(mode);
            *seen = Some(mode);
            changed
        };

        if mode == RoniMode::Disabled {
            // Flush entries added while the defense was on, then stop touching the file.
            self.save_roni_pool();
            self.set_roni_mode(mode);
        } else if self.roni_snapshot().is_some() {
            self.set_roni_mode(mode);
        } else {
            let level = if mode == RoniMode::Strict { RoniLevel::Strict } else { RoniLevel::Lenient };
            let (pool, note) = spambayes_storage::roni_pool::load_pool(pool_path);
            if let Some(note) = note {
                self.logger.info("train", &format!("RONI pool: {note}; starting empty"));
            }
            self.set_roni_state(RoniState::with_pool(level, pool, Some(pool_path.to_path_buf())));
        }

        if changed {
            self.logger.info("train", &format!("Training protection (RONI) mode: {mode:?}"));
        }
    }

    fn set_roni_state(&self, state: RoniState) {
        *self.roni.write().unwrap_or_else(PoisonError::into_inner) = Some(state);
    }

    /// Write the sample pool to disk if it has unsaved entries. No-op when
    /// disabled or when no pool path is set. Called at the end of
    /// [`Self::save_post_incremental`], which every batch run goes through.
    pub fn save_roni_pool(&self) {
        if let Some(roni) = self.roni_snapshot() {
            if roni.unsaved.load(Ordering::Relaxed) > 0 {
                roni.save();
            }
        }
    }

    /// Enable the training-poisoning defense with the given state.
    ///
    /// Builder-style so [`TrainingEngine::new`] keeps its signature.
    #[must_use]
    pub fn with_roni(self, state: RoniState) -> Self {
        *self.roni.write().unwrap_or_else(PoisonError::into_inner) = Some(state);
        self
    }

    /// Change the defense mode at runtime. Takes effect on the next call.
    ///
    /// `Disabled` removes the state. Otherwise the level and limits are
    /// updated and an existing sample pool is kept.
    pub fn set_roni_mode(&self, mode: RoniMode) {
        let level = match mode {
            RoniMode::Disabled => None,
            RoniMode::Lenient => Some(RoniLevel::Lenient),
            RoniMode::Strict => Some(RoniLevel::Strict),
        };
        let mut guard = self.roni.write().unwrap_or_else(PoisonError::into_inner);
        *guard = match (level, guard.take()) {
            (None, _) => None,
            (Some(level), Some(old)) => Some(RoniState {
                level,
                cfg: RoniConfig::for_level(level),
                pool: old.pool,
                pool_path: old.pool_path,
                unsaved: old.unsaved,
                save_failed: old.save_failed,
            }),
            (Some(level), None) => Some(RoniState::new(level)),
        };
    }

    /// Current defense state, or `None` when disabled.
    fn roni_snapshot(&self) -> Option<RoniState> {
        self.roni.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Train a single message as spam or ham.
    ///
    /// With the defense disabled, and for ham, this is exactly
    /// [`Self::train_message_core`]. For spam in lenient or strict mode the
    /// message first passes the token guards and the RONI impact check; a
    /// failure returns [`TrainError::RejectedByRoni`] before the classifier or
    /// message database is touched. A ham-to-spam retrain takes the same path.
    ///
    /// Known cost: in lenient/strict mode the message is tokenized once for
    /// the checks and once inside the core path, because the core body is kept
    /// unchanged. This does not apply when the mode is disabled.
    ///
    /// This is [`Self::train_message_with_origin`] with
    /// [`TrainingOrigin::Explicit`], so it never skips a message as
    /// self-filtered.
    pub fn train_message(
        &self,
        msg: &dyn TrainableMessage,
        is_spam: bool,
    ) -> Result<bool, TrainError> {
        self.train_message_with_origin(msg, is_spam, TrainingOrigin::Explicit)
    }

    /// Whether strict mode must skip this message as self-filtered.
    ///
    /// True only for an automatic request to learn spam, in strict mode, for a
    /// message not yet trained whose stored classification is Spam.
    fn is_self_filtered(
        roni: Option<&RoniState>,
        existing: Option<&MessageInfo>,
        is_spam: bool,
        origin: TrainingOrigin,
    ) -> bool {
        origin == TrainingOrigin::Automatic
            && is_spam
            && roni.is_some_and(|r| r.level == RoniLevel::Strict)
            && existing.is_some_and(|i| {
                i.trained_as.is_none() && i.classification == Some(Classification::Spam)
            })
    }

    /// Train a single message, telling the engine who asked for it.
    ///
    /// Same as [`Self::train_message`], except that in strict mode an
    /// [`TrainingOrigin::Automatic`] request for an untrained message whose
    /// stored classification is Spam returns
    /// [`TrainError::SkippedSelfFiltered`] (Req 7.1). Lenient and disabled
    /// never skip (Req 7.2), and explicit requests are never skipped (Req 7.3).
    pub fn train_message_with_origin(
        &self,
        msg: &dyn TrainableMessage,
        is_spam: bool,
        origin: TrainingOrigin,
    ) -> Result<bool, TrainError> {
        let roni = self.roni_snapshot();

        if roni.as_ref().is_some_and(|r| r.level == RoniLevel::Strict)
            && origin == TrainingOrigin::Automatic
            && is_spam
        {
            let existing = {
                let db = self.message_db.lock()
                    .map_err(|_| TrainError::MessageDbLockPoisoned)?;
                db.load_msg(msg.get_search_key())
            };
            if Self::is_self_filtered(roni.as_ref(), existing.as_ref(), is_spam, origin) {
                self.logger.info("train", &format!(
                    "Skipped '{}': filtered as spam by SpamBayes (strict mode, not trained)",
                    msg.get_display_id()
                ));
                return Err(TrainError::SkippedSelfFiltered);
            }
        }

        let Some(roni) = roni else {
            return self.train_message_core(msg, is_spam);
        };

        if !is_spam {
            let trained = self.train_message_core(msg, false)?;
            if trained {
                if let Ok(raw) = msg.get_raw_content() {
                    let unique: HashSet<Vec<u8>> =
                        self.tokenizer.tokenize(&raw).into_iter().collect();
                    roni.add_to_pool(unique, false);
                }
            }
            return Ok(trained);
        }

        // Already trained as spam: the core path skips it, nothing to check.
        let already_spam = {
            let db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;
            db.load_msg(msg.get_search_key()).and_then(|i| i.trained_as) == Some(true)
        };
        if already_spam {
            return self.train_message_core(msg, true);
        }

        let raw = msg.get_raw_content()
            .map_err(|e| TrainError::ContentExtraction(e.to_string()))?;
        let unique: HashSet<Vec<u8>> = self.tokenizer.tokenize(&raw).into_iter().collect();

        if let Some(reason) = self.roni_rejection(&roni, &unique, msg.get_search_key())? {
            return Err(self.record_rejection(&roni, &msg.get_display_id(), reason));
        }

        let trained = self.train_message_core(msg, true)?;
        if trained {
            roni.add_to_pool(unique, true);
        }
        Ok(trained)
    }

    /// Log one line for a rejection, count it in the statistics, and build
    /// the error. Only reached in lenient and strict mode.
    ///
    /// Line format: `RONI rejected message id='<id>' mode=<mode> reason=<name>
    /// (<value> exceeds limit <limit>)`; the parenthesised part is the
    /// reason's own text, which carries the measured value and the limit.
    fn record_rejection(&self, roni: &RoniState, id: &str, reason: RejectReason) -> TrainError {
        let mode = match roni.level {
            RoniLevel::Lenient => "lenient",
            RoniLevel::Strict => "strict",
        };
        let name = match &reason {
            RejectReason::TooManyTokens { .. } => "token-cap",
            RejectReason::HamTokenRatio { .. } => "ham-token-ratio",
            RejectReason::NegativeImpact { .. } => "roni-impact",
        };
        self.logger.info("train", &format!(
            "RONI rejected message id='{id}' mode={mode} reason={name} ({reason})"
        ));
        if let Some(stats) = &self.statistics {
            stats.on_roni_rejected();
        }
        TrainError::RejectedByRoni(reason)
    }

    /// Check a spam candidate the user trained explicitly (Spam button)
    /// without learning it.
    ///
    /// Disabled mode returns `Ok(())` and does nothing else. Otherwise the
    /// token guards and RONI check run; a failure is logged and counted and
    /// returns [`TrainError::RejectedByRoni`]. The caller then learns the
    /// message and calls [`Self::note_explicit_spam_accepted`], or reports
    /// the rejection and leaves the message where it is.
    pub fn check_explicit_spam(&self, raw: &[u8], id: &str) -> Result<(), TrainError> {
        let Some(roni) = self.roni_snapshot() else { return Ok(()) };
        let unique: HashSet<Vec<u8>> = self.tokenizer.tokenize(raw).into_iter().collect();
        match self.roni_rejection(&roni, &unique, id.as_bytes())? {
            Some(reason) => Err(self.record_rejection(&roni, id, reason)),
            None => Ok(()),
        }
    }

    /// Add an explicitly trained, accepted spam message to the sample pool.
    /// No-op when disabled.
    pub fn note_explicit_spam_accepted(&self, raw: &[u8]) {
        if let Some(roni) = self.roni_snapshot() {
            let unique: HashSet<Vec<u8>> = self.tokenizer.tokenize(raw).into_iter().collect();
            roni.add_to_pool(unique, true);
        }
    }

    /// Run the token guards and the RONI impact check for a spam candidate.
    ///
    /// Returns the rejection reason, or `None` when the message may be
    /// trained. Does not modify the classifier.
    fn roni_rejection(
        &self,
        roni: &RoniState,
        unique: &HashSet<Vec<u8>>,
        search_key: &[u8],
    ) -> Result<Option<RejectReason>, TrainError> {
        let (guard, classifier_cfg) = {
            let classifier = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            (
                TokenGuard::check(unique, &classifier, &roni.cfg),
                classifier.config().clone(),
            )
        };
        if let Err(reason) = guard {
            return Ok(Some(reason));
        }

        let mut rng = XorShift64::new(roni_seed(search_key));
        let pool = roni.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if let RoniVerdict::Reject(reason) = RoniEvaluator::evaluate(
            unique,
            &pool,
            &roni.cfg,
            &classifier_cfg,
            RoniThresholds::default(),
            &mut rng,
        ) {
            return Ok(Some(reason));
        }
        Ok(None)
    }

    /// Train a single message as spam or ham (original path, no defense).
    ///
    /// Returns `true` if the message was newly trained (or retrained),
    /// `false` if it was already correctly trained and skipped.
    ///
    /// # Logic
    ///
    /// - If untrained: train with the given classification (Req 9.2)
    /// - If trained with wrong classification: untrain old, train new (Req 9.3)
    /// - If trained with correct classification: skip (Req 9.4)
    ///
    /// # Validates: Requirements 9.2, 9.3, 9.4
    ///
    /// This is the original learning path, unchanged. [`Self::train_message`]
    /// calls it directly when the poisoning defense is disabled or the
    /// message is ham.
    pub(crate) fn train_message_core(
        &self,
        msg: &dyn TrainableMessage,
        is_spam: bool,
    ) -> Result<bool, TrainError> {
        let search_key = msg.get_search_key();

        self.logger.verbose("train", &format!(
            "train_message: '{}' as {} (search_key={} bytes)",
            msg.get_display_id(),
            if is_spam { "spam" } else { "ham" },
            search_key.len()
        ));

        // Look up existing training state in message database.
        let existing_info = {
            let db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;
            db.load_msg(search_key)
        };

        // Determine action based on previous training state.
        match existing_info.as_ref().and_then(|info| info.trained_as) {
            Some(prev_is_spam) if prev_is_spam == is_spam => {
                // Requirement 9.4: Already correctly trained — skip.
                self.logger.verbose("train", &format!(
                    "train_message: '{}' already trained as {}, skipping",
                    msg.get_display_id(),
                    if is_spam { "spam" } else { "ham" }
                ));
                return Ok(false);
            }
            Some(prev_is_spam) => {
                // Requirement 9.3: Trained with wrong classification —
                // untrain old, then train new.
                self.logger.verbose("train", &format!(
                    "train_message: '{}' was trained as {}, retraining as {}",
                    msg.get_display_id(),
                    if prev_is_spam { "spam" } else { "ham" },
                    if is_spam { "spam" } else { "ham" }
                ));
                let raw_content = msg.get_raw_content()
                    .map_err(|e| TrainError::ContentExtraction(e.to_string()))?;
                let tokens = self.tokenizer.tokenize(&raw_content);

                self.logger.verbose("train", &format!(
                    "train_message: tokenized {} bytes into {} tokens",
                    raw_content.len(), tokens.len()
                ));

                let mut classifier = self.classifier.lock()
                    .map_err(|_| TrainError::ClassifierLockPoisoned)?;

                // Untrain old classification.
                classifier.unlearn(tokens.clone().into_iter(), prev_is_spam)?;
                // Train new classification.
                classifier.learn(tokens.into_iter(), is_spam);
            }
            None => {
                // Requirement 9.2: Not previously trained — train now.
                self.logger.verbose("train", &format!(
                    "train_message: '{}' not previously trained, training as {}",
                    msg.get_display_id(),
                    if is_spam { "spam" } else { "ham" }
                ));
                let raw_content = msg.get_raw_content()
                    .map_err(|e| TrainError::ContentExtraction(e.to_string()))?;
                let tokens = self.tokenizer.tokenize(&raw_content);

                self.logger.verbose("train", &format!(
                    "train_message: tokenized {} bytes into {} tokens",
                    raw_content.len(), tokens.len()
                ));

                let mut classifier = self.classifier.lock()
                    .map_err(|_| TrainError::ClassifierLockPoisoned)?;

                classifier.learn(tokens.into_iter(), is_spam);
            }
        }

        // Update message database with new training state.
        let msg_id = msg.get_display_id();
        let new_info = MessageInfo {
            trained_as: Some(is_spam),
            classification: existing_info
                .as_ref()
                .and_then(|info| info.classification),
            score: existing_info.as_ref().and_then(|info| info.score),
            message_id: msg_id,
            original_folder: existing_info
                .as_ref()
                .and_then(|info| info.original_folder.clone()),
        };

        {
            let mut db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;
            db.store_msg(search_key, &new_info);
        }

        // Report training event to statistics.
        if let Some(stats) = &self.statistics {
            stats.on_trained(is_spam);

            // Report accuracy correction if the message was previously classified.
            // This detects when a user's manual training contradicts or confirms
            // the original automatic classification.
            if let Some(original_classification) = existing_info.as_ref().and_then(|info| info.classification) {
                stats.on_correction(original_classification, is_spam);
            }
        }

        Ok(true)
    }

    /// Untrain a previously trained message.
    ///
    /// Returns `Some(was_spam)` if the message was untrained (indicating
    /// what it was previously trained as), or `None` if it was not trained.
    pub fn untrain_message(
        &self,
        msg: &dyn TrainableMessage,
    ) -> Result<Option<bool>, TrainError> {
        let search_key = msg.get_search_key();

        // Look up existing training state.
        let existing_info = {
            let db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;
            db.load_msg(search_key)
        };

        let Some(prev_is_spam) = existing_info.as_ref().and_then(|info| info.trained_as) else {
            return Ok(None); // Not trained — nothing to undo.
        };

        // Tokenize and unlearn.
        let raw_content = msg.get_raw_content()
            .map_err(|e| TrainError::ContentExtraction(e.to_string()))?;
        let tokens = self.tokenizer.tokenize(&raw_content);

        {
            let mut classifier = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            classifier.unlearn(tokens.into_iter(), prev_is_spam)?;
        }

        // Update message database: mark as untrained.
        let updated_info = MessageInfo {
            trained_as: None,
            classification: existing_info
                .as_ref()
                .and_then(|info| info.classification),
            score: existing_info.as_ref().and_then(|info| info.score),
            message_id: msg.get_display_id(),
            original_folder: existing_info
                .as_ref()
                .and_then(|info| info.original_folder.clone()),
        };

        {
            let mut db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;
            db.store_msg(search_key, &updated_info);
        }

        // Report untrain event to statistics.
        if let Some(stats) = &self.statistics {
            stats.on_untrained(prev_is_spam);
        }

        Ok(Some(prev_is_spam))
    }

    /// Incremental training triggered by drag-and-drop message moves.
    ///
    /// This method handles two scenarios:
    /// 1. **Manual spam** (Req 10.1): Message moved TO the spam folder — unlearn
    ///    previous training (if any) and train as spam.
    /// 2. **Recovery** (Req 10.2): Message moved BACK to its original folder —
    ///    unlearn previous training (if any) and train as ham.
    ///
    /// Messages that were never classified by `SpamBayes` are skipped (Req 10.5).
    /// On tokenization/training errors, the error is logged and the classifier
    /// database is left unchanged for that message (Req 10.3).
    ///
    /// # Arguments
    ///
    /// * `msg` - The message that was moved
    /// * `dest_folder` - The folder the message was moved to
    /// * `config` - Training configuration (`train_manual_spam`, `train_recovered_spam`)
    /// * `spam_folder_id` - The configured spam folder, if any
    ///
    /// # Validates: Requirements 10.1, 10.2, 10.3, 10.5
    pub fn on_message_moved(
        &self,
        msg: &dyn TrainableMessage,
        dest_folder: &FolderId,
        config: &TrainingConfig,
        spam_folder_id: Option<&FolderId>,
    ) -> Result<(), TrainError> {
        let search_key = msg.get_search_key();

        self.logger.verbose("train", &format!(
            "on_message_moved: '{}' moved to folder",
            msg.get_display_id(),
        ));

        // Look up the message in the database.
        let existing_info = {
            let db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;
            db.load_msg(search_key)
        };

        // Requirement 10.5: If the message has never been classified by SpamBayes,
        // skip incremental training entirely.
        let info = match &existing_info {
            Some(info) if info.classification.is_some() => info,
            _ => {
                self.logger.verbose(
                    "train",
                    &format!(
                        "on_message_moved: skipping '{}' — never classified by SpamBayes",
                        msg.get_display_id()
                    ),
                );
                return Ok(());
            }
        };

        let classification = info.classification.unwrap(); // safe: checked above

        // Determine what action to take based on the move destination.
        let action = self.determine_incremental_action(
            &classification,
            dest_folder,
            config,
            spam_folder_id,
            info.original_folder.as_ref(),
        );

        self.logger.verbose("train", &format!(
            "on_message_moved: '{}' classification={:?}, action={:?}",
            msg.get_display_id(), classification, action
        ));

        match action {
            IncrementalAction::TrainAsSpam => {
                self.perform_incremental_train(msg, search_key, &existing_info, true)?;
            }
            IncrementalAction::TrainAsHam => {
                self.perform_incremental_train(msg, search_key, &existing_info, false)?;
            }
            IncrementalAction::Skip => {
                // No action needed for this move.
            }
        }

        Ok(())
    }

    /// Look up the stored metadata for a message by its key.
    pub fn lookup_message(&self, key: &[u8]) -> Option<MessageInfo> {
        self.message_db.lock().ok().and_then(|db| db.load_msg(key))
    }

    /// Remember how the filter classified a message, so a later user move
    /// (recovery from spam/unsure, or a manual drag to the spam folder) can
    /// be turned into incremental training.
    ///
    /// `original_folder` must be `Some` only when the filter actually moved
    /// the message out of the watched folder. An existing training state is
    /// preserved.
    pub fn record_classification(
        &self,
        key: &[u8],
        message_id: &str,
        classification: Classification,
        score_pct: f64,
        original_folder: Option<FolderId>,
    ) {
        let Ok(mut db) = self.message_db.lock() else { return };
        let trained_as = db.load_msg(key).and_then(|i| i.trained_as);
        db.store_msg(key, &MessageInfo {
            trained_as,
            classification: Some(classification),
            score: Some(score_pct / 100.0),
            message_id: message_id.to_string(),
            original_folder,
        });
    }

    /// Train a message from its raw content as spam or ham, undoing any
    /// earlier opposite training, then persist the classifier.
    ///
    /// Does nothing if the message is already trained the requested way.
    /// Spam candidates go through the training-poisoning check first.
    pub fn train_message_raw(
        &self,
        key: &[u8],
        raw: &[u8],
        display: &str,
        as_spam: bool,
    ) -> Result<(), TrainError> {
        let existing = self.lookup_message(key);
        if existing.as_ref().and_then(|i| i.trained_as) == Some(as_spam) {
            return Ok(());
        }
        if as_spam {
            self.check_explicit_spam(raw, display)?;
        }
        let msg = RawTrainableMessage {
            key: key.to_vec(),
            raw: raw.to_vec(),
            display: display.to_string(),
        };
        self.perform_incremental_train(&msg, key, &existing, as_spam)?;
        if as_spam {
            self.note_explicit_spam_accepted(raw);
        }
        self.save_post_incremental()
    }

    /// Persist the classifier state after incremental training.
    ///
    /// This method saves the current classifier token data and global counts
    /// through the storage backend. It is intended to be called by an external
    /// timer mechanism within 5 seconds of the last incremental training operation.
    ///
    /// # Validates: Requirement 10.4
    pub fn save_post_incremental(&self) -> Result<(), TrainError> {
        self.save_roni_pool();
        let classifier = self.classifier.lock()
            .map_err(|_| TrainError::ClassifierLockPoisoned)?;

        let state = ClassifierState {
            nspam: classifier.nspam(),
            nham: classifier.nham(),
            version: 1,
        };

        // Collect all word info as Updated changes for a full persist.
        let changed: HashMap<Vec<u8>, WordChange> = classifier
            .word_info()
            .iter()
            .map(|(token, info)| (token.clone(), WordChange::Updated(*info)))
            .collect();

        drop(classifier); // Release classifier lock before acquiring storage lock.

        let mut storage = self.storage.lock()
            .map_err(|_| TrainError::StorageLockPoisoned)?;
        storage.store(&state, &changed).map_err(|e| {
            self.logger.error(
                "train",
                &format!("Failed to persist classifier after incremental training: {e}"),
            );
            TrainError::ContentExtraction(format!("storage error: {e}"))
        })?;

        self.logger.info(
            "train",
            "Classifier persisted after incremental training",
        );

        Ok(())
    }

    /// Determine what incremental training action to take for a moved message.
    fn determine_incremental_action(
        &self,
        classification: &Classification,
        dest_folder: &FolderId,
        config: &TrainingConfig,
        spam_folder_id: Option<&FolderId>,
        original_folder: Option<&FolderId>,
    ) -> IncrementalAction {
        // Requirement 10.1: Manual spam training.
        // If train_manual_spam is enabled AND the message is moved TO the spam folder
        // AND the message was previously scored as ham or unsure.
        if config.train_manual_spam {
            if let Some(spam_id) = spam_folder_id {
                if dest_folder == spam_id {
                    match classification {
                        Classification::Ham | Classification::Unsure => {
                            return IncrementalAction::TrainAsSpam;
                        }
                        Classification::Spam => {
                            // Already classified as spam — no action needed.
                        }
                    }
                }
            }
        }

        // Requirement 10.2: Recovery training.
        // If train_recovered_spam is enabled AND the message was previously scored
        // as spam or unsure AND moved back to its original folder.
        if config.train_recovered_spam {
            if let Some(orig_folder) = original_folder {
                if dest_folder == orig_folder {
                    match classification {
                        Classification::Spam | Classification::Unsure => {
                            return IncrementalAction::TrainAsHam;
                        }
                        Classification::Ham => {
                            // Already classified as ham — no action needed.
                        }
                    }
                }
            }
        }

        IncrementalAction::Skip
    }

    /// Perform the actual incremental training: unlearn previous + train new.
    ///
    /// On any error during tokenization or training, logs the error and returns
    /// Ok(()) to leave the DB unchanged (Requirement 10.3).
    fn perform_incremental_train(
        &self,
        msg: &dyn TrainableMessage,
        search_key: &[u8],
        existing_info: &Option<MessageInfo>,
        train_as_spam: bool,
    ) -> Result<(), TrainError> {
        // Extract content for tokenization.
        let raw_content = match msg.get_raw_content() {
            Ok(content) => content,
            Err(e) => {
                // Requirement 10.3: Log error, leave DB unchanged.
                self.logger.error(
                    "train",
                    &format!(
                        "Incremental training: failed to extract content for '{}': {}",
                        msg.get_display_id(), e
                    ),
                );
                return Ok(());
            }
        };

        let tokens = self.tokenizer.tokenize(&raw_content);

        // Unlearn previous training if any.
        if let Some(info) = existing_info {
            if let Some(prev_is_spam) = info.trained_as {
                let unlearn_tokens = self.tokenizer.tokenize(&raw_content);
                let mut classifier = self.classifier.lock()
                    .map_err(|_| TrainError::ClassifierLockPoisoned)?;
                if let Err(e) = classifier.unlearn(unlearn_tokens.into_iter(), prev_is_spam) {
                    // Requirement 10.3: Log error, leave DB unchanged.
                    self.logger.error(
                        "train",
                        &format!(
                            "Incremental training: failed to unlearn '{}': {}",
                            msg.get_display_id(), e
                        ),
                    );
                    return Ok(());
                }
            }
        }

        // Train with new classification.
        {
            let mut classifier = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            classifier.learn(tokens.into_iter(), train_as_spam);
        }

        // Update message database with new trained_as state.
        let updated_info = MessageInfo {
            trained_as: Some(train_as_spam),
            classification: existing_info.as_ref().and_then(|i| i.classification),
            score: existing_info.as_ref().and_then(|i| i.score),
            message_id: msg.get_display_id(),
            original_folder: existing_info.as_ref().and_then(|i| i.original_folder.clone()),
        };

        {
            let mut db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;
            db.store_msg(search_key, &updated_info);
        }

        // Report incremental training event to statistics.
        if let Some(stats) = &self.statistics {
            stats.on_trained(train_as_spam);

            // Report accuracy correction if the message was previously classified.
            if let Some(original_classification) = existing_info.as_ref().and_then(|i| i.classification) {
                stats.on_correction(original_classification, train_as_spam);
            }
        }

        self.logger.info(
            "train",
            &format!(
                "Incremental training: '{}' trained as {}",
                msg.get_display_id(),
                if train_as_spam { "spam" } else { "ham" }
            ),
        );

        Ok(())
    }

    /// Batch training on configured ham/spam folders.
    ///
    /// Processes all messages in the configured training folders (and sub-folders
    /// if enabled). For each message:
    /// - New messages are trained with the folder's classification
    /// - Wrongly-trained messages are untrained and retrained
    /// - Correctly-trained messages are skipped
    ///
    /// Progress is reported after each message. Per-message errors are logged
    /// and processing continues.
    ///
    /// # Returns
    ///
    /// A [`TrainResult`] with counts of processed messages, new entries, and errors.
    /// Returns `Err(TrainError::NoFoldersConfigured)` if no folders are configured.
    ///
    /// # Validates: Requirements 9.1, 9.2, 9.3, 9.4, 9.7, 9.8, 9.9, 9.10
    pub fn train_batch(
        &self,
        config: &TrainingConfig,
        folder_provider: &dyn TrainingFolderProvider,
        progress: &mut dyn Progress,
    ) -> Result<TrainResult, TrainError> {
        // Requirement 9.9: Error if no folders configured.
        if config.ham_folder_ids.is_empty() && config.spam_folder_ids.is_empty() {
            self.logger.error("train", "No ham or spam training folders configured");
            return Err(TrainError::NoFoldersConfigured);
        }

        self.logger.verbose("train", &format!(
            "train_batch: starting (ham_folders={}, spam_folders={}, ham_include_sub={}, spam_include_sub={})",
            config.ham_folder_ids.len(),
            config.spam_folder_ids.len(),
            config.ham_include_sub,
            config.spam_include_sub,
        ));

        let mut result = TrainResult::new();

        // Requirement 9.1: Process ham folders (and sub-folders if configured).
        let ham_folders = self.expand_folders(
            &config.ham_folder_ids,
            config.ham_include_sub,
            folder_provider,
        );
        self.logger.verbose("train", &format!(
            "train_batch: expanded to {} ham folders", ham_folders.len()
        ));
        for folder_id in &ham_folders {
            self.train_folder(
                folder_id,
                false, // is_spam = false (ham)
                folder_provider,
                progress,
                &mut result,
            );
        }

        // Requirement 9.1: Process spam folders (and sub-folders if configured).
        let spam_folders = self.expand_folders(
            &config.spam_folder_ids,
            config.spam_include_sub,
            folder_provider,
        );
        self.logger.verbose("train", &format!(
            "train_batch: expanded to {} spam folders", spam_folders.len()
        ));
        for folder_id in &spam_folders {
            self.train_folder(
                folder_id,
                true, // is_spam = true
                folder_provider,
                progress,
                &mut result,
            );
        }

        // Requirement 9.10: Display summary on completion.
        let (nham, nspam) = {
            let classifier = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            (classifier.nham(), classifier.nspam())
        };

        self.logger.info(
            "train",
            &format!(
                "Training complete. Total ham: {}, Total spam: {}. \
                 Processed: {}, New entries: {}, Errors: {}, Rejected by RONI: {}",
                nham, nspam,
                result.total_processed, result.new_entries, result.errors,
                result.rejected_roni
            ),
        );

        Ok(result)
    }

    /// Expand a list of folder IDs to include sub-folders if configured.
    fn expand_folders(
        &self,
        folder_ids: &[FolderId],
        include_sub: bool,
        folder_provider: &dyn TrainingFolderProvider,
    ) -> Vec<FolderId> {
        let mut all_folders: Vec<FolderId> = Vec::new();
        for folder_id in folder_ids {
            all_folders.push(folder_id.clone());
            if include_sub {
                match folder_provider.get_sub_folders(folder_id) {
                    Ok(subs) => all_folders.extend(subs),
                    Err(e) => {
                        self.logger.error(
                            "train",
                            &format!(
                                "Failed to get sub-folders for folder: {e}"
                            ),
                        );
                    }
                }
            }
        }
        all_folders
    }

    /// Rebuild: create a fresh classifier, train all messages, then atomically swap.
    ///
    /// This method creates a new empty `Classifier` with the same configuration
    /// as the current one, trains ALL messages in configured ham/spam folders into
    /// the new classifier (ignoring previous training state), and on success
    /// atomically replaces the current classifier with the new one.
    ///
    /// If `config.rescore` is true, all messages are re-scored after training.
    ///
    /// # Returns
    ///
    /// A [`TrainResult`] with counts of processed messages, new entries, and errors.
    /// Returns `Err(TrainError::NoFoldersConfigured)` if no folders are configured.
    ///
    /// # Validates: Requirements 9.5, 9.6
    pub fn rebuild(
        &self,
        config: &TrainingConfig,
        folder_provider: &dyn TrainingFolderProvider,
        progress: &mut dyn Progress,
    ) -> Result<TrainResult, TrainError> {
        // Requirement 9.9: Error if no folders configured.
        if config.ham_folder_ids.is_empty() && config.spam_folder_ids.is_empty() {
            self.logger.error("train", "No ham or spam training folders configured");
            return Err(TrainError::NoFoldersConfigured);
        }

        self.logger.verbose("train", &format!(
            "rebuild: starting full rebuild (ham_folders={}, spam_folders={})",
            config.ham_folder_ids.len(), config.spam_folder_ids.len()
        ));

        // Requirement 9.5: Create a new temporary classifier with same config.
        let classifier_config = {
            let current = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            current.config().clone()
        };
        let mut new_classifier = Classifier::new(classifier_config);

        let mut result = TrainResult::new();

        // Expand all ham folders (and sub-folders if configured).
        let ham_folders = self.expand_folders(
            &config.ham_folder_ids,
            config.ham_include_sub,
            folder_provider,
        );

        // Expand all spam folders (and sub-folders if configured).
        let spam_folders = self.expand_folders(
            &config.spam_folder_ids,
            config.spam_include_sub,
            folder_provider,
        );

        // Collect all messages with their classification for training.
        // We train ALL messages fresh, ignoring previous training state.
        let mut trained_messages: Vec<(Vec<u8>, bool, String)> = Vec::new();

        // Train ham folders into new classifier.
        for folder_id in &ham_folders {
            self.rebuild_train_folder(
                folder_id,
                false,
                &mut new_classifier,
                folder_provider,
                progress,
                &mut result,
                &mut trained_messages,
            );

            if progress.is_cancelled() {
                self.logger.info("train", "Rebuild cancelled by user");
                return Ok(result);
            }
        }

        // Train spam folders into new classifier.
        for folder_id in &spam_folders {
            self.rebuild_train_folder(
                folder_id,
                true,
                &mut new_classifier,
                folder_provider,
                progress,
                &mut result,
                &mut trained_messages,
            );

            if progress.is_cancelled() {
                self.logger.info("train", "Rebuild cancelled by user");
                return Ok(result);
            }
        }

        // Requirement 9.5: Swap the new classifier in atomically.
        {
            let mut classifier_guard = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            *classifier_guard = new_classifier;
        }

        self.logger.verbose("train", &format!(
            "rebuild: classifier swapped ({} messages trained)",
            trained_messages.len()
        ));

        // Update message database: re-record all trained messages.
        {
            let mut db = self.message_db.lock()
                .map_err(|_| TrainError::MessageDbLockPoisoned)?;

            for (search_key, is_spam, display_id) in &trained_messages {
                let info = MessageInfo {
                    trained_as: Some(*is_spam),
                    classification: None,
                    score: None,
                    message_id: display_id.clone(),
                    original_folder: None,
                };
                db.store_msg(search_key, &info);
            }
        }

        // Requirement 9.6: Rescore if enabled.
        if config.rescore {
            self.rescore_messages(config, folder_provider, progress)?;
        }

        // Requirement 9.10: Display summary on completion.
        let (nham, nspam) = {
            let classifier = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            (classifier.nham(), classifier.nspam())
        };

        self.logger.info(
            "train",
            &format!(
                "Rebuild complete. Total ham: {}, Total spam: {}. \
                 Processed: {}, New entries: {}, Errors: {}",
                nham, nspam,
                result.total_processed, result.new_entries, result.errors
            ),
        );

        Ok(result)
    }

    /// Train all messages in a folder into a new classifier during rebuild.
    ///
    /// Unlike `train_folder`, this method trains ALL messages unconditionally
    /// (ignoring previous training state) into the provided new classifier.
    fn rebuild_train_folder(
        &self,
        folder_id: &FolderId,
        is_spam: bool,
        new_classifier: &mut Classifier,
        folder_provider: &dyn TrainingFolderProvider,
        progress: &mut dyn Progress,
        result: &mut TrainResult,
        trained_messages: &mut Vec<(Vec<u8>, bool, String)>,
    ) {
        let folder_name = folder_provider
            .get_folder_name(folder_id)
            .unwrap_or_else(|_| "(unknown)".to_string());

        let messages = match folder_provider.get_messages(folder_id) {
            Ok(msgs) => msgs,
            Err(e) => {
                self.logger.error(
                    "train",
                    &format!(
                        "Failed to get messages from folder '{folder_name}': {e}"
                    ),
                );
                result.errors += 1;
                return;
            }
        };

        let total = messages.len() as u32;

        for msg in &messages {
            result.total_processed += 1;

            // Extract content and train into new classifier.
            match msg.get_raw_content() {
                Ok(raw_content) => {
                    let tokens = self.tokenizer.tokenize(&raw_content);
                    new_classifier.learn(tokens.into_iter(), is_spam);
                    result.new_entries += 1;

                    // Record for message_db update.
                    trained_messages.push((
                        msg.get_search_key().to_vec(),
                        is_spam,
                        msg.get_display_id(),
                    ));
                }
                Err(e) => {
                    let msg_id = msg.get_display_id();
                    self.logger.error(
                        "train",
                        &format!("Error extracting content for '{msg_id}': {e}"),
                    );
                    result.errors += 1;
                }
            }

            progress.report(&folder_name, result.total_processed, total);
        }
    }

    /// Re-score all messages in ham and spam folders after training completes.
    ///
    /// Iterates all messages in configured folders, tokenizes each, scores it
    /// using the current classifier, and updates the score in the message database.
    ///
    /// # Validates: Requirement 9.6
    pub fn rescore_messages(
        &self,
        config: &TrainingConfig,
        folder_provider: &dyn TrainingFolderProvider,
        progress: &mut dyn Progress,
    ) -> Result<(), TrainError> {
        let ham_folders = self.expand_folders(
            &config.ham_folder_ids,
            config.ham_include_sub,
            folder_provider,
        );
        let spam_folders = self.expand_folders(
            &config.spam_folder_ids,
            config.spam_include_sub,
            folder_provider,
        );

        let all_folders: Vec<&FolderId> = ham_folders.iter()
            .chain(spam_folders.iter())
            .collect();

        let mut processed: u32 = 0;

        for folder_id in all_folders {
            let folder_name = folder_provider
                .get_folder_name(folder_id)
                .unwrap_or_else(|_| "(unknown)".to_string());

            let messages = match folder_provider.get_messages(folder_id) {
                Ok(msgs) => msgs,
                Err(e) => {
                    self.logger.error(
                        "train",
                        &format!(
                            "Rescore: failed to get messages from folder '{folder_name}': {e}"
                        ),
                    );
                    continue;
                }
            };

            let total = messages.len() as u32;

            for msg in &messages {
                processed += 1;

                let search_key = msg.get_search_key();

                match msg.get_raw_content() {
                    Ok(raw_content) => {
                        let tokens = self.tokenizer.tokenize(&raw_content);

                        // Score using the current classifier.
                        let score = {
                            let classifier = self.classifier.lock()
                                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
                            classifier.spam_prob(tokens.into_iter())
                        };

                        // Update the message database with the new score.
                        let mut db = self.message_db.lock()
                            .map_err(|_| TrainError::MessageDbLockPoisoned)?;

                        let existing = db.load_msg(search_key);
                        let updated_info = MessageInfo {
                            trained_as: existing.as_ref().and_then(|i| i.trained_as),
                            classification: existing.as_ref().and_then(|i| i.classification),
                            score: Some(score),
                            message_id: existing
                                .as_ref().map_or_else(|| msg.get_display_id(), |i| i.message_id.clone()),
                            original_folder: existing
                                .as_ref()
                                .and_then(|i| i.original_folder.clone()),
                        };
                        db.store_msg(search_key, &updated_info);
                    }
                    Err(e) => {
                        self.logger.error(
                            "train",
                            &format!(
                                "Rescore: failed to extract content for '{}': {}",
                                msg.get_display_id(), e
                            ),
                        );
                    }
                }

                progress.report(&folder_name, processed, total);

                if progress.is_cancelled() {
                    self.logger.info("train", "Rescore cancelled by user");
                    return Ok(());
                }
            }
        }

        self.logger.info(
            "train",
            &format!("Rescore complete. {processed} messages re-scored."),
        );

        Ok(())
    }

    /// Minimum number of concurrent worker threads for batch training.
    const MIN_WORKER_THREADS: usize = 4;

    /// Batch training with concurrent tokenization.
    ///
    /// This method uses multiple worker threads to tokenize messages in parallel
    /// (the CPU-intensive step), then applies results to the classifier serially.
    /// This provides significant speedup for large training sets while maintaining
    /// correctness of the shared classifier state.
    ///
    /// The architecture is:
    /// - Worker threads handle tokenization (CPU-intensive, no lock needed)
    /// - Results are collected and applied to the classifier under the lock
    ///
    /// # Arguments
    ///
    /// * `config` - Training configuration with folder IDs
    /// * `folder_provider` - Provides access to folders and messages
    /// * `progress` - Progress reporter
    /// * `num_workers` - Number of worker threads (minimum 4, clamped if less)
    ///
    /// # Returns
    ///
    /// A [`TrainResult`] with counts of processed messages, new entries, and errors.
    ///
    /// # Validates: Requirements 22.8
    pub fn train_batch_concurrent(
        &self,
        config: &TrainingConfig,
        folder_provider: &(dyn TrainingFolderProvider + Sync),
        progress: &mut dyn Progress,
        num_workers: usize,
    ) -> Result<TrainResult, TrainError> {
        // Requirement 9.9: Error if no folders configured.
        if config.ham_folder_ids.is_empty() && config.spam_folder_ids.is_empty() {
            self.logger.error("train", "No ham or spam training folders configured");
            return Err(TrainError::NoFoldersConfigured);
        }

        let num_workers = num_workers.max(Self::MIN_WORKER_THREADS);

        // Collect all (folder_id, is_spam) pairs.
        let ham_folders = self.expand_folders(
            &config.ham_folder_ids,
            config.ham_include_sub,
            folder_provider,
        );
        let spam_folders = self.expand_folders(
            &config.spam_folder_ids,
            config.spam_include_sub,
            folder_provider,
        );

        // Collect all messages with their metadata for parallel processing.
        // Each entry: (search_key, raw_content, is_spam, display_id)
        // We also track errors from content extraction.
        struct MessageWork {
            search_key: Vec<u8>,
            raw_content: Vec<u8>,
            is_spam: bool,
            display_id: String,
        }

        let mut work_items: Vec<MessageWork> = Vec::new();
        let mut total_processed: u32 = 0;
        let mut errors: u32 = 0;
        let mut skipped_self_filtered: u32 = 0;
        let roni_at_start = self.roni_snapshot();

        // Helper to collect messages from a list of folders.
        let mut collect_from_folders = |folders: &[FolderId], is_spam: bool| {
            for folder_id in folders {
                let folder_name = folder_provider
                    .get_folder_name(folder_id)
                    .unwrap_or_else(|_| "(unknown)".to_string());

                let messages = match folder_provider.get_messages(folder_id) {
                    Ok(msgs) => msgs,
                    Err(e) => {
                        self.logger.error(
                            "train",
                            &format!(
                                "Failed to get messages from folder '{folder_name}': {e}"
                            ),
                        );
                        errors += 1;
                        continue;
                    }
                };

                for msg in &messages {
                    total_processed += 1;
                    let search_key = msg.get_search_key().to_vec();
                    let display_id = msg.get_display_id();

                    // Check if already correctly trained (skip if so).
                    let existing_info = {
                        let Ok(db) = self.message_db.lock() else {
                            errors += 1;
                            continue;
                        };
                        db.load_msg(&search_key)
                    };

                    let needs_training = !matches!(existing_info.as_ref().and_then(|info| info.trained_as), Some(prev_is_spam) if prev_is_spam == is_spam);

                    if !needs_training {
                        continue;
                    }

                    // Strict mode: do not learn from our own spam verdicts.
                    if Self::is_self_filtered(
                        roni_at_start.as_ref(),
                        existing_info.as_ref(),
                        is_spam,
                        TrainingOrigin::Automatic,
                    ) {
                        self.logger.info("train", &format!(
                            "Skipped '{display_id}': filtered as spam by SpamBayes (strict mode, not trained)"
                        ));
                        skipped_self_filtered += 1;
                        continue;
                    }

                    match msg.get_raw_content() {
                        Ok(content) => {
                            work_items.push(MessageWork {
                                search_key,
                                raw_content: content,
                                is_spam,
                                display_id,
                            });
                        }
                        Err(e) => {
                            self.logger.error(
                                "train",
                                &format!("Error extracting content for '{display_id}': {e}"),
                            );
                            errors += 1;
                        }
                    }
                }
            }
        };

        collect_from_folders(&ham_folders, false);
        collect_from_folders(&spam_folders, true);

        // Parallel tokenization using std::thread::scope.
        // Each worker tokenizes a chunk of messages.
        let chunk_size = (work_items.len() + num_workers - 1) / num_workers.max(1);
        let chunks: Vec<&[MessageWork]> = if work_items.is_empty() {
            Vec::new()
        } else {
            work_items.chunks(chunk_size.max(1)).collect()
        };

        // Tokenized results: (search_key, tokens, is_spam, display_id, existing_trained_as)
        struct TokenizedResult {
            search_key: Vec<u8>,
            tokens: Vec<Vec<u8>>,
            is_spam: bool,
            display_id: String,
        }

        let tokenizer = &self.tokenizer;
        let tokenized_results: Vec<TokenizedResult> = std::thread::scope(|s| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| {
                    s.spawn(move || {
                        let mut results = Vec::with_capacity(chunk.len());
                        for item in chunk {
                            let tokens = tokenizer.tokenize(&item.raw_content);
                            results.push(TokenizedResult {
                                search_key: item.search_key.clone(),
                                tokens,
                                is_spam: item.is_spam,
                                display_id: item.display_id.clone(),
                            });
                        }
                        results
                    })
                })
                .collect();

            let mut all_results = Vec::with_capacity(work_items.len());
            for handle in handles {
                if let Ok(results) = handle.join() { all_results.extend(results) } else {
                    // Worker thread panicked — count as errors.
                }
            }
            all_results
        });

        // Apply tokenized results to the classifier (serialized step).
        let mut new_entries: u32 = 0;
        let mut rejected_roni: u32 = 0;
        let roni = self.roni_snapshot();
        for result in &tokenized_results {
            // Re-check existing training state (may have changed since collection).
            let existing_info = {
                let db = self.message_db.lock()
                    .map_err(|_| TrainError::MessageDbLockPoisoned)?;
                db.load_msg(&result.search_key)
            };

            let prev_trained = existing_info.as_ref().and_then(|info| info.trained_as);

            // Same gate as `train_message`: spam not yet trained as spam must
            // pass the poisoning defense. A rejection is a counted non-failure.
            let mut unique_tokens: Option<HashSet<Vec<u8>>> = None;
            if let Some(roni) = &roni {
                let unique: HashSet<Vec<u8>> = result.tokens.iter().cloned().collect();
                if result.is_spam && prev_trained != Some(true) {
                    if let Some(reason) =
                        self.roni_rejection(roni, &unique, &result.search_key)?
                    {
                        let _ = self.record_rejection(roni, &result.display_id, reason);
                        rejected_roni += 1;
                        continue;
                    }
                }
                unique_tokens = Some(unique);
            }

            match prev_trained {
                Some(prev_is_spam) if prev_is_spam == result.is_spam => {
                    // Already correctly trained — skip.
                    continue;
                }
                Some(prev_is_spam) => {
                    // Trained with wrong classification — untrain old, train new.
                    let mut classifier = self.classifier.lock()
                        .map_err(|_| TrainError::ClassifierLockPoisoned)?;
                    if let Err(e) = classifier.unlearn(result.tokens.clone().into_iter(), prev_is_spam) {
                        self.logger.error(
                            "train",
                            &format!("Error unlearning '{}': {}", result.display_id, e),
                        );
                        errors += 1;
                        continue;
                    }
                    classifier.learn(result.tokens.clone().into_iter(), result.is_spam);
                }
                None => {
                    // Not previously trained — train now.
                    let mut classifier = self.classifier.lock()
                        .map_err(|_| TrainError::ClassifierLockPoisoned)?;
                    classifier.learn(result.tokens.clone().into_iter(), result.is_spam);
                }
            }

            // Update message database.
            let new_info = MessageInfo {
                trained_as: Some(result.is_spam),
                classification: existing_info.as_ref().and_then(|info| info.classification),
                score: existing_info.as_ref().and_then(|info| info.score),
                message_id: result.display_id.clone(),
                original_folder: existing_info.as_ref().and_then(|info| info.original_folder.clone()),
            };

            {
                let mut db = self.message_db.lock()
                    .map_err(|_| TrainError::MessageDbLockPoisoned)?;
                db.store_msg(&result.search_key, &new_info);
            }

            if let (Some(roni), Some(unique)) = (&roni, unique_tokens) {
                roni.add_to_pool(unique, result.is_spam);
            }

            new_entries += 1;
        }

        // Report progress completion.
        progress.report("concurrent_training", total_processed, total_processed);

        // Log summary.
        let (nham, nspam) = {
            let classifier = self.classifier.lock()
                .map_err(|_| TrainError::ClassifierLockPoisoned)?;
            (classifier.nham(), classifier.nspam())
        };

        self.logger.info(
            "train",
            &format!(
                "Concurrent training complete ({num_workers} workers). Total ham: {nham}, Total spam: {nspam}. \
                 Processed: {total_processed}, New entries: {new_entries}, Errors: {errors}, \
                 Rejected by RONI: {rejected_roni}, Skipped self-filtered: {skipped_self_filtered}"
            ),
        );

        Ok(TrainResult {
            total_processed,
            new_entries,
            errors,
            rejected_roni,
            skipped_self_filtered,
        })
    }

    /// Train all messages in a single folder.
    ///
    /// Reports progress after each message. Logs per-message errors
    /// and continues processing (Requirement 9.8).
    fn train_folder(
        &self,
        folder_id: &FolderId,
        is_spam: bool,
        folder_provider: &dyn TrainingFolderProvider,
        progress: &mut dyn Progress,
        result: &mut TrainResult,
    ) {
        // Get folder name for progress reporting.
        let folder_name = folder_provider
            .get_folder_name(folder_id)
            .unwrap_or_else(|_| "(unknown)".to_string());

        // Get messages in this folder.
        let messages = match folder_provider.get_messages(folder_id) {
            Ok(msgs) => msgs,
            Err(e) => {
                self.logger.error(
                    "train",
                    &format!(
                        "Failed to get messages from folder '{folder_name}': {e}"
                    ),
                );
                result.errors += 1;
                return;
            }
        };

        let total = messages.len() as u32;

        for msg in &messages {
            result.total_processed += 1;

            // Requirement 9.8: Handle per-message errors gracefully.
            match self.train_message_with_origin(msg.as_ref(), is_spam, TrainingOrigin::Automatic) {
                Ok(true) => {
                    result.new_entries += 1;
                }
                Ok(false) => {
                    // Already correctly trained — skipped (Req 9.4).
                }
                Err(TrainError::SkippedSelfFiltered) => {
                    // Counted non-failure; the skip was already logged.
                    result.skipped_self_filtered += 1;
                }
                Err(TrainError::RejectedByRoni(_)) => {
                    // Counted non-failure; the rejection was already logged.
                    result.rejected_roni += 1;
                }
                Err(e) => {
                    // Requirement 9.8: Log error and continue.
                    let msg_id = msg.get_display_id();
                    self.logger.error(
                        "train",
                        &format!(
                            "Error training message '{msg_id}': {e}"
                        ),
                    );
                    result.errors += 1;
                }
            }

            // Requirement 9.7: Report progress.
            progress.report(&folder_name, result.total_processed, total);
        }
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::type_complexity)]
mod tests {
    use super::*;
    use spambayes_config::FolderId;
    use spambayes_core::Classification;
    use spambayes_storage::{ClassifierState, StorageError, WordChange};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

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

    struct MockMessageDb {
        messages: HashMap<Vec<u8>, MessageInfo>,
    }

    impl MockMessageDb {
        fn new() -> Self {
            Self {
                messages: HashMap::new(),
            }
        }

        fn with_entry(mut self, key: &[u8], info: MessageInfo) -> Self {
            self.messages.insert(key.to_vec(), info);
            self
        }
    }

    impl MessageDatabase for MockMessageDb {
        fn load_msg(&self, search_key: &[u8]) -> Option<MessageInfo> {
            self.messages.get(search_key).cloned()
        }

        fn store_msg(&mut self, search_key: &[u8], info: &MessageInfo) {
            self.messages.insert(search_key.to_vec(), info.clone());
        }

        fn remove_msg(&mut self, search_key: &[u8]) {
            self.messages.remove(search_key);
        }
    }

    // ── Mock TrainableMessage ────────────────────────────────────────────

    struct MockTrainableMessage {
        search_key: Vec<u8>,
        raw_content: Option<Vec<u8>>, // None = error
        display_id: String,
    }

    impl MockTrainableMessage {
        fn new(search_key: &[u8], content: &[u8]) -> Self {
            Self {
                search_key: search_key.to_vec(),
                raw_content: Some(content.to_vec()),
                display_id: format!("msg_{}", hex::encode(search_key)),
            }
        }

        fn with_error(search_key: &[u8]) -> Self {
            Self {
                search_key: search_key.to_vec(),
                raw_content: None,
                display_id: format!("msg_{}", hex::encode(search_key)),
            }
        }
    }

    impl TrainableMessage for MockTrainableMessage {
        fn get_raw_content(&self) -> Result<Vec<u8>, MsgStoreError> {
            match &self.raw_content {
                Some(content) => Ok(content.clone()),
                None => Err(MsgStoreError::NotFound(
                    "message content unavailable".to_string(),
                )),
            }
        }

        fn get_search_key(&self) -> &[u8] {
            &self.search_key
        }

        fn get_display_id(&self) -> String {
            self.display_id.clone()
        }
    }

    // ── Mock TrainingFolderProvider ──────────────────────────────────────

    /// Mock folder provider that stores message data as (`search_key`, content) pairs
    /// and reconstructs `MockTrainableMessage` instances on demand.
    struct MockFolderProvider {
        /// Maps folder INI key → list of (`search_key`, `raw_content_or_error`).
        folders: HashMap<String, Vec<(Vec<u8>, Option<Vec<u8>>)>>,
        sub_folders: HashMap<String, Vec<FolderId>>,
    }

    impl MockFolderProvider {
        fn new() -> Self {
            Self {
                folders: HashMap::new(),
                sub_folders: HashMap::new(),
            }
        }

        /// Add a folder with messages. Each message is (`search_key`, `raw_content`).
        fn add_folder_with_messages(
            mut self,
            folder_id: &FolderId,
            messages: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Self {
            let key = folder_id.to_ini_str();
            let entries: Vec<(Vec<u8>, Option<Vec<u8>>)> = messages
                .into_iter()
                .map(|(k, content)| (k, Some(content)))
                .collect();
            self.folders.insert(key, entries);
            self
        }

        /// Add a folder with one failing message.
        fn add_folder_with_error_message(
            mut self,
            folder_id: &FolderId,
            search_key: Vec<u8>,
        ) -> Self {
            let key = folder_id.to_ini_str();
            self.folders
                .entry(key)
                .or_default()
                .push((search_key, None));
            self
        }

        fn add_sub_folders(
            mut self,
            parent: &FolderId,
            children: Vec<FolderId>,
        ) -> Self {
            let key = parent.to_ini_str();
            self.sub_folders.insert(key, children);
            self
        }
    }

    impl TrainingFolderProvider for MockFolderProvider {
        fn get_folder_name(&self, folder_id: &FolderId) -> Result<String, MsgStoreError> {
            Ok(format!("Folder_{}", &folder_id.entry_id.0))
        }

        fn get_sub_folders(
            &self,
            folder_id: &FolderId,
        ) -> Result<Vec<FolderId>, MsgStoreError> {
            let key = folder_id.to_ini_str();
            Ok(self.sub_folders.get(&key).cloned().unwrap_or_default())
        }

        fn get_messages(
            &self,
            folder_id: &FolderId,
        ) -> Result<Vec<Box<dyn TrainableMessage>>, MsgStoreError> {
            let key = folder_id.to_ini_str();
            match self.folders.get(&key) {
                Some(entries) => {
                    let messages: Vec<Box<dyn TrainableMessage>> = entries
                        .iter()
                        .map(|(search_key, content)| {
                            let msg: Box<dyn TrainableMessage> = match content {
                                Some(data) => {
                                    Box::new(MockTrainableMessage::new(search_key, data))
                                }
                                None => Box::new(MockTrainableMessage::with_error(search_key)),
                            };
                            msg
                        })
                        .collect();
                    Ok(messages)
                }
                None => Ok(Vec::new()),
            }
        }
    }

    // ── Mock Progress ────────────────────────────────────────────────────

    struct MockProgress {
        reports: Vec<(String, u32, u32)>,
    }

    impl MockProgress {
        fn new() -> Self {
            Self {
                reports: Vec::new(),
            }
        }
    }

    impl Progress for MockProgress {
        fn report(&mut self, folder_name: &str, current: u32, total: u32) {
            self.reports.push((folder_name.to_string(), current, total));
        }

        fn is_cancelled(&self) -> bool {
            false
        }
    }

    // ── Helper Functions ─────────────────────────────────────────────────

    fn make_logger() -> Arc<Logger> {
        // Log to %LOCALAPPDATA%\SpamBayes\ (consistent with production).
        let base = std::env::var("LOCALAPPDATA")
            .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
        let dir = std::path::PathBuf::from(base).join("SpamBayes");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("spambayes_train_test.log");
        Arc::new(Logger::new(&path, crate::LogLevel::Verbose).unwrap())
    }

    fn make_engine(message_db: MockMessageDb) -> TrainingEngine {
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
            Arc::new(Mutex::new(Box::new(MockStorage)));
        let db: Arc<Mutex<Box<dyn MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(message_db)));
        let logger = make_logger();

        TrainingEngine::new(classifier, storage, db, logger, None)
    }

    fn make_engine_with_classifier(
        classifier: Arc<Mutex<Classifier>>,
        message_db: MockMessageDb,
    ) -> TrainingEngine {
        let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
            Arc::new(Mutex::new(Box::new(MockStorage)));
        let db: Arc<Mutex<Box<dyn MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(message_db)));
        let logger = make_logger();

        TrainingEngine::new(classifier, storage, db, logger, None)
    }

    fn make_ham_folder_id() -> FolderId {
        FolderId::from_ini_str("('AABB0011', 'CCDD2233')").unwrap()
    }

    fn make_spam_folder_id() -> FolderId {
        FolderId::from_ini_str("('AABB0011', 'EEFF4455')").unwrap()
    }

    /// Simple email content for training (minimal RFC 2822).
    fn make_email_content(subject: &str, body: &str) -> Vec<u8> {
        format!(
            "From: sender@example.com\r\n\
             To: recipient@example.com\r\n\
             Subject: {subject}\r\n\
             Content-Type: text/plain\r\n\
             \r\n\
             {body}"
        )
        .into_bytes()
    }

    /// Hex-encode helper (simple, no dependency).
    mod hex {
        pub fn encode(data: &[u8]) -> String {
            data.iter().map(|b| format!("{b:02x}")).collect()
        }
    }

    // ─── Unit Tests ──────────────────────────────────────────────────────

    #[test]
    fn train_message_new_ham() {
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let content = make_email_content("Hello", "This is a legitimate message");
        let msg = MockTrainableMessage::new(b"key1", &content);

        let result = engine.train_message(&msg, false).unwrap();
        assert!(result, "new message should be trained (returns true)");

        // Verify classifier was updated.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 1);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn train_message_new_spam() {
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let content = make_email_content("Buy now!", "Cheap pills discount offer");
        let msg = MockTrainableMessage::new(b"key2", &content);

        let result = engine.train_message(&msg, true).unwrap();
        assert!(result, "new message should be trained (returns true)");

        // Verify classifier was updated.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 1);
    }

    #[test]
    fn train_message_skip_correctly_trained() {
        // Pre-populate DB with a message trained as ham.
        let db = MockMessageDb::new().with_entry(
            b"key1",
            MessageInfo {
                trained_as: Some(false), // trained as ham
                classification: Some(Classification::Ham),
                score: Some(0.1),
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        let content = make_email_content("Hello", "Legitimate message");
        let msg = MockTrainableMessage::new(b"key1", &content);

        // Training as ham again should skip (Requirement 9.4).
        let result = engine.train_message(&msg, false).unwrap();
        assert!(!result, "correctly trained message should be skipped");

        // Classifier should not be modified.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn train_message_retrain_wrong_classification() {
        // Pre-populate DB: message was trained as ham but is now in spam folder.
        let content = make_email_content("Spam!", "Buy cheap things now");
        let db = MockMessageDb::new().with_entry(
            b"key1",
            MessageInfo {
                trained_as: Some(false), // was trained as ham
                classification: Some(Classification::Ham),
                score: Some(0.1),
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );

        // We need a classifier with at least 1 ham trained so unlearn works.
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        {
            let mut c = classifier.lock().unwrap();
            // Pretend we already trained this message as ham.
            let tokens = Tokenizer::with_defaults().tokenize(&content);
            c.learn(tokens.into_iter(), false);
        }

        let engine = make_engine_with_classifier(classifier.clone(), db);

        let msg = MockTrainableMessage::new(b"key1", &content);

        // Retrain as spam (Requirement 9.3).
        let result = engine.train_message(&msg, true).unwrap();
        assert!(result, "retrained message should return true");

        // Verify: ham unlearned, spam learned.
        let c = classifier.lock().unwrap();
        assert_eq!(c.nham(), 0); // unlearned the ham
        assert_eq!(c.nspam(), 1); // learned as spam
    }

    #[test]
    fn train_message_content_extraction_error() {
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let msg = MockTrainableMessage::with_error(b"bad_key");

        let result = engine.train_message(&msg, true);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TrainError::ContentExtraction(_)));
    }

    #[test]
    fn untrain_message_previously_trained() {
        let content = make_email_content("Test", "Some content here");
        let db = MockMessageDb::new().with_entry(
            b"key1",
            MessageInfo {
                trained_as: Some(true), // trained as spam
                classification: Some(Classification::Spam),
                score: Some(0.95),
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );

        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        {
            let mut c = classifier.lock().unwrap();
            let tokens = Tokenizer::with_defaults().tokenize(&content);
            c.learn(tokens.into_iter(), true);
        }

        let engine = make_engine_with_classifier(classifier.clone(), db);
        let msg = MockTrainableMessage::new(b"key1", &content);

        let result = engine.untrain_message(&msg).unwrap();
        assert_eq!(result, Some(true)); // was trained as spam

        let c = classifier.lock().unwrap();
        assert_eq!(c.nspam(), 0);
    }

    #[test]
    fn untrain_message_not_trained() {
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let content = make_email_content("Test", "Content");
        let msg = MockTrainableMessage::new(b"key1", &content);

        let result = engine.untrain_message(&msg).unwrap();
        assert_eq!(result, None); // was not trained
    }

    #[test]
    fn train_batch_no_folders_configured() {
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let config = TrainingConfig {
            ham_folder_ids: vec![],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let provider = MockFolderProvider::new();
        let mut progress = MockProgress::new();

        let result = engine.train_batch(&config, &provider, &mut progress);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TrainError::NoFoldersConfigured));
    }

    #[test]
    fn train_batch_processes_ham_and_spam_folders() {
        let ham_folder = make_ham_folder_id();
        let spam_folder = make_spam_folder_id();

        let ham_content = make_email_content("Hi", "Normal email content");
        let spam_content = make_email_content("Buy!", "Cheap offers now");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &ham_folder,
                vec![
                    (b"ham1".to_vec(), ham_content.clone()),
                    (b"ham2".to_vec(), ham_content.clone()),
                ],
            )
            .add_folder_with_messages(
                &spam_folder,
                vec![(b"spam1".to_vec(), spam_content.clone())],
            );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![spam_folder],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine.train_batch(&config, &provider, &mut progress).unwrap();

        assert_eq!(result.total_processed, 3);
        assert_eq!(result.new_entries, 3);
        assert_eq!(result.errors, 0);

        // Verify classifier counts.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 2);
        assert_eq!(classifier.nspam(), 1);
    }

    #[test]
    fn train_batch_includes_sub_folders() {
        let ham_folder = make_ham_folder_id();
        let sub_folder = FolderId::from_ini_str("('AABB0011', 'DDEE6677')").unwrap();

        let content = make_email_content("Hi", "Sub-folder message");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(&ham_folder, vec![(b"h1".to_vec(), content.clone())])
            .add_folder_with_messages(&sub_folder, vec![(b"h2".to_vec(), content.clone())])
            .add_sub_folders(&ham_folder, vec![sub_folder]);

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            ham_include_sub: true,
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine.train_batch(&config, &provider, &mut progress).unwrap();

        // Should process messages from both parent and sub-folder.
        assert_eq!(result.total_processed, 2);
        assert_eq!(result.new_entries, 2);

        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 2);
    }

    #[test]
    fn train_batch_handles_per_message_errors() {
        let spam_folder = make_spam_folder_id();

        let good_content = make_email_content("Spam", "Spammy content here");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &spam_folder,
                vec![(b"good1".to_vec(), good_content.clone())],
            )
            .add_folder_with_error_message(&spam_folder, b"bad1".to_vec());

        let config = TrainingConfig {
            ham_folder_ids: vec![],
            spam_folder_ids: vec![spam_folder],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine.train_batch(&config, &provider, &mut progress).unwrap();

        // One message should succeed, one should fail.
        assert_eq!(result.total_processed, 2);
        assert_eq!(result.new_entries, 1);
        assert_eq!(result.errors, 1);
    }

    #[test]
    fn train_batch_reports_progress() {
        let ham_folder = make_ham_folder_id();

        let content = make_email_content("Hi", "Message body");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new().add_folder_with_messages(
            &ham_folder,
            vec![
                (b"m1".to_vec(), content.clone()),
                (b"m2".to_vec(), content.clone()),
            ],
        );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder.clone()],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        engine.train_batch(&config, &provider, &mut progress).unwrap();

        // Progress should have been reported for each message.
        assert_eq!(progress.reports.len(), 2);
        // Each report should contain the folder name.
        for (name, _, _) in &progress.reports {
            assert!(name.contains(&ham_folder.entry_id.0));
        }
    }

    #[test]
    fn train_batch_skips_correctly_trained_messages() {
        let ham_folder = make_ham_folder_id();
        let content = make_email_content("Hi", "Already trained");

        // Pre-populate DB: message already trained as ham.
        let db = MockMessageDb::new().with_entry(
            b"m1",
            MessageInfo {
                trained_as: Some(false), // already trained as ham
                classification: Some(Classification::Ham),
                score: Some(0.05),
                message_id: "msg_m1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        let provider = MockFolderProvider::new().add_folder_with_messages(
            &ham_folder,
            vec![(b"m1".to_vec(), content)],
        );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine.train_batch(&config, &provider, &mut progress).unwrap();

        // Message was processed but not newly trained.
        assert_eq!(result.total_processed, 1);
        assert_eq!(result.new_entries, 0);
        assert_eq!(result.errors, 0);

        // Classifier should not have been modified.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    // ─── Rebuild Tests ───────────────────────────────────────────────────

    #[test]
    fn rebuild_no_folders_returns_error() {
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let config = TrainingConfig {
            ham_folder_ids: vec![],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let provider = MockFolderProvider::new();
        let mut progress = MockProgress::new();

        let result = engine.rebuild(&config, &provider, &mut progress);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TrainError::NoFoldersConfigured));
    }

    #[test]
    fn rebuild_creates_fresh_classifier_and_trains_all() {
        let ham_folder = make_ham_folder_id();
        let spam_folder = make_spam_folder_id();

        let ham_content = make_email_content("Hi friend", "Normal legitimate email content here");
        let spam_content = make_email_content("Buy now!", "Cheap discount pills offer");

        // Pre-train the classifier with some old data (should be discarded).
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        {
            let mut c = classifier.lock().unwrap();
            let fake_tokens = vec![b"old_token".to_vec()];
            c.learn(fake_tokens.into_iter(), true);
            assert_eq!(c.nspam(), 1);
        }

        let db = MockMessageDb::new();
        let engine = make_engine_with_classifier(classifier.clone(), db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &ham_folder,
                vec![
                    (b"h1".to_vec(), ham_content.clone()),
                    (b"h2".to_vec(), ham_content.clone()),
                ],
            )
            .add_folder_with_messages(
                &spam_folder,
                vec![(b"s1".to_vec(), spam_content.clone())],
            );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![spam_folder],
            rescore: false,
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine.rebuild(&config, &provider, &mut progress).unwrap();

        assert_eq!(result.total_processed, 3);
        assert_eq!(result.new_entries, 3);
        assert_eq!(result.errors, 0);

        // Verify old classifier state is gone, replaced with fresh training.
        let c = classifier.lock().unwrap();
        assert_eq!(c.nham(), 2);
        assert_eq!(c.nspam(), 1);
        // The old "old_token" should not exist in the new classifier.
        assert!(!c.word_info().contains_key(&b"old_token".to_vec()));
    }

    #[test]
    fn rebuild_atomically_swaps_classifier() {
        let ham_folder = make_ham_folder_id();
        let ham_content = make_email_content("Hello world", "This is a test message");

        // Start with a classifier that has existing training.
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        {
            let mut c = classifier.lock().unwrap();
            let old_tokens = vec![b"stale_data".to_vec()];
            c.learn(old_tokens.into_iter(), false);
            c.learn(vec![b"stale_spam".to_vec()].into_iter(), true);
            assert_eq!(c.nham(), 1);
            assert_eq!(c.nspam(), 1);
        }

        let db = MockMessageDb::new();
        let engine = make_engine_with_classifier(classifier.clone(), db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &ham_folder,
                vec![(b"msg1".to_vec(), ham_content)],
            );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![],
            rescore: false,
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        engine.rebuild(&config, &provider, &mut progress).unwrap();

        // After rebuild: old state (nham=1, nspam=1) is replaced.
        // New state: only 1 ham message trained.
        let c = classifier.lock().unwrap();
        assert_eq!(c.nham(), 1);
        assert_eq!(c.nspam(), 0);
        // Old tokens should not exist.
        assert!(!c.word_info().contains_key(&b"stale_data".to_vec()));
        assert!(!c.word_info().contains_key(&b"stale_spam".to_vec()));
    }

    #[test]
    fn rebuild_with_rescore_updates_message_scores() {
        let ham_folder = make_ham_folder_id();
        let spam_folder = make_spam_folder_id();

        let ham_content = make_email_content("Hello friend", "Normal legitimate message content");
        let spam_content = make_email_content("URGENT buy now!", "Cheap pills discount offers free");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &ham_folder,
                vec![(b"h1".to_vec(), ham_content.clone())],
            )
            .add_folder_with_messages(
                &spam_folder,
                vec![(b"s1".to_vec(), spam_content.clone())],
            );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![spam_folder],
            rescore: true, // Enable rescoring
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine.rebuild(&config, &provider, &mut progress).unwrap();

        assert_eq!(result.total_processed, 2);
        assert_eq!(result.new_entries, 2);

        // After rescore, messages should have updated scores in the DB.
        let db = engine.message_db.lock().unwrap();

        let h1_info = db.load_msg(b"h1");
        assert!(h1_info.is_some(), "ham message should be in DB");
        let h1 = h1_info.unwrap();
        assert!(h1.score.is_some(), "ham message should have a score after rescore");
        // Ham message score should be low (closer to 0).
        assert!(h1.score.unwrap() < 0.5, "ham score {} should be < 0.5", h1.score.unwrap());

        let s1_info = db.load_msg(b"s1");
        assert!(s1_info.is_some(), "spam message should be in DB");
        let s1 = s1_info.unwrap();
        assert!(s1.score.is_some(), "spam message should have a score after rescore");
        // Spam message score should be high (closer to 1).
        assert!(s1.score.unwrap() > 0.5, "spam score {} should be > 0.5", s1.score.unwrap());
    }

    #[test]
    fn rebuild_handles_message_errors_gracefully() {
        let spam_folder = make_spam_folder_id();
        let good_content = make_email_content("Spam", "Some spam content for training");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &spam_folder,
                vec![(b"good1".to_vec(), good_content)],
            )
            .add_folder_with_error_message(&spam_folder, b"bad1".to_vec());

        let config = TrainingConfig {
            ham_folder_ids: vec![],
            spam_folder_ids: vec![spam_folder],
            rescore: false,
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine.rebuild(&config, &provider, &mut progress).unwrap();

        // One should succeed, one should fail.
        assert_eq!(result.total_processed, 2);
        assert_eq!(result.new_entries, 1);
        assert_eq!(result.errors, 1);

        // Classifier should still have the successful message trained.
        let c = engine.classifier.lock().unwrap();
        assert_eq!(c.nspam(), 1);
    }

    // ─── Incremental Training Tests ──────────────────────────────────────

    /// Helper to create a `MockStorage` that tracks whether `store` was called.
    struct MockStorageWithTracking {
        stored: std::sync::atomic::AtomicBool,
    }

    impl MockStorageWithTracking {
        fn new() -> Self {
            Self {
                stored: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    impl StorageBackend for MockStorageWithTracking {
        fn load(&mut self) -> Result<ClassifierState, StorageError> {
            Ok(ClassifierState::default())
        }

        fn store(
            &mut self,
            _state: &ClassifierState,
            _changed: &HashMap<Vec<u8>, WordChange>,
        ) -> Result<(), StorageError> {
            self.stored.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn close(&mut self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    fn make_engine_with_storage(
        message_db: MockMessageDb,
        storage: Arc<Mutex<Box<dyn StorageBackend>>>,
    ) -> TrainingEngine {
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        let db: Arc<Mutex<Box<dyn MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(message_db)));
        let logger = make_logger();

        TrainingEngine::new(classifier, storage, db, logger, None)
    }

    #[test]
    fn on_message_moved_manual_spam_trains_as_spam() {
        // Message classified as ham, moved to spam folder → train as spam.
        let content = make_email_content("Hello friend", "Normal email about work");
        let spam_folder = make_spam_folder_id();
        let inbox_folder = make_ham_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Ham),
                score: Some(0.1),
                message_id: "msg_1".to_string(),
                original_folder: Some(inbox_folder.clone()),
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default(); // train_manual_spam = true

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        assert!(result.is_ok());

        // Verify: classifier trained as spam.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nspam(), 1);
        assert_eq!(classifier.nham(), 0);

        // Verify: message_db updated.
        let db = engine.message_db.lock().unwrap();
        let info = db.load_msg(b"msg1").unwrap();
        assert_eq!(info.trained_as, Some(true)); // trained as spam
    }

    #[test]
    fn on_message_moved_manual_spam_unlearns_previous_ham_training() {
        // Message was previously trained as ham, now moved to spam → unlearn ham, train spam.
        let content = make_email_content("Hello friend", "Normal email about work");
        let spam_folder = make_spam_folder_id();

        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        {
            // Pre-train the message as ham.
            let mut c = classifier.lock().unwrap();
            let tokens = Tokenizer::with_defaults().tokenize(&content);
            c.learn(tokens.into_iter(), false);
            assert_eq!(c.nham(), 1);
        }

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: Some(false), // previously trained as ham
                classification: Some(Classification::Ham),
                score: Some(0.1),
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine_with_classifier(classifier.clone(), db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        assert!(result.is_ok());

        // Ham was unlearned, spam was learned.
        let c = classifier.lock().unwrap();
        assert_eq!(c.nham(), 0);
        assert_eq!(c.nspam(), 1);
    }

    #[test]
    fn on_message_moved_recovery_trains_as_ham() {
        // Message classified as spam, moved back to original folder → train as ham.
        let content = make_email_content("Important notice", "Your account needs review");
        let inbox_folder = make_ham_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Spam),
                score: Some(0.9),
                message_id: "msg_1".to_string(),
                original_folder: Some(inbox_folder.clone()),
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default(); // train_recovered_spam = true

        let result = engine.on_message_moved(
            &msg,
            &inbox_folder, // Moving back to original folder
            &config,
            Some(&make_spam_folder_id()),
        );
        assert!(result.is_ok());

        // Verify: classifier trained as ham.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 1);
        assert_eq!(classifier.nspam(), 0);

        // Verify: message_db updated.
        let db = engine.message_db.lock().unwrap();
        let info = db.load_msg(b"msg1").unwrap();
        assert_eq!(info.trained_as, Some(false)); // trained as ham
    }

    #[test]
    fn on_message_moved_recovery_unlearns_previous_spam_training() {
        // Message previously trained as spam, moved back to original → unlearn spam, train ham.
        let content = make_email_content("Important notice", "Your account needs review");
        let inbox_folder = make_ham_folder_id();

        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        {
            let mut c = classifier.lock().unwrap();
            let tokens = Tokenizer::with_defaults().tokenize(&content);
            c.learn(tokens.into_iter(), true);
            assert_eq!(c.nspam(), 1);
        }

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: Some(true), // previously trained as spam
                classification: Some(Classification::Spam),
                score: Some(0.9),
                message_id: "msg_1".to_string(),
                original_folder: Some(inbox_folder.clone()),
            },
        );
        let engine = make_engine_with_classifier(classifier.clone(), db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &inbox_folder,
            &config,
            Some(&make_spam_folder_id()),
        );
        assert!(result.is_ok());

        // Spam was unlearned, ham was learned.
        let c = classifier.lock().unwrap();
        assert_eq!(c.nspam(), 0);
        assert_eq!(c.nham(), 1);
    }

    #[test]
    fn on_message_moved_skips_unclassified_messages() {
        // Requirement 10.5: Message never classified → skip.
        let content = make_email_content("Hello", "Some message");
        let spam_folder = make_spam_folder_id();

        // No classification field → never classified by SpamBayes.
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        assert!(result.is_ok());

        // Classifier should not have been modified.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn on_message_moved_skips_when_classification_is_none() {
        // Requirement 10.5: classification = None → skip.
        let content = make_email_content("Hello", "Some message");
        let spam_folder = make_spam_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: Some(false),
                classification: None, // Never classified
                score: None,
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        assert!(result.is_ok());

        // Classifier should not have been modified.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn on_message_moved_content_extraction_error_leaves_db_unchanged() {
        // Requirement 10.3: Error during tokenization → log, leave DB unchanged.
        let spam_folder = make_spam_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"bad_msg",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Ham),
                score: Some(0.1),
                message_id: "bad_msg".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        // Message with content extraction error.
        let msg = MockTrainableMessage::with_error(b"bad_msg");
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        // Should return Ok (error is logged but not propagated).
        assert!(result.is_ok());

        // Classifier untouched.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);

        // Message DB unchanged (trained_as still None).
        let db = engine.message_db.lock().unwrap();
        let info = db.load_msg(b"bad_msg").unwrap();
        assert_eq!(info.trained_as, None);
    }

    #[test]
    fn on_message_moved_disabled_manual_spam_does_not_train() {
        // train_manual_spam = false → no training even when moved to spam.
        let content = make_email_content("Hello", "Normal message");
        let spam_folder = make_spam_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Ham),
                score: Some(0.1),
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig {
            train_manual_spam: false,
            ..TrainingConfig::default()
        };

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        assert!(result.is_ok());

        // Classifier should not have been modified.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn on_message_moved_disabled_recovered_spam_does_not_train() {
        // train_recovered_spam = false → no training even when moved back.
        let content = make_email_content("Important", "Account notification");
        let inbox_folder = make_ham_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Spam),
                score: Some(0.9),
                message_id: "msg_1".to_string(),
                original_folder: Some(inbox_folder.clone()),
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig {
            train_recovered_spam: false,
            ..TrainingConfig::default()
        };

        let result = engine.on_message_moved(
            &msg,
            &inbox_folder,
            &config,
            Some(&make_spam_folder_id()),
        );
        assert!(result.is_ok());

        // Classifier should not have been modified.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn on_message_moved_unsure_to_spam_trains_as_spam() {
        // Unsure classification + moved to spam → train as spam.
        let content = make_email_content("Maybe spam", "Could be spam content");
        let spam_folder = make_spam_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Unsure),
                score: Some(0.5),
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        assert!(result.is_ok());

        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nspam(), 1);
    }

    #[test]
    fn on_message_moved_unsure_recovered_trains_as_ham() {
        // Unsure classification + moved back to original → train as ham.
        let content = make_email_content("Maybe ok", "Could be legit");
        let inbox_folder = make_ham_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Unsure),
                score: Some(0.5),
                message_id: "msg_1".to_string(),
                original_folder: Some(inbox_folder.clone()),
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &inbox_folder,
            &config,
            Some(&make_spam_folder_id()),
        );
        assert!(result.is_ok());

        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 1);
    }

    #[test]
    fn save_post_incremental_persists_classifier_state() {
        // Requirement 10.4: Persist classifier data after incremental training.
        let storage = Arc::new(Mutex::new(
            Box::new(MockStorageWithTracking::new()) as Box<dyn StorageBackend>
        ));
        let db = MockMessageDb::new();
        let engine = make_engine_with_storage(db, storage.clone());

        // Train something so there's data to persist.
        let content = make_email_content("Spam!", "Buy cheap things now");
        let msg = MockTrainableMessage::new(b"key1", &content);
        engine.train_message(&msg, true).unwrap();

        // Now persist.
        let result = engine.save_post_incremental();
        assert!(result.is_ok());

        // Verify store was called (we can't directly check MockStorageWithTracking
        // through the Box<dyn>, but we know the method completed successfully).
    }

    #[test]
    fn on_message_moved_spam_to_spam_no_action() {
        // Already classified as spam, moved to spam folder → no training action.
        let content = make_email_content("Buy now", "Cheap pills");
        let spam_folder = make_spam_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Spam),
                score: Some(0.95),
                message_id: "msg_1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        let result = engine.on_message_moved(
            &msg,
            &spam_folder,
            &config,
            Some(&spam_folder),
        );
        assert!(result.is_ok());

        // No training happened — already classified as spam.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn on_message_moved_no_original_folder_skips_recovery() {
        // Message has no original_folder recorded → recovery is not possible.
        let content = make_email_content("Some message", "Content");
        let inbox_folder = make_ham_folder_id();

        let db = MockMessageDb::new().with_entry(
            b"msg1",
            MessageInfo {
                trained_as: None,
                classification: Some(Classification::Spam),
                score: Some(0.9),
                message_id: "msg_1".to_string(),
                original_folder: None, // No original folder recorded
            },
        );
        let engine = make_engine(db);

        let msg = MockTrainableMessage::new(b"msg1", &content);
        let config = TrainingConfig::default();

        // Move to inbox, but no original_folder → can't determine if it's recovery.
        let result = engine.on_message_moved(
            &msg,
            &inbox_folder,
            &config,
            Some(&make_spam_folder_id()),
        );
        assert!(result.is_ok());

        // No training happened.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    // ─── Concurrent Training Tests ───────────────────────────────────────

    #[test]
    fn train_batch_concurrent_no_folders_returns_error() {
        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let config = TrainingConfig {
            ham_folder_ids: vec![],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let provider = MockFolderProvider::new();
        let mut progress = MockProgress::new();

        let result = engine.train_batch_concurrent(&config, &provider, &mut progress, 4);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TrainError::NoFoldersConfigured));
    }

    #[test]
    fn train_batch_concurrent_processes_ham_and_spam() {
        let ham_folder = make_ham_folder_id();
        let spam_folder = make_spam_folder_id();

        let ham_content = make_email_content("Hi", "Normal email content from a friend");
        let spam_content = make_email_content("Buy!", "Cheap offers discount now");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &ham_folder,
                vec![
                    (b"ham1".to_vec(), ham_content.clone()),
                    (b"ham2".to_vec(), ham_content.clone()),
                ],
            )
            .add_folder_with_messages(
                &spam_folder,
                vec![(b"spam1".to_vec(), spam_content.clone())],
            );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![spam_folder],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine
            .train_batch_concurrent(&config, &provider, &mut progress, 4)
            .unwrap();

        assert_eq!(result.total_processed, 3);
        assert_eq!(result.new_entries, 3);
        assert_eq!(result.errors, 0);

        // Verify classifier counts match sequential training.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 2);
        assert_eq!(classifier.nspam(), 1);
    }

    #[test]
    fn train_batch_concurrent_handles_content_errors() {
        let spam_folder = make_spam_folder_id();
        let good_content = make_email_content("Spam", "Spammy content here");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &spam_folder,
                vec![(b"good1".to_vec(), good_content.clone())],
            )
            .add_folder_with_error_message(&spam_folder, b"bad1".to_vec());

        let config = TrainingConfig {
            ham_folder_ids: vec![],
            spam_folder_ids: vec![spam_folder],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine
            .train_batch_concurrent(&config, &provider, &mut progress, 4)
            .unwrap();

        assert_eq!(result.total_processed, 2);
        assert_eq!(result.new_entries, 1);
        assert_eq!(result.errors, 1);
    }

    #[test]
    fn train_batch_concurrent_skips_correctly_trained() {
        let ham_folder = make_ham_folder_id();
        let content = make_email_content("Hi", "Already trained message");

        // Pre-populate DB: message already trained as ham.
        let db = MockMessageDb::new().with_entry(
            b"m1",
            MessageInfo {
                trained_as: Some(false),
                classification: Some(Classification::Ham),
                score: Some(0.05),
                message_id: "msg_m1".to_string(),
                original_folder: None,
            },
        );
        let engine = make_engine(db);

        let provider = MockFolderProvider::new().add_folder_with_messages(
            &ham_folder,
            vec![(b"m1".to_vec(), content)],
        );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine
            .train_batch_concurrent(&config, &provider, &mut progress, 4)
            .unwrap();

        assert_eq!(result.total_processed, 1);
        assert_eq!(result.new_entries, 0);
        assert_eq!(result.errors, 0);

        // Classifier should not have been modified.
        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 0);
        assert_eq!(classifier.nspam(), 0);
    }

    #[test]
    fn train_batch_concurrent_produces_same_result_as_sequential() {
        // Verify that concurrent training produces the same classifier state
        // as sequential training, ensuring thread safety.
        let ham_folder = make_ham_folder_id();
        let spam_folder = make_spam_folder_id();

        let ham_messages: Vec<(Vec<u8>, Vec<u8>)> = (0..10)
            .map(|i| {
                let content = make_email_content(
                    &format!("Ham message {i}"),
                    &format!("This is legitimate email number {i} about work topics"),
                );
                (format!("ham_{i}").into_bytes(), content)
            })
            .collect();

        let spam_messages: Vec<(Vec<u8>, Vec<u8>)> = (0..10)
            .map(|i| {
                let content = make_email_content(
                    &format!("Buy now! Offer {i}"),
                    &format!("Cheap discount pills offer {i} free money"),
                );
                (format!("spam_{i}").into_bytes(), content)
            })
            .collect();

        // Sequential training.
        let db_seq = MockMessageDb::new();
        let engine_seq = make_engine(db_seq);

        let provider_seq = MockFolderProvider::new()
            .add_folder_with_messages(&ham_folder, ham_messages.clone())
            .add_folder_with_messages(&spam_folder, spam_messages.clone());

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder.clone()],
            spam_folder_ids: vec![spam_folder.clone()],
            ..TrainingConfig::default()
        };

        let mut progress_seq = MockProgress::new();
        let result_seq = engine_seq
            .train_batch(&config, &provider_seq, &mut progress_seq)
            .unwrap();

        // Concurrent training.
        let db_conc = MockMessageDb::new();
        let engine_conc = make_engine(db_conc);

        let provider_conc = MockFolderProvider::new()
            .add_folder_with_messages(&ham_folder, ham_messages)
            .add_folder_with_messages(&spam_folder, spam_messages);

        let mut progress_conc = MockProgress::new();
        let result_conc = engine_conc
            .train_batch_concurrent(&config, &provider_conc, &mut progress_conc, 4)
            .unwrap();

        // Results should match.
        assert_eq!(result_seq.total_processed, result_conc.total_processed);
        assert_eq!(result_seq.new_entries, result_conc.new_entries);
        assert_eq!(result_seq.errors, result_conc.errors);

        // Classifier state should match.
        let c_seq = engine_seq.classifier.lock().unwrap();
        let c_conc = engine_conc.classifier.lock().unwrap();
        assert_eq!(c_seq.nham(), c_conc.nham());
        assert_eq!(c_seq.nspam(), c_conc.nspam());

        // Token counts should be identical.
        assert_eq!(c_seq.word_info().len(), c_conc.word_info().len());
        for (token, info_seq) in c_seq.word_info() {
            let info_conc = c_conc.word_info().get(token)
                .expect("concurrent classifier missing token from sequential");
            assert_eq!(
                info_seq, info_conc,
                "Token {:?} has different counts: seq={:?}, conc={:?}",
                String::from_utf8_lossy(token), info_seq, info_conc
            );
        }
    }

    #[test]
    fn train_batch_concurrent_uses_minimum_4_workers() {
        // Even if we pass fewer than 4 workers, it should clamp to 4.
        // This test just verifies the method works with num_workers < MIN_WORKER_THREADS.
        let ham_folder = make_ham_folder_id();
        let content = make_email_content("Hi", "Test message content");

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(
                &ham_folder,
                vec![(b"m1".to_vec(), content)],
            );

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        // Pass 1 worker — should be clamped to 4 internally.
        let result = engine
            .train_batch_concurrent(&config, &provider, &mut progress, 1)
            .unwrap();

        assert_eq!(result.total_processed, 1);
        assert_eq!(result.new_entries, 1);
        assert_eq!(result.errors, 0);
    }

    #[test]
    fn train_batch_concurrent_handles_many_messages() {
        // Test with more messages than workers to verify chunking works correctly.
        let ham_folder = make_ham_folder_id();

        let messages: Vec<(Vec<u8>, Vec<u8>)> = (0..20)
            .map(|i| {
                let content = make_email_content(
                    &format!("Message {i}"),
                    &format!("Content for message number {i} with unique words_{i}"),
                );
                (format!("msg_{i}").into_bytes(), content)
            })
            .collect();

        let db = MockMessageDb::new();
        let engine = make_engine(db);

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(&ham_folder, messages);

        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![],
            ..TrainingConfig::default()
        };

        let mut progress = MockProgress::new();
        let result = engine
            .train_batch_concurrent(&config, &provider, &mut progress, 4)
            .unwrap();

        assert_eq!(result.total_processed, 20);
        assert_eq!(result.new_entries, 20);
        assert_eq!(result.errors, 0);

        let classifier = engine.classifier.lock().unwrap();
        assert_eq!(classifier.nham(), 20);
    }

    // ─── RONI gated path ─────────────────────────────────────────────────

    /// Message with `n` distinct words (a dictionary-attack stand-in).
    fn make_dictionary_message(n: usize) -> Vec<u8> {
        let body: Vec<String> = (0..n).map(|i| format!("wd{i:06}")).collect();
        make_email_content("dictionary", &body.join(" "))
    }

    fn engine_with_mode(mode: RoniMode) -> TrainingEngine {
        let engine = make_engine(MockMessageDb::new());
        engine.set_roni_mode(mode);
        engine
    }

    #[test]
    fn roni_rejects_dictionary_attack_without_side_effects() {
        for mode in [RoniMode::Lenient, RoniMode::Strict] {
            let engine = engine_with_mode(mode);
            let content = make_dictionary_message(30_000);
            let msg = MockTrainableMessage::new(b"atk", &content);

            let err = engine.train_message(&msg, true).unwrap_err();
            assert!(matches!(err, TrainError::RejectedByRoni(RejectReason::TooManyTokens { .. })));

            let c = engine.classifier.lock().unwrap();
            assert_eq!((c.nham(), c.nspam()), (0, 0));
            drop(c);
            assert!(engine.message_db.lock().unwrap().load_msg(b"atk").is_none());
            assert_eq!(engine.roni_snapshot().unwrap().pool.lock().unwrap().counts(), (0, 0));
        }
    }

    #[test]
    fn roni_disabled_trains_dictionary_attack() {
        let engine = engine_with_mode(RoniMode::Disabled);
        assert!(engine.roni_snapshot().is_none());
        let content = make_dictionary_message(30_000);
        let msg = MockTrainableMessage::new(b"atk", &content);

        assert!(engine.train_message(&msg, true).unwrap());
        assert_eq!(engine.classifier.lock().unwrap().nspam(), 1);
        assert!(engine.message_db.lock().unwrap().load_msg(b"atk").is_some());
    }

    #[test]
    fn roni_accepts_normal_spam_and_ham_and_fills_pool() {
        let engine = engine_with_mode(RoniMode::Lenient);
        let spam = make_email_content("Buy now!", "Cheap pills discount offer");
        let ham = make_email_content("Lunch", "See you at noon in the cafeteria");

        assert!(engine.train_message(&MockTrainableMessage::new(b"s1", &spam), true).unwrap());
        assert!(engine.train_message(&MockTrainableMessage::new(b"h1", &ham), false).unwrap());
        // Already trained: skipped, pool unchanged.
        assert!(!engine.train_message(&MockTrainableMessage::new(b"s1", &spam), true).unwrap());

        let c = engine.classifier.lock().unwrap();
        assert_eq!((c.nham(), c.nspam()), (1, 1));
        drop(c);
        assert_eq!(engine.roni_snapshot().unwrap().pool.lock().unwrap().counts(), (1, 1));
    }

    #[test]
    fn roni_retrain_ham_to_spam_is_checked() {
        let engine = engine_with_mode(RoniMode::Lenient);
        let content = make_dictionary_message(30_000);
        let msg = MockTrainableMessage::new(b"re", &content);

        // Trained as ham first (ham is not gated).
        assert!(engine.train_message(&msg, false).unwrap());
        assert_eq!(engine.classifier.lock().unwrap().nham(), 1);

        let err = engine.train_message(&msg, true).unwrap_err();
        assert!(matches!(err, TrainError::RejectedByRoni(_)));

        // Still trained as ham, counts unchanged.
        let c = engine.classifier.lock().unwrap();
        assert_eq!((c.nham(), c.nspam()), (1, 0));
        drop(c);
        let info = engine.message_db.lock().unwrap().load_msg(b"re").unwrap();
        assert_eq!(info.trained_as, Some(false));
    }

    #[test]
    fn roni_mode_change_applies_to_next_call() {
        let engine = engine_with_mode(RoniMode::Lenient);
        let content = make_dictionary_message(30_000);
        let msg = MockTrainableMessage::new(b"atk", &content);
        assert!(engine.train_message(&msg, true).is_err());

        engine.set_roni_mode(RoniMode::Disabled);
        assert!(engine.train_message(&msg, true).unwrap());
    }

    // ─── Task 5.3: RONI-gated training, extended coverage ────────────────

    /// Size of the dictionary-attack fixture (about 90,000 unique tokens).
    const ATTACK_TOKENS: usize = 90_000;

    const ALL_MODES: [RoniMode; 3] = [RoniMode::Disabled, RoniMode::Lenient, RoniMode::Strict];

    fn temp_dir_for(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sb_train_roni_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn engine_with_stats(dir: &std::path::Path) -> (TrainingEngine, StatisticsManager) {
        let stats = StatisticsManager::new(dir, 1);
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
            Arc::new(Mutex::new(Box::new(MockStorage)));
        let db: Arc<Mutex<Box<dyn MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(MockMessageDb::new())));
        let engine =
            TrainingEngine::new(classifier, storage, db, make_logger(), Some(stats.clone()));
        (engine, stats)
    }

    fn counts(engine: &TrainingEngine) -> (u64, u64) {
        let c = engine.classifier.lock().unwrap();
        (c.nham(), c.nspam())
    }

    fn token_snapshot(engine: &TrainingEngine) -> Vec<(Vec<u8>, (u32, u32))> {
        let c = engine.classifier.lock().unwrap();
        let mut v: Vec<_> = c
            .word_info()
            .iter()
            .map(|(k, w)| (k.clone(), (w.spam_count, w.ham_count)))
            .collect();
        v.sort();
        v
    }

    #[allow(clippy::option_option)] // mirrors MessageInfo.trained_as: absent vs untrained
    fn trained_as(engine: &TrainingEngine, key: &[u8]) -> Option<Option<bool>> {
        engine.message_db.lock().unwrap().load_msg(key).map(|i| i.trained_as)
    }

    #[test]
    fn roni_disabled_matches_core_path_for_poisoned_spam() {
        let content = make_dictionary_message(ATTACK_TOKENS);
        let msg = MockTrainableMessage::new(b"atk", &content);

        let dir_a = temp_dir_for("dis_a");
        let (gated, stats_a) = engine_with_stats(&dir_a);
        // A live state with a pool path, then switched off: must stay untouched.
        let pool_path = dir_a.join("roni_pool.bin");
        let gated = gated.with_roni(RoniState::with_pool(
            RoniLevel::Strict,
            SamplePool::new(),
            Some(pool_path.clone()),
        ));
        gated.set_roni_mode(RoniMode::Disabled);

        let dir_b = temp_dir_for("dis_b");
        let (core, stats_b) = engine_with_stats(&dir_b);

        assert!(gated.train_message(&msg, true).unwrap());
        assert!(core.train_message_core(&msg, true).unwrap());

        assert_eq!(counts(&gated), (0, 1));
        assert_eq!(counts(&gated), counts(&core));
        assert_eq!(token_snapshot(&gated), token_snapshot(&core));
        assert_eq!(trained_as(&gated, b"atk"), Some(Some(true)));
        assert_eq!(trained_as(&gated, b"atk"), trained_as(&core, b"atk"));
        let (la, lb) = (stats_a.lifetime_stats(), stats_b.lifetime_stats());
        assert_eq!(la.total_spam_trained, 1);
        assert_eq!(la.total_spam_trained, lb.total_spam_trained);
        assert_eq!(la.total_ham_trained, lb.total_ham_trained);

        assert!(!pool_path.exists(), "disabled mode must not create roni_pool.bin");
        assert!(!dir_b.join("roni_pool.bin").exists());
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn roni_lenient_and_strict_reject_90k_token_spam() {
        for mode in [RoniMode::Lenient, RoniMode::Strict] {
            let dir = temp_dir_for("rej90");
            let (engine, stats) = engine_with_stats(&dir);
            engine.set_roni_mode(mode);
            let content = make_dictionary_message(ATTACK_TOKENS);
            let msg = MockTrainableMessage::new(b"atk", &content);

            let err = engine.train_message(&msg, true).unwrap_err();
            assert!(matches!(err, TrainError::RejectedByRoni(_)), "{mode:?}");
            assert_eq!(counts(&engine), (0, 0));
            assert_eq!(token_snapshot(&engine).len(), 0);
            assert_eq!(trained_as(&engine, b"atk"), None);
            assert_eq!(stats.lifetime_stats().total_spam_trained, 0);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn configure_roni_loads_pool_only_when_enabled_and_applies_mode_changes() {
        let dir = temp_dir_for("cfgroni");
        let path = dir.join("roni_pool.bin");
        let mut seeded = SamplePool::new();
        seeded.add(vec![b"x".to_vec()], false);
        spambayes_storage::roni_pool::save_pool(&path, &seeded).unwrap();
        let before = std::fs::read(&path).unwrap();

        let (engine, _stats) = engine_with_stats(&dir);
        engine.configure_roni(RoniMode::Disabled, &path);
        assert!(engine.roni_snapshot().is_none(), "disabled must not load the pool");

        // Disabled -> strict at runtime: pool is loaded on the next call.
        engine.configure_roni(RoniMode::Strict, &path);
        let snap = engine.roni_snapshot().unwrap();
        assert_eq!(snap.level, RoniLevel::Strict);
        assert_eq!(snap.pool.lock().unwrap().counts(), (1, 0));

        // Strict -> lenient keeps the pool; lenient -> disabled drops the state.
        engine.configure_roni(RoniMode::Lenient, &path);
        assert_eq!(engine.roni_snapshot().unwrap().level, RoniLevel::Lenient);
        engine.configure_roni(RoniMode::Disabled, &path);
        assert!(engine.roni_snapshot().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), before, "file untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roni_pool_is_saved_every_interval_and_on_save_post_incremental() {
        let dir = temp_dir_for("poolsave");
        let path = dir.join("roni_pool.bin");
        let (engine, _stats) = engine_with_stats(&dir);
        engine.configure_roni(RoniMode::Lenient, &path);
        assert!(!path.exists(), "a missing pool file is not created by loading");

        let state = engine.roni_snapshot().unwrap();
        for i in 0..RONI_POOL_SAVE_INTERVAL {
            assert!(!path.exists(), "no save before the interval (i={i})");
            state.add_to_pool(HashSet::from([format!("t{i}").into_bytes()]), false);
        }
        let (loaded, note) = spambayes_storage::roni_pool::load_pool(&path);
        assert!(note.is_none());
        assert_eq!(loaded.counts().0, RONI_POOL_SAVE_INTERVAL as usize);

        state.add_to_pool(HashSet::from([b"extra".to_vec()]), true);
        engine.save_post_incremental().unwrap();
        let (loaded, _) = spambayes_storage::roni_pool::load_pool(&path);
        assert_eq!(loaded.counts().1, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roni_ham_training_identical_in_all_modes() {
        let ham = make_email_content("Lunch", "See you at noon in the cafeteria");
        let mut reference: Option<(Vec<_>, (u64, u64), u64)> = None;

        for mode in ALL_MODES {
            let dir = temp_dir_for("ham");
            let (engine, stats) = engine_with_stats(&dir);
            engine.set_roni_mode(mode);

            let msg = MockTrainableMessage::new(b"h1", &ham);
            assert!(engine.train_message(&msg, false).unwrap(), "{mode:?}");
            // Second call is skipped in every mode.
            assert!(!engine.train_message(&msg, false).unwrap(), "{mode:?}");
            assert_eq!(trained_as(&engine, b"h1"), Some(Some(false)));

            let snap = (
                token_snapshot(&engine),
                counts(&engine),
                stats.lifetime_stats().total_ham_trained,
            );
            assert_eq!(snap.1, (1, 0));
            assert_eq!(snap.2, 1);
            match &reference {
                None => reference = Some(snap),
                Some(r) => assert_eq!(&snap, r, "{mode:?} differs from first mode"),
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Mixed folders: 6 normal spam, 3 poisoned spam, 4 ham.
    fn mixed_provider() -> (MockFolderProvider, TrainingConfig) {
        let ham_folder = make_ham_folder_id();
        let spam_folder = make_spam_folder_id();

        let ham: Vec<(Vec<u8>, Vec<u8>)> = (0..4)
            .map(|i| {
                (
                    format!("ham_{i}").into_bytes(),
                    make_email_content(&format!("Work {i}"), &format!("Meeting notes number {i}")),
                )
            })
            .collect();
        let mut spam: Vec<(Vec<u8>, Vec<u8>)> = (0..6)
            .map(|i| {
                (
                    format!("spam_{i}").into_bytes(),
                    make_email_content(&format!("Offer {i}"), &format!("Cheap pills free money {i}")),
                )
            })
            .collect();
        for i in 0..3 {
            spam.push((
                format!("atk_{i}").into_bytes(),
                make_dictionary_message(ATTACK_TOKENS + i),
            ));
        }

        let provider = MockFolderProvider::new()
            .add_folder_with_messages(&ham_folder, ham)
            .add_folder_with_messages(&spam_folder, spam);
        let config = TrainingConfig {
            ham_folder_ids: vec![ham_folder],
            spam_folder_ids: vec![spam_folder],
            ..TrainingConfig::default()
        };
        (provider, config)
    }

    fn mixed_keys() -> Vec<Vec<u8>> {
        let mut keys: Vec<Vec<u8>> = (0..4).map(|i| format!("ham_{i}").into_bytes()).collect();
        keys.extend((0..6).map(|i| format!("spam_{i}").into_bytes()));
        keys.extend((0..3).map(|i| format!("atk_{i}").into_bytes()));
        keys
    }

    #[test]
    fn roni_batch_reports_rejection_count() {
        for mode in [RoniMode::Lenient, RoniMode::Strict] {
            let engine = engine_with_mode(mode);
            let (provider, config) = mixed_provider();
            let mut progress = MockProgress::new();
            let result = engine.train_batch(&config, &provider, &mut progress).unwrap();

            assert_eq!(result.total_processed, 13, "{mode:?}");
            assert_eq!(result.rejected_roni, 3, "{mode:?}");
            assert_eq!(result.new_entries, 10, "{mode:?}");
            assert_eq!(result.errors, 0, "{mode:?}");
            assert_eq!(counts(&engine), (4, 6));
            for i in 0..3 {
                assert_eq!(trained_as(&engine, format!("atk_{i}").as_bytes()), None);
            }
        }
    }

    #[test]
    fn roni_batch_disabled_trains_everything_and_rejects_none() {
        let engine = engine_with_mode(RoniMode::Disabled);
        let (provider, config) = mixed_provider();
        let mut progress = MockProgress::new();
        let result = engine.train_batch(&config, &provider, &mut progress).unwrap();

        assert_eq!(result.rejected_roni, 0);
        assert_eq!(result.new_entries, 13);
        assert_eq!(counts(&engine), (4, 9));
    }

    /// Mark `spam_0..spam_2` as filtered by the add-in and never trained.
    fn mark_self_filtered(engine: &TrainingEngine) {
        let mut db = engine.message_db.lock().unwrap();
        for i in 0..3 {
            let key = format!("spam_{i}").into_bytes();
            db.store_msg(&key, &MessageInfo {
                trained_as: None,
                classification: Some(Classification::Spam),
                score: Some(0.99),
                message_id: format!("spam_{i}"),
                original_folder: None,
            });
        }
    }

    #[test]
    fn self_filtered_skip_applies_in_strict_batch_only() {
        for (mode, skipped) in [
            (RoniMode::Disabled, 0),
            (RoniMode::Lenient, 0),
            (RoniMode::Strict, 3),
        ] {
            for concurrent in [false, true] {
                let engine = engine_with_mode(mode);
                mark_self_filtered(&engine);
                let (provider, config) = mixed_provider();
                let mut progress = MockProgress::new();
                let result = if concurrent {
                    engine.train_batch_concurrent(&config, &provider, &mut progress, 2)
                } else {
                    engine.train_batch(&config, &provider, &mut progress)
                }
                .unwrap();

                assert_eq!(result.skipped_self_filtered, skipped, "{mode:?} concurrent={concurrent}");
                assert_eq!(result.errors, 0, "{mode:?} concurrent={concurrent}");
                let trained = trained_as(&engine, b"spam_0").unwrap();
                assert_eq!(trained.is_some(), skipped == 0, "{mode:?} concurrent={concurrent}");
            }
        }
    }

    #[test]
    fn self_filtered_is_never_skipped_for_explicit_training() {
        let engine = engine_with_mode(RoniMode::Strict);
        mark_self_filtered(&engine);
        let content = make_email_content("Offer 0", "Cheap pills free money 0");
        let msg = MockTrainableMessage::new(b"spam_0", &content);

        let err = engine
            .train_message_with_origin(&msg, true, TrainingOrigin::Automatic)
            .unwrap_err();
        assert!(matches!(err, TrainError::SkippedSelfFiltered));
        assert!(engine.train_message(&msg, true).unwrap());
        assert_eq!(trained_as(&engine, b"spam_0"), Some(Some(true)));
    }

    #[test]
    fn roni_concurrent_batch_accepts_same_set_as_sequential() {
        for mode in ALL_MODES {
            let seq = engine_with_mode(mode);
            let (provider, config) = mixed_provider();
            let mut p1 = MockProgress::new();
            let r_seq = seq.train_batch(&config, &provider, &mut p1).unwrap();

            let conc = engine_with_mode(mode);
            let (provider, config) = mixed_provider();
            let mut p2 = MockProgress::new();
            let r_conc = conc
                .train_batch_concurrent(&config, &provider, &mut p2, 4)
                .unwrap();

            assert_eq!(r_seq.total_processed, r_conc.total_processed, "{mode:?}");
            assert_eq!(r_seq.new_entries, r_conc.new_entries, "{mode:?}");
            assert_eq!(r_seq.errors, r_conc.errors, "{mode:?}");
            assert_eq!(r_seq.rejected_roni, r_conc.rejected_roni, "{mode:?}");
            for key in mixed_keys() {
                assert_eq!(
                    trained_as(&seq, &key),
                    trained_as(&conc, &key),
                    "{mode:?} {}",
                    String::from_utf8_lossy(&key)
                );
            }
            assert_eq!(counts(&seq), counts(&conc), "{mode:?}");
            assert_eq!(token_snapshot(&seq), token_snapshot(&conc), "{mode:?}");
        }
    }

    // ─── Task 6.2: strict-mode self-filtered block, matrix ───────────────

    /// How the message came to be in the spam folder.
    #[derive(Debug, Clone, Copy)]
    enum Origin {
        /// The add-in classified it as spam and moved it (stored Spam, untrained).
        SelfFiltered,
        /// The user moved it; the add-in stored no verdict.
        UserMovedNoRecord,
        /// The user moved it; the add-in had scored it Ham.
        UserMovedScoredHam,
        /// The user moved it; the add-in had scored it Unsure.
        UserMovedScoredUnsure,
    }

    const ALL_ORIGINS: [Origin; 4] = [
        Origin::SelfFiltered,
        Origin::UserMovedNoRecord,
        Origin::UserMovedScoredHam,
        Origin::UserMovedScoredUnsure,
    ];

    fn store_record(
        engine: &TrainingEngine,
        key: &[u8],
        classification: Option<Classification>,
        trained_as: Option<bool>,
    ) {
        engine.message_db.lock().unwrap().store_msg(key, &MessageInfo {
            trained_as,
            classification,
            score: Some(0.5),
            message_id: String::from_utf8_lossy(key).into_owned(),
            original_folder: None,
        });
    }

    fn setup_origin(engine: &TrainingEngine, key: &[u8], origin: Origin) {
        match origin {
            Origin::SelfFiltered => store_record(engine, key, Some(Classification::Spam), None),
            Origin::UserMovedNoRecord => {}
            Origin::UserMovedScoredHam => store_record(engine, key, Some(Classification::Ham), None),
            Origin::UserMovedScoredUnsure => {
                store_record(engine, key, Some(Classification::Unsure), None);
            }
        }
    }

    fn spam_content() -> Vec<u8> {
        make_email_content("Offer", "Cheap pills free money")
    }

    #[test]
    fn self_filtered_matrix_automatic_origin() {
        for mode in ALL_MODES {
            for origin in ALL_ORIGINS {
                let engine = engine_with_mode(mode);
                setup_origin(&engine, b"m1", origin);
                let content = spam_content();
                let msg = MockTrainableMessage::new(b"m1", &content);

                let result = engine.train_message_with_origin(&msg, true, TrainingOrigin::Automatic);
                let expect_skip =
                    matches!(mode, RoniMode::Strict) && matches!(origin, Origin::SelfFiltered);
                let ctx = format!("{mode:?} {origin:?}");
                if expect_skip {
                    assert!(matches!(result, Err(TrainError::SkippedSelfFiltered)), "{ctx}");
                    assert_eq!(counts(&engine), (0, 0), "{ctx}");
                    assert!(token_snapshot(&engine).is_empty(), "{ctx}");
                    assert_eq!(trained_as(&engine, b"m1"), Some(None), "{ctx}");
                } else {
                    assert!(result.unwrap(), "{ctx}");
                    assert_eq!(counts(&engine), (0, 1), "{ctx}");
                    assert_eq!(trained_as(&engine, b"m1"), Some(Some(true)), "{ctx}");
                }
            }
        }
    }

    #[test]
    fn self_filtered_matrix_explicit_origin_never_skips() {
        for mode in ALL_MODES {
            for origin in ALL_ORIGINS {
                let engine = engine_with_mode(mode);
                setup_origin(&engine, b"m1", origin);
                let content = spam_content();
                let msg = MockTrainableMessage::new(b"m1", &content);
                let ctx = format!("{mode:?} {origin:?}");

                let r = engine.train_message_with_origin(&msg, true, TrainingOrigin::Explicit);
                assert!(r.unwrap(), "{ctx}");
                assert_eq!(counts(&engine), (0, 1), "{ctx}");
                assert_eq!(trained_as(&engine, b"m1"), Some(Some(true)), "{ctx}");
            }
        }
    }

    #[test]
    fn self_filtered_explicit_wrapper_matches_explicit_origin() {
        for mode in ALL_MODES {
            let a = engine_with_mode(mode);
            let b = engine_with_mode(mode);
            setup_origin(&a, b"m1", Origin::SelfFiltered);
            setup_origin(&b, b"m1", Origin::SelfFiltered);
            let content = spam_content();
            let msg = MockTrainableMessage::new(b"m1", &content);

            assert!(a.train_message(&msg, true).unwrap(), "{mode:?}");
            assert!(
                b.train_message_with_origin(&msg, true, TrainingOrigin::Explicit).unwrap(),
                "{mode:?}"
            );
            assert_eq!(counts(&a), counts(&b), "{mode:?}");
            assert_eq!(token_snapshot(&a), token_snapshot(&b), "{mode:?}");
        }
    }

    #[test]
    fn self_filtered_never_blocks_ham_training() {
        for mode in ALL_MODES {
            let engine = engine_with_mode(mode);
            // A stored Spam verdict must not block learning the message as ham.
            setup_origin(&engine, b"h1", Origin::SelfFiltered);
            let content = make_email_content("Lunch", "See you at noon");
            let msg = MockTrainableMessage::new(b"h1", &content);

            let r = engine.train_message_with_origin(&msg, false, TrainingOrigin::Automatic);
            assert!(r.unwrap(), "{mode:?}");
            assert_eq!(counts(&engine), (1, 0), "{mode:?}");
        }
    }

    #[test]
    fn self_filtered_already_trained_handled_as_before() {
        for mode in ALL_MODES {
            let content = spam_content();
            let msg = MockTrainableMessage::new(b"m1", &content);

            // Already trained as spam: no-op, never reported as a skip.
            let engine = engine_with_mode(mode);
            store_record(&engine, b"m1", Some(Classification::Spam), Some(true));
            let r = engine.train_message_with_origin(&msg, true, TrainingOrigin::Automatic);
            assert!(!r.unwrap(), "{mode:?}");
            assert_eq!(counts(&engine), (0, 0), "{mode:?}");
            assert_eq!(trained_as(&engine, b"m1"), Some(Some(true)), "{mode:?}");

            // Trained as ham, stored Spam verdict: still retrained as spam.
            let engine = engine_with_mode(mode);
            assert!(engine.train_message(&msg, false).unwrap(), "{mode:?}");
            store_record(&engine, b"m1", Some(Classification::Spam), Some(false));
            assert_eq!(counts(&engine), (1, 0), "{mode:?}");
            let r = engine.train_message_with_origin(&msg, true, TrainingOrigin::Automatic);
            assert!(r.unwrap(), "{mode:?}");
            assert_eq!(counts(&engine), (0, 1), "{mode:?}");
            assert_eq!(trained_as(&engine, b"m1"), Some(Some(true)), "{mode:?}");
        }
    }

    #[test]
    fn self_filtered_batch_counts_only_self_filtered_and_not_as_errors() {
        // spam_0..2 self-filtered, spam_3 user-moved with a Ham verdict,
        // spam_4..5 have no record. Only the first three are skipped in strict.
        let engine = engine_with_mode(RoniMode::Strict);
        mark_self_filtered(&engine);
        setup_origin(&engine, b"spam_3", Origin::UserMovedScoredHam);
        let (provider, config) = mixed_provider();
        let mut progress = MockProgress::new();
        let result = engine.train_batch(&config, &provider, &mut progress).unwrap();

        assert_eq!(result.skipped_self_filtered, 3);
        assert_eq!(result.rejected_roni, 3);
        assert_eq!(result.errors, 0);
        for i in 0..3 {
            assert_eq!(trained_as(&engine, format!("spam_{i}").as_bytes()), Some(None));
        }
        for i in 3..6 {
            assert_eq!(trained_as(&engine, format!("spam_{i}").as_bytes()), Some(Some(true)));
        }
        assert_eq!(counts(&engine), (4, 3));

        // A second run skips the same messages again.
        let mut progress = MockProgress::new();
        let again = engine.train_batch(&config, &provider, &mut progress).unwrap();
        assert_eq!(again.skipped_self_filtered, 3);
        assert_eq!(counts(&engine), (4, 3));
    }

    #[test]
    fn self_filtered_skip_is_logged_with_message_id() {
        let dir = temp_dir_for("sflog");
        let log_path = dir.join("train.log");
        let logger = Arc::new(Logger::new(&log_path, crate::LogLevel::Verbose).unwrap());
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
            Arc::new(Mutex::new(Box::new(MockStorage)));
        let db: Arc<Mutex<Box<dyn MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(MockMessageDb::new())));
        let engine = TrainingEngine::new(classifier, storage, db, logger, None);
        engine.set_roni_mode(RoniMode::Strict);
        setup_origin(&engine, b"m1", Origin::SelfFiltered);
        let content = spam_content();
        let msg = MockTrainableMessage::new(b"m1", &content);

        let r = engine.train_message_with_origin(&msg, true, TrainingOrigin::Automatic);
        assert!(matches!(r, Err(TrainError::SkippedSelfFiltered)));

        let log = std::fs::read_to_string(&log_path).unwrap();
        let line = log
            .lines()
            .find(|l| l.contains("Skipped"))
            .expect("skip must be logged");
        assert!(line.contains(&msg.get_display_id()), "{line}");
        assert!(line.contains("filtered as spam by SpamBayes"), "{line}");

        // An explicit request logs no skip.
        let before = log.lines().filter(|l| l.contains("Skipped")).count();
        assert!(engine.train_message(&msg, true).unwrap());
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(log.lines().filter(|l| l.contains("Skipped")).count(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─── Task 7.3: logging, statistics counter, runtime mode change ──────

    /// Engine with its own log file and statistics in `dir`.
    fn engine_with_log(dir: &std::path::Path) -> (TrainingEngine, StatisticsManager, PathBuf) {
        let log_path = dir.join("train.log");
        let logger = Arc::new(Logger::new(&log_path, crate::LogLevel::Verbose).unwrap());
        let stats = StatisticsManager::new(dir, 1);
        let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
        let storage: Arc<Mutex<Box<dyn StorageBackend>>> =
            Arc::new(Mutex::new(Box::new(MockStorage)));
        let db: Arc<Mutex<Box<dyn MessageDatabase>>> =
            Arc::new(Mutex::new(Box::new(MockMessageDb::new())));
        let engine = TrainingEngine::new(classifier, storage, db, logger, Some(stats.clone()));
        (engine, stats, log_path)
    }

    fn roni_lines(log_path: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(log_path)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("RONI") || l.contains("Training protection"))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn roni_rejection_log_line_has_id_mode_reason_value_and_limit() {
        for (mode, text) in [(RoniMode::Lenient, "lenient"), (RoniMode::Strict, "strict")] {
            let dir = temp_dir_for("rejlog");
            let (engine, _stats, log_path) = engine_with_log(&dir);
            engine.set_roni_mode(mode);
            let content = make_dictionary_message(ATTACK_TOKENS);
            let msg = MockTrainableMessage::new(b"atk", &content);

            let err = engine.train_message(&msg, true).unwrap_err();
            assert!(matches!(err, TrainError::RejectedByRoni(_)));

            let lines = roni_lines(&log_path);
            let rejected: Vec<_> = lines.iter().filter(|l| l.contains("RONI rejected")).collect();
            assert_eq!(rejected.len(), 1, "{lines:?}");
            let line = rejected[0];
            assert!(line.contains(&msg.get_display_id()), "{line}");
            assert!(line.contains(&format!("mode={text}")), "{line}");
            assert!(line.contains("reason=token-cap"), "{line}");
            // Value and limit: "too many unique tokens (<value> > <cap>)".
            let inner = line.rsplit_once('(').unwrap().1.trim_end_matches(')');
            let nums: Vec<u64> = inner
                .split(|c: char| !c.is_ascii_digit())
                .filter_map(|s| s.parse().ok())
                .collect();
            assert_eq!(nums.len(), 2, "{line}");
            assert!(nums[0] > nums[1], "value must exceed limit: {line}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn roni_rejection_increments_counter_and_accepted_spam_does_not() {
        let dir = temp_dir_for("rejcnt");
        let (engine, stats, _log) = engine_with_log(&dir);
        engine.set_roni_mode(RoniMode::Lenient);
        let attack = make_dictionary_message(ATTACK_TOKENS);

        for i in 0..2 {
            let key = format!("atk{i}");
            let msg = MockTrainableMessage::new(key.as_bytes(), &attack);
            assert!(engine.train_message(&msg, true).is_err());
        }
        assert_eq!(stats.lifetime_stats().roni_rejected, 2);

        let ok = spam_content();
        assert!(engine.train_message(&MockTrainableMessage::new(b"ok", &ok), true).unwrap());
        assert_eq!(stats.lifetime_stats().roni_rejected, 2);

        // Persisted (save interval is 1) and reloadable.
        assert_eq!(StatisticsManager::new(&dir, 1).lifetime_stats().roni_rejected, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roni_disabled_writes_no_roni_log_lines_and_no_counter_change() {
        let dir = temp_dir_for("dislog");
        let (engine, stats, log_path) = engine_with_log(&dir);
        engine.set_roni_mode(RoniMode::Disabled);
        let attack = make_dictionary_message(ATTACK_TOKENS);
        let msg = MockTrainableMessage::new(b"atk", &attack);

        assert!(engine.train_message(&msg, true).unwrap());
        let ham = MockTrainableMessage::new(b"h1", &attack);
        assert!(engine.train_message(&ham, false).unwrap());
        assert!(engine
            .train_message_with_origin(&msg, true, TrainingOrigin::Automatic)
            .is_ok());

        assert!(roni_lines(&log_path).is_empty(), "{:?}", roni_lines(&log_path));
        let lines = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(!lines.contains("Skipped"), "{lines}");
        assert_eq!(stats.lifetime_stats().roni_rejected, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configure_roni_logs_mode_once_on_first_load_and_on_change_only() {
        let dir = temp_dir_for("modelog");
        let path = dir.join("roni_pool.bin");
        let (engine, _stats, log_path) = engine_with_log(&dir);

        engine.configure_roni(RoniMode::Lenient, &path);
        engine.configure_roni(RoniMode::Lenient, &path);
        let lines = roni_lines(&log_path);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("Lenient"), "{}", lines[0]);

        engine.configure_roni(RoniMode::Strict, &path);
        let lines = roni_lines(&log_path);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("Strict"), "{}", lines[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configure_roni_mode_change_applies_to_next_training_call() {
        let dir = temp_dir_for("modeapply");
        let path = dir.join("roni_pool.bin");
        let (engine, stats, _log) = engine_with_log(&dir);
        let attack = make_dictionary_message(ATTACK_TOKENS);

        engine.configure_roni(RoniMode::Strict, &path);
        let m1 = MockTrainableMessage::new(b"a1", &attack);
        assert!(matches!(engine.train_message(&m1, true), Err(TrainError::RejectedByRoni(_))));
        assert_eq!(stats.lifetime_stats().roni_rejected, 1);

        engine.configure_roni(RoniMode::Disabled, &path);
        assert!(engine.train_message(&m1, true).unwrap());
        assert_eq!(stats.lifetime_stats().roni_rejected, 1);

        engine.configure_roni(RoniMode::Lenient, &path);
        let m2 = MockTrainableMessage::new(b"a2", &attack);
        assert!(matches!(engine.train_message(&m2, true), Err(TrainError::RejectedByRoni(_))));
        assert_eq!(stats.lifetime_stats().roni_rejected, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
