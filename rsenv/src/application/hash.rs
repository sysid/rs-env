//! Content hashing for staleness detection
//!
//! Provides SHA-256 based content hashing for detecting when plaintext files
//! have changed since their last encryption.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::application::{ApplicationError, ApplicationResult};
use crate::infrastructure::traits::FileSystem;

/// Compute 8-character hex hash of content (first 32 bits of SHA-256).
///
/// # Arguments
/// * `content` - Byte slice to hash
///
/// # Returns
/// 8-character lowercase hex string (e.g., "a1b2c3d4")
pub fn content_hash(content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    let result = hasher.finalize();
    // First 4 bytes = 8 hex characters
    hex::encode(&result[..4])
}

/// Compute hash of file contents.
///
/// # Arguments
/// * `path` - Path to file
///
/// # Returns
/// 8-character hex hash of file content
pub fn file_hash(path: &Path) -> ApplicationResult<String> {
    let content = std::fs::read(path).map_err(|e| ApplicationError::OperationFailed {
        context: format!("read file for hashing: {}", path.display()),
        source: Box::new(e),
    })?;
    Ok(content_hash(&content))
}

/// Parse an encrypted filename to extract the original name and hash.
///
/// Pattern: `{name}.{hash8}.enc` where hash8 is exactly 8 hex characters.
///
/// # Arguments
/// * `enc_path` - Path to encrypted file
///
/// # Returns
/// Some((original_filename, hash)) or None if pattern doesn't match
///
/// # Examples
/// ```
/// use std::path::Path;
/// use rsenv::application::hash::parse_encrypted_filename;
///
/// let result = parse_encrypted_filename(Path::new("secrets.env.a1b2c3d4.enc"));
/// assert_eq!(result, Some(("secrets.env".to_string(), "a1b2c3d4".to_string())));
///
/// let result = parse_encrypted_filename(Path::new("secrets.env.enc"));
/// assert_eq!(result, None); // Old format, no hash
/// ```
pub fn parse_encrypted_filename(enc_path: &Path) -> Option<(String, String)> {
    let filename = enc_path.file_name()?.to_str()?;

    // Must end with .enc
    let without_enc = filename.strip_suffix(".enc")?;

    // Must have a hash component (8 hex chars) before .enc
    // Pattern: {name}.{hash8}
    let last_dot = without_enc.rfind('.')?;
    let hash = &without_enc[last_dot + 1..];

    // Validate hash is exactly 8 hex characters
    if hash.len() != 8 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }

    let name = &without_enc[..last_dot];
    if name.is_empty() {
        return None;
    }

    Some((name.to_string(), hash.to_lowercase()))
}

/// Check if a filename matches the old encryption format (without hash).
///
/// Old format: `{name}.enc` (no hash component)
/// New format: `{name}.{hash8}.enc`
///
/// # Arguments
/// * `enc_path` - Path to encrypted file
///
/// # Returns
/// true if this is the old format (needs migration)
pub fn is_old_enc_format(enc_path: &Path) -> bool {
    let filename = match enc_path.file_name().and_then(|f| f.to_str()) {
        Some(f) => f,
        None => return false,
    };

    // Must end with .enc
    if !filename.ends_with(".enc") {
        return false;
    }

    // If we can parse it as new format, it's not old format
    if parse_encrypted_filename(enc_path).is_some() {
        return false;
    }

    // Old format: just {name}.enc
    true
}

/// Generate encrypted filename with embedded hash.
///
/// # Arguments
/// * `plaintext` - Path to plaintext file
/// * `hash` - 8-character hex hash
///
/// # Returns
/// Path with format `{name}.{hash}.enc`
///
/// # Examples
/// ```
/// use std::path::Path;
/// use rsenv::application::hash::encrypted_filename;
///
/// let result = encrypted_filename(Path::new("secrets.env"), "a1b2c3d4");
/// assert_eq!(result.file_name().unwrap().to_str().unwrap(), "secrets.env.a1b2c3d4.enc");
/// ```
pub fn encrypted_filename(plaintext: &Path, hash: &str) -> PathBuf {
    let name = plaintext.file_name().unwrap().to_str().unwrap();
    plaintext.with_file_name(format!("{}.{}.enc", name, hash))
}

/// Encrypted versions of `plaintext` that sit next to it, sorted.
///
/// Matches `{name}.{hash}.enc` and the old `{name}.enc`, and nothing else: a
/// `{name}.local.{hash}.enc` belongs to a different plaintext. The plaintext itself
/// need not exist - after `sops clean` only its ciphertext is left.
///
/// Uses `walkdir` directly because `FileSystem` has no `read_dir`.
pub fn encrypted_siblings(plaintext: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (
        plaintext.parent(),
        plaintext.file_name().and_then(|n| n.to_str()),
    ) else {
        return Vec::new();
    };

    let mut found: Vec<PathBuf> = walkdir::WalkDir::new(parent)
        .min_depth(1)
        .max_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .filter(|path| match parse_encrypted_filename(path) {
            Some((parsed_name, _)) => parsed_name == name,
            None => {
                is_old_enc_format(path)
                    && path.file_name().and_then(|n| n.to_str()) == Some(&format!("{name}.enc"))
            }
        })
        .collect();
    found.sort();
    found
}

/// Content identity of a file or directory tree: full SHA-256, hex.
///
/// Covers every entry's relative path, kind (file, directory, symlink), file bytes and
/// symlink target, so it changes for any content change, rename, added empty directory or
/// retargeted link, and for nothing else (not for mtimes or creation order). Symlinks are
/// hashed by target and never followed: vault copies carry relative links that only
/// resolve at the project location.
///
/// ponytail: re-reads every byte of the tree on each call, so cost is linear in content
/// size. Fine for today's swap entries; if that ever hurts, cache per-file hashes keyed by
/// (path, size, mtime).
pub fn tree_hash(fs: &dyn FileSystem, root: &Path) -> ApplicationResult<String> {
    let mut hasher = Sha256::new();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(false)
        .sort_by_file_name()
        .into_iter();

    for entry in walker {
        let entry = entry.map_err(|e| ApplicationError::OperationFailed {
            context: format!("walk {} for hashing", root.display()),
            source: Box::new(std::io::Error::other(e.to_string())),
        })?;
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap_or(path);

        let (kind, payload): (&[u8], Vec<u8>) = if fs.is_symlink(path) {
            let target = fs
                .read_link(path)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("read symlink for hashing: {}", path.display()),
                    source: Box::new(e),
                })?;
            (b"l", target.as_os_str().as_encoded_bytes().to_vec())
        } else if fs.is_dir(path) {
            (b"d", Vec::new())
        } else {
            let bytes = fs
                .read_bytes(path)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("read file for hashing: {}", path.display()),
                    source: Box::new(e),
                })?;
            (b"f", Sha256::digest(&bytes).to_vec())
        };

        // Length-prefixed fields: no path or payload can forge an entry boundary.
        for field in [kind, relative.as_os_str().as_encoded_bytes(), &payload] {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field);
        }
    }

    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_content_hash_deterministic() {
        let hash1 = content_hash(b"hello world");
        let hash2 = content_hash(b"hello world");
        assert_eq!(hash1, hash2);
        assert_eq!(hash1.len(), 8);
    }

    #[test]
    fn test_content_hash_different_content() {
        let hash1 = content_hash(b"hello");
        let hash2 = content_hash(b"world");
        assert_ne!(hash1, hash2);
    }

    #[test]
    fn test_parse_encrypted_filename_new_format() {
        let path = Path::new("/vault/secrets.env.a1b2c3d4.enc");
        let result = parse_encrypted_filename(path);
        assert_eq!(
            result,
            Some(("secrets.env".to_string(), "a1b2c3d4".to_string()))
        );
    }

    #[test]
    fn test_parse_encrypted_filename_old_format() {
        let path = Path::new("/vault/secrets.env.enc");
        let result = parse_encrypted_filename(path);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_encrypted_filename_invalid_hash() {
        // Too short
        let path = Path::new("/vault/secrets.env.a1b2.enc");
        assert_eq!(parse_encrypted_filename(path), None);

        // Too long
        let path = Path::new("/vault/secrets.env.a1b2c3d4e5.enc");
        assert_eq!(parse_encrypted_filename(path), None);

        // Non-hex
        let path = Path::new("/vault/secrets.env.ghijklmn.enc");
        assert_eq!(parse_encrypted_filename(path), None);
    }

    #[test]
    fn test_is_old_enc_format() {
        assert!(is_old_enc_format(Path::new("secrets.env.enc")));
        assert!(!is_old_enc_format(Path::new("secrets.env.a1b2c3d4.enc")));
        assert!(!is_old_enc_format(Path::new("secrets.env")));
    }

    #[test]
    fn test_encrypted_filename() {
        let path = Path::new("/vault/secrets.env");
        let result = encrypted_filename(path, "a1b2c3d4");
        assert_eq!(result, Path::new("/vault/secrets.env.a1b2c3d4.enc"));
    }

    #[test]
    fn given_new_and_old_format_ciphertexts_when_encrypted_siblings_then_both_found() {
        let temp = tempfile::TempDir::new().unwrap();
        let plaintext = temp.path().join("secrets.env");
        std::fs::write(&plaintext, "x").unwrap();
        std::fs::write(temp.path().join("secrets.env.a1b2c3d4.enc"), "c").unwrap();
        std::fs::write(temp.path().join("secrets.env.enc"), "c").unwrap();

        let found = encrypted_siblings(&plaintext);

        assert_eq!(
            found,
            vec![
                temp.path().join("secrets.env.a1b2c3d4.enc"),
                temp.path().join("secrets.env.enc"),
            ]
        );
    }

    #[test]
    fn given_ciphertext_of_longer_name_when_encrypted_siblings_then_not_matched() {
        let temp = tempfile::TempDir::new().unwrap();
        let plaintext = temp.path().join("secrets.env");
        std::fs::write(temp.path().join("secrets.env.local.a1b2c3d4.enc"), "c").unwrap();
        std::fs::write(temp.path().join("secrets.env.local.enc"), "c").unwrap();

        assert!(encrypted_siblings(&plaintext).is_empty());
    }

    #[test]
    fn given_only_ciphertext_left_when_encrypted_siblings_then_found_without_plaintext() {
        let temp = tempfile::TempDir::new().unwrap();
        let plaintext = temp.path().join("id_rsa");
        std::fs::write(temp.path().join("id_rsa.0badcafe.enc"), "c").unwrap();

        assert_eq!(
            encrypted_siblings(&plaintext),
            vec![temp.path().join("id_rsa.0badcafe.enc")]
        );
    }

    #[test]
    fn given_missing_parent_dir_when_encrypted_siblings_then_empty() {
        let temp = tempfile::TempDir::new().unwrap();
        let plaintext = temp.path().join("nope/secrets.env");

        assert!(encrypted_siblings(&plaintext).is_empty());
    }
}
