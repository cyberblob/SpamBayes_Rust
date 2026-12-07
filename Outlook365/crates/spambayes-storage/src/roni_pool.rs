//! File persistence for the RONI [`SamplePool`] (`roni_pool.bin`).
//!
//! The byte format lives in `spambayes-core`; this module only reads and
//! writes the file. Loading never fails: a missing or corrupt file yields an
//! empty pool plus a message the caller can log.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use spambayes_core::roni::SamplePool;

use crate::safe_write::safe_write;
use crate::StorageError;

/// File name of the pool inside `%LOCALAPPDATA%\SpamBayes\`.
pub const POOL_FILE_NAME: &str = "roni_pool.bin";

/// Upper bound on the file size read from disk (guards against huge files).
const MAX_POOL_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Load the pool from `path`.
///
/// Returns the pool and an optional note for the log. A missing file gives an
/// empty pool and no note. An unreadable or corrupt file gives an empty pool
/// and a note describing the problem. Never panics.
#[must_use]
pub fn load_pool(path: &Path) -> (SamplePool, Option<String>) {
    match fs::metadata(path) {
        Ok(m) if m.len() > MAX_POOL_FILE_BYTES => {
            return (
                SamplePool::new(),
                Some(format!(
                    "RONI pool file {} too large ({} bytes); starting empty",
                    path.display(),
                    m.len()
                )),
            );
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return (SamplePool::new(), None),
        Err(e) => {
            return (
                SamplePool::new(),
                Some(format!("RONI pool file {} unreadable: {e}; starting empty", path.display())),
            );
        }
    }
    match fs::read(path) {
        Ok(bytes) => match SamplePool::from_bytes(&bytes) {
            Ok(pool) => (pool, None),
            Err(e) => (
                SamplePool::new(),
                Some(format!("RONI pool file {} corrupt: {e}; starting empty", path.display())),
            ),
        },
        Err(e) => (
            SamplePool::new(),
            Some(format!("RONI pool file {} unreadable: {e}; starting empty", path.display())),
        ),
    }
}

/// Save the pool to `path` atomically.
///
/// # Errors
///
/// Returns [`StorageError`] when the file cannot be written.
pub fn save_pool(path: &Path, pool: &SamplePool) -> Result<(), StorageError> {
    safe_write(path, &pool.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_file_gives_empty_pool_without_note() {
        let dir = TempDir::new().unwrap();
        let (pool, note) = load_pool(&dir.path().join(POOL_FILE_NAME));
        assert_eq!(pool.counts(), (0, 0));
        assert!(note.is_none());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(POOL_FILE_NAME);
        let mut pool = SamplePool::new();
        pool.add(vec![b"a".to_vec(), b"b".to_vec()], false);
        pool.add(vec![b"spam".to_vec()], true);
        save_pool(&path, &pool).unwrap();
        let (loaded, note) = load_pool(&path);
        assert!(note.is_none());
        assert_eq!(loaded, pool);
    }

    #[test]
    fn truncated_file_gives_empty_pool_and_note() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(POOL_FILE_NAME);
        let mut pool = SamplePool::new();
        pool.add(vec![b"a".to_vec()], true);
        let bytes = pool.to_bytes();
        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        let (loaded, note) = load_pool(&path);
        assert_eq!(loaded.counts(), (0, 0));
        assert!(note.is_some());
    }

    #[test]
    fn save_overwrites_existing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(POOL_FILE_NAME);
        let mut pool = SamplePool::new();
        pool.add(vec![b"a".to_vec()], false);
        save_pool(&path, &pool).unwrap();
        pool.add(vec![b"b".to_vec()], true);
        save_pool(&path, &pool).unwrap();
        assert_eq!(load_pool(&path).0, pool);
    }

    #[test]
    fn corrupt_file_gives_empty_pool_and_note() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(POOL_FILE_NAME);
        fs::write(&path, b"garbage").unwrap();
        let (pool, note) = load_pool(&path);
        assert_eq!(pool.counts(), (0, 0));
        assert!(note.unwrap().contains("corrupt"));
    }
}
