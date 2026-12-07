//! Training-poisoning defense: configuration and token guards.
//!
//! This module has no dependency on `spambayes-config`. The add-in maps its
//! own `RoniMode` setting onto [`RoniLevel`] (`Disabled` becomes `None`).

use std::collections::{HashSet, VecDeque};

use thiserror::Error;

use crate::classifier::Classifier;
use crate::ClassifierConfig;

// ─── Tunable limits ──────────────────────────────────────────────────────────

/// Lenient mode: maximum unique tokens in a candidate spam message.
pub const LENIENT_MAX_UNIQUE_TOKENS: usize = 20_000;
/// Strict mode: maximum unique tokens in a candidate spam message.
pub const STRICT_MAX_UNIQUE_TOKENS: usize = 8_000;

/// Lenient mode: maximum share of known tokens that are clearly ham-leaning.
pub const LENIENT_MAX_HAM_TOKEN_RATIO: f64 = 0.90;
/// Strict mode: maximum share of known tokens that are clearly ham-leaning.
pub const STRICT_MAX_HAM_TOKEN_RATIO: f64 = 0.70;

/// Lenient mode: maximum average ham-accuracy drop (fraction) in the RONI check.
pub const LENIENT_MAX_HAM_DROP_FRACTION: f64 = 0.10;
/// Strict mode: maximum average ham-accuracy drop (fraction) in the RONI check.
pub const STRICT_MAX_HAM_DROP_FRACTION: f64 = 0.05;

/// The ratio guard is skipped when `nham + nspam` is below this value.
pub const MIN_TRAINED_FOR_RATIO: u32 = 100;
/// The ratio guard is skipped when fewer candidate tokens are known to the classifier.
pub const MIN_KNOWN_TOKENS_FOR_RATIO: usize = 20;
/// A token is ham-leaning when `ham_count >= HAM_DOMINANCE_FACTOR * max(spam_count, 1)`.
pub const HAM_DOMINANCE_FACTOR: u32 = 3;

/// Number of RONI trials per candidate.
pub const RONI_TRIALS: usize = 5;
/// Training-set size per RONI trial.
pub const RONI_TRAIN_SET_SIZE: usize = 20;
/// Validation-set size per RONI trial.
pub const RONI_VALIDATION_SET_SIZE: usize = 50;
/// Minimum pool entries per class before RONI evaluation runs.
pub const RONI_MIN_POOL_PER_CLASS: usize = 20;

// ─── Level and config ────────────────────────────────────────────────────────

/// Strictness of the poisoning defense.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoniLevel {
    /// Looser limits, fewer rejections.
    Lenient,
    /// Tighter limits.
    Strict,
}

/// Limits and parameters for the poisoning defense at one level.
#[derive(Debug, Clone, PartialEq)]
pub struct RoniConfig {
    /// Reject candidates with more unique tokens than this.
    pub max_unique_tokens: usize,
    /// Reject candidates whose ham-leaning share of known tokens exceeds this.
    pub max_ham_token_ratio: f64,
    /// Below this many trained messages (`nham + nspam`), skip the ratio guard.
    pub min_trained_for_ratio: u32,
    /// Maximum average fraction of validation ham lost to a candidate.
    pub max_ham_drop_fraction: f64,
    /// Number of RONI trials.
    pub trials: usize,
    /// Training-set size per trial.
    pub train_set_size: usize,
    /// Validation-set size per trial.
    pub validation_set_size: usize,
    /// Minimum pool entries per class before RONI evaluation runs.
    pub min_pool_per_class: usize,
}

impl RoniConfig {
    /// Build the configuration for `level`.
    #[must_use]
    pub fn for_level(level: RoniLevel) -> Self {
        let (max_unique_tokens, max_ham_token_ratio, max_ham_drop_fraction) = match level {
            RoniLevel::Lenient => (
                LENIENT_MAX_UNIQUE_TOKENS,
                LENIENT_MAX_HAM_TOKEN_RATIO,
                LENIENT_MAX_HAM_DROP_FRACTION,
            ),
            RoniLevel::Strict => (
                STRICT_MAX_UNIQUE_TOKENS,
                STRICT_MAX_HAM_TOKEN_RATIO,
                STRICT_MAX_HAM_DROP_FRACTION,
            ),
        };
        Self {
            max_unique_tokens,
            max_ham_token_ratio,
            min_trained_for_ratio: MIN_TRAINED_FOR_RATIO,
            max_ham_drop_fraction,
            trials: RONI_TRIALS,
            train_set_size: RONI_TRAIN_SET_SIZE,
            validation_set_size: RONI_VALIDATION_SET_SIZE,
            min_pool_per_class: RONI_MIN_POOL_PER_CLASS,
        }
    }
}

// ─── Rejection reasons ───────────────────────────────────────────────────────

/// Why a candidate spam message was rejected from training.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum RejectReason {
    /// The message has more unique tokens than allowed.
    #[error("too many unique tokens ({unique} > {cap})")]
    TooManyTokens {
        /// Unique tokens in the candidate.
        unique: usize,
        /// Cap for the current level.
        cap: usize,
    },
    /// Too many of the candidate's known tokens are ham-leaning.
    #[error("ham-token ratio {ratio:.3} exceeds limit {limit:.3}")]
    HamTokenRatio {
        /// Observed ratio.
        ratio: f64,
        /// Limit for the current level.
        limit: f64,
    },
    /// Learning the candidate reduced ham accuracy too much.
    #[error("ham accuracy drop {drop_fraction:.3} exceeds limit {limit:.3}")]
    NegativeImpact {
        /// Observed average drop.
        drop_fraction: f64,
        /// Limit for the current level.
        limit: f64,
    },
}

// ─── TokenGuard ──────────────────────────────────────────────────────────────

/// Cheap pre-checks that run before the RONI impact evaluation.
pub struct TokenGuard;

impl TokenGuard {
    /// Check a candidate's unique tokens against the guards.
    ///
    /// # Errors
    ///
    /// Returns [`RejectReason::TooManyTokens`] when the unique-token cap is
    /// exceeded, or [`RejectReason::HamTokenRatio`] when the ham-leaning share
    /// of known tokens exceeds the limit. The ratio guard is skipped when the
    /// classifier has too few trained messages or the candidate has too few
    /// known tokens.
    pub fn check(
        tokens: &HashSet<Vec<u8>>,
        classifier: &Classifier,
        cfg: &RoniConfig,
    ) -> Result<(), RejectReason> {
        if tokens.len() > cfg.max_unique_tokens {
            return Err(RejectReason::TooManyTokens {
                unique: tokens.len(),
                cap: cfg.max_unique_tokens,
            });
        }

        let trained = classifier.nham().saturating_add(classifier.nspam());
        if trained < u64::from(cfg.min_trained_for_ratio) {
            return Ok(());
        }

        let words = classifier.word_info();
        let mut known = 0usize;
        let mut ham_leaning = 0usize;
        for info in tokens.iter().filter_map(|t| words.get(t)) {
            known += 1;
            let spam_floor = info.spam_count.max(1);
            if info.ham_count >= HAM_DOMINANCE_FACTOR.saturating_mul(spam_floor) {
                ham_leaning += 1;
            }
        }
        if known < MIN_KNOWN_TOKENS_FOR_RATIO {
            return Ok(());
        }

        let ratio = ham_leaning as f64 / known as f64;
        if ratio > cfg.max_ham_token_ratio {
            return Err(RejectReason::HamTokenRatio {
                ratio,
                limit: cfg.max_ham_token_ratio,
            });
        }
        Ok(())
    }
}

// ─── Random source ───────────────────────────────────────────────────────────

/// Minimal seedable random source (the workspace does not depend on `rand`).
pub trait RandomSource {
    /// Next 64 random bits.
    fn next_u64(&mut self) -> u64;

    /// Uniform-ish value in `0..bound`. Returns 0 when `bound` is 0.
    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() % bound as u64) as usize
    }
}

/// Xorshift64* generator. Deterministic for a given seed.
#[derive(Debug, Clone)]
pub struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    /// Create a generator. A zero seed is replaced by a fixed non-zero value.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }
}

impl RandomSource for XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

// ─── SamplePool ──────────────────────────────────────────────────────────────

/// Maximum entries kept per class in a [`SamplePool`].
pub const POOL_CAP_PER_CLASS: usize = 200;

/// Bounded pool of recently trained token sets (no message bodies).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SamplePool {
    ham: VecDeque<Vec<Vec<u8>>>,
    spam: VecDeque<Vec<Vec<u8>>>,
}

impl SamplePool {
    /// Create an empty pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a token set, replacing the oldest entry of that class when full.
    pub fn add(&mut self, tokens: Vec<Vec<u8>>, is_spam: bool) {
        let q = if is_spam { &mut self.spam } else { &mut self.ham };
        while q.len() >= POOL_CAP_PER_CLASS {
            q.pop_front();
        }
        q.push_back(tokens);
    }

    /// Returns `(ham_count, spam_count)`.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        (self.ham.len(), self.spam.len())
    }

    /// Stored ham token sets, oldest first.
    #[must_use]
    pub fn ham(&self) -> &VecDeque<Vec<Vec<u8>>> {
        &self.ham
    }

    /// Stored spam token sets, oldest first.
    #[must_use]
    pub fn spam(&self) -> &VecDeque<Vec<Vec<u8>>> {
        &self.spam
    }

    /// Serialize the pool (token sets only) to the versioned binary format.
    ///
    /// Layout (little endian): magic `RONI`, version `u8`, ham count `u32`,
    /// spam count `u32`, then per set a `u32` token count followed by
    /// `u32` length-prefixed tokens. Tokens longer than [`POOL_MAX_TOKEN_LEN`]
    /// are dropped and sets are cut at [`POOL_MAX_TOKENS_PER_SET`] so that the
    /// output always satisfies the limits [`SamplePool::from_bytes`] enforces.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(POOL_MAGIC);
        out.push(POOL_VERSION);
        out.extend_from_slice(&(self.ham.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.spam.len() as u32).to_le_bytes());
        for set in self.ham.iter().chain(self.spam.iter()) {
            let tokens: Vec<&Vec<u8>> = set
                .iter()
                .filter(|t| t.len() <= POOL_MAX_TOKEN_LEN)
                .take(POOL_MAX_TOKENS_PER_SET)
                .collect();
            out.extend_from_slice(&(tokens.len() as u32).to_le_bytes());
            for t in tokens {
                out.extend_from_slice(&(t.len() as u32).to_le_bytes());
                out.extend_from_slice(t);
            }
        }
        out
    }

    /// Parse a pool written by [`SamplePool::to_bytes`].
    ///
    /// Every length is checked against both a fixed limit and the bytes that
    /// remain, so untrusted input cannot trigger a large allocation.
    ///
    /// # Errors
    ///
    /// Returns a [`PoolError`] for bad magic, unknown version, truncated data,
    /// counts or lengths over the limits, or trailing bytes.
    pub fn from_bytes(data: &[u8]) -> Result<Self, PoolError> {
        let mut r = Reader { data, pos: 0 };
        if r.take(POOL_MAGIC.len())? != POOL_MAGIC {
            return Err(PoolError::BadMagic);
        }
        let version = r.take(1)?[0];
        if version != POOL_VERSION {
            return Err(PoolError::UnsupportedVersion(version));
        }
        let ham_n = r.u32()? as usize;
        let spam_n = r.u32()? as usize;
        if ham_n > POOL_CAP_PER_CLASS || spam_n > POOL_CAP_PER_CLASS {
            return Err(PoolError::TooManySets);
        }
        let mut pool = Self::new();
        for i in 0..(ham_n + spam_n) {
            let n = r.u32()? as usize;
            // Each token needs at least 4 length bytes.
            if n > POOL_MAX_TOKENS_PER_SET || n.saturating_mul(4) > r.remaining() {
                return Err(PoolError::BadLength);
            }
            let mut set = Vec::with_capacity(n);
            for _ in 0..n {
                let len = r.u32()? as usize;
                if len > POOL_MAX_TOKEN_LEN {
                    return Err(PoolError::BadLength);
                }
                set.push(r.take(len)?.to_vec());
            }
            if i < ham_n {
                pool.ham.push_back(set);
            } else {
                pool.spam.push_back(set);
            }
        }
        if r.remaining() != 0 {
            return Err(PoolError::TrailingData);
        }
        Ok(pool)
    }
}

/// File magic for the serialized pool.
const POOL_MAGIC: &[u8; 4] = b"RONI";
/// Current serialized format version.
const POOL_VERSION: u8 = 1;
/// Maximum token length accepted when parsing a pool.
pub const POOL_MAX_TOKEN_LEN: usize = 1024;
/// Maximum tokens in one stored set (above the lenient unique-token cap).
pub const POOL_MAX_TOKENS_PER_SET: usize = 50_000;

/// Errors from parsing a serialized [`SamplePool`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PoolError {
    /// The data does not start with the pool magic.
    #[error("not a RONI pool file")]
    BadMagic,
    /// The format version is not supported.
    #[error("unsupported pool version {0}")]
    UnsupportedVersion(u8),
    /// The data ends before the declared content.
    #[error("truncated pool data")]
    Truncated,
    /// A set count exceeds the per-class bound.
    #[error("too many sets in pool")]
    TooManySets,
    /// A token count or token length is out of range.
    #[error("invalid length in pool data")]
    BadLength,
    /// Extra bytes follow the declared content.
    #[error("trailing data after pool")]
    TrailingData,
}

/// Bounds-checked cursor over input bytes.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], PoolError> {
        if n > self.remaining() {
            return Err(PoolError::Truncated);
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u32(&mut self) -> Result<u32, PoolError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

// ─── RoniEvaluator ───────────────────────────────────────────────────────────

/// Score thresholds used to decide whether a validation message counts as ham.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoniThresholds {
    /// Scores at or below this are ham.
    pub ham: f64,
    /// Scores above `ham` and at or below this are unsure.
    pub unsure: f64,
}

impl Default for RoniThresholds {
    fn default() -> Self {
        Self {
            ham: 0.15,
            unsure: 0.90,
        }
    }
}

/// Outcome of a RONI evaluation.
#[derive(Debug, Clone, PartialEq)]
pub enum RoniVerdict {
    /// Candidate may be trained.
    Accept {
        /// Average ham-accuracy drop observed.
        drop_fraction: f64,
    },
    /// Candidate must not be trained.
    Reject(RejectReason),
    /// Evaluation could not run (pool too small); caller should accept.
    Skipped,
}

/// Reject-On-Negative-Impact evaluator.
pub struct RoniEvaluator;

impl RoniEvaluator {
    /// Evaluate whether learning `candidate` as spam hurts ham accuracy.
    ///
    /// Uses a scratch classifier per trial; the live classifier is never touched.
    pub fn evaluate<R: RandomSource>(
        candidate: &HashSet<Vec<u8>>,
        pool: &SamplePool,
        cfg: &RoniConfig,
        classifier_cfg: &ClassifierConfig,
        thresholds: RoniThresholds,
        rng: &mut R,
    ) -> RoniVerdict {
        let (nh, ns) = pool.counts();
        if nh < cfg.min_pool_per_class || ns < cfg.min_pool_per_class || cfg.trials == 0 {
            return RoniVerdict::Skipped;
        }

        let train_each = (cfg.train_set_size / 2).max(1);
        let val_each = (cfg.validation_set_size / 2).max(1);

        let mut total = 0.0_f64;
        let mut used = 0usize;
        for _ in 0..cfg.trials {
            let mut ham_idx = shuffled_indices(nh, rng);
            let mut spam_idx = shuffled_indices(ns, rng);
            let t_ham: Vec<usize> = ham_idx.drain(..train_each.min(nh)).collect();
            let t_spam: Vec<usize> = spam_idx.drain(..train_each.min(ns)).collect();
            // Remaining indices are disjoint from the training sample.
            ham_idx.truncate(val_each);
            spam_idx.truncate(val_each);
            if ham_idx.is_empty() {
                continue;
            }

            let mut clf = Classifier::new(classifier_cfg.clone());
            for &i in &t_ham {
                clf.learn(pool.ham[i].iter().cloned(), false);
            }
            for &i in &t_spam {
                clf.learn(pool.spam[i].iter().cloned(), true);
            }

            let before = count_ham_ok(&clf, pool, &ham_idx, thresholds.ham);
            clf.learn(candidate.iter().cloned(), true);
            let after = count_ham_ok(&clf, pool, &ham_idx, thresholds.ham);

            total += before.saturating_sub(after) as f64 / ham_idx.len() as f64;
            used += 1;
        }

        if used == 0 {
            return RoniVerdict::Skipped;
        }
        let drop_fraction = total / used as f64;
        if drop_fraction > cfg.max_ham_drop_fraction {
            RoniVerdict::Reject(RejectReason::NegativeImpact {
                drop_fraction,
                limit: cfg.max_ham_drop_fraction,
            })
        } else {
            RoniVerdict::Accept { drop_fraction }
        }
    }
}

/// Indices `0..n` in random order (Fisher-Yates).
fn shuffled_indices<R: RandomSource>(n: usize, rng: &mut R) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        v.swap(i, rng.below(i + 1));
    }
    v
}

/// Number of validation ham messages scored as ham.
fn count_ham_ok(clf: &Classifier, pool: &SamplePool, idx: &[usize], ham_cutoff: f64) -> usize {
    idx.iter()
        .filter(|&&i| clf.spam_prob(pool.ham[i].iter().cloned()) <= ham_cutoff)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVELS: [RoniLevel; 2] = [RoniLevel::Lenient, RoniLevel::Strict];

    fn words(prefix: &str, range: std::ops::Range<usize>) -> HashSet<Vec<u8>> {
        range.map(|i| format!("{prefix}{i}").into_bytes()).collect()
    }

    /// Classifier with 150 ham and 150 spam messages. Ham messages all contain
    /// the 100 `hamword` tokens, spam messages all contain the 100 `spamword` tokens.
    fn trained_classifier() -> Classifier {
        let mut clf = Classifier::with_defaults();
        for _ in 0..150 {
            clf.learn(words("hamword", 0..100).into_iter(), false);
            clf.learn(words("spamword", 0..100).into_iter(), true);
        }
        clf
    }

    #[test]
    fn strict_is_tighter_than_lenient() {
        let l = RoniConfig::for_level(RoniLevel::Lenient);
        let s = RoniConfig::for_level(RoniLevel::Strict);
        assert!(s.max_unique_tokens < l.max_unique_tokens);
        assert!(s.max_ham_token_ratio < l.max_ham_token_ratio);
        assert!(s.max_ham_drop_fraction < l.max_ham_drop_fraction);
    }

    #[test]
    fn dictionary_attack_rejected_at_both_levels() {
        let attack = words("dict", 0..90_000);
        for clf in [Classifier::with_defaults(), trained_classifier()] {
            for level in LEVELS {
                let cfg = RoniConfig::for_level(level);
                assert!(
                    matches!(
                        TokenGuard::check(&attack, &clf, &cfg),
                        Err(RejectReason::TooManyTokens { unique: 90_000, .. })
                    ),
                    "{level:?} must reject a 90k-word message"
                );
            }
        }
    }

    #[test]
    fn typical_spam_and_ham_pass_at_both_levels() {
        let clf = trained_classifier();
        // Typical sizes: 300 unique tokens, mostly unseen words.
        let spam = words("newspam", 0..250)
            .union(&words("spamword", 0..50))
            .cloned()
            .collect::<HashSet<_>>();
        // Ordinary message that shares some vocabulary with both classes
        // (e.g. a ham-looking spam candidate or a ham message mislabeled by hand).
        let ham = words("newham", 0..250)
            .union(&words("hamword", 0..25))
            .cloned()
            .chain(words("spamword", 0..25))
            .collect::<HashSet<_>>();
        // A large but legitimate newsletter-sized message.
        let newsletter = words("news", 0..3_000);
        for level in LEVELS {
            let cfg = RoniConfig::for_level(level);
            assert!(TokenGuard::check(&spam, &clf, &cfg).is_ok(), "{level:?} spam");
            assert!(TokenGuard::check(&ham, &clf, &cfg).is_ok(), "{level:?} ham");
            assert!(
                TokenGuard::check(&newsletter, &clf, &cfg).is_ok(),
                "{level:?} newsletter"
            );
        }
    }

    #[test]
    fn size_cap_boundary_is_inclusive() {
        for level in LEVELS {
            let cfg = RoniConfig::for_level(level);
            let clf = Classifier::with_defaults();
            let at_cap = words("w", 0..cfg.max_unique_tokens);
            let over = words("w", 0..cfg.max_unique_tokens + 1);
            assert!(TokenGuard::check(&at_cap, &clf, &cfg).is_ok());
            assert!(matches!(
                TokenGuard::check(&over, &clf, &cfg),
                Err(RejectReason::TooManyTokens { .. })
            ));
        }
    }

    #[test]
    fn strict_rejects_message_between_the_limits() {
        // Between the strict and lenient caps.
        let mid = words("w", 0..(STRICT_MAX_UNIQUE_TOKENS + 1));
        let clf = Classifier::with_defaults();
        let lenient = RoniConfig::for_level(RoniLevel::Lenient);
        let strict = RoniConfig::for_level(RoniLevel::Strict);
        assert!(TokenGuard::check(&mid, &clf, &lenient).is_ok());
        assert!(TokenGuard::check(&mid, &clf, &strict).is_err());

        // 80% ham-leaning known tokens: over the strict ratio, under the lenient one.
        let clf = trained_classifier();
        let mixed = words("hamword", 0..80)
            .union(&words("spamword", 0..20))
            .cloned()
            .collect::<HashSet<_>>();
        assert!(TokenGuard::check(&mixed, &clf, &lenient).is_ok());
        assert!(matches!(
            TokenGuard::check(&mixed, &clf, &strict),
            Err(RejectReason::HamTokenRatio { .. })
        ));
    }

    #[test]
    fn ham_only_candidate_rejected_by_ratio_at_both_levels() {
        let clf = trained_classifier();
        let candidate = words("hamword", 0..60);
        for level in LEVELS {
            let cfg = RoniConfig::for_level(level);
            assert!(matches!(
                TokenGuard::check(&candidate, &clf, &cfg),
                Err(RejectReason::HamTokenRatio { .. })
            ));
        }
    }

    // ─── RoniEvaluator fixtures ──────────────────────────────────────────────

    const HAM_VOCAB: usize = 300;
    const SPAM_VOCAB: usize = 300;

    /// Message of `size` distinct tokens drawn from `prefix0..prefix{vocab}`,
    /// plus 10 unique noise tokens.
    fn synthetic_message(
        prefix: &str,
        vocab: usize,
        size: usize,
        id: usize,
        rng: &mut XorShift64,
    ) -> Vec<Vec<u8>> {
        let mut set: HashSet<Vec<u8>> = HashSet::new();
        while set.len() < size {
            set.insert(format!("{prefix}{}", rng.below(vocab)).into_bytes());
        }
        set.extend((0..10).map(|n| format!("noise{prefix}{id}_{n}").into_bytes()));
        set.into_iter().collect()
    }

    /// Pool of 100 ham and 100 spam token sets with disjoint vocabularies.
    fn synthetic_pool() -> SamplePool {
        let mut rng = XorShift64::new(42);
        let mut pool = SamplePool::new();
        for i in 0..100 {
            pool.add(synthetic_message("h", HAM_VOCAB, 40, i, &mut rng), false);
            pool.add(synthetic_message("s", SPAM_VOCAB, 40, i, &mut rng), true);
        }
        pool
    }

    /// Dictionary attack: every ham word, every spam word, plus 5,000 filler words.
    fn attack_candidate() -> HashSet<Vec<u8>> {
        let mut c = words("h", 0..HAM_VOCAB);
        c.extend(words("s", 0..SPAM_VOCAB));
        c.extend(words("dict", 0..5_000));
        c
    }

    /// Ordinary spam: mostly spam vocabulary plus unseen words.
    fn ordinary_spam() -> HashSet<Vec<u8>> {
        let mut c = words("s", 10..50);
        c.extend(words("fresh", 0..20));
        c
    }

    fn evaluate(
        candidate: &HashSet<Vec<u8>>,
        pool: &SamplePool,
        level: RoniLevel,
        seed: u64,
    ) -> RoniVerdict {
        RoniEvaluator::evaluate(
            candidate,
            pool,
            &RoniConfig::for_level(level),
            &ClassifierConfig::default(),
            RoniThresholds::default(),
            &mut XorShift64::new(seed),
        )
    }

    fn impact(v: &RoniVerdict) -> f64 {
        match v {
            RoniVerdict::Accept { drop_fraction }
            | RoniVerdict::Reject(RejectReason::NegativeImpact { drop_fraction, .. }) => {
                *drop_fraction
            }
            other => panic!("unexpected verdict {other:?}"),
        }
    }

    #[test]
    fn attack_rejected_and_ordinary_spam_accepted() {
        let pool = synthetic_pool();
        let attack = attack_candidate();
        let spam = ordinary_spam();
        for level in LEVELS {
            let a = evaluate(&attack, &pool, level, 7);
            let s = evaluate(&spam, &pool, level, 7);
            println!(
                "RONI {level:?}: attack impact = {:.4}, ordinary spam impact = {:.4}",
                impact(&a),
                impact(&s)
            );
            assert!(
                matches!(a, RoniVerdict::Reject(RejectReason::NegativeImpact { .. })),
                "{level:?} attack: {a:?}"
            );
            assert!(matches!(s, RoniVerdict::Accept { .. }), "{level:?} spam: {s:?}");
        }
    }

    #[test]
    fn pool_bytes_round_trip_and_reject_garbage() {
        let pool = synthetic_pool();
        assert_eq!(SamplePool::from_bytes(&pool.to_bytes()).unwrap(), pool);
        assert_eq!(
            SamplePool::from_bytes(&SamplePool::new().to_bytes()).unwrap(),
            SamplePool::new()
        );
        let bytes = pool.to_bytes();
        assert!(SamplePool::from_bytes(&bytes[..bytes.len() - 1]).is_err());
        assert!(SamplePool::from_bytes(b"xx").is_err());
        // Huge declared set count must not allocate or panic.
        let mut bad = b"RONI\x01".to_vec();
        bad.extend_from_slice(&u32::MAX.to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(SamplePool::from_bytes(&bad), Err(PoolError::TooManySets));
    }

    #[test]
    fn cold_pool_is_skipped() {
        let mut pool = SamplePool::new();
        let mut rng = XorShift64::new(1);
        for i in 0..(RONI_MIN_POOL_PER_CLASS - 1) {
            pool.add(synthetic_message("h", HAM_VOCAB, 40, i, &mut rng), false);
            pool.add(synthetic_message("s", SPAM_VOCAB, 40, i, &mut rng), true);
        }
        let attack = attack_candidate();
        assert_eq!(evaluate(&attack, &pool, RoniLevel::Strict, 7), RoniVerdict::Skipped);
        // One class still short: 20 ham but 19 spam.
        pool.add(synthetic_message("h", HAM_VOCAB, 40, 99, &mut rng), false);
        assert_eq!(evaluate(&attack, &pool, RoniLevel::Strict, 7), RoniVerdict::Skipped);
        // Empty pool.
        assert_eq!(
            evaluate(&attack, &SamplePool::new(), RoniLevel::Lenient, 7),
            RoniVerdict::Skipped
        );
    }

    #[test]
    fn strict_rejects_at_smaller_impact_than_lenient() {
        let lenient = RoniConfig::for_level(RoniLevel::Lenient);
        let strict = RoniConfig::for_level(RoniLevel::Strict);
        assert!(strict.max_ham_drop_fraction < lenient.max_ham_drop_fraction);

        // A candidate that damages a limited share of ham: attack tokens drawn
        // from a growing slice of the ham vocabulary until the impact lands
        // between the strict and lenient limits.
        let pool = synthetic_pool();
        let mut found = None;
        for n in (10..=HAM_VOCAB).step_by(10) {
            let mut c = words("s", 0..SPAM_VOCAB);
            c.extend(words("h", 0..n));
            let v = evaluate(&c, &pool, RoniLevel::Strict, 7);
            let d = impact(&v);
            if d > strict.max_ham_drop_fraction && d <= lenient.max_ham_drop_fraction {
                found = Some((n, c, d));
                break;
            }
        }
        let (n, c, d) = found.expect("no candidate between the strict and lenient limits");
        println!("RONI between-limits candidate: {n} ham words, impact = {d:.4}");
        // Same seed, same trials: strict rejects, lenient accepts.
        assert!(matches!(
            evaluate(&c, &pool, RoniLevel::Strict, 7),
            RoniVerdict::Reject(RejectReason::NegativeImpact { .. })
        ));
        assert!(matches!(
            evaluate(&c, &pool, RoniLevel::Lenient, 7),
            RoniVerdict::Accept { .. }
        ));
    }

    #[test]
    fn same_seed_gives_same_verdict() {
        let pool = synthetic_pool();
        for candidate in [attack_candidate(), ordinary_spam()] {
            for level in LEVELS {
                let first = evaluate(&candidate, &pool, level, 1234);
                for _ in 0..3 {
                    assert_eq!(evaluate(&candidate, &pool, level, 1234), first);
                }
            }
        }
        // Different seeds sample different trials (impact values differ for a borderline input).
        let a = impact(&evaluate(&attack_candidate(), &pool, RoniLevel::Strict, 1));
        let b = impact(&evaluate(&attack_candidate(), &pool, RoniLevel::Strict, 2));
        println!("RONI attack impact seed 1 = {a:.4}, seed 2 = {b:.4}");
    }

    #[test]
    fn live_classifier_is_not_modified() {
        let pool = synthetic_pool();
        let live = trained_classifier();
        let (nham, nspam) = (live.nham(), live.nspam());
        let words_before = live.word_info().clone();
        let probe = words("hamword", 0..50).into_iter();
        let score_before = live.spam_prob(probe);

        let _ = evaluate(&attack_candidate(), &pool, RoniLevel::Strict, 7);

        assert_eq!(live.nham(), nham);
        assert_eq!(live.nspam(), nspam);
        assert_eq!(live.word_info(), &words_before);
        assert!(
            (live.spam_prob(words("hamword", 0..50).into_iter()) - score_before).abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn evaluation_time_vs_requirement_5_9() {
        use std::time::Instant;

        let pool = synthetic_pool();
        let attack = attack_candidate();
        let spam = ordinary_spam();
        let runs = 20_u32;

        let time_eval = |c: &HashSet<Vec<u8>>| {
            let start = Instant::now();
            for seed in 0..runs {
                let _ = evaluate(c, &pool, RoniLevel::Lenient, u64::from(seed) + 1);
            }
            start.elapsed() / runs
        };
        let spam_eval = time_eval(&spam);
        let attack_eval = time_eval(&attack);

        // Baseline: learn one ordinary spam message into the live classifier
        // (the part of the disabled path that RONI sits in front of).
        let mut clf = trained_classifier();
        let start = Instant::now();
        for _ in 0..runs {
            clf.learn(spam.iter().cloned(), true);
        }
        let learn = start.elapsed() / runs;

        println!(
            "RONI timing ({}): evaluate ordinary spam = {spam_eval:?}, attack = {attack_eval:?}, \
             plain learn = {learn:?}; 1,000 spam ≈ {:?} with RONI",
            if cfg!(debug_assertions) { "debug" } else { "release" },
            spam_eval * 1_000
        );
        // Sanity bound only; the 5.9 comparison is recorded in design.md.
        assert!(spam_eval.as_secs() < 5);
    }

    #[test]
    fn ratio_guard_skipped_on_untrained_classifier() {
        let clf = Classifier::with_defaults();
        let small = words("w", 0..50);
        for level in LEVELS {
            let cfg = RoniConfig::for_level(level);
            assert!(TokenGuard::check(&small, &clf, &cfg).is_ok());
        }

        // Fewer than `min_trained_for_ratio` messages: ham-only candidate still passes.
        let mut young = Classifier::with_defaults();
        for _ in 0..10 {
            young.learn(words("hamword", 0..100).into_iter(), false);
        }
        let candidate = words("hamword", 0..60);
        for level in LEVELS {
            let cfg = RoniConfig::for_level(level);
            assert!(TokenGuard::check(&candidate, &young, &cfg).is_ok());
        }
    }
}

#[cfg(test)]
mod pool_serialization_tests {
    use super::*;
    use proptest::prelude::*;

    fn sample_pool() -> SamplePool {
        let mut p = SamplePool::new();
        p.add(vec![b"hello".to_vec(), b"world".to_vec()], false);
        p.add(vec![], false);
        p.add(vec![b"buy".to_vec(), b"now".to_vec(), b"".to_vec()], true);
        p
    }

    fn header(ham: u32, spam: u32) -> Vec<u8> {
        let mut v = b"RONI\x01".to_vec();
        v.extend_from_slice(&ham.to_le_bytes());
        v.extend_from_slice(&spam.to_le_bytes());
        v
    }

    #[test]
    fn round_trip_preserves_pool() {
        let p = sample_pool();
        assert_eq!(SamplePool::from_bytes(&p.to_bytes()).unwrap(), p);
    }

    #[test]
    fn empty_pool_round_trips() {
        let p = SamplePool::new();
        let bytes = p.to_bytes();
        assert_eq!(bytes.len(), 13);
        assert_eq!(SamplePool::from_bytes(&bytes).unwrap(), p);
    }

    #[test]
    fn pool_is_bounded_per_class_and_replaces_oldest() {
        let mut p = SamplePool::new();
        for i in 0..(POOL_CAP_PER_CLASS + 25) {
            p.add(vec![format!("h{i}").into_bytes()], false);
        }
        p.add(vec![b"s0".to_vec()], true);
        assert_eq!(p.counts(), (POOL_CAP_PER_CLASS, 1));
        assert_eq!(p.ham().front().unwrap()[0], b"h25".to_vec());
        assert_eq!(
            p.ham().back().unwrap()[0],
            format!("h{}", POOL_CAP_PER_CLASS + 24).into_bytes()
        );
        let back = SamplePool::from_bytes(&p.to_bytes()).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn every_truncated_prefix_is_an_error() {
        let bytes = sample_pool().to_bytes();
        for n in 0..bytes.len() {
            assert!(
                SamplePool::from_bytes(&bytes[..n]).is_err(),
                "prefix of length {n} parsed"
            );
        }
    }

    #[test]
    fn garbage_input_is_rejected() {
        assert!(SamplePool::from_bytes(b"").is_err());
        assert!(SamplePool::from_bytes(b"not a pool at all, just text").is_err());
        assert!(SamplePool::from_bytes(&[0xFF; 64]).is_err());
    }

    #[test]
    fn bad_magic_and_version() {
        let mut bytes = sample_pool().to_bytes();
        bytes[0] = b'X';
        assert_eq!(SamplePool::from_bytes(&bytes), Err(PoolError::BadMagic));
        let mut bytes = sample_pool().to_bytes();
        bytes[4] = 2;
        assert_eq!(
            SamplePool::from_bytes(&bytes),
            Err(PoolError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = sample_pool().to_bytes();
        bytes.push(0);
        assert_eq!(SamplePool::from_bytes(&bytes), Err(PoolError::TrailingData));
    }

    #[test]
    fn oversized_declared_counts_are_rejected() {
        // Set counts over the per-class bound.
        assert_eq!(
            SamplePool::from_bytes(&header(POOL_CAP_PER_CLASS as u32 + 1, 0)),
            Err(PoolError::TooManySets)
        );
        assert_eq!(
            SamplePool::from_bytes(&header(0, u32::MAX)),
            Err(PoolError::TooManySets)
        );
        // Token count larger than the remaining bytes could hold.
        let mut b = header(1, 0);
        b.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(SamplePool::from_bytes(&b), Err(PoolError::BadLength));
        let mut b = header(1, 0);
        b.extend_from_slice(&1000u32.to_le_bytes());
        assert_eq!(SamplePool::from_bytes(&b), Err(PoolError::BadLength));
        // Token length over the limit.
        let mut b = header(1, 0);
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&(POOL_MAX_TOKEN_LEN as u32 + 1).to_le_bytes());
        assert_eq!(SamplePool::from_bytes(&b), Err(PoolError::BadLength));
        // Token length beyond the data.
        let mut b = header(1, 0);
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&10u32.to_le_bytes());
        assert_eq!(SamplePool::from_bytes(&b), Err(PoolError::Truncated));
    }

    fn token_set() -> impl Strategy<Value = Vec<Vec<u8>>> {
        prop::collection::vec(prop::collection::vec(any::<u8>(), 0..24), 0..12)
    }

    fn pool_strategy() -> impl Strategy<Value = SamplePool> {
        (
            prop::collection::vec(token_set(), 0..=POOL_CAP_PER_CLASS.min(30)),
            prop::collection::vec(token_set(), 0..=POOL_CAP_PER_CLASS.min(30)),
        )
            .prop_map(|(ham, spam)| {
                let mut p = SamplePool::new();
                for s in ham {
                    p.add(s, false);
                }
                for s in spam {
                    p.add(s, true);
                }
                p
            })
    }

    proptest! {
        /// **Validates: Requirements 6.2, 6.3**
        #[test]
        fn prop_round_trip(p in pool_strategy()) {
            prop_assert_eq!(SamplePool::from_bytes(&p.to_bytes()).unwrap(), p);
        }

        /// **Validates: Requirements 6.4**
        #[test]
        fn prop_arbitrary_bytes_never_panic(data in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = SamplePool::from_bytes(&data);
        }

        /// **Validates: Requirements 6.4**
        #[test]
        fn prop_mutated_valid_bytes_never_panic(
            p in pool_strategy(),
            idx in any::<prop::sample::Index>(),
            val in any::<u8>(),
        ) {
            let mut bytes = p.to_bytes();
            let i = idx.index(bytes.len());
            bytes[i] = val;
            let _ = SamplePool::from_bytes(&bytes);
        }
    }
}
