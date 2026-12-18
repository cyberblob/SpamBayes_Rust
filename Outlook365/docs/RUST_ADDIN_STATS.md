# SpamBayes Rust Outlook Add-in — Code Review & Stats

> **Generated:** June 29, 2026  
> **Last updated:** December 2026, for v0.3.0-alpha.16  
> **Scope:** Exhaustive review of the Rust Outlook365 add-in codebase  
> **Purpose:** Feature map, flow documentation, and Exchange bounce-back analysis  
> **Note:** Python code is reference-only — DO NOT EDIT Python source files

---

## 1. Workspace Architecture

### Crate Dependency Hierarchy

```
spambayes-core       (pure Bayesian logic, no Windows deps)
    ↑
spambayes-config     (INI config, folder IDs, profiles)
    ↑
spambayes-storage    (mmap dbm, pickle import, message DB)
    ↑
spambayes-mapi       (MAPI session, store, folder, message)
    ↑
spambayes-addin      (COM DLL — the final artifact Outlook loads)
```

### Crate File Counts

| Crate | Source Files | Purpose |
|-------|-------------|---------|
| spambayes-core | 6 | Classifier, tokenizer, chi2, word_info |
| spambayes-config | 8 | INI parsing, config chain, migration, profiles |
| spambayes-storage | 9 | StorageBackend trait, mmap dbm, dumbdbm reader, pickle, message DB, RONI pool |
| spambayes-mapi | 7 | MAPI session, store, folder, message abstractions |
| spambayes-addin | 54 | COM DLL, lifecycle, filter, events, ribbon, GTK4 GUI (`gui/`, 19 files), 4 binaries (`bin/`), training |
| **Total** | **84** | |

---

## 2. Complete Source File Inventory

### spambayes-core/src/

| File | Lines | Purpose |
|------|-------|---------|
| `lib.rs` | — | WordInfo, Classification enum, ClassifierConfig, ClassifierError, ScoreResult |
| `classifier.rs` | — | Robinson-method Bayesian classifier, chi-squared combining, learn/unlearn/spam_prob |
| `tokenizer.rs` | — | RFC 2822 MIME parser, header/body/HTML/URL tokenization, skip-bigrams |
| `chi2.rs` | — | Chi-squared statistics combining function |
| `word_info.rs` | — | Per-token occurrence counts (spam_count, ham_count) |
| `roni.rs` | — | Training-poisoning defense: RONI levels, token guards, sample pool format (see section 17) |

### spambayes-config/src/

| File | Lines | Purpose |
|------|-------|---------|
| `lib.rs` | — | Re-exports all config types |
| `options.rs` | — | AppConfig, FilterConfig, TrainingConfig, GeneralConfig, NotificationConfig, CalendarConfig |
| `folder_id.rs` | — | FolderId, StoreId, EntryId types with INI parsing |
| `ini_parser.rs` | — | Python configparser-compatible INI read/write |
| `config_chain.rs` | — | Layered config (defaults → global → profile) with sparse save |
| `profile.rs` | — | Profile name resolution and sanitization |
| `migration.rs` | — | Migrate Python bayescustomize.ini → Rust format |
| `errors.rs` | — | ConfigError type |

### spambayes-storage/src/

| File | Lines | Purpose |
|------|-------|---------|
| `lib.rs` | — | StorageError, re-exports |
| `traits.rs` | — | StorageBackend trait, MessageDatabase trait, ClassifierState, MessageInfo |
| `dbm.rs` | — | MmapDbmBackend (memory-mapped dbm-compatible storage) |
| `pickle.rs` | — | PickleImporter for Python database migration |
| `message_db.rs` | — | MmapMessageDb (per-message metadata) |
| `migration.rs` | — | Database migration logic (Python → Rust) |
| `safe_write.rs` | — | Atomic file write with temp+rename |
| `dumbdbm.rs` | — | Reader for Python `dumbdbm` databases (`.dir` + `.dat`) used by the Python add-in |
| `roni_pool.rs` | — | File persistence for the RONI sample pool (`roni_pool.bin`) |

### spambayes-mapi/src/

| File | Lines | Purpose |
|------|-------|---------|
| `lib.rs` | — | Folder, Message, MapiSession, MessageStore structs |
| `errors.rs` | — | MsgStoreError hierarchy (ObjectChanged, ReadOnly, ProviderUnavailable, etc.) |
| `session.rs` | — | MapiSession logon, store enumeration |
| `store.rs` | — | MessageStoreOps, folder operations, message iteration |
| `folder.rs` | — | Folder access, MAPI error codes, property access |
| `message.rs` | — | Message property access, FieldValue, save_with_retry |
| `cleanup_table.rs` | — | Extended MAPI contents-table bindings for the spam auto-cleanup worker |

### spambayes-addin/src/

| File | Lines | Purpose |
|------|-------|---------|
| `lib.rs` | — | DllMain, DllGetClassObject, DllRegisterServer, AppError, LogLevel, CLSID |
| `addin_core.rs` | — | AddinCore (IDTExtensibility2), OnConnection/OnDisconnection/OnStartupComplete, timers |
| `class_factory.rs` | — | IClassFactory COM implementation |
| `com_invoke.rs` | — | Low-level IDispatch::Invoke helpers (dispatch_get, dispatch_put, dispatch_get_string) |
| `filter.rs` | — | FilterEngine (classify_raw, filter_message, filter_now, cleanup_old_spam) |
| `folder_sink.rs` | — | FolderItemsSink COM event sink for Items.ItemAdd (new email processing) |
| `timer.rs` | — | TimerFilterState state machine (Idle → WaitingStartDelay → Processing) |
| `train.rs` | — | TrainingEngine (batch training, incremental on message move, rebuild) |
| `toolbar.rs` | — | ToolbarManager (CommandBar creation), Spam/Not Spam button logic |
| `ribbon.rs` | — | IRibbonExtensibility, dynamic ribbon buttons (Spam/NotSpam/ShowClues/Manager) |
| `notification.rs` | — | NotificationManager (WAV sound, priority: Ham > Unsure > Spam, accumulate timer) |
| `statistics.rs` | — | StatisticsManager (session + lifetime counters, JSON persistence) |
| `logger.rs` | — | Logger (timestamped file logging with level filtering) |
| `registry.rs` | — | DllRegisterServer/DllUnregisterServer (HKCR + HKCU\...\Outlook\Addins) |
| `error_reporter.rs` | — | Once-per-session error MessageBox reporter |
| `export.rs` | — | ExportEngine (training data export to Ham/Spam bucket dirs) |
| `wizard.rs` | — | ConfigWizard (first-run multi-page folder setup, 6 pages) |
| `manager_dlg.rs` | — | ManagerDialog (statistics, thresholds, folder pickers via subprocess) |
| `av_status.rs` | — | Windows Security Center antivirus status, logged at startup (see section 20) |
| `cleanup_worker.rs` | — | Background spam auto-cleanup thread using Extended MAPI, so the Outlook UI thread is not blocked |
| `sync_sink.rs` | — | SyncObject.SyncEnd event sink; defers the startup scan until Outlook finishes syncing |
| `folder_tree_export.rs` | — | Exports the Outlook folder hierarchy to JSON for the 64-bit Manager when Outlook is 32-bit |
| `training_ipc.rs` | — | File-based handoff of batch training from the Manager to the add-in (32-bit Outlook) |
| `training_bridge.rs` | — | Adapts `TrainingEngine` to the GUI's `TrainingExecutor` trait |
| `updater.rs` | — | Periodic update check against a remote version manifest |
| `version_manifest.rs` | — | Remote version manifest parsing and comparison |
| `help_content.rs` | — | Help text constants (sections, wizard pages, security-prompt entry) and tooltips |
| `help_dialog.rs` | — | Context-sensitive, modeless help dialog |
| `help_dialog_template.rs` | — | In-memory DLGTEMPLATE for the help dialog |
| `tooltip_manager.rs` | — | Win32 tooltip registration for dialog controls |
| `splash_window.rs` | — | Win32 "Loading SpamBayes Manager" splash shown before GTK4 starts |
| `gui/` | — | GTK4 Manager: `manager_window`, `wizard_window`, `filter_now_dialog`, `clues_dialog`, `folder_browser`, `progress_dialog`, `gtk_runtime` (GTK thread), and `tabs/` (general, filtering, training, notifications, calendar, statistics, advanced) |
| `bin/` | — | `spambayes_manager`, `spambayes_clues` (Show Clues viewer), `spambayes_migrate` (Python to Rust migration with rollback), `mapi_test` (MAPI diagnostic) |

---

## 3. Feature Inventory (All Implemented Features)

### Core Classification Engine
1. **Bayesian Classifier** — Robinson-method spam probability with chi-squared combining
2. **Email Tokenizer** — RFC 2822 MIME parsing, header/body/HTML/URL token extraction, skip-bigrams
3. **Three-Way Classification** — Ham / Spam / Unsure with configurable thresholds
4. **Score Caching** — Probability cache keyed by (spam_count, ham_count) pairs

### Folder Monitoring & Filtering
5. **COM Event Sink** — Items.ItemAdd on watched folders via IConnectionPoint/Advise
6. **Auto-Filter on Arrival** — Score & move/copy messages on arrival
7. **Timer-Based Batching** — Start delay + interval processing to batch rapid arrivals
8. **Message Class Gate** — Only processes IPM.Note.*, IPM.Anti-Virus.*, and calendar items
9. **Reentrancy Guard** — Prevents nested event processing while dialog is open
10. **Filter Now** — Batch-score all messages in configured folders with progress callback

### Training
11. **Batch Training** — Train from configured ham/spam folders (incremental: skip already-trained)
12. **Incremental Training** — Train on manual Spam/Not Spam button clicks
13. **Untrain + Retrain** — Handles messages previously trained with wrong classification
14. **Classifier Persistence** — MmapDbmBackend saves to disk after training

### User Interface
15. **Ribbon UI** — IRibbonExtensibility with buttons: Spam, Not Spam, Show Clues, Manager
16. **Dynamic Button Visibility** — Buttons show/hide based on current folder context
17. **CommandBar Toolbar** — Legacy toolbar with Spam/Not Spam buttons; used only as the fallback on unlicensed Outlook and removed when the ribbon is detected
18. **Right-Click Context Menu** — Spam/Not Spam in mail item context menu
19. **Ribbon Invalidation** — 500ms polling detects folder navigation, refreshes buttons
20. **(Removed in alpha.15)** Button poll timer; button clicks are now dispatched through the ribbon

### Configuration & Setup
21. **Configuration Wizard** — 6-page first-run setup (Welcome → Watch → Spam → Unsure → Training → Finish)
22. **ConfigChain** — Layered config: defaults → default_bayes_customize.ini → <profile>_bayes_customize.ini → <profile>.ini with sparse save
23. **Config Migration** — Migrates Python bayescustomize.ini → Rust INI format
24. **First-Run Detection** — Auto-launches manager/wizard when no config file exists
25. **Manager Subprocess** — Launches spambayes_manager.exe, watches for exit to reload config

### Calendar Spam Filtering
26. **Calendar Item Detection** — Recognizes IPM.Schedule.Meeting.*, IPM.Schedule.Canceled.*, IPM.Appointment
27. **Calendar Spam Actions** — Prompt (dialog), Trash (delete), Move (to spam folder)
28. **Calendar Prompt Dialog** — Win32 MessageBox: Yes=Delete, No=Keep(ham), Cancel=DoNothing
29. **Dynamic Config Reload** — Re-reads CalendarConfig from disk on each calendar event

### Bounce-Back Detection & Handling
30. **Score-Based Bounce Detection** — Detects pre-scored messages returning to watch folder
31. **Re-Move Logic** — Re-moves bounced spam/unsure to correct destination folder
32. **User-Move Tracking** — RECENTLY_MOVED map prevents re-filtering of user-initiated ham moves
33. **Message Identity** — Uses InternetMessageId (or Subject+Sender fallback) for tracking

### Notifications & Statistics
34. **Notification Sounds** — WAV playback with accumulate timer (batch multiple into one sound)
35. **Priority Logic** — Ham > Unsure > Spam notification priority
36. **Session Statistics** — Per-session counters (reset each Outlook start)
37. **Lifetime Statistics** — Persistent counters in JSON (survive restarts)
38. **Auto-Save** — Stats persist every N classifications (configurable save_interval)

### Persistence & Migration
39. **MmapDbmBackend** — Memory-mapped dbm-compatible storage for classifier
40. **MmapMessageDb** — Per-message metadata database
41. **PickleImporter** — Imports Python pickle classifier databases
42. **Atomic File Writes** — temp+rename pattern for safe_write
43. **Database Migration** — Full Python → Rust database migration path

### Error Handling & Resilience
44. **ObjectChanged Retry** — Up to 3 retries on MAPI_E_OBJECT_CHANGED (0x80040109)
45. **Error Reporter** — Once-per-session MessageBox for fatal HRESULT errors
46. **MAPI Error Mapping** — NotFound, ReadOnly, ProviderUnavailable, ObjectChanged, generic
47. **Graceful MAPI Failure** — If MAPI init fails, add-in stays loaded but non-functional

### Other Features
48. **Show Clues** — Score selected message, display contributing tokens with evidence
49. **Training Data Export** — Export to Ham/Spam bucket directories (deterministic hashing)
50. **Spam Auto-Cleanup** — Delete old spam based on retention period + timestamp field
51. **COM Registration** — Full DllRegisterServer/DllUnregisterServer with registry entries
52. **Logging** — Timestamped file logging (addin_debug.log) with configurable verbosity
53. **Locale Safety** — Sets LC_NUMERIC to "C" to prevent float parsing issues
### Added after the original review
54. **Training-Poisoning Defense (RONI)** — Disabled / Lenient / Strict modes (section 17)
55. **Startup Scan Pacing and Sync Gating** — Paced scan of existing items, deferred until Outlook sync ends (section 18)
56. **Log Verbosity Levels and Rotation** — Levels 0/1/2, `OUTCOME` lines, one previous launch kept (section 19)
57. **Trusted Application Object** — Reads mail through the `Application` passed to `OnConnection` to avoid Outlook's programmatic-access guard (section 20)
58. **Antivirus Status and Protected-Read Diagnostics** — `AV status` and `COM GUARDED` log lines (section 20)
59. **Background Spam Cleanup** — Extended MAPI contents-table worker thread
60. **Python Migration** — dumbdbm reader plus `spambayes_migrate` tool with rollback
61. **GTK4 Manager GUI** — Tabbed Manager, wizard, Filter Now, folder browser, clues viewer
62. **Context-Sensitive Help** — Help dialog and tooltips driven by `help_content.rs`
63. **32-bit Outlook Support** — Folder tree export and training handoff for the 64-bit Manager
64. **Update Checker** — Remote version manifest comparison

---

## 4. Startup Flow (Add-in Initialization)

```
┌─────────────────────────────────────────────────────────────────────┐
│ OUTLOOK PROCESS START                                                │
├─────────────────────────────────────────────────────────────────────┤
│                                                                      │
│  1. DllMain (DLL_PROCESS_ATTACH)                                     │
│     └── Stores HMODULE, writes to addin_debug.log                    │
│                                                                      │
│  2. DllGetClassObject (COM asks for IClassFactory)                   │
│     └── Returns ClassFactory instance                                │
│                                                                      │
│  3. ClassFactory::CreateInstance                                      │
│     └── Creates AddinCore (IDTExtensibility2 + IDispatch)            │
│                                                                      │
│  4. QueryInterface(IID_IRibbonExtensibility)                         │
│     └── Returns separate RibbonExtensibility COM object              │
│                                                                      │
│  5. OnConnection (DISPID=1 or vtable slot 4)                         │
│     ├── Store Outlook Application pointer (AddRef)                   │
│     ├── Initialize Logger (addin_debug.log)                          │
│     ├── Initialize MAPI session (MAPILogonEx to profile)             │
│     │   └── If MAPI fails → report error, stay loaded but inactive   │
│     ├── Load config via ConfigChain                                  │
│     │   └── defaults → *_bayes_customize.ini → <profile>.ini         │
│     ├── Set LC_NUMERIC = "C" (locale safety)                         │
│     ├── Load classifier database (MmapDbmBackend)                    │
│     │   └── If missing → try pickle import → else empty DB           │
│     ├── Initialize StatisticsManager                                 │
│     ├── Setup FilterEngine (classifier + tokenizer + config)         │
│     └── Set initialized = true                                       │
│                                                                      │
│  6. OnStartupComplete                                                │
│     ├── Set GLOBAL_ADDIN_PTR for timer callbacks                     │
│     ├── First-run check: if no config → launch manager/wizard        │
│     ├── Start TOOLBAR_TIMER (1500ms one-shot)                        │
│     │   └── Creates CommandBar toolbar when it fires                 │
│     ├── Start FOLDER_HOOK_TIMER (2500ms one-shot)                    │
│     │   └── Sets up Items.ItemAdd event sinks on watched folders     │
│     ├── Start FOLDER_SWITCH_TIMER (500ms recurring)                  │
│     │   └── Polls current folder EntryID for ribbon invalidation     │
│     └── Invalidate ribbon for initial button visibility              │
│                                                                      │
│  ADD-IN IS NOW FULLY OPERATIONAL                                     │
└─────────────────────────────────────────────────────────────────────┘
```

### Timer IDs Reference

| Timer ID | Constant | Interval | Purpose |
|----------|----------|----------|---------|
| 0x5B01 | TOOLBAR_TIMER_ID | 1500ms (one-shot) | Deferred toolbar creation |
| 0x5B02 | BUTTON_POLL_TIMER_ID | 200ms (recurring) | Poll CommandBars.ActionControl |
| 0x5B03 | FOLDER_HOOK_TIMER_ID | 2500ms (one-shot) | Deferred folder event sink setup |
| 0x5B04 | FOLDER_SWITCH_TIMER_ID | 500ms (recurring) | Detect folder navigation, invalidate ribbon |
| 0x5B05 | MANAGER_WATCH_TIMER_ID | 1000ms (recurring) | Detect manager.exe exit, reload config |

---

## 5. New Email Arrival Flow (Watched Folder = "Junk Email")

```
┌─────────────────────────────────────────────────────────────────────┐
│ NEW EMAIL ARRIVES IN WATCHED FOLDER ("Junk Email")                   │
├─────────────────────────────────────────────────────────────────────┤
│                                                                      │
│  Outlook fires Items.ItemAdd event on the watched folder             │
│       ↓                                                              │
│  folder_sink_invoke (DISPID 0xF001)                                  │
│       ↓                                                              │
│  Extract MailItem IDispatch from VARIANT args (VT_DISPATCH)          │
│       ↓                                                              │
│  handle_item_add(sink, mail_item)                                    │
│       │                                                              │
│       ├── [1] REENTRANCY GUARD                                       │
│       │   └── If PROCESSING_EVENT is already true → SKIP (return)    │
│       │   └── Set PROCESSING_EVENT = true (cleared on exit)          │
│       │                                                              │
│       ├── [2] READ MESSAGE PROPERTIES                                │
│       │   ├── Subject (fallback: ConversationTopic)                  │
│       │   ├── SenderName (fallback: Organizer)                       │
│       │   └── MessageClass                                           │
│       │                                                              │
│       ├── [3] MESSAGE CLASS GATE                                     │
│       │   ├── IPM.Schedule.Meeting.* → CALENDAR PATH                 │
│       │   ├── IPM.Schedule.Canceled.* → CALENDAR PATH                │
│       │   ├── IPM.Appointment → CALENDAR PATH                        │
│       │   ├── IPM.Note.* → MAIL PATH (continue)                     │
│       │   ├── IPM.Anti-Virus.* → MAIL PATH (continue)               │
│       │   └── Anything else → SKIP (delivery receipts, posts, etc.)  │
│       │                                                              │
│       ├── [4] CHECK FILTER ENABLED                                   │
│       │   └── config.filter.enabled == false → SKIP                  │
│       │                                                              │
│       ├── [5] ALREADY-SCORED CHECK (has score field?)                │
│       │   ├── User moved as ham? → SKIP                              │
│       │   ├── Score >= spam_threshold → BOUNCE DETECTED, re-move     │
│       │   ├── Score >= unsure_threshold → BOUNCE DETECTED, re-move   │
│       │   └── Score is ham → SKIP (already handled)                  │
│       │                                                              │
│       ├── [6] USER-MOVED CHECK                                       │
│       │   └── was_user_moved_as_ham? → SKIP + clear                  │
│       │                                                              │
│       ├── [7] GET MESSAGE CONTENT                                    │
│       │   ├── Primary: MIME content via PropertyAccessor              │
│       │   └── Fallback: PR_TRANSPORT_MESSAGE_HEADERS + Body          │
│       │   └── Last resort: "Subject: <subject>\r\n\r\n<body>"       │
│       │                                                              │
│       ├── [8] CLASSIFY                                               │
│       │   ├── Lock FilterEngine mutex                                │
│       │   ├── tokenizer.tokenize(message_bytes) → tokens             │
│       │   ├── classifier.spam_prob(tokens) → probability (0.0-1.0)   │
│       │   ├── score_pct = probability * 100.0                        │
│       │   └── Classify against thresholds:                           │
│       │       ├── score >= 90.0 → Spam                               │
│       │       ├── score >= 15.0 → Unsure                             │
│       │       └── score < 15.0 → Ham                                 │
│       │                                                              │
│       ├── [9] SAVE SCORE (if save_spam_info enabled)                 │
│       │   ├── UserProperties.Find(field_name)                        │
│       │   ├── If not found → UserProperties.Add(field_name, olNumber)│
│       │   ├── Set Value = score_pct (float)                          │
│       │   └── MailItem.Save()                                        │
│       │                                                              │
│       └── [10] PERFORM ACTION                                        │
│           ├── SPAM: Move to spam_folder_id, mark as read             │
│           ├── UNSURE: Move to unsure_folder_id, mark as read         │
│           └── HAM: Leave in place (no move)                          │
│                                                                      │
│  The move is performed via:                                          │
│  1. Application.GetNamespace("MAPI")                                 │
│  2. Namespace.GetFolderFromID(EntryID, StoreID)                      │
│  3. MailItem.Move(folder)                                            │
│                                                                      │
└─────────────────────────────────────────────────────────────────────┘
```

---

## 6. Idle State (No New Emails in Watched Folder)

The add-in is **event-driven** — it does NOT poll for new messages.

When no emails arrive, the active recurring timers are:

```
┌─────────────────────────────────────────────────────────────────────┐
│ IDLE STATE — NO NEW EMAILS                                           │
├─────────────────────────────────────────────────────────────────────┤
│                                                                      │
│  Active Timers:                                                      │
│  ┌────────────────────────────────────────────────────────────┐      │
│  │ FOLDER_SWITCH_TIMER (500ms)                                │      │
│  │  • Reads current folder EntryID from ActiveExplorer        │      │
│  │  • Compares to LAST_FOLDER_ENTRY_ID                        │      │
│  │  • If changed → calls IRibbonUI::Invalidate()              │      │
│  │  • This updates Spam/NotSpam button visibility              │      │
│  │  • Cost: 1 dispatch_get per tick (very lightweight)         │      │
│  └────────────────────────────────────────────────────────────┘      │
│                                                                      │
│  ┌────────────────────────────────────────────────────────────┐      │
│  │ BUTTON_POLL_TIMER (200ms)                                  │      │
│  │  • Reads Application.CommandBars.ActionControl              │      │
│  │  • If a button was clicked → dispatches to handler          │      │
│  │  • Cost: 2 dispatch_get per tick (lightweight)              │      │
│  └────────────────────────────────────────────────────────────┘      │
│                                                                      │
│  Inactive Components:                                                │
│  • TimerFilterState is in Idle phase (no pending, no timers)         │
│  • FolderItemsSink is waiting for ItemAdd event (no CPU cost)        │
│  • FilterEngine mutex is unlocked                                    │
│  • Classifier is idle in memory                                      │
│  • No MAPI calls for message processing                              │
│                                                                      │
│  Total overhead: ~4 IDispatch::Invoke calls per second               │
│  (negligible CPU and memory impact)                                  │
└─────────────────────────────────────────────────────────────────────┘
```

---

## 7. Exchange Bounce-Back Analysis

### What the Code Does (and Does NOT Do)

**The Rust add-in NEVER sends, forwards, or replies to emails.**

The only operations it performs on messages:
1. **Reads** properties (Subject, Body, Headers, MIME content, MessageClass)
2. **Scores** messages using the Bayesian classifier
3. **Moves** messages between folders via `MailItem.Move(folder)`
4. **Saves** a custom UserProperty (spam score field) + `MailItem.Save()`
5. **Deletes** old spam messages (auto-cleanup)
6. **Marks as Read** (sets `UnRead = False`)

### How the Move Works

```rust
// folder_sink.rs::move_item_to_folder()
// 1. Get Application from MailItem
// 2. Application.GetNamespace("MAPI")
// 3. Namespace.GetFolderFromID(entry_id, store_id)
// 4. MailItem.Move(folder)  ← This is the ONLY move mechanism
```

This uses the Outlook Object Model's `MailItem.Move()` method, which performs
a MAPI folder-level move. It does NOT:
- Create a new message
- Send anything via SMTP
- Forward or reply
- Touch the transport layer

### Potential Causes of Exchange Bounce-Backs

Since the add-in doesn't send mail, "bounce-backs from Exchange" likely means
one of these scenarios:

#### Scenario A: Exchange Server-Side Rules Undoing the Move (MOST LIKELY)

```
1. Spam arrives in "Junk Email" (watched folder)
2. SpamBayes ItemAdd fires → classifies as Spam → moves to "SpamBayes Junk E-mail"
3. Exchange server-side Junk rule MOVES IT BACK to "Junk Email"
4. ItemAdd fires AGAIN on "Junk Email"
5. SpamBayes detects it already has a score → "Bounce-back detected"
6. Re-moves to "SpamBayes Junk E-mail"
7. Exchange moves it BACK again → INFINITE LOOP
```

**Why this happens:** Exchange Online and Exchange Server have a built-in
"Junk Email" rule that runs SERVER-SIDE. When you move a message OUT of the
Junk Email folder using client-side MAPI, Exchange may interpret this as the
user wanting it delivered and moves it back, OR a server-side transport rule
may re-evaluate and put it back in Junk.

**Evidence in code:** The `folder_sink.rs` already has bounce-back detection:
```rust
// Line ~647-667: "Bounce-back detected" logic
if check_has_score(mail_item, &general_config.field_score_name) {
    if score >= filter_config.spam_threshold {
        // Was spam — re-move to spam folder
        move_item_to_folder(mail_item, dest, &debug_path);
    }
}
```

This creates a potential infinite loop with Exchange.

#### Scenario B: MailItem.Save() Triggers Exchange Sync Conflict

```
1. Email arrives in Junk Email
2. SpamBayes adds UserProperty (score) and calls MailItem.Save()
3. Exchange is simultaneously syncing the same item
4. MAPI_E_OBJECT_CHANGED (0x80040109) occurs
5. Retry logic re-opens and re-saves
6. Exchange sees the modification and re-evaluates rules
7. Message gets moved back by Exchange
```

The `save_score_to_item()` function calls `MailItem.Save()` BEFORE the move.
If Exchange processes this save as a modification event, server-side rules
may re-trigger.

#### Scenario C: Moving FROM "Junk Email" to Custom Folder Confuses Exchange

Exchange Online has special behavior for the "Junk Email" folder:
- Items in Junk Email are tracked by the SafeList/BlockedSender system
- Moving FROM Junk to a non-Inbox folder via MAPI may cause Exchange to
  generate a "delivery status notification" or re-route
- Exchange interprets client-side moves from Junk Email as "false positive"
  reports and may take action

**Key insight:** Your watched folder IS "Junk Email" — this is the
Exchange-managed spam folder. SpamBayes is watching Exchange's own junk
folder and trying to move items out of it. Exchange may fight back.

#### Scenario D: The Move Generates an NDR (Non-Delivery Report)

If the destination folder's Store ID or Entry ID becomes stale (store
re-provisioned, folder deleted and recreated by Exchange), the
`GetFolderFromID` call may fail silently or redirect. The code checks
for null but doesn't log the HRESULT on partial failure:

```rust
let folder = match dispatch_invoke_2bstr(
    namespace, "GetFolderFromID", &dest.entry_id.0, &dest.store_id.0,
) {
    Some(p) if !p.is_null() => p,
    _ => {
        log_debug(debug_path, "move_item: GetFolderFromID failed");
        return;  // ← Silent failure, message stays in Junk Email
    }
};
```

### Recommendations for Investigation

1. **Check Exchange server-side rules** — In OWA: Settings → Mail → Rules.
   Look for any rule that targets the Junk Email folder.

2. **Check Exchange Junk Email settings** — The "Safe Senders" and
   "Blocked Senders" lists may conflict with SpamBayes moves.

3. **Enable detailed logging** — The debug log at
   `%LOCALAPPDATA%\SpamBayes\addin_debug.log` shows every bounce-back
   detection. Look for repeated "Bounce-back detected" entries for the
   same message.

4. **Consider changing the watched folder** — Instead of watching "Junk Email"
   (Exchange-managed), watch the Inbox. Let Exchange put junk in Junk Email,
   and let SpamBayes watch Inbox to catch what Exchange misses.

5. **Save AFTER move, not before** — Currently `save_score_to_item()` is
   called before the move. Saving the score modifies the message in the
   Exchange-managed Junk Email folder, which may trigger re-evaluation.

---

## 8. Shutdown Flow

```
┌─────────────────────────────────────────────────────────────────────┐
│ OUTLOOK SHUTDOWN                                                     │
├─────────────────────────────────────────────────────────────────────┤
│                                                                      │
│  1. OnBeginShutdown                                                  │
│     ├── Kill FOLDER_SWITCH_TIMER                                     │
│     ├── Release IRibbonUI reference                                  │
│     ├── Save dirty classifier data                                   │
│     └── Persist statistics to disk                                   │
│                                                                      │
│  2. OnDisconnection                                                  │
│     ├── Save dirty classifier data (again, safety)                   │
│     ├── Persist statistics to disk                                   │
│     ├── Release FilterEngine                                         │
│     ├── Release TimerState                                           │
│     ├── Disconnect all folder hooks (IConnectionPoint::Unadvise)     │
│     ├── Clear GLOBAL_ADDIN_PTR                                       │
│     ├── Release TrainingEngine                                       │
│     ├── Release StatisticsManager                                    │
│     ├── Release NotificationManager                                  │
│     ├── Release Classifier + Storage                                 │
│     ├── MAPI Logoff                                                  │
│     ├── Release Application pointer                                  │
│     ├── Kill manager subprocess (if running)                         │
│     ├── Set initialized = false                                      │
│     └── Release Logger (last)                                        │
│                                                                      │
└─────────────────────────────────────────────────────────────────────┘
```

---

## 9. User Action Flows

### "Spam" Button Click Flow

```
User selects message(s) → clicks "Spam" button
    ↓
Ribbon OnSpamClick / CommandBar ActionControl detected
    ↓
AddinCore::train_and_move_selected(is_spam=true)
    ├── Get ActiveExplorer.Selection
    ├── Get config (spam_folder_id as destination)
    ├── For each selected item:
    │   ├── Get MIME content (or headers + body fallback)
    │   ├── Tokenize message
    │   ├── classifier.learn(tokens, is_spam=true)
    │   ├── mark_as_user_moved(item, is_ham=false)
    │   └── move_item_to_folder(item, spam_folder_id)
    ├── Save classifier to disk
    └── Invalidate ribbon
```

### "Not Spam" Button Click Flow

```
User selects message(s) → clicks "Not Spam" button
    ↓
Ribbon OnNotSpamClick / CommandBar ActionControl detected
    ↓
AddinCore::train_and_move_selected(is_spam=false)
    ├── Get ActiveExplorer.Selection
    ├── Get config (first watch_folder_id as destination = Inbox)
    ├── For each selected item:
    │   ├── Get MIME content (or headers + body fallback)
    │   ├── Tokenize message
    │   ├── classifier.learn(tokens, is_spam=false)
    │   ├── mark_as_user_moved(item, is_ham=true)  ← PREVENTS re-filtering
    │   └── move_item_to_folder(item, watch_folder_id)
    ├── Save classifier to disk
    └── Invalidate ribbon
```

### "Show Clues" Button Click Flow

```
User selects a message → clicks "Show Clues"
    ↓
AddinCore::show_clues_for_selected()
    ├── Get ActiveExplorer.Selection.Item(1)
    ├── Extract Subject + Body + Headers
    ├── Tokenize message
    ├── classifier.spam_prob_with_evidence(tokens)
    ├── Format clues as text (token → probability pairs)
    └── Display in GTK4 dialog (or Win32 MessageBox fallback)
```

---

## 10. Configuration Structure

### Default Thresholds

| Setting | Default | Description |
|---------|---------|-------------|
| spam_threshold | 90.0% | Score at or above = Spam |
| unsure_threshold | 15.0% | Score between unsure and spam = Unsure |
| spam_action | Move | What to do with spam messages |
| unsure_action | Move | What to do with unsure messages |
| ham_action | Untouched | What to do with ham messages |
| timer_start_delay | 2.0s | Delay before processing queued messages |
| timer_interval | 1.0s | Interval between processing each queued message |
| timer_wait_for_sync | true | Hold processing until Send/Receive finishes |
| startup_scan_max_items | 0 | Newest existing items checked per folder at startup (0 = all) |
| startup_settle_seconds | 30 | Folder item count must stay unchanged this long before the scan (0 = off) |
| startup_settle_max_minutes | 15 | Upper limit on the settle wait |
| fast_batch_enabled | true | Fast batch mode for very large folders |
| fast_batch_threshold | 10000 | Folder item count that starts fast batch mode |
| fast_batch_size | 500 | Items per fast batch |
| fast_batch_pause | 5.0s | Pause between fast batches |
| save_spam_info | true | Whether to save score to message property |
| field_score_name | "Spam" | Name of the UserProperty for score storage |

### Folder Configuration

| Folder Role | Current Setting |
|-------------|----------------|
| Watched Folder | "Junk Email" (Exchange-managed) |
| Spam Destination | "SpamBayes Junk E-mail" |
| Unsure Destination | "SpamBayes Junk Suspects" |
| Ham Destination | (first watch folder / Inbox) |

### Config File Locations

```
%LOCALAPPDATA%\SpamBayes\
├── default.ini          ← Profile-specific config (sparse, overrides only)
├── default_bayes_customize.ini  ← Optional hand-edited overrides (never written by the add-in)
├── spambayes.db         ← Classifier token database
└── roni_pool.bin        ← Training-poisoning sample pool (lenient/strict only, see section 17)
```

---

## 11. COM Interface Implementation

| Interface | Implementation | Purpose |
|-----------|---------------|---------|
| IUnknown | AddinCore, ClassFactory, FolderItemsSink, RibbonExtensibility | Ref counting, QI |
| IClassFactory | ClassFactory | Creates AddinCore instances |
| IDTExtensibility2 | AddinCore (vtable-based) | Add-in lifecycle (5 callbacks) |
| IDispatch | AddinCore (for ribbon callbacks), FolderItemsSink | Automation interface |
| IRibbonExtensibility | RibbonExtensibility (separate object) | Ribbon XML + callbacks |
| IConnectionPoint | Used via Advise/Unadvise | Event sink subscription |

### COM Threading Model

- **STA (Single-Threaded Apartment)** — All COM calls happen on Outlook's main thread
- Global static pointers (GLOBAL_ADDIN_PTR, POLL_APP_PTR, etc.) are safe because
  they're only accessed from the STA thread
- Internal state uses `Arc<Mutex<_>>` for the classifier and storage (defensive,
  even though single-threaded access)

---

## 12. MAPI Error Handling

| HRESULT | Error | Handling |
|---------|-------|----------|
| 0x8004010F | MAPI_E_NOT_FOUND | → MsgStoreError::NotFound |
| 0x8004010A | MAPI_E_OBJECT_DELETED | → MsgStoreError::NotFound |
| 0x80040003 | MAPI_E_NO_ACCESS | → MsgStoreError::ReadOnly (skip silently) |
| 0x80040115 | MAPI_E_NETWORK_ERROR | → MsgStoreError::ProviderUnavailable |
| 0x8004011D | MAPI_E_FAILONEPROVIDER | → MsgStoreError::ProviderUnavailable |
| 0x80040109 | MAPI_E_OBJECT_CHANGED | → MsgStoreError::ObjectChanged (retry 3x) |
| Other | — | → MsgStoreError::Mapi { hr, context } |

---

## 13. Key Differences from Python Implementation

| Aspect | Python (Outlook2000/) | Rust (Outlook365/) |
|--------|----------------------|-------------------|
| Language | Python 3 + pywin32 | Rust (native DLL) |
| COM Bridge | win32com.client dispatch | Raw vtable FFI |
| MAPI Access | Extended MAPI via pywin32 | Direct MAPI C API via FFI |
| Classifier DB | pickle + dbm (Python) | mmap dbm (Rust) |
| Config Format | bayescustomize.ini | default.ini (compatible format) |
| GUI Framework | Tkinter (Python) | GTK4 (spambayes_manager.exe) |
| Threading | GIL-protected | Arc<Mutex<_>> explicit locking |
| Event Model | win32com.client.DispatchWithEvents | Raw IConnectionPoint + IDispatch sink |
| Toolbar | CommandBars via win32com | CommandBars via raw IDispatch |
| Ribbon | Not implemented | IRibbonExtensibility (full ribbon) |
| Build Output | .py source + COM registration | .dll (single file) |
| Distribution | Python + pywin32 required | Standalone installer (no runtime needed) |
| Calendar Filter | Not implemented | Full implementation (Prompt/Trash/Move) |

---

## 14. Known Issues & Investigation Points

### Exchange Bounce-Back Loop (Primary Issue)

**Root Cause Hypothesis:** The watched folder is "Junk Email" which is an
Exchange-managed special folder. Exchange has server-side rules that control
what stays in and leaves that folder. When SpamBayes moves items OUT of
"Junk Email" via client-side MAPI, Exchange may:

1. Interpret the move as a "false positive" report
2. Re-apply server-side junk rules that put it back
3. Trigger sync conflicts when `MailItem.Save()` modifies the item

**The loop:**
```
Exchange puts item in Junk Email
  → SpamBayes ItemAdd fires
  → Classifies & moves to SpamBayes Junk E-mail
  → Exchange sync puts it back in Junk Email
  → ItemAdd fires AGAIN
  → "Bounce-back detected" → re-moves
  → Exchange puts it back...
```

**Mitigation already in code:**
- Score-check on arrival: if already scored, re-moves without re-classifying
- RECENTLY_MOVED map tracks user-initiated ham moves to skip them
- But neither prevents the Exchange ↔ SpamBayes infinite loop

### Possible Fixes (for future consideration)

1. **Max-retry counter per message**: After N bounce-back re-moves for the
   same message, give up and leave it in place. Use the InternetMessageId
   as the key with a counter.

2. **Move the watched folder**: Watch Inbox instead of Junk Email. Let Exchange
   handle its own Junk folder. SpamBayes catches what Exchange misses.

3. **Save score AFTER move**: Currently `save_score_to_item()` calls
   `MailItem.Save()` while the message is still in the Exchange Junk folder.
   This modification may trigger Exchange re-evaluation. Move first, then
   save score on the message in its new location.

4. **Use MAPI-level move instead of OOM**: The `MailItem.Move()` call goes
   through the Outlook Object Model. A lower-level `IMAPIFolder::CopyMessages`
   with `MESSAGE_MOVE` flag might be more atomic and less likely to trigger
   Exchange's high-level rule engine.

5. **Suppress ItemAdd during move**: Before moving, temporarily disconnect
   the destination folder's event sink (if any), move, then reconnect. This
   prevents the ItemAdd event on the destination from creating confusion.

---

## 15. Data Flow Summary

```
                    ┌──────────────────┐
                    │  Exchange Server  │
                    └────────┬─────────┘
                             │ (MAPI sync)
                    ┌────────▼─────────┐
                    │   Junk Email      │ ← WATCHED FOLDER
                    │   (Exchange)      │
                    └────────┬─────────┘
                             │ Items.ItemAdd event
                    ┌────────▼─────────┐
                    │  FolderItemsSink  │
                    │  (folder_sink.rs) │
                    └────────┬─────────┘
                             │
              ┌──────────────┼──────────────┐
              │              │              │
    ┌─────────▼───┐  ┌──────▼──────┐  ┌───▼─────────┐
    │  Get MIME   │  │  Tokenize   │  │  Classify   │
    │  Content    │  │  (core)     │  │  (core)     │
    └─────────────┘  └─────────────┘  └──────┬──────┘
                                              │
              ┌───────────────┬───────────────┼───────────────┐
              │               │               │               │
    ┌─────────▼───┐  ┌───────▼─────┐  ┌──────▼──────┐  ┌────▼──────┐
    │  Save Score │  │  Move to    │  │  Move to    │  │  Leave    │
    │  Property   │  │  Spam Fldr  │  │  Unsure Fldr│  │  in Place │
    │  (Save)     │  │  (Move)     │  │  (Move)     │  │  (Ham)    │
    └─────────────┘  └─────────────┘  └─────────────┘  └───────────┘
```

---

## 16. Build & Test Commands

```cmd
# Full build
cd Outlook365
cargo build --release --target x86_64-pc-windows-msvc --lib

# Run all unit tests
cargo test --target x86_64-pc-windows-msvc --lib

# Build manager GUI
cargo build --release --target x86_64-pc-windows-msvc --bin spambayes_manager --features gui

# Build everything (DLL + Manager + Installer)
build_all.bat
```

---

## 17. Training-Poisoning Defense

Spec: `.kiro/specs/training-poisoning-defense/`. Code: `spambayes-core/src/roni.rs`,
`spambayes-storage/src/roni_pool.rs`, `spambayes-addin/src/train.rs`.

### Threat Model

Nelson et al., "Exploiting Machine Learning to Subvert Your Spam Filter"
(LEET 2008), describe two attacks on a Bayesian filter that learns from its
own mail:

- **Dictionary attack** — spam that contains a very large vocabulary. When the
  filter trains on it as spam, ordinary ham words gain spam evidence and later
  legitimate mail is classified as spam or unsure.
- **Focused attack** — spam written to contain the words of one specific
  future message, so that message is blocked.

The add-in is exposed because it learns from spam it files itself, from the
Spam button, and from batch training of the spam folder.

### Modes

Setting: `[Training] roni_mode = disabled | lenient | strict` (default `lenient`).
The Manager GUI shows it as the combo box "Training protection (RONI)" on the
Training tab (Disabled, Lenient, Strict). A mode change applies on the next
training call.

| Mode | Behavior |
|------|----------|
| `disabled` | Original learning path. No pool file is read or written, no new log lines, no new counters. |
| `lenient` | Token guards, then the RONI check. Drop limit 10%. |
| `strict` | Token guards, then the RONI check. Drop limit 5%. Also skips self-filtered spam. |

Only spam learning is gated. Ham training always takes the original path.

### Defenses per Mode (`lenient` and `strict`)

```
train_message(msg, is_spam)
  ├─ ham ........................................ learn (unchanged)
  └─ spam
       ├─ strict + self-filtered + untrained + automatic ... skip
       ├─ token guards ................................... reject on fail
       ├─ pool < 20 ham or < 20 spam ..................... learn, add to pool
       └─ RONI check ..................................... reject if over limit
```

1. **Token guards** (no pool needed)

   | Guard | Lenient | Strict |
   |-------|---------|--------|
   | Max unique tokens | 20,000 | 8,000 |
   | Max ham-leaning share of known tokens | 0.90 | 0.70 |

   A token is ham-leaning when `ham_count >= 3 * max(spam_count, 1)`. The ratio
   guard runs only when `nham + nspam >= 100` and the message has at least 20
   known tokens.
2. **RONI check** (Reject On Negative Impact). 5 trials. Each trial trains a
   scratch classifier on 20 pool messages, scores 50 validation messages
   (half ham), learns the candidate as spam, and scores again. The drop in
   ham classified as ham, averaged over trials, must not exceed 10% (lenient)
   or 5% (strict). The live classifier is never modified by the check.
3. **Sample pool.** Up to 200 accepted token sets per class (ham and spam),
   stored in `%LOCALAPPDATA%\SpamBayes\roni_pool.bin` (versioned binary,
   written with `safe_write`). A missing or corrupt file gives an empty pool
   and one log line. The pool is saved every 25 accepted messages and at the
   start of each batch run's post-training save.
4. **Strict-mode skip.** Spam the add-in filtered itself (stored
   classification is Spam and never trained) is not learned from, to avoid a
   feedback loop. The explicit Spam button is never skipped, and is still
   subject to the guards and RONI check.

Rejected messages stay in place. An explicit Spam-button rejection is shown
through the error reporter. Batch and automatic rejections are logged
(component `train`: message id, mode, reason, measured value, limit) and
counted, with no per-message dialog.

### New File and Counters

| Item | Where | Notes |
|------|-------|-------|
| `roni_pool.bin` | `%LOCALAPPDATA%\SpamBayes\` | Created only in lenient/strict |
| `roni_rejected` | `spambayes_stats.json` | Lifetime counter, optional on load (defaults to 0) |
| `rejected_roni` | `TrainingResult` (batch) | Spam rejected by guards or RONI in this run |
| `skipped_self_filtered` | `TrainingResult` (batch) | Strict-mode skips in this run |

### Known Limits

- **Focused attacks are not covered.** RONI cannot separate them from normal
  spam (Nelson et al.), and the guards do not address them.
- **Tuning constants are verified on synthetic data only.** The limits above
  (20,000 / 8,000 tokens, 0.90 / 0.70 ratio, 10% / 5% drop) were checked with
  generated fixtures, not real mailboxes. Real-mailbox tuning is a follow-up.
- **Cold start.** Until the pool holds 20 ham and 20 spam, only the token
  guards run.
- **Requirement 5.9 timing is unverified.** One evaluation took about 2 ms
  (release, synthetic 50-token messages) against 4.7 µs for a bare `learn`.
  Whether a real 1,000-spam batch stays within 10 times the `disabled` time
  (including MAPI reads and message DB writes) has not been measured.
- **Rejected messages are re-evaluated each batch run.** They are not recorded
  as trained, so every batch run checks them again.
- **Pool drift.** The pool holds only accepted messages, so a slow attack
  under the guard limits can shift it. The size cap limits this.
- **Pool file writers.** The add-in engine and the per-batch engine each hold
  their own pool and write the same file. The last writer wins.

---

## 18. Startup Scan Pacing (alpha.14)

Code: `spambayes-addin/src/folder_sink.rs` (paced scan, fast batch), `addin_core.rs` (settle wait,
`run_deferred_startup_scan`), `spambayes-config/src/options.rs` (settings), `gui/tabs/advanced.rs` (UI).

### Why

The startup backlog (messages held during sync plus the scan of existing items) used to run as one
loop on Outlook's UI thread and froze Outlook. `SyncEnd` also fires when Send/Receive ends, not when
Exchange cached mode has finished filling a large folder, so scans could start on a partial folder.

### Flow

```
Folder hooks set up
  └─ wait for SyncEnd (timer_wait_for_sync), with timeout fallback
       └─ settle wait: poll watched-folder item counts every 5s
            ├─ unchanged for startup_settle_seconds → start scan
            ├─ new ItemAdd in a watched folder     → restart the stable period
            └─ startup_settle_max_minutes reached  → start scan anyway
                 └─ paced scan (timer): start delay, then one real item per interval
                      └─ folder count >= fast_batch_threshold → fast batch mode
```

### Paced scan

- A cursor walks each folder's `Items` collection from newest to oldest, bounded by `startup_scan_max_items`.
- One item that needs work is processed per `timer_interval`. Already-scored ham is skipped within a
  100 ms budget per tick and does not use an interval.
- Delays are clamped to 0.4-60 s. The startup scan is always paced, even if background filtering is
  off or a delay is 0.
- Every `Items.Item()` reference is released on all paths. Leaked items exhaust Exchange's per-session
  open-message limit and make sender/body reads fail ("SKIP no MIME content").
- A changed `timer_interval` applies to already-queued work after the config reloads.

### Fast batch mode

Applies when `fast_batch_enabled` and `timer_enabled` are on and the folder holds at least
`fast_batch_threshold` items. A batch of `fast_batch_size` items runs with no delay between items,
in slices of at most 250 ms so Outlook can pump messages. After a full batch the scan waits
`fast_batch_pause` seconds. Items held in the sync queue always use normal pacing.

### Settings

See the `[Filter]` rows in section 10. Invalid values fall back to defaults with a warning.
`fast_batch_size` and `startup_settle_max_minutes` must be at least 1.


## 19. Log Verbosity (folder_monitor.log)

Code: `spambayes-addin/src/folder_sink.rs` (`log_pipe`, `log_outcome`, `log_debug_important`, `log_debug`,
`pipe_line_shown_at_level_0`), `gui/tabs/advanced.rs` (verbosity entry). Setting: `[General] verbose`.

| Level | Name | Written |
|-------|------|---------|
| 0 | Quiet | One `OUTCOME` line per acted-on message, written after the move result is known; startup summary (`STARTUP build=`, `HOOKS ACTIVE`, `CLASSIFIER`); `WARNING`, `HOOK FAILED`, `MOVE FAILED`, `CLASSIFY FAILED`, `ACTION SKIPPED`, `BOUNCE`, `CACHED`, `RECOVERY`, `MANUAL SPAM`, `COM ... failed` |
| 1 | Normal | Level 0 plus the `[PIPE]` trail: `PICKUP`, `CLASSIFY`, `ACTION`, `MOVE OK`/`MOVE FAILED`, `DONE`, `SKIP`, `CONFIG`, `PACED`, `SETTLE`, plus `log_debug_important` lifecycle lines. No `OUTCOME` line (the trail covers it). |
| 2 | Verbose | Everything, including `ItemAdd FIRED`, `Subject:`, `Sender:`, `CLASSIFICATION`, `Score:`, thresholds, content source, calendar handling, `clear_scl`/cleanup-timestamp details, and event-queue tracing. |

`OUTCOME` format: `Spam 100.00% -> moved: 'subject' from 'sender' (Inbox)`. Failure variants:
`MOVE FAILED, left in place`, `NOT MOVED, no destination folder configured`. Untouched messages and
copies that return no status are not reported as failures. Copy is logged as `copied` without verification.

Level 0 filtering is by message prefix inside `log_pipe`. A new `[PIPE]` message is hidden at level 0
unless its prefix is added to `pipe_line_shown_at_level_0`.

`ItemAdd FIRED`, `Subject:`, `Sender:`, `CLASSIFICATION` and `Score:` were `log_debug_important` (level 1)
before this change and are now level 2, since the `[PIPE]` trail already records the same facts.

### Per-launch rotation

On the first write of each Outlook process, `folder_sink.rs` (`rotate_log_once`) renames `folder_monitor.log` to
`folder_monitor.prev.log`, replacing any older copy. If the rename fails the old log is truncated. Only the current and
previous launch are kept, at every verbosity level. There is no size cap within one session. `addin_debug.log` is not rotated.

## 20. Outlook Programmatic-Access Prompt Diagnostics
Code: `spambayes-addin/src/com_invoke.rs` (`dispatch_get_string`, `is_guarded_property`, `log_guarded_access`),
`av_status.rs` (`describe_antivirus_status`), `addin_core.rs` (`OnConnection`). Related: `set_trusted_application`.
Outlook's object model guard shows "A program is trying to access email address information stored in Outlook"
when protected properties are read through an object not derived from the `Application` passed to `OnConnection`,
and Windows Security Center reports the antivirus as missing, off, snoozed or out of date. The add-in uses the trusted
`Application` first (`trusted_application_addref`) and falls back to `CoCreateInstance("Outlook.Application")`.
Diagnostics, all read-only:
| Line | Where | Meaning |
|------|-------|---------|
| `OnConnection: trusted Application stored=true/false` | `addin_debug.log` | Whether the trusted object was kept. |
| `OnConnection: AV status: overall=<GOOD/NOT_MONITORED/POOR/SNOOZE/unavailable>; products=N; [name state=<ON/OFF/SNOOZED/EXPIRED> signatures=<up-to-date/OUT-OF-DATE>]` | `addin_debug.log`, and `[PIPE] COM AV status: ...` in `folder_monitor.log` | Security Center antivirus health via `WscGetSecurityProviderHealth` and `IWSCProductList`. |
| `[PIPE] COM GUARDED read of '<prop>' at <file>:<line> (n=N, trusted_app_set=<bool>)` | `folder_monitor.log` | Read of Body, HTMLBody, SenderName, SenderEmailAddress, Organizer, To, CC, BCC, RTFBody, ReplyRecipientNames or Address through `dispatch_get_string`. `#[track_caller]` supplies the caller. The first 25 are logged, then every 200th. |
| `[PIPE] COM GUARDED SLOW read of '<prop>' took N ms at <file>:<line> ...` | `folder_monitor.log` | The read took 1 second or more, so a prompt was probably waiting for the user. Always logged. |
Both `COM ` line types are shown at verbosity 0 (`pipe_line_shown_at_level_0` matches the `COM ` prefix).
Limits: only string reads through `dispatch_get_string` are watched. Reads of `Recipients`, `Sender` or
`GetAddressEntry` objects are not logged. The add-in reports the antivirus status and never changes it.
