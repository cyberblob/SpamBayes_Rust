//! Reader for Python `dumbdbm` databases (`<base>.dir` + `<base>.dat`).
//!
//! The Python `SpamBayes` Outlook add-in stores its classifier with the `dbm`
//! storage type. On Windows, where no `gdbm`/`ndbm` is available, Python falls
//! back to `dbm.dumb`:
//!
//! - `<base>.dir` is a Latin-1 text file with one line per record:
//!   `'key', (offset, size)` where `'key'` is a Python string literal.
//! - `<base>.dat` holds the values; each record starts at `offset` and is
//!   `size` bytes long (offsets are 512-byte aligned).
//!
//! Token values are pickles of `(spamcount, hamcount)`. The special key
//! `saved state` holds a pickle of `(version, nspam, nham)`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use spambayes_core::WordInfo;

use crate::pickle::PickleImporter;
use crate::traits::ClassifierState;
use crate::StorageError;

/// Key under which the classifier stores `(version, nspam, nham)`.
const STATE_KEY: &[u8] = b"saved state";

/// Pickle version written by the Python classifier.
const PICKLE_VERSION: i64 = 5;

/// One `(key, value)` record of a dumbdbm database.
pub type Record = (Vec<u8>, Vec<u8>);

/// Read every record of a dumbdbm database.
///
/// `base` is the path without the `.dir` / `.dat` suffix.
///
/// # Errors
///
/// Returns an error if either file is unreadable or the index is malformed.
pub fn read_dumbdbm(base: &Path) -> Result<Vec<Record>, StorageError> {
    let dir_path = with_suffix(base, ".dir");
    let dat_path = with_suffix(base, ".dat");
    let dir_bytes = fs::read(&dir_path)?;
    let dat = fs::read(&dat_path)?;

    // The index is Latin-1: each byte is one character.
    let dir_text: String = dir_bytes.iter().map(|&b| char::from(b)).collect();

    let mut records = Vec::new();
    for (lineno, line) in dir_text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, pos, size) = parse_index_line(line).ok_or_else(|| {
            StorageError::Corrupted(format!(
                "{}: malformed index line {}",
                dir_path.display(),
                lineno + 1
            ))
        })?;
        let end = pos.checked_add(size).filter(|&e| e <= dat.len()).ok_or_else(|| {
            StorageError::Corrupted(format!(
                "{}: record {} points past end of data file",
                dir_path.display(),
                lineno + 1
            ))
        })?;
        records.push((key, dat[pos..end].to_vec()));
    }
    Ok(records)
}

/// Import a Python classifier stored in a dumbdbm database.
///
/// # Errors
///
/// Returns an error if the database cannot be read or has no `saved state`
/// record of the expected version.
pub fn import_dumbdbm_classifier(
    base: &Path,
) -> Result<(ClassifierState, HashMap<Vec<u8>, WordInfo>), StorageError> {
    let records = read_dumbdbm(base)?;
    let mut state: Option<ClassifierState> = None;
    let mut tokens = HashMap::with_capacity(records.len());

    for (key, value) in records {
        if key == STATE_KEY {
            let t = PickleImporter::parse_int_tuple(&value)?;
            if t.len() != 3 || t[0] != PICKLE_VERSION {
                return Err(StorageError::Corrupted(format!(
                    "unexpected classifier state record {t:?}"
                )));
            }
            state = Some(ClassifierState {
                nspam: u64::try_from(t[1]).unwrap_or(0),
                nham: u64::try_from(t[2]).unwrap_or(0),
                version: u32::try_from(PICKLE_VERSION).unwrap_or(5),
            });
        } else {
            // Skip a record we cannot decode rather than failing the import.
            let Ok(t) = PickleImporter::parse_int_tuple(&value) else {
                continue;
            };
            if t.len() == 2 {
                tokens.insert(
                    key,
                    WordInfo {
                        spam_count: u32::try_from(t[0]).unwrap_or(0),
                        ham_count: u32::try_from(t[1]).unwrap_or(0),
                    },
                );
            }
        }
    }

    let state = state.ok_or_else(|| {
        StorageError::Corrupted("dumbdbm database has no 'saved state' record".to_string())
    })?;
    Ok((state, tokens))
}

fn with_suffix(base: &Path, suffix: &str) -> std::path::PathBuf {
    let mut s = base.as_os_str().to_os_string();
    s.push(suffix);
    s.into()
}

/// Parse `'key', (pos, size)` into the key bytes and location.
fn parse_index_line(line: &str) -> Option<(Vec<u8>, usize, usize)> {
    let chars: Vec<char> = line.chars().collect();
    let (key, i) = parse_py_str(&chars)?;
    // Expect `, (pos, size)`.
    let rest: String = chars[i..].iter().collect();
    let rest = rest.trim();
    let rest = rest.strip_prefix(',')?.trim();
    let rest = rest.strip_prefix('(')?.strip_suffix(')')?;
    let mut parts = rest.split(',');
    let pos = parts.next()?.trim().parse().ok()?;
    let size = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((key, pos, size))
}

/// Parse a Python string literal at the start of `chars`.
///
/// Returns the decoded bytes (each character is a Latin-1 byte, or a code
/// point written with `\x`, `\u` or `\U` escapes that is encoded as UTF-8
/// when above 0xFF) and the index just past the closing quote.
fn parse_py_str(chars: &[char]) -> Option<(Vec<u8>, usize)> {
    let quote = *chars.first()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let mut out = Vec::new();
    let mut pos = 1;
    while pos < chars.len() {
        let ch = chars[pos];
        if ch == quote {
            return Some((out, pos + 1));
        }
        if ch != '\\' {
            push_char(&mut out, ch);
            pos += 1;
            continue;
        }
        pos += 1;
        let esc = *chars.get(pos)?;
        pos += 1;
        match esc {
            '\\' | '\'' | '"' => push_char(&mut out, esc),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'a' => out.push(7),
            'b' => out.push(8),
            'f' => out.push(12),
            'v' => out.push(11),
            '0'..='7' => {
                // Up to three octal digits.
                let mut code = esc.to_digit(8)?;
                for _ in 0..2 {
                    match chars.get(pos).and_then(|d| d.to_digit(8)) {
                        Some(digit) => {
                            code = code * 8 + digit;
                            pos += 1;
                        }
                        None => break,
                    }
                }
                push_code(&mut out, code);
            }
            'x' | 'u' | 'U' => {
                let width = match esc {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let hex: String = chars.get(pos..pos + width)?.iter().collect();
                push_code(&mut out, u32::from_str_radix(&hex, 16).ok()?);
                pos += width;
            }
            _ => return None,
        }
    }
    None
}

fn push_char(out: &mut Vec<u8>, c: char) {
    push_code(out, u32::from(c));
}

fn push_code(out: &mut Vec<u8>, code: u32) {
    if let Ok(b) = u8::try_from(code) {
        out.push(b);
    } else if let Some(c) = char::from_u32(code) {
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_and_escaped_keys() {
        let (k, p, s) = parse_index_line("'impreza', (0, 10)").unwrap();
        assert_eq!((k.as_slice(), p, s), (&b"impreza"[..], 0, 10));

        let (k, p, s) = parse_index_line(r"'a\x96\\b\'c', (512, 114)").unwrap();
        assert_eq!(k, vec![b'a', 0x96, b'\\', b'b', b'\'', b'c']);
        assert_eq!((p, s), (512, 114));

        let (k, _, _) = parse_index_line(r#""it's", (0, 1)"#).unwrap();
        assert_eq!(k, b"it's".to_vec());
    }

    #[test]
    fn rejects_malformed_lines() {
        assert!(parse_index_line("'x' (0, 1)").is_none());
        assert!(parse_index_line("x, (0, 1)").is_none());
        assert!(parse_index_line("'x', (0)").is_none());
    }

    #[test]
    fn imports_database() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("db");
        // saved state = (5, 3, 7); token = (1, 2). Protocol 2 pickles.
        let state = [0x80, 2, b'K', 5, b'K', 3, b'K', 7, 0x87, b'q', 0, b'.'];
        let word = [0x80, 2, b'K', 1, b'K', 2, 0x86, b'q', 0, b'.'];
        let mut dat = vec![0u8; 1024];
        dat[..state.len()].copy_from_slice(&state);
        dat[512..512 + word.len()].copy_from_slice(&word);
        fs::write(with_suffix(&base, ".dat"), &dat).unwrap();
        fs::write(
            with_suffix(&base, ".dir"),
            format!(
                "'saved state', (0, {})\n'tok', (512, {})\n",
                state.len(),
                word.len()
            ),
        )
        .unwrap();

        let (st, tokens) = import_dumbdbm_classifier(&base).unwrap();
        assert_eq!((st.nspam, st.nham), (3, 7));
        assert_eq!(tokens.len(), 1);
        let w = tokens[&b"tok"[..]];
        assert_eq!((w.spam_count, w.ham_count), (1, 2));
    }
}
