//! File-based handoff of batch training from the Manager to the add-in.
//!
//! The Manager (`spambayes_manager.exe`) is always 64-bit. With 32-bit
//! Outlook it cannot log on to MAPI, so it cannot read messages to train on.
//! Training inside the add-in also keeps Outlook's live classifier current
//! instead of leaving it stale while the Manager writes `spambayes.db`.
//!
//! Protocol (all files in the SpamBayes data directory):
//! 1. Manager writes `train_request.json` (atomically, via rename).
//! 2. The add-in's 1-second manager-watch timer calls [`take_request`] and
//!    [`start_job`], which trains on a background thread inside Outlook.
//! 3. The add-in writes progress and the final result to `train_status.json`.
//! 4. To stop, the Manager creates `train_cancel`; the add-in checks it
//!    between messages.
//!
//! The add-in passes [`TRAIN_VIA_ADDIN_ARG`] when it launches the Manager.
//! Without it (Manager started on its own) the Manager trains in-process.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spambayes_config::{EntryId, FolderId, StoreId};

use crate::logger::Logger;
use crate::training_bridge::TrainingExecutorBridge;

/// Manager command-line flag: send training requests to the add-in.
pub const TRAIN_VIA_ADDIN_ARG: &str = "--train-via-addin";
/// Request file written by the Manager.
pub const REQUEST_FILE: &str = "train_request.json";
/// Status file written by the add-in.
pub const STATUS_FILE: &str = "train_status.json";
/// Cancel marker created by the Manager.
pub const CANCEL_FILE: &str = "train_cancel";

/// Training is in progress.
pub const STATE_RUNNING: &str = "running";
/// Training finished; counts are valid.
pub const STATE_DONE: &str = "done";
/// Training failed; `message` holds the reason.
pub const STATE_ERROR: &str = "error";

/// Hex-encoded folder identity, as stored in the config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderRef {
    pub store_id: String,
    pub entry_id: String,
}

impl From<&FolderId> for FolderRef {
    fn from(f: &FolderId) -> Self {
        Self {
            store_id: f.store_id.0.clone(),
            entry_id: f.entry_id.0.clone(),
        }
    }
}

impl FolderRef {
    fn to_folder_id(&self) -> FolderId {
        FolderId::new(
            StoreId::new(self.store_id.clone()),
            EntryId::new(self.entry_id.clone()),
        )
    }
}

/// A training request from the Manager.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainRequest {
    /// Unique per request; echoed in every status update.
    pub id: String,
    pub ham: Vec<FolderRef>,
    pub spam: Vec<FolderRef>,
    pub rescore: bool,
    pub rebuild: bool,
}

/// Progress or result written by the add-in.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrainStatus {
    pub id: String,
    /// One of [`STATE_RUNNING`], [`STATE_DONE`], [`STATE_ERROR`].
    pub state: String,
    pub folder: String,
    pub current: u32,
    pub total: u32,
    pub total_processed: u32,
    pub new_entries: u32,
    pub errors: u32,
    #[serde(default)]
    pub rejected_roni: u32,
    #[serde(default)]
    pub skipped_self_filtered: u32,
    pub message: String,
}

/// Write JSON via a temp file and rename so readers never see a partial file.
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

// ─── Add-in side ─────────────────────────────────────────────────────────────

/// Set while a training job is running in this process.
static JOB_RUNNING: AtomicBool = AtomicBool::new(false);

/// Read and remove a pending request, if any. Unreadable files are removed.
#[must_use]
pub fn take_request(data_dir: &Path) -> Option<TrainRequest> {
    let path = data_dir.join(REQUEST_FILE);
    if !path.is_file() {
        return None;
    }
    let req = read_json::<TrainRequest>(&path);
    let _ = std::fs::remove_file(&path);
    req
}

/// Write an error status for `id` (used when a job cannot start).
pub fn write_error(data_dir: &Path, id: &str, message: &str) {
    let status = TrainStatus {
        id: id.to_string(),
        state: STATE_ERROR.to_string(),
        message: message.to_string(),
        ..TrainStatus::default()
    };
    let _ = write_json_atomic(&data_dir.join(STATUS_FILE), &status);
}

/// Start a training job on a background thread. Returns `false` (and writes
/// an error status) if a job is already running.
pub fn start_job(
    data_dir: PathBuf,
    req: TrainRequest,
    bridge: TrainingExecutorBridge,
    logger: Arc<Logger>,
) -> bool {
    if JOB_RUNNING.swap(true, Ordering::SeqCst) {
        write_error(&data_dir, &req.id, "Training is already running in Outlook.");
        return false;
    }
    let _ = std::fs::remove_file(data_dir.join(CANCEL_FILE));

    std::thread::spawn(move || {
        let status_path = data_dir.join(STATUS_FILE);
        let cancel_path = data_dir.join(CANCEL_FILE);
        logger.info(
            "training_ipc",
            &format!(
                "Training request {}: {} ham folder(s), {} spam folder(s), rescore={}, rebuild={}",
                req.id,
                req.ham.len(),
                req.spam.len(),
                req.rescore,
                req.rebuild
            ),
        );
        let _ = write_json_atomic(
            &status_path,
            &TrainStatus {
                id: req.id.clone(),
                state: STATE_RUNNING.to_string(),
                folder: "Starting...".to_string(),
                ..TrainStatus::default()
            },
        );

        let cancelled = Arc::new(AtomicBool::new(false));
        let progress_cancelled = Arc::clone(&cancelled);
        let progress_id = req.id.clone();
        let progress_path = status_path.clone();
        // Throttle status writes; every message would be a file write.
        let last_write: Mutex<Option<Instant>> = Mutex::new(None);
        let progress: Box<dyn Fn(&str, u32, u32) + Send> =
            Box::new(move |folder: &str, current: u32, total: u32| {
                if cancel_path.exists() {
                    progress_cancelled.store(true, Ordering::SeqCst);
                }
                let Ok(mut last) = last_write.lock() else { return };
                let due = last.is_none_or(|t| t.elapsed() >= Duration::from_millis(200));
                if due || current >= total {
                    *last = Some(Instant::now());
                    let _ = write_json_atomic(
                        &progress_path,
                        &TrainStatus {
                            id: progress_id.clone(),
                            state: STATE_RUNNING.to_string(),
                            folder: folder.to_string(),
                            current,
                            total,
                            ..TrainStatus::default()
                        },
                    );
                }
            });

        let ham: Vec<FolderId> = req.ham.iter().map(FolderRef::to_folder_id).collect();
        let spam: Vec<FolderId> = req.spam.iter().map(FolderRef::to_folder_id).collect();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            bridge.run_batch(ham, spam, req.rescore, req.rebuild, progress, cancelled)
        }));

        let final_status = match result {
            Ok(Ok(r)) => {
                logger.info(
                    "training_ipc",
                    &format!(
                        "Training request {} complete: processed={}, new={}, errors={}, \
                         rejected_roni={}, skipped_self_filtered={}",
                        req.id, r.total_processed, r.new_entries, r.errors,
                        r.rejected_roni, r.skipped_self_filtered
                    ),
                );
                TrainStatus {
                    id: req.id.clone(),
                    state: STATE_DONE.to_string(),
                    total_processed: r.total_processed,
                    new_entries: r.new_entries,
                    errors: r.errors,
                    rejected_roni: r.rejected_roni,
                    skipped_self_filtered: r.skipped_self_filtered,
                    ..TrainStatus::default()
                }
            }
            Ok(Err(e)) => {
                logger.error("training_ipc", &format!("Training request {} failed: {e}", req.id));
                TrainStatus {
                    id: req.id.clone(),
                    state: STATE_ERROR.to_string(),
                    message: e,
                    ..TrainStatus::default()
                }
            }
            Err(_) => {
                logger.error("training_ipc", &format!("Training request {} panicked", req.id));
                TrainStatus {
                    id: req.id.clone(),
                    state: STATE_ERROR.to_string(),
                    message: "Training thread in Outlook panicked unexpectedly.".to_string(),
                    ..TrainStatus::default()
                }
            }
        };
        let _ = write_json_atomic(&status_path, &final_status);
        let _ = std::fs::remove_file(data_dir.join(CANCEL_FILE));
        JOB_RUNNING.store(false, Ordering::SeqCst);
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sb_ipc_{name}_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn request_round_trip_and_removed_after_take() {
        let dir = temp_dir("req");
        let fid = FolderId::new(
            StoreId::new("aa".to_string()),
            EntryId::new("bb".to_string()),
        );
        let req = TrainRequest {
            id: "x1".into(),
            ham: vec![FolderRef::from(&fid)],
            spam: vec![],
            rescore: true,
            rebuild: false,
        };
        write_json_atomic(&dir.join(REQUEST_FILE), &req).unwrap();
        let got = take_request(&dir).expect("request");
        assert_eq!(got.id, "x1");
        assert_eq!(got.ham[0].to_folder_id(), fid);
        assert!(got.rescore && !got.rebuild);
        assert!(!dir.join(REQUEST_FILE).exists());
        assert!(take_request(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_request_is_discarded() {
        let dir = temp_dir("bad");
        std::fs::write(dir.join(REQUEST_FILE), b"{not json").unwrap();
        assert!(take_request(&dir).is_none());
        assert!(!dir.join(REQUEST_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_error_produces_error_status() {
        let dir = temp_dir("err");
        write_error(&dir, "id9", "boom");
        let s: TrainStatus = read_json(&dir.join(STATUS_FILE)).unwrap();
        assert_eq!((s.id.as_str(), s.state.as_str(), s.message.as_str()), ("id9", STATE_ERROR, "boom"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ─── Manager side ────────────────────────────────────────────────────────────

/// `TrainingExecutor` that forwards requests to the add-in inside Outlook.
#[cfg(feature = "gui")]
pub struct AddinTrainingExecutor {
    data_dir: PathBuf,
}

#[cfg(feature = "gui")]
impl AddinTrainingExecutor {
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }
}

/// How long to wait for the add-in to pick up a request.
#[cfg(feature = "gui")]
const PICKUP_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a running job may go without any status change.
#[cfg(feature = "gui")]
const STALL_TIMEOUT: Duration = Duration::from_secs(300);

#[cfg(feature = "gui")]
impl crate::gui::tabs::training::TrainingExecutor for AddinTrainingExecutor {
    fn train_batch(
        &self,
        ham_folder_ids: Vec<FolderId>,
        spam_folder_ids: Vec<FolderId>,
        rescore: bool,
        rebuild: bool,
        progress_reporter: Box<dyn Fn(&str, u32, u32) + Send>,
        is_cancelled: Arc<AtomicBool>,
    ) -> Result<crate::gui::tabs::training::TrainingResult, String> {
        let request_path = self.data_dir.join(REQUEST_FILE);
        let status_path = self.data_dir.join(STATUS_FILE);
        let cancel_path = self.data_dir.join(CANCEL_FILE);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let id = format!("{}-{nanos}", std::process::id());

        let _ = std::fs::remove_file(&status_path);
        let _ = std::fs::remove_file(&cancel_path);
        let req = TrainRequest {
            id: id.clone(),
            ham: ham_folder_ids.iter().map(FolderRef::from).collect(),
            spam: spam_folder_ids.iter().map(FolderRef::from).collect(),
            rescore,
            rebuild,
        };
        write_json_atomic(&request_path, &req)
            .map_err(|e| format!("Could not write training request: {e}"))?;
        progress_reporter("Waiting for Outlook", 0, 0);

        let started = Instant::now();
        let mut last_change = Instant::now();
        let mut last_seen: Option<(String, u32, u32)> = None;
        let mut cancel_sent = false;

        loop {
            std::thread::sleep(Duration::from_millis(200));

            if is_cancelled.load(Ordering::SeqCst) && !cancel_sent {
                let _ = std::fs::write(&cancel_path, id.as_bytes());
                cancel_sent = true;
            }

            match read_json::<TrainStatus>(&status_path) {
                Some(s) if s.id == id => match s.state.as_str() {
                    STATE_DONE => {
                        return Ok(crate::gui::tabs::training::TrainingResult {
                            total_processed: s.total_processed,
                            new_entries: s.new_entries,
                            errors: s.errors,
                            rejected_roni: s.rejected_roni,
                            skipped_self_filtered: s.skipped_self_filtered,
                        });
                    }
                    STATE_ERROR => return Err(s.message),
                    _ => {
                        let key = (s.folder.clone(), s.current, s.total);
                        if last_seen.as_ref() != Some(&key) {
                            progress_reporter(&s.folder, s.current, s.total);
                            last_seen = Some(key);
                            last_change = Instant::now();
                        } else if last_change.elapsed() > STALL_TIMEOUT {
                            return Err(
                                "Outlook stopped reporting training progress for 5 minutes."
                                    .to_string(),
                            );
                        }
                    }
                },
                _ => {
                    if last_seen.is_none() && started.elapsed() > PICKUP_TIMEOUT {
                        let _ = std::fs::remove_file(&request_path);
                        return Err(
                            "Outlook did not pick up the training request.\n\n\
                             Make sure Outlook is running with the SpamBayes add-in, \
                             then open the Manager from the SpamBayes button and try again."
                                .to_string(),
                        );
                    }
                }
            }
        }
    }
}
