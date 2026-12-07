//! SpamBayes Manager — GTK4 native launcher.
//!
//! Standalone executable that opens the SpamBayes Manager window using
//! the GTK4 runtime. This can be launched independently of Outlook for
//! configuration management.
//!
//! **Validates: Requirements 14.1, 14.2, 14.3**

#![windows_subsystem = "windows"]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use spambayes_config::AppConfig;

fn get_data_directory() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let path = PathBuf::from(local_app_data).join("SpamBayes");
        if path.is_dir() || std::fs::create_dir_all(&path).is_ok() {
            return path;
        }
    }
    std::env::temp_dir()
}

/// Load the classifier database and create a training executor bridge.
///
/// Returns `None` if the classifier cannot be loaded (training will be
/// unavailable but the manager can still open for configuration).
/// On success, returns the executor and (nham, nspam) counts.
fn create_training_executor(
    data_dir: &PathBuf,
    roni_mode: spambayes_config::RoniMode,
) -> Option<(Arc<dyn spambayes_addin::gui::tabs::TrainingExecutor>, u64, u64)> {
    use spambayes_core::classifier::Classifier;
    use spambayes_storage::{MmapDbmBackend, MmapMessageDb, StorageBackend, MessageDatabase};
    use spambayes_addin::training_bridge::TrainingExecutorBridge;
    use spambayes_addin::logger::Logger;

    let db_path = data_dir.join("spambayes.db");
    let msg_db_path = data_dir.join("spambayes_msg.db");

    // Load or create the classifier database.
    let (classifier, storage): (
        Arc<Mutex<Classifier>>,
        Arc<Mutex<Box<dyn StorageBackend>>>,
    ) = if db_path.exists() {
        let mut backend = MmapDbmBackend::new(&db_path);
        match backend.load() {
            Ok(state) => {
                let config = spambayes_core::ClassifierConfig::default();
                let word_data = backend.data().clone();
                let classifier = Classifier::from_state(
                    config,
                    state.nspam,
                    state.nham,
                    word_data,
                );
                (
                    Arc::new(Mutex::new(classifier)),
                    Arc::new(Mutex::new(Box::new(backend) as Box<dyn StorageBackend>)),
                )
            }
            Err(e) => {
                log::error!("Failed to load classifier database: {e}");
                // Fall through to empty classifier
                let config = spambayes_core::ClassifierConfig::default();
                let classifier = Classifier::new(config);
                let backend = MmapDbmBackend::new(&db_path);
                (
                    Arc::new(Mutex::new(classifier)),
                    Arc::new(Mutex::new(Box::new(backend) as Box<dyn StorageBackend>)),
                )
            }
        }
    } else {
        // Try migration from Python database.
        if let Some((state, tokens)) = spambayes_storage::try_migrate_classifier(data_dir) {
            let config = spambayes_core::ClassifierConfig::default();
            let classifier = Classifier::from_state(config, state.nspam, state.nham, tokens);
            let backend = MmapDbmBackend::new(&db_path);
            (
                Arc::new(Mutex::new(classifier)),
                Arc::new(Mutex::new(Box::new(backend) as Box<dyn StorageBackend>)),
            )
        } else {
            // No database found — initialize empty.
            let config = spambayes_core::ClassifierConfig::default();
            let classifier = Classifier::new(config);
            let backend = MmapDbmBackend::new(&db_path);
            (
                Arc::new(Mutex::new(classifier)),
                Arc::new(Mutex::new(Box::new(backend) as Box<dyn StorageBackend>)),
            )
        }
    };

    // Create message database.
    let message_db: Arc<Mutex<Box<dyn MessageDatabase>>> =
        Arc::new(Mutex::new(Box::new(MmapMessageDb::new(msg_db_path))));

    // Create logger.
    let log_path = data_dir.join("addin_debug.log");
    let logger = Logger::new(&log_path, spambayes_addin::LogLevel::Info)
        .or_else(|_| Logger::new(&Logger::default_path(), spambayes_addin::LogLevel::Info))
        .ok()?;
    let logger = Arc::new(logger);

    // Read classifier counts before creating the bridge.
    let (nham, nspam) = {
        let c = classifier.lock().ok()?;
        (c.nham(), c.nspam())
    };

    // Create the training executor bridge.
    let bridge = TrainingExecutorBridge::new(
        classifier,
        storage,
        message_db,
        logger,
        None, // No statistics in standalone mode
    )
    .with_roni_mode(
        roni_mode,
        data_dir.join(spambayes_storage::roni_pool::POOL_FILE_NAME),
    );

    Some((Arc::new(bridge), nham, nspam))
}

fn main() {
    // Initialize COM apartment (required for MAPI in a standalone process).
    // Must happen before any MAPI or COM calls.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        );
    }

    // Show a lightweight splash window immediately while heavy initialization
    // (GTK4 DLL loading, classifier DB, MAPI folder tree) proceeds.
    let splash = spambayes_addin::splash_window::show();

    // Load configuration from %LOCALAPPDATA%\SpamBayes\default.ini
    let data_dir = get_data_directory();
    let profile_name = "default";

    let config = match AppConfig::load(&data_dir, profile_name) {
        Ok(c) => c,
        Err(_) => AppConfig::default(),
    };

    // Folder tree source, in order of preference:
    // 1. `--folder-tree <path>` exported by the add-in DLL from inside Outlook.
    //    Required for 32-bit Outlook: this exe is 64-bit and cannot log on to
    //    32-bit MAPI.
    // 2. Our own MAPI load (works when Outlook is 64-bit or when the Manager
    //    is started standalone).
    let exported_tree_path = folder_tree_arg();
    let folder_tree_handle = std::thread::spawn(move || {
        use spambayes_addin::gui::folder_browser::{set_folder_load_error, FolderProvider};
        use spambayes_addin::gui::mapi_folder_provider::MapiFolderProvider;

        if let Some(path) = exported_tree_path {
            match read_exported_tree(&path) {
                Ok(t) => {
                    manager_log(&format!(
                        "Manager: folder tree read from {}: {} store(s), {} folder node(s)",
                        path.display(),
                        t.len(),
                        count_nodes(&t)
                    ));
                    return Some(t);
                }
                Err(e) => manager_log(&format!(
                    "Manager: could not read exported folder tree {}: {e}; trying MAPI",
                    path.display()
                )),
            }
        }

        // COM must be initialized on this thread for MAPI access.
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
            );
        }

        let provider = MapiFolderProvider::load();
        let tree = match provider.load_folder_tree() {
            Ok(t) => {
                manager_log(&format!(
                    "Manager: folder tree loaded via MAPI: {} store(s), {} folder node(s)",
                    t.len(),
                    count_nodes(&t)
                ));
                Some(t)
            }
            Err(e) => {
                let msg = format!(
                    "{e}\n\nIf Outlook is 32-bit, open the Manager from the SpamBayes \
                     button in Outlook so the add-in can supply the folder list."
                );
                manager_log(&format!("Manager: folder tree load via MAPI failed: {e}"));
                set_folder_load_error(msg);
                None
            }
        };

        unsafe { windows::Win32::System::Com::CoUninitialize(); }
        tree
    });

    // Create the training executor (loads classifier database).
    let training_executor = create_training_executor(&data_dir, config.training.roni_mode);

    // Initialize GTK4 runtime (runs concurrently with MAPI load above).
    let runtime = match spambayes_addin::gui::gtk_runtime::GtkRuntime::init() {
        Ok(rt) => rt,
        Err(e) => {
            // Close splash before showing error dialog.
            if let Some(ref s) = splash {
                s.close();
            }
            spambayes_addin::gui::gtk_runtime::fallback_message_box(
                "SpamBayes Manager",
                &format!(
                    "Failed to initialize GTK4 runtime:\n{e}\n\n\
                     Please ensure GTK4 libraries are installed."
                ),
            );
            return;
        }
    };

    // Build manager state from config.
    let state = spambayes_addin::manager_dlg::ManagerState::from_config(&config);

    // Wait for the folder tree to finish loading (should be done by now
    // since GTK init also takes time).
    let folder_tree = folder_tree_handle.join().unwrap_or(None);

    // Show manager (with training executor) or wizard if first-run.
    // Close the splash now — all heavy loading is done and the GTK4 window
    // will appear immediately.
    if let Some(ref s) = splash {
        s.close();
    }
    drop(splash);

    let (done_tx, done_rx) = std::sync::mpsc::channel();

    if let Some((executor, nham, nspam)) = training_executor {
        // Create a StatisticsManager to load lifetime classification stats
        // from the persistent stats file (spambayes_stats.json).
        let stats_mgr = spambayes_addin::statistics::StatisticsManager::new(&data_dir, 10);
        let mut stats = spambayes_addin::manager_dlg::ManagerStats::from_statistics(&stats_mgr);
        // Populate manual classification counts from the classifier DB
        // (nham = messages trained as good, nspam = messages trained as spam).
        stats.manually_classified_good = nham;
        stats.manually_classified_spam = nspam;
        stats.ham_trained = nham;
        stats.spam_trained = nspam;
        // When launched by the add-in, train inside Outlook instead: this exe
        // is 64-bit and cannot use 32-bit Outlook's MAPI, and training there
        // keeps Outlook's live classifier current.
        let executor: Arc<dyn spambayes_addin::gui::tabs::TrainingExecutor> =
            if std::env::args().any(|a| a == spambayes_addin::training_ipc::TRAIN_VIA_ADDIN_ARG) {
                manager_log("Manager: batch training will run inside Outlook (add-in)");
                Arc::new(spambayes_addin::training_ipc::AddinTrainingExecutor::new(data_dir.clone()))
            } else {
                executor
            };
        runtime.show_manager_or_wizard_with_training(
            state,
            config,
            &data_dir,
            profile_name,
            folder_tree,
            executor,
            Some(stats),
            Some(stats_mgr),
            move || {
                let _ = done_tx.send(());
            },
        );
    } else {
        // Training unavailable — show manager without training support.
        runtime.show_manager_or_wizard_if_first_run(
            state,
            config,
            &data_dir,
            profile_name,
            folder_tree,
            move || {
                let _ = done_tx.send(());
            },
        );
    }

    // Wait for the manager window to close before exiting.
    let _ = done_rx.recv();

    // Shut down GTK4 runtime gracefully.
    runtime.shutdown();

    // Uninitialize COM apartment.
    unsafe {
        windows::Win32::System::Com::CoUninitialize();
    }
}

/// Append a line to the shared debug log.
fn manager_log(line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(get_data_directory().join("addin_debug.log"))
    {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

/// Value of `--folder-tree <path>`, if given.
fn folder_tree_arg() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        if a == spambayes_addin::folder_tree_export::FOLDER_TREE_ARG {
            return args.next().map(PathBuf::from);
        }
    }
    None
}

/// Read the JSON folder tree written by the add-in DLL.
fn read_exported_tree(
    path: &std::path::Path,
) -> Result<Vec<spambayes_addin::gui::folder_browser::FolderNode>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let tree: Vec<spambayes_addin::gui::folder_browser::FolderNode> =
        serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if tree.is_empty() {
        return Err("file contains no stores".to_string());
    }
    Ok(tree)
}

fn count_nodes(nodes: &[spambayes_addin::gui::folder_browser::FolderNode]) -> usize {
    nodes.iter().map(|n| 1 + count_nodes(&n.children)).sum()
}