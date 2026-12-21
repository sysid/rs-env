//! The swap lock: content of `swap/<entry>@@<host>@@rsenv_active`.
//!
//! A lock marks an entry as swapped in on the host named in its file name. It is committed
//! to the vault repo, so another machine sharing the vault sees it and refuses to swap the
//! entry. It also records the content hash of the vault copy as of the last swap-in or
//! sync: when the hash no longer matches, something other than rsenv changed the vault copy
//! (an edit, a `git pull`), and syncing over it would lose that change.

/// Lock-format version; a lock of any other version does not parse.
const VERSION: u32 = 2;

const HEADER: &str = "# rsenv swap lock - do not edit.\n\
# Marks this entry as swapped in on the host named in the file name. vault_hash is the\n\
# content hash of the vault copy at the last swap-in or sync.\n";

/// Parsed content of a swap lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapLock {
    /// `tree_hash` of the vault copy at the last swap-in or sync (SHA-256, hex).
    pub vault_hash: String,
}

impl SwapLock {
    pub fn new(vault_hash: String) -> Self {
        Self { vault_hash }
    }

    /// The file content.
    pub fn render(&self) -> String {
        format!(
            "{HEADER}version = {VERSION}\nvault_hash = {}\n",
            self.vault_hash
        )
    }

    /// Parse file content; `None` unless it is a complete lock of the current version.
    pub fn parse(text: &str) -> Option<Self> {
        let mut version = None;
        let mut vault_hash = None;
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            match key.trim() {
                "version" => version = value.trim().parse::<u32>().ok(),
                "vault_hash" => vault_hash = Some(value.trim().to_string()),
                _ => return None,
            }
        }
        let vault_hash = vault_hash?;
        let is_sha256_hex =
            vault_hash.len() == 64 && vault_hash.chars().all(|c| c.is_ascii_hexdigit());
        (version == Some(VERSION) && is_sha256_hex).then_some(Self { vault_hash })
    }
}
