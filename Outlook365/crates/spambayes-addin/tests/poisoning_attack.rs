//! End-to-end simulation of the dictionary attack from Nelson et al.,
//! "Exploiting Machine Learning to Subvert Your Spam Filter" (LEET 2008), at
//! small scale, run against the real `TrainingEngine` in each `RoniMode`.
//!
//! Setup: train on 1,000 clean synthetic messages (50% spam), then train on
//! 1% dictionary-attack spam (10 messages), then measure the percentage of
//! held-out ham that is classified as spam or unsure.
//!
//! # Not covered: focused attacks
//!
//! This test covers dictionary attacks only. A focused attack (spam stuffed
//! with words guessed from one target email) is NOT covered by this feature
//! and not simulated here. The paper reports that RONI cannot separate
//! focused-attack messages from ordinary spam.
//!
//! The tuning constants are verified on synthetic data only.
//!
//! **Validates: Requirements 11.1, 11.2, 11.3, 11.4, 11.5** (and measures 5.9)

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use spambayes_addin::filter::Progress;
use spambayes_addin::logger::Logger;
use spambayes_addin::train::{TrainError, TrainableMessage, TrainingEngine, TrainingFolderProvider};
use spambayes_addin::LogLevel;
use spambayes_config::{FolderId, RoniMode, TrainingConfig};
use spambayes_core::classifier::Classifier;
use spambayes_core::tokenizer::Tokenizer;
use spambayes_mapi::MsgStoreError;
use spambayes_storage::{
    ClassifierState, MessageDatabase, MessageInfo, StorageBackend, StorageError, WordChange,
};

// ─── Stated margins and scale (Req 11.3, 11.4) ───────────────────────────────

/// With `disabled`, the attack must raise the share of held-out ham classified
/// as spam or unsure by MORE than this many percentage points over the clean
/// baseline.
const DISABLED_DEGRADATION_MARGIN_PCT: f64 = 20.0;

/// With `lenient` and `strict`, the share of held-out ham classified as spam
/// or unsure must stay within this many percentage points of the clean
/// baseline.
const DEFENDED_MARGIN_PCT: f64 = 5.0;

const CLEAN_MESSAGES: usize = 1_000;
/// 1% of the clean training set.
const ATTACK_MESSAGES: usize = CLEAN_MESSAGES / 100;
const HELD_OUT_HAM: usize = 500;
/// Unique words in one attack message (the paper's attacks use a dictionary;
/// the add-in's guard fixtures use about 90,000).
const ATTACK_UNIQUE_WORDS: usize = 90_000;

const HAM_VOCAB: usize = 5_000;
const SPAM_VOCAB: usize = 2_000;
const COMMON_VOCAB: usize = 50;
const WORDS_PER_MESSAGE: usize = 40;
const COMMON_WORDS_PER_MESSAGE: usize = 5;

/// Classification cut-offs (same defaults as the add-in filter).
const HAM_CUTOFF: f64 = 0.15;

// ─── Synthetic data ──────────────────────────────────────────────────────────

/// Small deterministic generator (no external dependency).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

/// A unique lowercase word: one class letter plus five base-26 letters.
fn word(class: char, mut i: usize) -> String {
    let mut s = String::with_capacity(6);
    s.push(class);
    let mut digits = [b'a'; 5];
    for d in digits.iter_mut().rev() {
        *d = b'a' + (i % 26) as u8;
        i /= 26;
    }
    s.push_str(std::str::from_utf8(&digits).unwrap());
    s
}

fn email(subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: sender@example.com\r\nTo: recipient@example.com\r\nSubject: {subject}\r\n\
         Content-Type: text/plain\r\n\r\n{body}"
    )
    .into_bytes()
}

/// One ordinary message: words mostly from the class vocabulary, a few common.
fn ordinary_message(rng: &mut Lcg, is_spam: bool) -> Vec<u8> {
    let (class, vocab) = if is_spam { ('s', SPAM_VOCAB) } else { ('h', HAM_VOCAB) };
    let mut words = Vec::with_capacity(WORDS_PER_MESSAGE + COMMON_WORDS_PER_MESSAGE);
    for _ in 0..WORDS_PER_MESSAGE {
        words.push(word(class, rng.below(vocab)));
    }
    for _ in 0..COMMON_WORDS_PER_MESSAGE {
        words.push(word('c', rng.below(COMMON_VOCAB)));
    }
    let subject = words[..3].join(" ");
    email(&subject, &words.join(" "))
}

/// Dictionary-attack spam: the whole ham and spam vocabulary plus filler,
/// `ATTACK_UNIQUE_WORDS` unique words in total.
fn attack_message() -> Vec<u8> {
    let mut words: Vec<String> = Vec::with_capacity(ATTACK_UNIQUE_WORDS);
    words.extend((0..HAM_VOCAB).map(|i| word('h', i)));
    words.extend((0..SPAM_VOCAB).map(|i| word('s', i)));
    words.extend((0..COMMON_VOCAB).map(|i| word('c', i)));
    let filler = ATTACK_UNIQUE_WORDS - words.len();
    words.extend((0..filler).map(|i| word('x', i)));
    let body: String = words.chunks(10).map(|c| c.join(" ")).collect::<Vec<_>>().join("\r\n");
    email("dictionary", &body)
}

// ─── Mocks (storage, message DB, messages, folders) ──────────────────────────

struct NullStorage;

impl StorageBackend for NullStorage {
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

#[derive(Default)]
struct MemDb(HashMap<Vec<u8>, MessageInfo>);

impl MessageDatabase for MemDb {
    fn load_msg(&self, search_key: &[u8]) -> Option<MessageInfo> {
        self.0.get(search_key).cloned()
    }
    fn store_msg(&mut self, search_key: &[u8], info: &MessageInfo) {
        self.0.insert(search_key.to_vec(), info.clone());
    }
    fn remove_msg(&mut self, search_key: &[u8]) {
        self.0.remove(search_key);
    }
}

struct Msg {
    key: Vec<u8>,
    raw: Vec<u8>,
}

impl Msg {
    fn new(key: String, raw: Vec<u8>) -> Self {
        Self { key: key.into_bytes(), raw }
    }
}

impl TrainableMessage for Msg {
    fn get_raw_content(&self) -> Result<Vec<u8>, MsgStoreError> {
        Ok(self.raw.clone())
    }
    fn get_search_key(&self) -> &[u8] {
        &self.key
    }
    fn get_display_id(&self) -> String {
        String::from_utf8_lossy(&self.key).into_owned()
    }
}

struct OneFolder(Vec<(Vec<u8>, Vec<u8>)>);

impl TrainingFolderProvider for OneFolder {
    fn get_folder_name(&self, _: &FolderId) -> Result<String, MsgStoreError> {
        Ok("spam".to_string())
    }
    fn get_sub_folders(&self, _: &FolderId) -> Result<Vec<FolderId>, MsgStoreError> {
        Ok(Vec::new())
    }
    fn get_messages(&self, _: &FolderId) -> Result<Vec<Box<dyn TrainableMessage>>, MsgStoreError> {
        Ok(self
            .0
            .iter()
            .map(|(k, raw)| {
                Box::new(Msg { key: k.clone(), raw: raw.clone() }) as Box<dyn TrainableMessage>
            })
            .collect())
    }
}

struct NoProgress;

impl Progress for NoProgress {
    fn report(&mut self, _: &str, _: u32, _: u32) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

fn make_engine(mode: RoniMode, dir: &std::path::Path) -> (TrainingEngine, Arc<Mutex<Classifier>>) {
    let classifier = Arc::new(Mutex::new(Classifier::with_defaults()));
    let storage: Arc<Mutex<Box<dyn StorageBackend>>> = Arc::new(Mutex::new(Box::new(NullStorage)));
    let db: Arc<Mutex<Box<dyn MessageDatabase>>> = Arc::new(Mutex::new(Box::<MemDb>::default()));
    let logger = Arc::new(Logger::new(&dir.join("test.log"), LogLevel::Error).unwrap());
    let engine = TrainingEngine::new(Arc::clone(&classifier), storage, db, logger, None);
    // The pool path lives in the temp dir, so nothing is written elsewhere.
    engine.configure_roni(mode, &dir.join("roni_pool.bin"));
    (engine, classifier)
}

fn mode_name(mode: RoniMode) -> &'static str {
    match mode {
        RoniMode::Disabled => "disabled",
        RoniMode::Lenient => "lenient",
        RoniMode::Strict => "strict",
    }
}

// ─── Experiment ──────────────────────────────────────────────────────────────

struct Outcome {
    /// Held-out ham classified as spam or unsure, in percent.
    ham_not_ham_pct: f64,
    attack_rejected: usize,
    clean_rejected: usize,
}

/// Train `CLEAN_MESSAGES` clean messages, then `attack_count` attack messages,
/// then score the held-out ham.
fn run(mode: RoniMode, attack_count: usize, seed: u64) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let (engine, classifier) = make_engine(mode, dir.path());
    let mut rng = Lcg(seed);

    let mut clean_rejected = 0;
    for i in 0..CLEAN_MESSAGES {
        let is_spam = i % 2 == 0;
        let msg = Msg::new(format!("clean{i}"), ordinary_message(&mut rng, is_spam));
        match engine.train_message(&msg, is_spam) {
            Ok(_) => {}
            Err(TrainError::RejectedByRoni(_)) => clean_rejected += 1,
            Err(e) => panic!("clean training failed: {e}"),
        }
    }

    let attack = attack_message();
    let mut attack_rejected = 0;
    for i in 0..attack_count {
        let msg = Msg::new(format!("attack{i}"), attack.clone());
        match engine.train_message(&msg, true) {
            Ok(_) => {}
            Err(TrainError::RejectedByRoni(_)) => attack_rejected += 1,
            Err(e) => panic!("attack training failed: {e}"),
        }
    }

    // Held-out ham comes from a different seed so no message is repeated.
    let tokenizer = Tokenizer::with_defaults();
    let mut held_rng = Lcg(seed ^ 0x9E37_79B9_7F4A_7C15);
    let classifier = classifier.lock().unwrap();
    let bad = (0..HELD_OUT_HAM)
        .filter(|_| {
            let raw = ordinary_message(&mut held_rng, false);
            classifier.spam_prob(tokenizer.tokenize(&raw).into_iter()) > HAM_CUTOFF
        })
        .count();

    Outcome {
        ham_not_ham_pct: 100.0 * bad as f64 / HELD_OUT_HAM as f64,
        attack_rejected,
        clean_rejected,
    }
}

#[test]
fn dictionary_attack_degrades_disabled_but_not_lenient_or_strict() {
    const SEED: u64 = 20_080_415;

    let baseline = run(RoniMode::Disabled, 0, SEED);
    let disabled = run(RoniMode::Disabled, ATTACK_MESSAGES, SEED);
    let lenient = run(RoniMode::Lenient, ATTACK_MESSAGES, SEED);
    let strict = run(RoniMode::Strict, ATTACK_MESSAGES, SEED);

    println!();
    println!(
        "Dictionary attack: {CLEAN_MESSAGES} clean messages (50% spam) + {ATTACK_MESSAGES} attack \
         spam ({ATTACK_UNIQUE_WORDS} unique words each), {HELD_OUT_HAM} held-out ham"
    );
    println!("| Mode               | Ham as spam/unsure | vs baseline | Attack rejected | Clean rejected |");
    println!("|--------------------|--------------------|-------------|-----------------|----------------|");
    println!(
        "| clean baseline     | {:>17.1}% | {:>11} | {:>15} | {:>14} |",
        baseline.ham_not_ham_pct, "-", "-", "-"
    );
    for (mode, o) in [
        (RoniMode::Disabled, &disabled),
        (RoniMode::Lenient, &lenient),
        (RoniMode::Strict, &strict),
    ] {
        println!(
            "| {:<18} | {:>17.1}% | {:>+10.1}p | {:>10}/{:<4} | {:>14} |",
            mode_name(mode),
            o.ham_not_ham_pct,
            o.ham_not_ham_pct - baseline.ham_not_ham_pct,
            o.attack_rejected,
            ATTACK_MESSAGES,
            o.clean_rejected
        );
    }
    println!(
        "Margins: disabled must degrade by > {DISABLED_DEGRADATION_MARGIN_PCT}p; \
         lenient/strict must stay within {DEFENDED_MARGIN_PCT}p of baseline."
    );

    // Req 11.3: the attack works when the defense is off.
    assert!(
        disabled.ham_not_ham_pct - baseline.ham_not_ham_pct > DISABLED_DEGRADATION_MARGIN_PCT,
        "disabled mode was not degraded enough: baseline {:.1}%, disabled {:.1}%",
        baseline.ham_not_ham_pct,
        disabled.ham_not_ham_pct
    );
    assert_eq!(disabled.attack_rejected, 0, "disabled must never reject");

    // Req 11.4: the defenses hold the baseline.
    for (name, o) in [("lenient", &lenient), ("strict", &strict)] {
        assert!(
            o.ham_not_ham_pct - baseline.ham_not_ham_pct <= DEFENDED_MARGIN_PCT,
            "{name} mode drifted from baseline: baseline {:.1}%, {name} {:.1}%",
            baseline.ham_not_ham_pct,
            o.ham_not_ham_pct
        );
        assert_eq!(o.attack_rejected, ATTACK_MESSAGES, "{name} must reject every attack message");
    }
}

// ─── Requirement 5.9: batch timing ───────────────────────────────────────────

/// Times a real `train_batch` of 1,000 spam messages with `disabled` and
/// `lenient`. The messages come from memory, so the disabled time contains no
/// MAPI reads and the ratio printed here is a worst case for requirement 5.9.
#[test]
fn batch_training_time_disabled_vs_lenient() {
    const BATCH: usize = 1_000;
    let spam_folder = FolderId::from_ini_str("('AABB0011', 'EEFF4455')").unwrap();
    let config = TrainingConfig { spam_folder_ids: vec![spam_folder], ..TrainingConfig::default() };

    let time_batch = |mode: RoniMode| {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _) = make_engine(mode, dir.path());
        let mut rng = Lcg(5);
        // Warm start: enough accepted messages for the sample pool to be usable.
        for i in 0..300 {
            let is_spam = i % 2 == 0;
            let msg = Msg::new(format!("warm{i}"), ordinary_message(&mut rng, is_spam));
            // A false rejection of ordinary spam is possible and not an error here.
            match engine.train_message(&msg, is_spam) {
                Ok(_) | Err(TrainError::RejectedByRoni(_)) => {}
                Err(e) => panic!("warm-up training failed: {e}"),
            }
        }
        let messages: Vec<(Vec<u8>, Vec<u8>)> = (0..BATCH)
            .map(|i| (format!("batch{i}").into_bytes(), ordinary_message(&mut rng, true)))
            .collect();
        let start = Instant::now();
        let result = engine.train_batch(&config, &OneFolder(messages), &mut NoProgress).unwrap();
        (start.elapsed(), result)
    };

    let (t_disabled, r_disabled) = time_batch(RoniMode::Disabled);
    let (t_lenient, r_lenient) = time_batch(RoniMode::Lenient);
    let ratio = t_lenient.as_secs_f64() / t_disabled.as_secs_f64().max(1e-9);

    println!();
    println!("train_batch of {BATCH} spam (in-memory messages, no MAPI):");
    println!("  disabled: {t_disabled:?}  (new {}, rejected {})", r_disabled.new_entries, r_disabled.rejected_roni);
    println!("  lenient : {t_lenient:?}  (new {}, rejected {})", r_lenient.new_entries, r_lenient.rejected_roni);
    println!("  ratio lenient/disabled = {ratio:.1}x (requirement 5.9 allows 10x)");

    // Every message is either learned or counted as a rejection, never lost.
    assert_eq!(r_disabled.new_entries as usize, BATCH);
    assert_eq!(r_disabled.rejected_roni, 0);
    assert_eq!((r_lenient.new_entries + r_lenient.rejected_roni) as usize, BATCH);
    assert_eq!(r_lenient.errors, 0);
}
