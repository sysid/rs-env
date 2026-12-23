//! File swap-in/swap-out service
//!
//! Manages atomic file swapping between project and vault versions
//! with hostname-based conflict detection and state tracking.
//!
//! ## File State Diagrams
//!
//! ```text
//! SWAPPED OUT (normal state):
//! project/                          vault/swap/
//!   config.yml <- original            config.yml <- override version
//!
//! SWAPPED IN:
//! project/                          vault/swap/
//!   config.yml <- override (copy)     config.yml <- vault copy (canonical, committed)
//!                                     config.yml@@<host>@@rsenv_active <- lock
//!                                     config.yml.rsenv_original <- backup
//! ```
//!
//! The vault copy stays in place while swapped in; `swap sync` (also run by `swap out`
//! and `vault commit`) mirrors the project content back into it. The lock records the
//! vault copy's content hash at the last swap-in or sync, so a sync refuses to overwrite
//! a vault copy that changed behind rsenv's back. Nested entries are never swapped in at
//! the same time.
//!
//! ## Dot-file Handling
//!
//! Dot-files (`.gitignore`, `.envrc`, etc.) are neutralized in the vault to
//! prevent them from having active effects. The naming convention is:
//! - `.gitignore` → `dot.gitignore` (neutralized)
//! - `.hidden/` → `dot.hidden/` (neutralized directory)

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tracing::debug;
use walkdir::WalkDir;

use crate::application::dotfile::{
    is_dotfile, neutralize_name, neutralize_path, restore_name, restore_path,
};
use crate::application::hash::{encrypted_siblings, parse_encrypted_filename, tree_hash};
use crate::application::parse_rsenv_metadata;
use crate::application::services::VaultService;
use crate::application::swap_lock::SwapLock;
use crate::application::{ApplicationError, ApplicationResult, DeleteProblem, IoResultExt};
use crate::cli::output;
use crate::config::Settings;
use crate::domain::{expand_env_vars, SwapFile, SwapState, Vault, VaultSwapStatus};
use crate::infrastructure::traits::FileSystem;

/// How a path changed relative to the swap-in baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapChangeKind {
    /// Present in the project, absent from the baseline.
    Added,
    /// Present in the baseline, absent from the project.
    Deleted,
    /// Content (or symlink target) differs.
    Modified,
    /// Changed between file, directory and symlink.
    TypeChanged,
}

/// One changed path inside a swapped-in entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapChange {
    /// Path relative to the swapped entry root, in PROJECT-side (restored) naming.
    /// Empty when the swapped entry is itself a file or symlink.
    pub relative_path: PathBuf,
    /// Absolute path in the project. Does not exist for `Deleted`.
    pub project_path: PathBuf,
    /// Absolute path of the baseline copy. Does not exist for `Added`.
    /// Opaque to callers - do not parse it.
    pub baseline_path: PathBuf,
    pub kind: SwapChangeKind,
    /// True when either side is non-UTF-8 or contains NUL, so a patch must not be rendered.
    pub is_binary: bool,
}

/// Diff of one swapped-in entry against its swap-in baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapEntryDiff {
    /// Swapped entry root in the project (file, directory or symlink).
    pub project_path: PathBuf,
    /// Host that performed the swap-in.
    pub hostname: String,
    /// Empty means clean.
    pub changes: Vec<SwapChange>,
    /// The swapped entry is missing from the project entirely - an interrupted swap-in,
    /// or a manual deletion. Reported as one fact rather than N deletions.
    pub project_root_missing: bool,
    /// The vault copy changed since the last swap-in or sync: the next sync would refuse.
    pub vault_changed: bool,
}

/// Result of `swap out --global`.
#[derive(Debug, Default)]
pub struct GlobalSwapOut {
    /// Vaults whose entries (swapped in by this host) were swapped out
    pub swapped_out: Vec<VaultSwapStatus>,
    /// Vaults that failed, by vault directory name; each is left swapped in
    pub failures: Vec<(String, ApplicationError)>,
}

/// A vault found under the vaults directory, with the project it records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedVault {
    /// Vault directory name (`<name>-<id>`)
    pub vault_id: String,
    pub vault_path: PathBuf,
    /// `sourceDir` from the vault's metadata; may no longer exist
    pub project_path: PathBuf,
}

/// How a vault relates to its project, for `vault list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VaultLinkState {
    /// The recorded project exists and its `.envrc` leads to this vault
    Ok,
    /// Nothing exists at the recorded project path: moved or deleted
    Moved,
    /// The recorded project exists, but its `.envrc` does not lead to this vault
    Unlinked,
    /// No `dot.envrc` with an rsenv section, so no project is recorded
    Unknown,
}

/// One line of `vault list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultListing {
    /// Vault directory name (`<name>-<id>`)
    pub vault_id: String,
    pub vault_path: PathBuf,
    /// Recorded project path; `None` if the state is `Unknown`
    pub project_path: Option<PathBuf>,
    pub state: VaultLinkState,
    /// Swap entries swapped in, on any host
    pub swapped_in: usize,
    /// Swapped-out files
    pub swapped_out: usize,
}

/// One validated entry of a `swap delete`: everything `apply_delete` needs, so the CLI
/// can show the plan and ask before anything changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapDeletion {
    /// Absolute project path.
    pub project_path: PathBuf,
    /// Project-relative path in PROJECT-side naming, as the user named it.
    pub relative: PathBuf,
    /// Vault override path (`swap/<neutralized>`). Absent while swapped in.
    pub vault_path: PathBuf,
    /// Whether the override itself exists in the vault.
    pub has_override: bool,
    /// Backup of the project original, when present.
    pub backup_path: Option<PathBuf>,
    /// Sentinel of a swap-in on THIS host. Other hosts are refused during planning.
    pub sentinel_path: Option<PathBuf>,
    /// Ciphertexts of the override (`<name>.<hash>.enc`).
    pub encrypted: Vec<PathBuf>,
    /// Swapped in and edited since: those edits never reached the vault and are lost.
    pub modified: bool,
}

impl SwapDeletion {
    pub fn swapped_in(&self) -> bool {
        self.sentinel_path.is_some()
    }
}

/// A sentinel found in a vault's `swap/` directory.
///
/// A sentinel marks a swapped-IN entry. Its name is
/// `<neutralized_base>@@<hostname>@@rsenv_active` and it holds a byte copy of the vault
/// override as it stood at swap-in time, so it is the baseline for `diff`.
#[derive(Debug, Clone)]
struct SentinelEntry {
    /// Absolute path of the sentinel itself.
    sentinel_path: PathBuf,
    /// Path of the un-suffixed override relative to `swap/`. Still NEUTRALIZED.
    vault_relative: PathBuf,
    /// Host that performed the swap-in.
    hostname: String,
}

/// Git's heuristic: NUL in the leading block, or content that is not valid UTF-8.
///
/// Public so the patch renderer uses the same definition that populated
/// [`SwapChange::is_binary`] - the two must never disagree.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0) || std::str::from_utf8(bytes).is_err()
}

/// File swap-in/swap-out service.
pub struct SwapService {
    fs: Arc<dyn FileSystem>,
    vault_service: Arc<VaultService>,
    #[allow(dead_code)] // May be used for future configuration
    settings: Arc<Settings>,
}

impl SwapService {
    /// Create a new swap service.
    pub fn new(
        fs: Arc<dyn FileSystem>,
        vault_service: Arc<VaultService>,
        settings: Arc<Settings>,
    ) -> Self {
        Self {
            fs,
            vault_service,
            settings,
        }
    }

    // ============================================================
    // Metadata validation
    // ============================================================

    /// Validate that vault metadata matches current project directory.
    /// Prints a colored warning if mismatch detected.
    fn validate_metadata(&self, vault: &Vault, project_dir: &Path) {
        let dot_envrc_path = vault.path.join("dot.envrc");
        let content = match self.fs.read_to_string(&dot_envrc_path) {
            Ok(c) => c,
            Err(_) => return, // Can't read, skip validation
        };

        let metadata = match parse_rsenv_metadata(&content) {
            Some(m) => m,
            None => return, // No metadata, skip validation
        };

        let stored_path = PathBuf::from(expand_env_vars(&metadata.source_dir));
        if stored_path != project_dir {
            output::warning(&format!(
                "Vault metadata out of sync: sourceDir is '{}' but you're in '{}'.\n  \
                 Run: rsenv vault reconnect {}\n  \
                 Or manually update: {}/dot.envrc",
                stored_path.display(),
                project_dir.display(),
                dot_envrc_path.display(),
                vault.path.display()
            ));
        }
    }

    /// Wake direnv so every shell sitting in the project re-derives `RSENV_SWAPPED`.
    ///
    /// A swap run in one shell cannot write another shell's environment, so the state
    /// consumers see (starship, guard functions) is whatever direnv exported last. direnv
    /// re-evaluates when a watched file's mtime changes and always watches the project's
    /// `.envrc` - a symlink to this vault's `dot.envrc`. Bumping the mtime is therefore
    /// the whole mechanism, and it is safe in both directions that matter: `direnv allow`
    /// is keyed on sha256(path + content), and SOPS staleness on content alone, so an
    /// unchanged byte stream keeps both intact.
    ///
    /// Best-effort: the swap itself already succeeded, so a failure here warns rather
    /// than turning a completed swap into an error.
    fn notify_direnv(&self, vault_path: &Path) {
        let dot_envrc = vault_path.join("dot.envrc");
        match self.fs.bump_mtime(&dot_envrc) {
            Ok(()) => debug!("notify_direnv: bumped mtime of {}", dot_envrc.display()),
            Err(e) => output::warning(&format!(
                "Could not refresh direnv for {}: {}.\n  \
                 RSENV_SWAPPED may be stale in open shells - run: direnv reload",
                dot_envrc.display(),
                e
            )),
        }
    }

    // ============================================================
    // Helper methods for vault paths
    // ============================================================

    /// Resolve a user-given swap path to `(absolute project path, path relative to project)`.
    ///
    /// With `to_project_name`, a path given by its vault name (`dot.x`, which tab completion
    /// against the vault offers) is mapped to its project-side name (`.x`) first, so that
    /// recording, backup, rename and status all agree on one path. A literal `dot.*` project
    /// name cannot be told apart from a neutralized one (`neutralize_name` is not injective);
    /// it maps to the dot-file, as `restore_dotfiles` already does inside swapped directories.
    fn resolve_entry(
        project_dir: &Path,
        file: &Path,
        to_project_name: bool,
    ) -> ApplicationResult<(PathBuf, PathBuf)> {
        // Sanitize trailing whitespace (NBSP from copy-paste) before anything else
        let project_file = if file.is_absolute() {
            sanitize_path(file)
        } else {
            sanitize_path(&project_dir.join(file))
        };
        let relative = project_file
            .strip_prefix(project_dir)
            .map_err(|_| ApplicationError::OperationFailed {
                context: format!(
                    "file {} is not within project {}",
                    project_file.display(),
                    project_dir.display()
                ),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "file not in project",
                )),
            })?
            .to_path_buf();
        let relative = if to_project_name {
            restore_path(&relative)
        } else {
            relative
        };
        Ok((project_dir.join(&relative), relative))
    }

    /// Write the lock for an entry whose vault copy is `vault_file`.
    fn write_lock(&self, lock_path: &Path, vault_file: &Path) -> ApplicationResult<()> {
        let hash = tree_hash(self.fs.as_ref(), vault_file)?;
        self.fs
            .ensure_parent(lock_path)
            .with_path_context("create lock parent for", lock_path)?;
        self.fs
            .write(lock_path, &SwapLock::new(hash).render())
            .with_path_context("write swap lock", lock_path)?;
        Ok(())
    }

    /// Read a lock; an unreadable or foreign-format entry is an error, never "unlocked".
    fn read_lock(&self, lock_path: &Path) -> ApplicationResult<SwapLock> {
        let text = if self.fs.is_dir(lock_path) {
            // An older rsenv's directory sentinel: a content copy, not a lock.
            None
        } else {
            Some(
                self.fs
                    .read_to_string(lock_path)
                    .with_path_context("read swap lock", lock_path)?,
            )
        };
        text.as_deref()
            .and_then(SwapLock::parse)
            .ok_or_else(|| ApplicationError::OperationFailed {
                context: format!(
                    "{} is not a swap lock of this rsenv version. Resolve a merge conflict in it, \
                 or swap the entry out with the rsenv that swapped it in; a file of that name \
                 inside a swap entry must be renamed",
                    lock_path.display()
                ),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid swap lock",
                )),
            })
    }

    /// Refuse an entry that lies inside, or contains, an entry that is swapped in.
    fn refuse_nested(&self, swap_dir: &Path, vault_relative: &Path) -> ApplicationResult<()> {
        let nested = self.find_sentinels(swap_dir)?.into_iter().find(|s| {
            s.vault_relative != vault_relative
                && (s.vault_relative.starts_with(vault_relative)
                    || vault_relative.starts_with(&s.vault_relative))
        });
        match nested {
            None => Ok(()),
            Some(other) => Err(ApplicationError::OperationFailed {
                context: format!(
                    "{} is nested with {}, which is swapped in (host '{}'). Nested entries \
                     cannot be swapped in at the same time: swap that one out first",
                    restore_path(vault_relative).display(),
                    restore_path(&other.vault_relative).display(),
                    other.hostname
                ),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "nested swap",
                )),
            }),
        }
    }

    /// Get sentinel path in vault for a file.
    /// Format: `vault/swap/<neutralized_rel_path>@@<hostname>@@rsenv_active`
    fn get_sentinel_path(swap_dir: &Path, relative: &Path, hostname: &str) -> PathBuf {
        let neutralized = neutralize_path(relative);
        let parent = swap_dir
            .join(&neutralized)
            .parent()
            .unwrap_or(swap_dir)
            .to_path_buf();
        let file_name = neutralized
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        parent.join(format!("{}@@{}@@rsenv_active", file_name, hostname))
    }

    /// Get backup path in vault for a file.
    /// Format: `vault/swap/<neutralized_rel_path>.rsenv_original`
    fn get_backup_path(swap_dir: &Path, relative: &Path) -> PathBuf {
        let neutralized = neutralize_path(relative);
        let parent = swap_dir
            .join(&neutralized)
            .parent()
            .unwrap_or(swap_dir)
            .to_path_buf();
        let file_name = neutralized
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        parent.join(format!("{}.rsenv_original", file_name))
    }

    /// Find any sentinel for a file (from any host) in vault.
    /// Returns `(sentinel_path, hostname)` if found.
    fn find_any_sentinel(&self, swap_dir: &Path, relative: &Path) -> Option<(PathBuf, String)> {
        let neutralized = neutralize_path(relative);
        let sentinel_dir = swap_dir.join(&neutralized).parent()?.to_path_buf();
        let base_name = neutralized.file_name()?.to_string_lossy().to_string();

        if !self.fs.exists(&sentinel_dir) {
            return None;
        }

        // Look for pattern: <filename>@@<hostname>@@rsenv_active
        // Entry can be either a file or directory (for directory swapping)
        for entry in WalkDir::new(&sentinel_dir)
            .max_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.depth() > 0)
        // skip root, allow files AND directories
        {
            let name = entry.file_name().to_string_lossy().to_string();

            // Pattern: {base_name}@@{hostname}@@rsenv_active
            let prefix = format!("{}@@", base_name);
            if name.ends_with("@@rsenv_active") && name.starts_with(&prefix) {
                // Extract hostname: split on @@ and take middle part
                let parts: Vec<&str> = name.split("@@").collect();
                if parts.len() == 3 && parts[2] == "rsenv_active" {
                    let hostname = parts[1].to_string();
                    return Some((entry.path().to_path_buf(), hostname));
                }
            }
        }
        None
    }

    // ============================================================
    // Dot-file neutralization helpers
    // ============================================================

    /// Neutralize dot-files in path: `.foo` → `dot.foo`
    ///
    /// For directories: recursively finds and renames all dot-files and dot-directories.
    /// For standalone dot-files: renames the file directly.
    ///
    /// Prevents dot-files in vault from having active effects (e.g., .gitignore
    /// affecting git's view of vault, .envrc being sourced by direnv).
    fn neutralize_dotfiles(&self, path: &Path) -> ApplicationResult<()> {
        // Safety net: callers check before moving anything, but a rename here must never
        // be allowed to replace an existing destination.
        self.refuse_dotname_collisions(path)?;
        if self.fs.is_dir(path) {
            // For directories, we need to handle this carefully:
            // 1. First collect all dot-files/dirs to rename (to avoid iterator invalidation)
            // 2. Process deepest paths first (so we don't invalidate parent paths)
            let mut to_rename: Vec<PathBuf> = Vec::new();

            for entry in WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
                if let Some(name) = entry.path().file_name() {
                    if is_dotfile(name) {
                        to_rename.push(entry.path().to_path_buf());
                    }
                }
            }

            // Sort by depth (deepest first) to avoid invalidating parent paths
            to_rename.sort_by_key(|b| std::cmp::Reverse(b.components().count()));

            for dotpath in to_rename {
                if let Some(name) = dotpath.file_name() {
                    let name_str = name.to_string_lossy();
                    let neutralized_name = neutralize_name(&name_str);
                    if neutralized_name != name_str {
                        let neutralized = dotpath.with_file_name(&neutralized_name);
                        debug!(
                            "neutralize_dotfile: {} -> {}",
                            dotpath.display(),
                            neutralized.display()
                        );
                        self.fs
                            .rename(&dotpath, &neutralized)
                            .with_path_context("neutralize dot-file", &dotpath)?;
                    }
                }
            }
        } else if let Some(name) = path.file_name() {
            // Standalone dot-file
            if is_dotfile(name) && self.fs.exists(path) {
                let name_str = name.to_string_lossy();
                let neutralized_name = neutralize_name(&name_str);
                let neutralized = path.with_file_name(&neutralized_name);
                debug!(
                    "neutralize_dotfile: {} -> {}",
                    path.display(),
                    neutralized.display()
                );
                self.fs
                    .rename(path, &neutralized)
                    .with_path_context("neutralize dot-file", path)?;
            }
        }
        Ok(())
    }

    /// Pairs `(.foo, dot.foo)` inside directory `path` that neutralizing would merge.
    ///
    /// On Unix `rename` silently replaces an existing destination, so renaming `.foo` onto
    /// a literal `dot.foo` would destroy the latter.
    fn find_dotname_collisions(&self, path: &Path) -> Vec<(PathBuf, PathBuf)> {
        if !self.fs.is_dir(path) || self.fs.is_symlink(path) {
            return Vec::new();
        }
        WalkDir::new(path)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter_map(|entry| {
                let name = entry.file_name();
                if !is_dotfile(name) {
                    return None;
                }
                let target = entry
                    .path()
                    .with_file_name(neutralize_name(&name.to_string_lossy()));
                self.fs
                    .exists_or_is_symlink(&target)
                    .then(|| (entry.path().to_path_buf(), target))
            })
            .collect()
    }

    /// Fail, changing nothing, if neutralizing `path` would merge two names into one.
    ///
    /// Called BEFORE content is moved, so a refusal leaves every file where it was.
    fn refuse_dotname_collisions(&self, path: &Path) -> ApplicationResult<()> {
        let collisions = self.find_dotname_collisions(path);
        if collisions.is_empty() {
            return Ok(());
        }
        let pairs: Vec<String> = collisions
            .iter()
            .map(|(dot, literal)| format!("  {} vs {}", dot.display(), literal.display()))
            .collect();
        Err(ApplicationError::OperationFailed {
            context: format!(
                "both a dot-file and its vault name exist; the vault stores `.foo` as \
                 `dot.foo`, so one would overwrite the other. Rename one of each pair:\n{}",
                pairs.join("\n")
            ),
            source: Box::new(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "dot-name collision",
            )),
        })
    }

    /// Restore neutralized dot-files in path: `dot.foo` → `.foo`
    ///
    /// For directories: recursively finds and restores all neutralized dot-files.
    /// For standalone dot-file paths: checks if the neutralized form exists and restores it.
    ///
    /// Restores dot-files when content is swapped back into the project.
    fn restore_dotfiles(&self, path: &Path) -> ApplicationResult<()> {
        if self.fs.is_dir(path) {
            // Collect all neutralized files to rename
            let mut to_rename: Vec<PathBuf> = Vec::new();

            for entry in WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
                if let Some(name) = entry.path().file_name() {
                    let name_str = name.to_string_lossy();
                    if name_str.starts_with("dot.") {
                        to_rename.push(entry.path().to_path_buf());
                    }
                }
            }

            // Sort by depth (deepest first) to avoid invalidating parent paths
            to_rename.sort_by_key(|b| std::cmp::Reverse(b.components().count()));

            for neutralized_path in to_rename {
                if let Some(name) = neutralized_path.file_name() {
                    let name_str = name.to_string_lossy();
                    let restored_name = restore_name(&name_str);
                    if restored_name != name_str {
                        let restored = neutralized_path.with_file_name(&restored_name);
                        debug!(
                            "restore_dotfile: {} -> {}",
                            neutralized_path.display(),
                            restored.display()
                        );
                        self.fs
                            .rename(&neutralized_path, &restored)
                            .with_path_context("restore dot-file", &neutralized_path)?;
                    }
                }
            }
        } else if let Some(name) = path.file_name() {
            // Standalone: check if neutralized form exists
            if is_dotfile(name) {
                let name_str = name.to_string_lossy();
                let neutralized_name = neutralize_name(&name_str);
                let neutralized = path.with_file_name(&neutralized_name);
                if self.fs.exists(&neutralized) {
                    debug!(
                        "restore_dotfile: {} -> {}",
                        neutralized.display(),
                        path.display()
                    );
                    self.fs
                        .rename(&neutralized, path)
                        .with_path_context("restore dot-file", &neutralized)?;
                }
            }
        }
        Ok(())
    }

    /// Find bare (non-neutralized) dot-files in vault path.
    ///
    /// Returns a list of paths to dot-files that should be neutralized.
    fn find_bare_dotfiles(&self, path: &Path) -> Vec<PathBuf> {
        let mut bare = Vec::new();

        if !self.fs.exists(path) {
            return bare;
        }

        if self.fs.is_dir(path) {
            // Directory: recursively find all bare dot-files
            for entry in WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
                if let Some(name) = entry.path().file_name() {
                    if is_dotfile(name) {
                        bare.push(entry.path().to_path_buf());
                    }
                }
            }
        } else if let Some(name) = path.file_name() {
            if is_dotfile(name) {
                bare.push(path.to_path_buf());
            }
        }

        bare
    }

    // ============================================================
    // Public API
    // ============================================================

    /// Swap files in (replace project files with vault overrides).
    ///
    /// For each file:
    /// 1. Check for existing swap (lock in vault) and refuse nested entries
    /// 2. Write the lock with the vault copy's content hash
    /// 3. Backup original to vault: `<rel_path>.rsenv_original`
    /// 4. COPY vault content to project; the vault copy stays
    ///
    /// # Arguments
    /// * `project_dir` - Project directory
    /// * `files` - Files to swap in (relative or absolute paths)
    ///
    /// # Returns
    /// Vec of swapped files with their new state
    pub fn swap_in(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<SwapFile>> {
        let vault = self
            .vault_service
            .get(project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.to_path_buf()))?;

        // Validate metadata - warn if out of sync
        self.validate_metadata(&vault, project_dir);

        let mut swapped = Vec::new();
        let result = self.swap_in_entries(&vault, project_dir, files, &mut swapped);
        // Entries before a failing one did change state, so shells must hear of it too.
        if !swapped.is_empty() {
            self.notify_direnv(&vault.path);
        }
        result.map(|()| swapped)
    }

    /// Swap in one entry after the other; `swapped` holds those done, also on failure.
    fn swap_in_entries(
        &self,
        vault: &Vault,
        project_dir: &Path,
        files: &[PathBuf],
        swapped: &mut Vec<SwapFile>,
    ) -> ApplicationResult<()> {
        let hostname = Self::get_hostname()?;
        let swap_dir = vault.path.join("swap");
        debug!(
            "swap_in: project_dir={}, swap_dir={}, hostname={}",
            project_dir.display(),
            swap_dir.display(),
            hostname
        );

        for file in files {
            let (project_file, relative) = Self::resolve_entry(project_dir, file, true)?;
            let relative = relative.as_path();

            // Compute vault path - first try neutralized form (expected after init/swap_out)
            let neutralized_relative = neutralize_path(relative);
            let vault_file_neutralized = swap_dir.join(&neutralized_relative);
            let vault_file_original = swap_dir.join(relative);

            debug!(
                "swap_in: checking vault_file_neutralized={}, exists={}",
                vault_file_neutralized.display(),
                self.fs.exists(&vault_file_neutralized)
            );
            debug!(
                "swap_in: checking vault_file_original={}, exists={}",
                vault_file_original.display(),
                self.fs.exists(&vault_file_original)
            );

            // Determine which vault file to use:
            // 1. Prefer neutralized form (dot.xxx) - this is the expected form after init
            // 2. Fall back to original form if neutralized doesn't exist
            //    (this allows the bare dotfile check below to catch and reject it)
            // Note: Use exists_or_is_symlink() to handle broken symlinks in vault
            let vault_file = if self.fs.exists_or_is_symlink(&vault_file_neutralized) {
                vault_file_neutralized
            } else if self.fs.exists_or_is_symlink(&vault_file_original) {
                vault_file_original
            } else {
                // Neither exists - will fail with "no vault override" error below
                vault_file_neutralized // Use neutralized form in error message
            };

            // 1. Check for existing swap (sentinel in VAULT)
            if let Some((_, existing_host)) = self.find_any_sentinel(&swap_dir, relative) {
                if existing_host == hostname {
                    // Idempotent: already swapped in by same host, skip
                    eprintln!("{} already swapped in, skipping", project_file.display());
                    continue;
                } else {
                    return Err(ApplicationError::OperationFailed {
                        context: format!(
                            "{} is swapped in by host '{}', cannot swap from '{}'",
                            project_file.display(),
                            existing_host,
                            hostname
                        ),
                        source: Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "swapped by different host",
                        )),
                    });
                }
            }

            // 2. Check vault override exists (including broken symlinks)
            if !self.fs.exists_or_is_symlink(&vault_file) {
                return Err(ApplicationError::OperationFailed {
                    context: format!("no vault override for {}", project_file.display()),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "vault override not found",
                    )),
                });
            }

            // 2a. No nested swaps: an entry inside or around a swapped-in one would put
            //     one entry's lock and live content inside the other's copies.
            self.refuse_nested(&swap_dir, &neutralize_path(relative))?;

            // 2b. Safety check: reject if bare dot-files exist in vault
            let bare_dotfiles = self.find_bare_dotfiles(&vault_file);
            if !bare_dotfiles.is_empty() {
                let expected_renames: Vec<String> = bare_dotfiles
                    .iter()
                    .map(|p| {
                        let name = p
                            .file_name()
                            .map(|n| n.to_string_lossy())
                            .unwrap_or_default();
                        let neutralized = neutralize_name(&name);
                        format!(
                            "  {} → {}",
                            p.display(),
                            p.with_file_name(&neutralized).display()
                        )
                    })
                    .collect();
                return Err(ApplicationError::OperationFailed {
                    context: format!(
                        "vault contains bare dot-files that should be neutralized.\n\
                         Please rename:\n{}",
                        expected_renames.join("\n")
                    ),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "bare dot-file in vault",
                    )),
                });
            }

            // 3. Write the lock: marks the entry as swapped in on this host and records
            //    the vault copy's hash, against which every later sync is checked.
            let sentinel_path = Self::get_sentinel_path(&swap_dir, relative, &hostname);
            debug!("swap_in: writing lock at {}", sentinel_path.display());
            self.write_lock(&sentinel_path, &vault_file)?;

            // 4. Backup original to VAULT (if exists)
            // Use move_path for cross-device support (vault may be on different FS)
            let backup_path = Self::get_backup_path(&swap_dir, relative);
            if self.fs.exists(&project_file) {
                debug!(
                    "swap_in: backing up {} to {}",
                    project_file.display(),
                    backup_path.display()
                );
                self.fs
                    .move_path(&project_file, &backup_path)
                    .map_err(|e| {
                        // Cleanup sentinel on failure
                        let _ = self.fs.remove_any(&sentinel_path);
                        ApplicationError::OperationFailed {
                            context: format!(
                                "backup {} to {}",
                                project_file.display(),
                                backup_path.display()
                            ),
                            source: Box::new(e),
                        }
                    })?;
            }

            // 5. COPY vault content to project; the vault copy stays canonical
            debug!(
                "swap_in: copying {} to {}",
                vault_file.display(),
                project_file.display()
            );
            self.fs.copy_any(&vault_file, &project_file).map_err(|e| {
                // Rollback: drop the partial copy, restore backup, remove lock
                let _ = self.fs.remove_any(&project_file);
                if self.fs.exists(&backup_path) {
                    let _ = self.fs.move_path(&backup_path, &project_file);
                }
                let _ = self.fs.remove_any(&sentinel_path);
                ApplicationError::OperationFailed {
                    context: format!(
                        "copy {} to {}",
                        vault_file.display(),
                        project_file.display()
                    ),
                    source: Box::new(e),
                }
            })?;

            // Swapped in from here on, even if a dot-file below cannot be renamed.
            swapped.push(SwapFile {
                project_path: project_file.clone(),
                vault_path: vault_file,
                state: SwapState::In {
                    hostname: hostname.clone(),
                },
            });

            // 6. Restore any neutralized dot-files in project
            debug!("swap_in: restoring dot-files in {}", project_file.display());
            self.restore_dotfiles(&project_file)?;
        }

        // NOTE: swap state is deliberately NOT written to dot.envrc. That file is
        // content-addressed (`dot.envrc.<hash>.enc`) and SOPS-encrypted, so a line that
        // changes with swap state makes every vault permanently stale and rewrites the
        // ciphertext on each cycle. Consumers derive it: `rsenv swap status --silent`.
        Ok(())
    }

    /// Swap files out (restore original project files).
    ///
    /// For each file:
    /// 1. Find lock in vault
    /// 2. Sync project content into the vault copy (captures changes; refuses if the
    ///    vault copy changed since the last sync), then remove the project copy
    /// 3. Restore original from backup in vault
    /// 4. Remove lock
    ///
    /// # Arguments
    /// * `project_dir` - Project directory
    /// * `files` - Files to swap out
    ///
    /// # Returns
    /// Vec of swapped files with their new state
    pub fn swap_out(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<SwapFile>> {
        let vault = self
            .vault_service
            .get(project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.to_path_buf()))?;

        // Validate metadata - warn if out of sync
        self.validate_metadata(&vault, project_dir);

        let mut swapped = Vec::new();
        let result = self.swap_out_entries(&vault, project_dir, files, &mut swapped);
        // Entries before a failing one did change state, so shells must hear of it too.
        if !swapped.is_empty() {
            self.notify_direnv(&vault.path);
        }
        result.map(|()| swapped)
    }

    /// Swap out one entry after the other; `swapped` holds those done, also on failure.
    fn swap_out_entries(
        &self,
        vault: &Vault,
        project_dir: &Path,
        files: &[PathBuf],
        swapped: &mut Vec<SwapFile>,
    ) -> ApplicationResult<()> {
        let hostname = Self::get_hostname()?;
        let swap_dir = vault.path.join("swap");
        debug!(
            "swap_out: project_dir={}, swap_dir={}, files={:?}",
            project_dir.display(),
            swap_dir.display(),
            files
        );

        for file in files {
            let (project_file, relative) = Self::resolve_entry(project_dir, file, true)?;
            let relative = relative.as_path();

            // Neutralize path for vault storage (e.g., .github → dot.github)
            let neutralized_relative = neutralize_path(relative);
            let vault_file = swap_dir.join(&neutralized_relative);
            let backup_path = Self::get_backup_path(&swap_dir, relative);

            // Find sentinel in VAULT
            match self.find_any_sentinel(&swap_dir, relative) {
                Some((sentinel_path, sentinel_host)) => {
                    debug!(
                        "swap_out: found sentinel for {} (host={})",
                        project_file.display(),
                        sentinel_host
                    );
                    // Normal swap-out case: sentinel exists
                    if sentinel_host != hostname {
                        return Err(ApplicationError::OperationFailed {
                            context: format!(
                                "{} is swapped in by host '{}', cannot swap out from '{}'",
                                project_file.display(),
                                sentinel_host,
                                hostname
                            ),
                            source: Box::new(std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                "swapped by different host",
                            )),
                        });
                    }

                    // 1. Sync the project content into the vault copy (captures changes,
                    //    refuses if the vault copy changed behind the lock), then drop the
                    //    project copy: the vault copy now holds the same content.
                    //    A missing project path is never mirrored as "delete everything".
                    let project_existed = self.fs.exists_or_is_symlink(&project_file);
                    if project_existed {
                        let entry = SentinelEntry {
                            sentinel_path: sentinel_path.clone(),
                            vault_relative: neutralized_relative.clone(),
                            hostname: sentinel_host.clone(),
                        };
                        self.sync_entry(&swap_dir, &entry, &project_file, false)?;
                        self.discard_project_copy(&project_file)?;
                    }

                    // 2. Restore original from backup in VAULT
                    if self.fs.exists(&backup_path) {
                        debug!(
                            "swap_out: restoring original from {}",
                            backup_path.display()
                        );
                        if let Err(e) = self.fs.move_path(&backup_path, &project_file) {
                            // Rollback: rebuild the project copy from the synced vault copy
                            if project_existed {
                                let _ = self.fs.copy_any(&vault_file, &project_file);
                                let _ = self.restore_dotfiles(&project_file);
                            }
                            return Err(ApplicationError::OperationFailed {
                                context: format!(
                                    "restore {} from {}",
                                    project_file.display(),
                                    backup_path.display()
                                ),
                                source: Box::new(e),
                            });
                        }
                    }

                    // 3. Remove sentinel from VAULT (file or directory)
                    debug!("swap_out: removing sentinel {}", sentinel_path.display());
                    self.fs
                        .remove_any(&sentinel_path)
                        .with_path_context("remove sentinel", &sentinel_path)?;
                }
                None => {
                    // Idempotent: not swapped in, skip
                    eprintln!("{} not swapped in, skipping", project_file.display());
                    continue;
                }
            }

            swapped.push(SwapFile {
                project_path: project_file,
                vault_path: vault_file,
                state: SwapState::Out,
            });
        }

        // See swap_in: dot.envrc's content is never touched, so there is no marker to
        // clean up - only its mtime moves, to wake direnv.
        Ok(())
    }

    /// Remove a project copy whose content the vault copy already holds.
    ///
    /// The copy is first renamed aside in one step, so the entry's project path is either
    /// whole or gone. Deleting in place could fail halfway (an entry that cannot be
    /// unlinked) and leave a partial tree that the lock, just re-recorded by the sync,
    /// would accept as the truth: the next sync would mirror the missing files out of the
    /// vault copy too. A rest that cannot be deleted stays under the aside name, with a
    /// warning; nothing in it is lost, the vault copy is complete.
    fn discard_project_copy(&self, project_file: &Path) -> ApplicationResult<()> {
        let name = project_file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let aside = project_file.with_file_name(format!("{name}{REMOVING}"));
        if self.fs.exists_or_is_symlink(&aside) {
            self.fs
                .remove_any(&aside)
                .with_path_context("remove leftover of an earlier swap-out", &aside)?;
        }
        debug!(
            "swap_out: discarding project copy {} via {}",
            project_file.display(),
            aside.display()
        );
        self.fs
            .rename(project_file, &aside)
            .with_path_context("move project copy aside", project_file)?;
        if let Err(e) = self.fs.remove_any(&aside) {
            output::warning(&format!(
                "Could not delete all of {}: {}.\n  \
                 Its content is safe in the vault; delete it by hand.",
                aside.display(),
                e
            ));
        }
        Ok(())
    }

    /// Push the project content of swapped-in entries into their vault copies.
    ///
    /// The entries stay swapped in. Without paths: every entry this host has swapped in for
    /// the project. Paths select like `swap diff` (an entry, a path inside one, or an
    /// ancestor); a path selecting no such entry, or one swapped in elsewhere, is an error.
    /// Each entry is refused if its vault copy changed since the last swap-in or sync,
    /// unless `force`.
    pub fn sync(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
        force: bool,
    ) -> ApplicationResult<Vec<SwapFile>> {
        let vault = self
            .vault_service
            .get(project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.to_path_buf()))?;
        let swap_dir = vault.path.join("swap");
        let hostname = Self::get_hostname()?;

        let wanted: Vec<PathBuf> = files
            .iter()
            .map(|f| Self::resolve_entry(project_dir, f, true).map(|(abs, _)| abs))
            .collect::<ApplicationResult<_>>()?;
        let overlaps = |root: &Path| {
            wanted.is_empty()
                || wanted
                    .iter()
                    .any(|w| root.starts_with(w) || w.starts_with(root))
        };

        let mut selected = Vec::new();
        for sentinel in self.find_sentinels(&swap_dir)? {
            let project_root = self.resolve_project_root(project_dir, &sentinel.vault_relative);
            if !overlaps(&project_root) {
                continue;
            }
            if sentinel.hostname != hostname {
                if !wanted.is_empty() {
                    return Err(ApplicationError::OperationFailed {
                        context: format!(
                            "{} is swapped in by host '{}', cannot sync from '{}'",
                            project_root.display(),
                            sentinel.hostname,
                            hostname
                        ),
                        source: Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "swapped by different host",
                        )),
                    });
                }
                continue;
            }
            selected.push((sentinel, project_root));
        }
        if !wanted.is_empty() && selected.is_empty() {
            return Err(ApplicationError::OperationFailed {
                context: format!(
                    "no swapped-in entry matches {}",
                    files
                        .iter()
                        .map(|f| f.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "nothing to sync",
                )),
            });
        }

        let mut synced = Vec::new();
        for (sentinel, project_root) in selected {
            self.sync_entry(&swap_dir, &sentinel, &project_root, force)?;
            synced.push(SwapFile {
                project_path: project_root,
                vault_path: swap_dir.join(&sentinel.vault_relative),
                state: SwapState::In {
                    hostname: hostname.clone(),
                },
            });
        }
        Ok(synced)
    }

    /// Mirror one entry's project content into its vault copy, then re-record the lock.
    ///
    /// The new copy is built next to the old one and swapped in by renames inside `swap/`,
    /// so a failure while copying leaves the old copy and lock untouched. A crash between
    /// the two renames leaves only the `@@rsenv_sync_old` copy: the next sync then sees the
    /// vault copy missing, refuses, and `--force` rebuilds it.
    fn sync_entry(
        &self,
        swap_dir: &Path,
        sentinel: &SentinelEntry,
        project_root: &Path,
        force: bool,
    ) -> ApplicationResult<()> {
        if !self.fs.exists_or_is_symlink(project_root) {
            return Err(ApplicationError::OperationFailed {
                context: format!(
                    "{} is missing from the project; nothing to sync",
                    project_root.display()
                ),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "project copy missing",
                )),
            });
        }
        let lock = self.read_lock(&sentinel.sentinel_path)?;
        let vault_file = swap_dir.join(&sentinel.vault_relative);
        let vault_exists = self.fs.exists_or_is_symlink(&vault_file);

        if !force {
            let unchanged =
                vault_exists && tree_hash(self.fs.as_ref(), &vault_file)? == lock.vault_hash;
            if !unchanged {
                return Err(ApplicationError::SyncConflict(project_root.to_path_buf()));
            }
        }
        self.refuse_dotname_collisions(project_root)?;

        let sibling = |suffix: &str| {
            let name = vault_file
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            vault_file.with_file_name(format!("{name}{suffix}"))
        };
        let new = sibling(SYNC_NEW);
        let old = sibling(SYNC_OLD);

        // Leftovers of an interrupted sync. `new` is always garbage; `old` is garbage once
        // the vault copy exists again, and otherwise the only surviving copy: kept.
        if self.fs.exists_or_is_symlink(&new) {
            self.fs
                .remove_any(&new)
                .with_path_context("remove stale sync copy", &new)?;
        }
        if vault_exists && self.fs.exists_or_is_symlink(&old) {
            self.fs
                .remove_any(&old)
                .with_path_context("remove stale sync copy", &old)?;
        }

        debug!(
            "sync: {} -> {}",
            project_root.display(),
            vault_file.display()
        );
        self.fs
            .ensure_parent(&new)
            .with_path_context("create vault parent for", &new)?;
        let built = self
            .fs
            .copy_any(project_root, &new)
            .with_path_context("copy project content for sync", project_root)
            .and_then(|_| {
                if self.fs.is_dir(&new) && !self.fs.is_symlink(&new) {
                    self.neutralize_dotfiles(&new)
                } else {
                    Ok(())
                }
            });
        if let Err(e) = built {
            let _ = self.fs.remove_any(&new);
            return Err(e);
        }

        if vault_exists {
            self.fs
                .rename(&vault_file, &old)
                .with_path_context("move old vault copy aside", &vault_file)?;
        }
        if let Err(e) = self.fs.rename(&new, &vault_file) {
            if vault_exists {
                let _ = self.fs.rename(&old, &vault_file);
            }
            let _ = self.fs.remove_any(&new);
            return Err(ApplicationError::OperationFailed {
                context: format!("install synced copy at {}", vault_file.display()),
                source: Box::new(e),
            });
        }
        if self.fs.exists_or_is_symlink(&old) {
            self.fs
                .remove_any(&old)
                .with_path_context("remove old vault copy", &old)?;
        }

        self.write_lock(&sentinel.sentinel_path, &vault_file)
    }

    /// After `vault commit` encrypted into swapped-in vault copies: bring the ciphertext
    /// changes back into the project copies and re-record the locks.
    ///
    /// Encryption writes new ciphertexts into a vault copy and removes stale ones. Left
    /// there alone, the next sync would restore the project's stale ciphertext and the
    /// next commit would re-encrypt it: a noise commit per run. Only entries whose vault
    /// copy changed since the sync are touched, and only their `*.enc` files.
    pub fn adopt_encrypted(&self, project_dir: &Path) -> ApplicationResult<()> {
        let Some(vault) = self.vault_service.get(project_dir)? else {
            return Ok(());
        };
        let swap_dir = vault.path.join("swap");
        let hostname = Self::get_hostname()?;

        for sentinel in self.find_sentinels(&swap_dir)? {
            if sentinel.hostname != hostname {
                continue;
            }
            let vault_copy = swap_dir.join(&sentinel.vault_relative);
            let project_root = self.resolve_project_root(project_dir, &sentinel.vault_relative);
            let lock = self.read_lock(&sentinel.sentinel_path)?;
            if tree_hash(self.fs.as_ref(), &vault_copy)? == lock.vault_hash {
                continue;
            }
            if self.fs.is_dir(&vault_copy) && self.fs.is_dir(&project_root) {
                self.mirror_ciphertexts(&vault_copy, &project_root)?;
            }
            self.write_lock(&sentinel.sentinel_path, &vault_copy)?;
        }
        Ok(())
    }

    /// Make the `*.enc` files under `project_root` equal those under `vault_copy`.
    fn mirror_ciphertexts(&self, vault_copy: &Path, project_root: &Path) -> ApplicationResult<()> {
        let ciphertexts = |root: &Path| -> Vec<PathBuf> {
            WalkDir::new(root)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .filter(|e| parse_encrypted_filename(e.path()).is_some())
                .filter_map(|e| e.path().strip_prefix(root).ok().map(Path::to_path_buf))
                .collect()
        };

        for rel in ciphertexts(vault_copy) {
            let from = vault_copy.join(&rel);
            let to = project_root.join(restore_path(&rel));
            let same = self.fs.exists(&to)
                && self.fs.read_bytes(&to).ok() == self.fs.read_bytes(&from).ok();
            if !same {
                debug!("adopt_encrypted: {} -> {}", from.display(), to.display());
                self.fs
                    .ensure_parent(&to)
                    .with_path_context("create project parent for", &to)?;
                self.fs
                    .copy(&from, &to)
                    .with_path_context("copy ciphertext into project", &from)?;
            }
        }
        for rel in ciphertexts(project_root) {
            if !self.fs.exists(&vault_copy.join(neutralize_path(&rel))) {
                let stale = project_root.join(&rel);
                debug!("adopt_encrypted: removing stale {}", stale.display());
                self.fs
                    .remove_file(&stale)
                    .with_path_context("remove stale ciphertext", &stale)?;
            }
        }
        Ok(())
    }

    /// Initialize files in vault (move from project to vault).
    ///
    /// This is for first-time setup: moves project files to vault
    /// so they can later be swapped in/out.
    ///
    /// # Arguments
    /// * `project_dir` - Project directory
    /// * `files` - Files to initialize (must exist in project)
    ///
    /// # Returns
    /// Vec of initialized files
    pub fn swap_init(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<SwapFile>> {
        let vault = self
            .vault_service
            .get(project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.to_path_buf()))?;

        let swap_dir = vault.path.join("swap");
        debug!(
            "swap_init: project_dir={}, swap_dir={}, files={:?}",
            project_dir.display(),
            swap_dir.display(),
            files
        );
        let mut initialized = Vec::new();

        for file in files {
            // The name is kept as given: init moves an existing project path, so there is
            // nothing to normalize against.
            let (project_file, relative) = Self::resolve_entry(project_dir, file, false)?;
            let relative = relative.as_path();

            // Every other swap command reads `dot.x` as the vault name of `.x`, so a literal
            // `dot.x` would come back as a different project file.
            if restore_path(relative) != relative {
                return Err(ApplicationError::OperationFailed {
                    context: format!(
                        "{} cannot be managed: the vault stores `.foo` as `dot.foo`, so swap \
                         commands would read it as {}. Rename it first",
                        relative.display(),
                        restore_path(relative).display()
                    ),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "reserved dot. name",
                    )),
                });
            }

            // Neutralize path BEFORE creating vault file (e.g., .github → dot.github)
            let neutralized_relative = neutralize_path(relative);
            let vault_file = swap_dir.join(&neutralized_relative);

            // Check project file exists (including symlinks)
            if !self.fs.exists_or_is_symlink(&project_file) {
                return Err(ApplicationError::OperationFailed {
                    context: format!("project file does not exist: {}", project_file.display()),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "file not found",
                    )),
                });
            }

            // Check vault file does NOT exist (including broken symlinks)
            if self.fs.exists_or_is_symlink(&vault_file) {
                return Err(ApplicationError::OperationFailed {
                    context: format!("vault already has file: {}", vault_file.display()),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "already initialized",
                    )),
                });
            }

            // Inside a swapped-in entry the vault path is content of its locked vault copy.
            self.refuse_nested(&swap_dir, &neutralized_relative)?;
            self.refuse_dotname_collisions(&project_file)?;

            // Create parent dirs in vault
            self.fs
                .ensure_parent(&vault_file)
                .with_path_context("create vault parent for", &vault_file)?;

            // Move project to vault (no sentinel, no backup)
            // Use move_path for cross-device support (vault may be on different FS)
            debug!(
                "swap_init: moving {} to vault at {}",
                project_file.display(),
                vault_file.display()
            );
            self.fs.move_path(&project_file, &vault_file).map_err(|e| {
                ApplicationError::OperationFailed {
                    context: format!(
                        "move {} to {}",
                        project_file.display(),
                        vault_file.display()
                    ),
                    source: Box::new(e),
                }
            })?;

            // Path is already neutralized, but for directories we still need to
            // neutralize any dotfiles INSIDE the directory
            if self.fs.is_dir(&vault_file) {
                self.neutralize_dotfiles(&vault_file)?;
            }

            initialized.push(SwapFile {
                project_path: project_file,
                vault_path: vault_file,
                state: SwapState::Out,
            });
        }

        Ok(initialized)
    }

    /// Get swap status for all swappable files in a project.
    ///
    /// Finds all files that have vault overrides (swapped out) or sentinels (swapped in).
    ///
    /// # Arguments
    /// * `project_dir` - Project directory
    ///
    /// # Returns
    /// Vec of SwapFile with current states
    pub fn status(&self, project_dir: &Path) -> ApplicationResult<Vec<SwapFile>> {
        debug!("status: project_dir={}", project_dir.display());
        let vault = match self.vault_service.get(project_dir)? {
            Some(v) => v,
            None => {
                debug!("status: no vault found");
                return Ok(vec![]);
            }
        };

        // Validate metadata - warn if out of sync
        self.validate_metadata(&vault, project_dir);

        self.status_impl(&vault.path, project_dir)
    }

    /// Files swapped in BY THIS HOST.
    ///
    /// Foreign-host sentinels are excluded, matching `diff`: they describe another
    /// machine's baseline, and `swap_out` refuses to touch them. Treating them as ours
    /// would be a dead end — there is no local action that can clear them.
    pub fn swapped_in_here(&self, project_dir: &Path) -> ApplicationResult<Vec<SwapFile>> {
        let here = Self::get_hostname()?;
        Ok(self
            .status(project_dir)?
            .into_iter()
            .filter(|f| matches!(&f.state, SwapState::In { hostname } if *hostname == here))
            .collect())
    }

    /// Status check without metadata validation warnings (for silent/scripting mode).
    pub fn status_quiet(&self, project_dir: &Path) -> ApplicationResult<Vec<SwapFile>> {
        debug!("status_quiet: project_dir={}", project_dir.display());
        let vault = match self.vault_service.get(project_dir)? {
            Some(v) => v,
            None => {
                debug!("status_quiet: no vault found");
                return Ok(vec![]);
            }
        };
        self.status_impl(&vault.path, project_dir)
    }

    /// Core status implementation - works directly with vault and project paths.
    fn status_impl(
        &self,
        vault_path: &Path,
        project_dir: &Path,
    ) -> ApplicationResult<Vec<SwapFile>> {
        debug!(
            "status_impl: vault_path={}, project_dir={}",
            vault_path.display(),
            project_dir.display()
        );

        let swap_dir = vault_path.join("swap");
        if !self.fs.exists(&swap_dir) {
            debug!("status_impl: swap_dir does not exist");
            return Ok(vec![]);
        }

        let mut files = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();

        // A swapped-in entry's vault copy stays in place; its content must not show up as
        // swap units of its own.
        let locked: Vec<PathBuf> = self
            .find_sentinels(&swap_dir)?
            .iter()
            .map(|s| swap_dir.join(&s.vault_relative))
            .collect();

        // Walk vault swap directory (files AND directories)
        for entry in WalkDir::new(&swap_dir)
            .into_iter()
            .filter_entry(|e| {
                !e.path()
                    .ancestors()
                    .skip(1)
                    .any(|a| locked.iter().any(|l| l == a))
            })
            .filter_map(|e| e.ok())
            .filter(|e| e.depth() > 0)
        {
            let entry_path = entry.path().to_path_buf();

            // Skip entries inside sentinel/backup directories
            if is_inside_special_dir(&entry_path) {
                continue;
            }

            let name = entry_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();

            // Skip backups and in-flight sync copies
            if name.ends_with(".rsenv_original")
                || name.ends_with(SYNC_NEW)
                || name.ends_with(SYNC_OLD)
            {
                continue;
            }

            // Handle sentinel files/directories (indicates swapped-in state)
            if name.ends_with("@@rsenv_active") {
                if let Some((base_name, _hostname)) = parse_sentinel_name(&name) {
                    let parent = entry_path.parent().unwrap_or(&swap_dir);
                    let base_vault_path = parent.join(base_name);

                    let relative = base_vault_path.strip_prefix(&swap_dir).map_err(|_| {
                        ApplicationError::OperationFailed {
                            context: format!("strip prefix from {}", base_vault_path.display()),
                            source: Box::new(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "path error",
                            )),
                        }
                    })?;

                    if !seen_paths.contains(relative) {
                        seen_paths.insert(relative.to_path_buf());
                        let project_path = project_dir.join(restore_path(relative));
                        let state = self.get_swap_state(&swap_dir, relative)?;

                        files.push(SwapFile {
                            project_path,
                            vault_path: base_vault_path,
                            state,
                        });
                    }
                }
                continue;
            }

            // Regular vault file/directory (swapped out)
            let relative = entry_path.strip_prefix(&swap_dir).map_err(|_| {
                ApplicationError::OperationFailed {
                    context: format!("strip prefix from {}", entry_path.display()),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "path error",
                    )),
                }
            })?;

            if !seen_paths.contains(relative) {
                seen_paths.insert(relative.to_path_buf());
                let project_path = project_dir.join(restore_path(relative));
                let state = self.get_swap_state(&swap_dir, relative)?;

                files.push(SwapFile {
                    project_path,
                    vault_path: entry_path,
                    state,
                });
            }
        }

        let files = filter_to_leaves(files);
        debug!("status_impl: found {} swap files", files.len());
        Ok(files)
    }

    // ============================================================
    // Diff against the swap-in baseline
    // ============================================================

    /// Find every sentinel in a vault's swap directory.
    ///
    /// Uses `filter_entry` so a sentinel is yielded but never descended into: its contents
    /// are the swapped payload, not swap units of their own.
    fn find_sentinels(&self, swap_dir: &Path) -> ApplicationResult<Vec<SentinelEntry>> {
        let mut found = Vec::new();
        let mut pending = vec![swap_dir.to_path_buf()];

        while let Some(dir) = pending.pop() {
            let children: Vec<walkdir::DirEntry> = WalkDir::new(&dir)
                .min_depth(1)
                .max_depth(1)
                .into_iter()
                .filter_map(|e| e.ok())
                .collect();

            // Locks first: a directory with a lock beside it is a vault copy, whose
            // content is payload, not more swap units.
            let mut locked = std::collections::HashSet::new();
            for child in &children {
                let name = child.file_name().to_string_lossy().to_string();
                let Some((base_name, hostname)) = parse_sentinel_name(&name) else {
                    continue;
                };
                // Every lock-named entry is a lock: one that does not parse (a merge
                // conflict, an older rsenv's content-copy sentinel) is an error, never
                // "not swapped in". A swapped-out entry's content carrying such a name is
                // refused too: it cannot be told apart from swap state.
                self.read_lock(child.path())?;
                locked.insert(base_name.to_string());
                let vault_relative = dir
                    .join(base_name)
                    .strip_prefix(swap_dir)
                    .map(Path::to_path_buf)
                    .map_err(|_| ApplicationError::OperationFailed {
                        context: format!("strip prefix from {}", dir.display()),
                        source: Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "path error",
                        )),
                    })?;
                found.push(SentinelEntry {
                    sentinel_path: child.path().to_path_buf(),
                    vault_relative,
                    hostname: hostname.to_string(),
                });
            }

            for child in &children {
                let name = child.file_name().to_string_lossy().to_string();
                if child.file_type().is_dir() && !is_special_name(&name) && !locked.contains(&name)
                {
                    pending.push(child.path().to_path_buf());
                }
            }
        }

        found.sort_by(|a, b| a.vault_relative.cmp(&b.vault_relative));
        Ok(found)
    }

    /// Map a sentinel's vault-relative path to the entry's root in the project.
    ///
    /// Interior components need no probing: the directory branch of `restore_dotfiles`
    /// renames every `dot.*` unconditionally, so `restore_path` models it exactly. The
    /// BASENAME is different - the file branch only renames when the destination name is a
    /// bare dotfile, so a file swapped in under its vault name keeps that name on disk.
    /// Probe for it rather than trusting the mapping.
    fn resolve_project_root(&self, project_dir: &Path, vault_relative: &Path) -> PathBuf {
        let restored = project_dir.join(restore_path(vault_relative));
        if self.fs.exists_or_is_symlink(&restored) {
            return restored;
        }

        let parent_rel = vault_relative.parent().unwrap_or_else(|| Path::new(""));
        let verbatim = project_dir
            .join(restore_path(parent_rel))
            .join(vault_relative.file_name().unwrap_or_default());
        if self.fs.exists_or_is_symlink(&verbatim) {
            return verbatim;
        }

        // Neither exists: report the canonical (restored) form as missing.
        restored
    }

    /// Compare one path pair. Returns `None` when they are equivalent.
    ///
    /// Symlinks are compared by TARGET and never followed: vault trees carry relative
    /// symlinks that only resolve at the project location, so a baseline copy is routinely
    /// dangling where it sits. Reading through it would fail.
    fn compare_pair(
        &self,
        baseline: &Path,
        project: &Path,
    ) -> ApplicationResult<Option<(SwapChangeKind, bool)>> {
        let baseline_is_link = self.fs.is_symlink(baseline);
        let project_is_link = self.fs.is_symlink(project);

        if baseline_is_link || project_is_link {
            if baseline_is_link != project_is_link {
                return Ok(Some((SwapChangeKind::TypeChanged, false)));
            }
            let baseline_target = self
                .fs
                .read_link(baseline)
                .with_path_context("read symlink", baseline)?;
            let project_target = self
                .fs
                .read_link(project)
                .with_path_context("read symlink", project)?;
            return Ok(if baseline_target == project_target {
                None
            } else {
                Some((SwapChangeKind::Modified, false))
            });
        }

        let baseline_is_dir = self.fs.is_dir(baseline);
        let project_is_dir = self.fs.is_dir(project);
        if baseline_is_dir != project_is_dir {
            return Ok(Some((SwapChangeKind::TypeChanged, false)));
        }
        if baseline_is_dir {
            // Directories carry no content of their own; their entries are compared.
            return Ok(None);
        }

        let baseline_bytes = self
            .fs
            .read_bytes(baseline)
            .with_path_context("read", baseline)?;
        let project_bytes = self
            .fs
            .read_bytes(project)
            .with_path_context("read", project)?;

        Ok(if baseline_bytes == project_bytes {
            None
        } else {
            Some((
                SwapChangeKind::Modified,
                is_binary(&baseline_bytes) || is_binary(&project_bytes),
            ))
        })
    }

    /// Compare a swapped entry against its baseline.
    fn compare_entry(
        &self,
        baseline_root: &Path,
        project_root: &Path,
    ) -> ApplicationResult<Vec<SwapChange>> {
        // No baseline at all (a vault copy lost to an interrupted sync): everything in the
        // project is what a sync would write.
        if !self.fs.exists_or_is_symlink(baseline_root) {
            let added = |relative_path: PathBuf| SwapChange {
                baseline_path: baseline_root.join(neutralize_path(&relative_path)),
                project_path: project_root.join(&relative_path),
                relative_path,
                kind: SwapChangeKind::Added,
                is_binary: false,
            };
            if !self.fs.is_dir(project_root) || self.fs.is_symlink(project_root) {
                return Ok(vec![added(PathBuf::new())]);
            }
            let mut changes: Vec<SwapChange> = WalkDir::new(project_root)
                .min_depth(1)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    e.path()
                        .strip_prefix(project_root)
                        .ok()
                        .map(Path::to_path_buf)
                })
                .map(added)
                .collect();
            changes.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
            return Ok(changes);
        }

        // A non-directory entry is a single unit; the root IS the comparison.
        if !self.fs.is_dir(baseline_root) || self.fs.is_symlink(baseline_root) {
            return Ok(match self.compare_pair(baseline_root, project_root)? {
                None => vec![],
                Some((kind, is_binary)) => vec![SwapChange {
                    relative_path: PathBuf::new(),
                    project_path: project_root.to_path_buf(),
                    baseline_path: baseline_root.to_path_buf(),
                    kind,
                    is_binary,
                }],
            });
        }

        // Baseline side: map vault -> project with restore_path. This is the ONLY
        // direction used. neutralize_path is never called, because it is not injective -
        // a literal `dot.foo` and a real `.foo` both map to `dot.foo`.
        let mut baseline_by_project_rel: std::collections::BTreeMap<PathBuf, PathBuf> =
            std::collections::BTreeMap::new();
        for entry in WalkDir::new(baseline_root)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if let Ok(vault_rel) = entry.path().strip_prefix(baseline_root) {
                baseline_by_project_rel.insert(restore_path(vault_rel), entry.path().to_path_buf());
            }
        }

        // Project side: relative paths as they actually are. No mapping needed.
        let mut project_rels: std::collections::BTreeSet<PathBuf> =
            std::collections::BTreeSet::new();
        for entry in WalkDir::new(project_root)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if let Ok(rel) = entry.path().strip_prefix(project_root) {
                project_rels.insert(rel.to_path_buf());
            }
        }

        let mut changes = Vec::new();

        for (project_rel, baseline_path) in &baseline_by_project_rel {
            let project_path = project_root.join(project_rel);

            if !project_rels.contains(project_rel) {
                changes.push(SwapChange {
                    relative_path: project_rel.clone(),
                    project_path,
                    baseline_path: baseline_path.clone(),
                    kind: SwapChangeKind::Deleted,
                    is_binary: false,
                });
                continue;
            }

            if let Some((kind, is_binary)) = self.compare_pair(baseline_path, &project_path)? {
                changes.push(SwapChange {
                    relative_path: project_rel.clone(),
                    project_path,
                    baseline_path: baseline_path.clone(),
                    kind,
                    is_binary,
                });
            }
        }

        for project_rel in &project_rels {
            if !baseline_by_project_rel.contains_key(project_rel) {
                changes.push(SwapChange {
                    relative_path: project_rel.clone(),
                    project_path: project_root.join(project_rel),
                    baseline_path: baseline_root.join(neutralize_path(project_rel)),
                    kind: SwapChangeKind::Added,
                    is_binary: false,
                });
            }
        }

        changes.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        Ok(changes)
    }

    /// Diff swapped-in entries against their vault copies.
    ///
    /// Answers "what would the next sync write" - the baseline is the vault copy, which
    /// holds the content of the last swap-in or sync. Never refuses: an entry whose vault
    /// copy changed behind the lock is flagged (`vault_changed`) instead.
    ///
    /// Sentinels are enumerated directly rather than via `status()`, because
    /// `filter_to_leaves` drops a swapped-in directory as soon as a descendant gets its own
    /// vault override. Foreign-host sentinels are skipped: they describe another machine's
    /// baseline.
    ///
    /// # Arguments
    /// * `project_dir` - Project directory
    /// * `files` - Entries to diff; empty means all swapped-in entries in the vault
    pub fn diff(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<SwapEntryDiff>> {
        let vault = match self.vault_service.get(project_dir)? {
            Some(v) => v,
            None => {
                debug!("diff: no vault found");
                return Ok(vec![]);
            }
        };

        let swap_dir = vault.path.join("swap");
        if !self.fs.exists(&swap_dir) {
            return Ok(vec![]);
        }

        let hostname = Self::get_hostname()?;

        let wanted: Vec<PathBuf> = files
            .iter()
            .map(|f| {
                if f.is_absolute() {
                    sanitize_path(f)
                } else {
                    sanitize_path(&project_dir.join(f))
                }
            })
            .collect();

        let mut diffs = Vec::new();

        for sentinel in self.find_sentinels(&swap_dir)? {
            if sentinel.hostname != hostname {
                debug!(
                    "diff: skipping {} - swapped in by host '{}'",
                    sentinel.sentinel_path.display(),
                    sentinel.hostname
                );
                continue;
            }

            let project_root = self.resolve_project_root(project_dir, &sentinel.vault_relative);

            // Path filter follows git pathspec semantics: an argument selects everything at
            // or below it. It may name a swap unit, a path INSIDE one (`thoughts/notes.md`),
            // or an ancestor of one (`.`). An entry is in scope when it overlaps a requested
            // path in either direction; its changes are narrowed further below.
            if !wanted.is_empty()
                && !wanted
                    .iter()
                    .any(|w| project_root.starts_with(w) || w.starts_with(&project_root))
            {
                continue;
            }

            if !self.fs.exists_or_is_symlink(&project_root) {
                diffs.push(SwapEntryDiff {
                    project_path: project_root,
                    hostname: sentinel.hostname,
                    changes: vec![],
                    project_root_missing: true,
                    vault_changed: false,
                });
                continue;
            }

            let vault_copy = swap_dir.join(&sentinel.vault_relative);
            let lock = self.read_lock(&sentinel.sentinel_path)?;
            let vault_changed = !self.fs.exists_or_is_symlink(&vault_copy)
                || tree_hash(self.fs.as_ref(), &vault_copy)? != lock.vault_hash;
            let mut changes = self.compare_entry(&vault_copy, &project_root)?;

            // Narrow to the requested paths. The entry itself stays in the result even when
            // nothing under it matched, so callers can distinguish "this path is clean" from
            // "nothing is swapped in".
            if !wanted.is_empty() {
                changes.retain(|c| wanted.iter().any(|w| c.project_path.starts_with(w)));
            }

            diffs.push(SwapEntryDiff {
                project_path: project_root,
                hostname: sentinel.hostname,
                changes,
                project_root_missing: false,
                vault_changed,
            });
        }

        diffs.sort_by(|a, b| a.project_path.cmp(&b.project_path));
        debug!("diff: {} swapped-in entries", diffs.len());
        Ok(diffs)
    }

    /// Where `swap log` looks: the vault directory and git pathspecs relative to `swap/`.
    ///
    /// Project paths map to vault names (`.claude` → `dot.claude`). A plain prefix mapping
    /// gives `swap diff`'s pathspec semantics for free: git matches a pathspec at or below
    /// it, so an entry, a path inside one, and an ancestor (`.`) all select correctly. No
    /// paths means the whole `swap/` directory, which is the empty pathspec.
    pub fn log_pathspecs(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<(PathBuf, Vec<PathBuf>)> {
        let vault = self
            .vault_service
            .get(project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.to_path_buf()))?;

        let mut specs = Vec::new();
        for file in files {
            let (_, relative) = Self::resolve_entry(project_dir, file, true)?;
            specs.push(neutralize_path(&relative));
        }
        if specs.is_empty() {
            specs.push(PathBuf::new());
        }
        Ok((vault.path, specs))
    }

    /// Every vault directly under `vault_base_dir` with readable rsenv metadata, and the
    /// project directory it records (`sourceDir`, not checked for existence).
    pub fn recorded_vaults(&self, vault_base_dir: &Path) -> Vec<RecordedVault> {
        let mut found = Vec::new();
        if !self.fs.exists(vault_base_dir) {
            return found;
        }
        for entry in WalkDir::new(vault_base_dir)
            .min_depth(1)
            .max_depth(1) // Only immediate children (vaults are direct subdirs)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_dir())
        {
            let vault_path = entry.path().to_path_buf();
            let dot_envrc_path = vault_path.join("dot.envrc");
            let metadata = match self.fs.read_to_string(&dot_envrc_path) {
                Ok(content) => parse_rsenv_metadata(&content),
                Err(e) => {
                    debug!("recorded_vaults: skipping {} ({})", vault_path.display(), e);
                    continue;
                }
            };
            let Some(metadata) = metadata else {
                debug!(
                    "recorded_vaults: no valid metadata in {}",
                    dot_envrc_path.display()
                );
                continue;
            };
            found.push(RecordedVault {
                vault_id: entry.file_name().to_string_lossy().to_string(),
                project_path: PathBuf::from(expand_env_vars(&metadata.source_dir)),
                vault_path,
            });
        }
        found
    }

    /// Vaults directly under `vault_base_dir` that [`Self::recorded_vaults`] cannot
    /// return: vault data, but no `dot.envrc` with an rsenv section, so nothing says which
    /// project they belong to. Directories without vault data (`.claude/`, say) are not
    /// vaults and are left out.
    pub fn unrecorded_vaults(&self, vault_base_dir: &Path) -> Vec<PathBuf> {
        let recorded = self.recorded_vaults(vault_base_dir);
        WalkDir::new(vault_base_dir)
            .min_depth(1)
            .max_depth(1)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_dir())
            .map(|e| e.into_path())
            .filter(|dir| {
                ["dot.envrc", "envs", "guarded", "swap"]
                    .iter()
                    .any(|name| self.fs.exists(&dir.join(name)))
            })
            .filter(|dir| !recorded.iter().any(|r| r.vault_path == *dir))
            .collect()
    }

    /// Every vault directly under `vault_base_dir` with the state of its project: healthy
    /// ones first, then the problems by kind; by name within each group.
    pub fn list_vaults(&self, vault_base_dir: &Path) -> ApplicationResult<Vec<VaultListing>> {
        let recorded = self
            .recorded_vaults(vault_base_dir)
            .into_iter()
            .map(|r| (r.vault_path, Some(r.project_path)));
        let unrecorded = self
            .unrecorded_vaults(vault_base_dir)
            .into_iter()
            .map(|vault_path| (vault_path, None));

        let mut listings = Vec::new();
        for (vault_path, project_path) in recorded.chain(unrecorded) {
            let state = match &project_path {
                None => VaultLinkState::Unknown,
                Some(p) if !self.fs.exists(p) => VaultLinkState::Moved,
                Some(p) if self.vault_service.is_used_by(&vault_path, p) => VaultLinkState::Ok,
                Some(_) => VaultLinkState::Unlinked,
            };
            // Only the counts are used, so any path does for a missing project.
            let files =
                self.status_impl(&vault_path, project_path.as_deref().unwrap_or(&vault_path))?;
            let swapped_in = files
                .iter()
                .filter(|f| matches!(f.state, SwapState::In { .. }))
                .count();
            listings.push(VaultListing {
                vault_id: vault_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
                vault_path,
                project_path,
                state,
                swapped_in,
                swapped_out: files.len() - swapped_in,
            });
        }
        listings.sort_by(|a, b| (a.state, &a.vault_id).cmp(&(b.state, &b.vault_id)));
        Ok(listings)
    }

    /// Get swap status for all vaults in a base directory.
    ///
    /// Scans for vault directories (those containing `dot.envrc`) and
    /// reports any files currently swapped in.
    ///
    /// # Arguments
    /// * `vault_base_dir` - Directory containing vaults
    ///
    /// # Returns
    /// Vec of VaultSwapStatus for vaults with active swaps (empty vec if all clean)
    pub fn status_all_vaults(
        &self,
        vault_base_dir: &Path,
    ) -> ApplicationResult<Vec<VaultSwapStatus>> {
        debug!(
            "status_all_vaults: vault_base_dir={}",
            vault_base_dir.display()
        );
        let mut results = Vec::new();

        if !self.fs.exists(vault_base_dir) {
            debug!("status_all_vaults: vault_base_dir does not exist");
            return Ok(results);
        }

        for RecordedVault {
            vault_id,
            vault_path,
            project_path,
        } in self.recorded_vaults(vault_base_dir)
        {
            let project_path_valid = self.fs.exists(&project_path);

            debug!(
                "status_all_vaults: checking vault {} -> project {} (valid={})",
                vault_id,
                project_path.display(),
                project_path_valid
            );

            // Get swap status directly from vault (works even if project path is stale)
            let status = match self.status_impl(&vault_path, &project_path) {
                Ok(s) => s,
                Err(e) => {
                    debug!(
                        "status_all_vaults: failed to get status for vault {}: {}",
                        vault_id, e
                    );
                    continue;
                }
            };

            // Filter to only active swaps (SwapState::In)
            let active_swaps: Vec<SwapFile> = status
                .into_iter()
                .filter(|s| matches!(s.state, SwapState::In { .. }))
                .collect();

            // Only include vaults with active swaps
            if !active_swaps.is_empty() {
                results.push(VaultSwapStatus {
                    vault_id,
                    vault_path,
                    // Only set project_path if it's valid (exists on disk)
                    project_path: if project_path_valid {
                        Some(project_path)
                    } else {
                        None
                    },
                    active_swaps,
                });
            }
        }

        debug!(
            "status_all_vaults: found {} vaults with active swaps",
            results.len()
        );
        Ok(results)
    }

    /// Swap out all swapped-in files in a project's vault.
    ///
    /// Convenience method to restore all active swaps to their original state.
    ///
    /// # Arguments
    /// * `project_dir` - Project directory
    ///
    /// # Returns
    /// Vec of SwapFile that were swapped out (empty if nothing was swapped in)
    pub fn swap_out_vault(&self, project_dir: &Path) -> ApplicationResult<Vec<SwapFile>> {
        debug!("swap_out_vault: project_dir={}", project_dir.display());

        let status = self.status(project_dir)?;
        let swapped_in: Vec<PathBuf> = status
            .iter()
            .filter(|s| matches!(s.state, SwapState::In { .. }))
            .map(|s| s.project_path.clone())
            .collect();

        if swapped_in.is_empty() {
            debug!("swap_out_vault: no files swapped in");
            return Ok(vec![]);
        }

        debug!("swap_out_vault: swapping out {} files", swapped_in.len());
        self.swap_out(project_dir, &swapped_in)
    }

    /// Swap out all vaults in vault_base_dir.
    ///
    /// Scans for vault directories (those containing `dot.envrc`) and
    /// swaps out any active swaps. Uses max_depth(1) - no recursion.
    ///
    /// # Arguments
    /// * `vault_base_dir` - Directory containing vaults
    ///
    /// Only entries this host swapped in are touched: another machine's lock is not ours
    /// to release. A failing vault (e.g. a sync conflict) is recorded and left swapped
    /// in; the remaining vaults still proceed.
    pub fn swap_out_all_vaults(&self, vault_base_dir: &Path) -> ApplicationResult<GlobalSwapOut> {
        debug!(
            "swap_out_all_vaults: vault_base_dir={}",
            vault_base_dir.display()
        );

        // First get status to find vaults with active swaps
        let statuses = self.status_all_vaults(vault_base_dir)?;

        if statuses.is_empty() {
            debug!("swap_out_all_vaults: no active swaps found");
            return Ok(GlobalSwapOut::default());
        }

        let hostname = Self::get_hostname()?;
        let mut outcome = GlobalSwapOut::default();

        for mut status in statuses {
            status
                .active_swaps
                .retain(|s| matches!(&s.state, SwapState::In { hostname: h } if *h == hostname));
            if status.active_swaps.is_empty() {
                continue;
            }
            match &status.project_path {
                Some(project_path) => {
                    let swapped_in: Vec<PathBuf> = status
                        .active_swaps
                        .iter()
                        .map(|s| s.project_path.clone())
                        .collect();

                    debug!(
                        "swap_out_all_vaults: swapping out {} files in {}",
                        swapped_in.len(),
                        status.vault_id
                    );

                    match self.swap_out(project_path, &swapped_in) {
                        Ok(_) => outcome.swapped_out.push(status),
                        Err(e) => outcome.failures.push((status.vault_id.clone(), e)),
                    }
                }
                None => {
                    // Nothing to restore into. The CLI names every such vault up front.
                    debug!(
                        "swap_out_all_vaults: skipping {}, its project path is gone",
                        status.vault_id
                    );
                }
            }
        }

        debug!(
            "swap_out_all_vaults: {} swapped out, {} failed",
            outcome.swapped_out.len(),
            outcome.failures.len()
        );
        Ok(outcome)
    }

    /// Validate a `swap delete` and describe what it would remove. Changes nothing.
    ///
    /// After the delete, the entry is no longer swap-managed and the project is in its
    /// swapped-out state:
    ///
    /// | state            | vault loses                          | project ends as   |
    /// |------------------|--------------------------------------|-------------------|
    /// | out              | override, ciphertexts, stray backup  | untouched         |
    /// | in (this host)   | sentinel, ciphertexts; backup moves  | original restored |
    /// | in (other host)  | refused                              | untouched         |
    /// | not managed      | refused                              | untouched         |
    ///
    /// All-or-nothing: every refused path is collected into one `DeleteRefused`.
    pub fn plan_delete(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<SwapDeletion>> {
        let vault = self
            .vault_service
            .get(project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.to_path_buf()))?;

        // Validate metadata - warn if out of sync
        self.validate_metadata(&vault, project_dir);

        let hostname = Self::get_hostname()?;
        let swap_dir = vault.path.join("swap");
        debug!(
            "plan_delete: project_dir={}, files={:?}",
            project_dir.display(),
            files
        );

        let mut plan = Vec::new();
        let mut problems = Vec::new();

        for file in files {
            let (project_path, relative) = Self::resolve_entry(project_dir, file, true)?;

            let sentinel_path = match self.find_any_sentinel(&swap_dir, &relative) {
                Some((_, host)) if host != hostname => {
                    problems.push(DeleteProblem::SwappedInElsewhere {
                        path: relative,
                        hostname: host,
                    });
                    continue;
                }
                Some((path, _)) => Some(path),
                None => None,
            };

            // Vault stores neutralized dotfiles (e.g. .github → dot.github),
            // matching swap in/out/init. Without this the override is never found.
            let vault_path = swap_dir.join(neutralize_path(&relative));

            // A path inside (or around) a swapped-in entry would delete content of its
            // locked vault copy (or the lock itself).
            self.refuse_nested(&swap_dir, &neutralize_path(&relative))?;
            let has_override = self.fs.exists_or_is_symlink(&vault_path);
            let backup_path = Some(Self::get_backup_path(&swap_dir, &relative))
                .filter(|p| self.fs.exists_or_is_symlink(p));
            let encrypted = encrypted_siblings(&vault_path);

            if sentinel_path.is_none()
                && !has_override
                && backup_path.is_none()
                && encrypted.is_empty()
            {
                problems.push(DeleteProblem::NotManaged {
                    path: relative,
                    list_cmd: "rsenv swap status",
                });
                continue;
            }

            // Unsynced edits: the project copy differs from the vault copy.
            let modified = sentinel_path.is_some()
                && has_override
                && self.fs.exists_or_is_symlink(&project_path)
                && !self.compare_entry(&vault_path, &project_path)?.is_empty();

            plan.push(SwapDeletion {
                project_path,
                relative,
                vault_path,
                has_override,
                backup_path,
                sentinel_path,
                encrypted,
                modified,
            });
        }

        if !problems.is_empty() {
            return Err(ApplicationError::DeleteRefused { problems });
        }
        Ok(plan)
    }

    /// Carry out a plan from [`Self::plan_delete`].
    ///
    /// For a swapped-in entry the project content is removed BEFORE the backup is moved
    /// back. That needs no temp copy and loses nothing on failure: the original stays in
    /// the backup until it lands, and the sentinel goes last, so a failed run is still
    /// "swapped in" and re-running the delete completes it.
    pub fn apply_delete(&self, project_dir: &Path, plan: &[SwapDeletion]) -> ApplicationResult<()> {
        for entry in plan {
            debug!("apply_delete: {}", entry.relative.display());

            if let Some(sentinel) = &entry.sentinel_path {
                if self.fs.exists_or_is_symlink(&entry.project_path) {
                    self.fs
                        .remove_any(&entry.project_path)
                        .with_path_context("discard swapped-in content", &entry.project_path)?;
                }
                if let Some(backup) = &entry.backup_path {
                    self.fs
                        .move_path(backup, &entry.project_path)
                        .map_err(|e| ApplicationError::OperationFailed {
                            context: format!(
                                "restore {} from {}",
                                entry.project_path.display(),
                                backup.display()
                            ),
                            source: Box::new(e),
                        })?;
                }
                self.fs
                    .remove_any(sentinel)
                    .with_path_context("remove sentinel", sentinel)?;
            } else if let Some(backup) = &entry.backup_path {
                // Swapped out yet a backup exists: left over from an interrupted swap.
                self.fs
                    .remove_any(backup)
                    .with_path_context("delete backup", backup)?;
            }

            if self.fs.exists_or_is_symlink(&entry.vault_path) {
                self.fs
                    .remove_any(&entry.vault_path)
                    .with_path_context("delete vault file", &entry.vault_path)?;
            }
            for enc in &entry.encrypted {
                self.fs
                    .remove_file(enc)
                    .with_path_context("delete encrypted file", enc)?;
            }
        }

        // A swapped-in entry just changed state; same direnv refresh as swap_in/swap_out.
        if plan.iter().any(SwapDeletion::swapped_in) {
            if let Some(vault) = self.vault_service.get(project_dir)? {
                self.notify_direnv(&vault.path);
            }
        }
        Ok(())
    }

    /// Remove entries from swap management: [`Self::plan_delete`] then
    /// [`Self::apply_delete`], without asking.
    pub fn delete(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<SwapDeletion>> {
        let plan = self.plan_delete(project_dir, files)?;
        self.apply_delete(project_dir, &plan)?;
        Ok(plan)
    }

    /// Get the current swap state of a file by checking vault for sentinel.
    fn get_swap_state(&self, swap_dir: &Path, relative: &Path) -> ApplicationResult<SwapState> {
        if let Some((_, hostname)) = self.find_any_sentinel(swap_dir, relative) {
            Ok(SwapState::In { hostname })
        } else {
            Ok(SwapState::Out)
        }
    }

    /// Get current hostname.
    fn get_hostname() -> ApplicationResult<String> {
        hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .map_err(|e| ApplicationError::OperationFailed {
                context: "get hostname".to_string(),
                source: Box::new(e),
            })
    }
}

/// True when `path` lies *inside* a sentinel or backup directory.
///
/// Entries under those trees are the swapped content itself, not swap units. Without this
/// check a file inside a swapped directory that happens to be named
/// `x@@host@@rsenv_active` would be mistaken for a sentinel of its own.
fn is_inside_special_dir(path: &Path) -> bool {
    path.ancestors().skip(1).any(|ancestor| {
        ancestor
            .file_name()
            .map(|n| is_special_name(&n.to_string_lossy()))
            .unwrap_or(false)
    })
}

/// Suffix of the new vault copy a sync builds next to the old one.
const SYNC_NEW: &str = "@@rsenv_sync_new";
/// Suffix the old vault copy is renamed to while a sync swaps in the new one.
const SYNC_OLD: &str = "@@rsenv_sync_old";

/// Suffix a swapped-in project copy is renamed to by `swap out` before it is deleted.
const REMOVING: &str = ".rsenv_removing";

/// Names rsenv owns inside `swap/`: locks, backups and in-flight sync copies.
fn is_special_name(name: &str) -> bool {
    name.ends_with("@@rsenv_active")
        || name.ends_with(".rsenv_original")
        || name.ends_with(SYNC_NEW)
        || name.ends_with(SYNC_OLD)
}

/// Parse a sentinel file name of the form `<base>@@<hostname>@@rsenv_active`.
///
/// Returns `(base_name, hostname)`, where `base_name` is still NEUTRALIZED
/// (`dot.claude`, not `.claude`).
///
/// Shared by `status_impl` and `find_sentinels` so the two can never disagree about what
/// counts as a sentinel. Note a base name containing `@@` yields more than three parts and
/// is deliberately not recognised — matching the existing behaviour of `find_any_sentinel`.
fn parse_sentinel_name(name: &str) -> Option<(&str, &str)> {
    if !name.ends_with("@@rsenv_active") {
        return None;
    }
    let parts: Vec<&str> = name.split("@@").collect();
    if parts.len() == 3 && parts[2] == "rsenv_active" {
        Some((parts[0], parts[1]))
    } else {
        None
    }
}

/// Sanitize path by trimming trailing whitespace from each component.
/// Handles NBSP (U+00A0) and other whitespace that can sneak in via copy-paste.
fn sanitize_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut result = PathBuf::new();

    for component in path.components() {
        match component {
            Component::Normal(s) => {
                let s = s.to_string_lossy();
                let trimmed = s.trim_end_matches(|c: char| c.is_whitespace());
                if !trimmed.is_empty() {
                    result.push(trimmed);
                }
            }
            Component::Prefix(p) => result.push(p.as_os_str()),
            Component::RootDir => result.push("/"),
            Component::CurDir => result.push("."),
            Component::ParentDir => result.push(".."),
        }
    }

    result
}

/// Filters swap files to only include leaf entries.
/// An entry is a leaf if no other entry in the list has it as an ancestor.
fn filter_to_leaves(mut files: Vec<SwapFile>) -> Vec<SwapFile> {
    // Sort by path depth (deeper paths first) for efficient comparison
    files.sort_by(|a, b| {
        b.project_path
            .components()
            .count()
            .cmp(&a.project_path.components().count())
    });

    let mut leaves = Vec::new();

    for file in files {
        // Check if any already-added leaf has this path as an ancestor
        let is_ancestor = leaves.iter().any(|leaf: &SwapFile| {
            leaf.project_path.starts_with(&file.project_path)
                && leaf.project_path != file.project_path
        });

        if !is_ancestor {
            leaves.push(file);
        }
    }

    // Re-sort by path for consistent output
    leaves.sort_by(|a, b| a.project_path.cmp(&b.project_path));
    leaves
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_swap_file(project_path: &str) -> SwapFile {
        SwapFile {
            project_path: PathBuf::from(project_path),
            vault_path: PathBuf::from(format!("/vault/swap{}", project_path)),
            state: SwapState::Out,
        }
    }

    #[test]
    fn given_flat_list_when_filter_to_leaves_then_all_kept() {
        let files = vec![
            make_swap_file("/project/a.txt"),
            make_swap_file("/project/b.txt"),
            make_swap_file("/project/c.txt"),
        ];

        let result = filter_to_leaves(files);

        assert_eq!(result.len(), 3);
    }

    #[test]
    fn given_parent_and_child_when_filter_to_leaves_then_only_child_kept() {
        let files = vec![
            make_swap_file("/project/app"),
            make_swap_file("/project/app/config.yml"),
        ];

        let result = filter_to_leaves(files);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].project_path,
            PathBuf::from("/project/app/config.yml")
        );
    }

    #[test]
    fn given_deep_hierarchy_when_filter_to_leaves_then_only_deepest_kept() {
        let files = vec![
            make_swap_file("/project/app"),
            make_swap_file("/project/app/src"),
            make_swap_file("/project/app/src/main"),
            make_swap_file("/project/app/src/main/config.yml"),
        ];

        let result = filter_to_leaves(files);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].project_path,
            PathBuf::from("/project/app/src/main/config.yml")
        );
    }

    #[test]
    fn given_mixed_hierarchy_when_filter_to_leaves_then_only_leaves_kept() {
        // Simulates the real-world case from the bug report
        let files = vec![
            make_swap_file("/project/.claude"),
            make_swap_file("/project/app"),
            make_swap_file("/project/app/src"),
            make_swap_file("/project/app/src/main/resources/application-local.yml"),
            make_swap_file("/project/dockercompose"),
            make_swap_file("/project/dockercompose/docker-compose.yml"),
            make_swap_file("/project/CLAUDE.md"),
        ];

        let result = filter_to_leaves(files);

        assert_eq!(result.len(), 4);
        let paths: Vec<_> = result.iter().map(|f| &f.project_path).collect();
        assert!(paths.contains(&&PathBuf::from("/project/.claude")));
        assert!(paths.contains(&&PathBuf::from(
            "/project/app/src/main/resources/application-local.yml"
        )));
        assert!(paths.contains(&&PathBuf::from("/project/dockercompose/docker-compose.yml")));
        assert!(paths.contains(&&PathBuf::from("/project/CLAUDE.md")));
    }

    #[test]
    fn given_sibling_dirs_with_children_when_filter_to_leaves_then_children_kept() {
        let files = vec![
            make_swap_file("/project/app"),
            make_swap_file("/project/app/a.txt"),
            make_swap_file("/project/lib"),
            make_swap_file("/project/lib/b.txt"),
        ];

        let result = filter_to_leaves(files);

        assert_eq!(result.len(), 2);
        let paths: Vec<_> = result.iter().map(|f| &f.project_path).collect();
        assert!(paths.contains(&&PathBuf::from("/project/app/a.txt")));
        assert!(paths.contains(&&PathBuf::from("/project/lib/b.txt")));
    }

    #[test]
    fn given_empty_list_when_filter_to_leaves_then_empty() {
        let files: Vec<SwapFile> = vec![];
        let result = filter_to_leaves(files);
        assert!(result.is_empty());
    }

    #[test]
    fn given_path_with_trailing_nbsp_when_sanitize_then_trimmed() {
        // U+00A0 is non-breaking space
        let path = PathBuf::from("thoughts/doc\u{00A0}");
        let result = sanitize_path(&path);
        assert_eq!(result, PathBuf::from("thoughts/doc"));
    }

    #[test]
    fn given_path_with_trailing_space_when_sanitize_then_trimmed() {
        let path = PathBuf::from("thoughts/doc ");
        let result = sanitize_path(&path);
        assert_eq!(result, PathBuf::from("thoughts/doc"));
    }

    #[test]
    fn given_clean_path_when_sanitize_then_unchanged() {
        let path = PathBuf::from("thoughts/doc/file.txt");
        let result = sanitize_path(&path);
        assert_eq!(result, PathBuf::from("thoughts/doc/file.txt"));
    }

    #[test]
    fn given_path_with_multiple_trailing_whitespace_when_sanitize_then_all_trimmed() {
        let path = PathBuf::from("a\u{00A0}/b /c\t");
        let result = sanitize_path(&path);
        assert_eq!(result, PathBuf::from("a/b/c"));
    }
}
