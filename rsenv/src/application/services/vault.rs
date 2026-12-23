//! Vault (project-associated directory) management service
//!
//! Handles creation and management of vaults - secure storage locations
//! for project-specific sensitive files and configurations.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tracing::debug;

use crate::application::dotfile::{neutralize_path, restore_path};
use crate::application::hash::{encrypted_siblings, is_old_enc_format, parse_encrypted_filename};
use crate::application::services::environment::{default_env_content, DEFAULT_ENVS};
use crate::application::{ApplicationError, ApplicationResult, DeleteProblem, IoResultExt};
use crate::config::Settings;
use crate::domain::{expand_env_vars, GuardedFile, Vault};
use crate::infrastructure::traits::FileSystem;

/// One validated entry of a `guard delete`. Guarded data has no other copy, so the CLI
/// shows this plan and asks before [`VaultService::apply_guard_delete`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardDeletion {
    /// Absolute project path (the guard link, which may be gone).
    pub project_path: PathBuf,
    /// Project-relative path in PROJECT-side naming, as the user named it.
    pub relative: PathBuf,
    /// Vault copy (`guarded/<neutralized>`).
    pub vault_path: PathBuf,
    /// Whether the vault copy exists (after `sops clean` only ciphertext may be left).
    pub has_vault_file: bool,
    /// Whether the project path is our guard link and gets removed.
    pub has_link: bool,
    /// Ciphertexts of the vault copy (`<name>.<hash>.enc`).
    pub encrypted: Vec<PathBuf>,
}

/// Vault management service.
pub struct VaultService {
    fs: Arc<dyn FileSystem>,
    settings: Arc<Settings>,
}

impl VaultService {
    /// Create a new vault service.
    pub fn new(fs: Arc<dyn FileSystem>, settings: Arc<Settings>) -> Self {
        Self { fs, settings }
    }

    /// Discover vault path from project's .envrc symlink.
    ///
    /// This is a standalone function that doesn't require Settings,
    /// enabling vault discovery before full config loading.
    ///
    /// # Arguments
    /// * `fs` - FileSystem trait for file operations
    /// * `project_dir` - Path to the project directory
    ///
    /// # Returns
    /// Some(vault_path) if project is initialized, None otherwise
    pub fn discover_vault_path(
        fs: &dyn FileSystem,
        project_dir: &Path,
    ) -> ApplicationResult<Option<std::path::PathBuf>> {
        // Canonicalize project_dir for consistent path handling
        let project_dir = match fs.canonicalize(project_dir) {
            Ok(p) => p,
            Err(_) => return Ok(None), // Project dir doesn't exist
        };
        let envrc_path = project_dir.join(".envrc");

        // Check if .envrc exists and is a symlink
        if !fs.exists(&envrc_path) || !fs.is_symlink(&envrc_path) {
            return Ok(None);
        }

        // Read symlink target
        let target = match fs.read_link(&envrc_path) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };

        // Target should be dot.envrc in a vault directory
        if !target.ends_with("dot.envrc") {
            return Ok(None);
        }

        // Resolve relative symlink target to absolute path
        let resolved_target = if target.is_relative() {
            project_dir.join(&target)
        } else {
            target.clone()
        };

        // Canonicalize to get clean absolute path
        let resolved_target = match fs.canonicalize(&resolved_target) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };

        // Get vault directory (parent of dot.envrc)
        Ok(resolved_target.parent().map(|p| p.to_path_buf()))
    }

    /// Initialize a vault for a project.
    ///
    /// Creates a new vault directory and links it to the project via .envrc symlink.
    /// If the project already has a vault, returns the existing one.
    ///
    /// # Arguments
    /// * `project_dir` - Path to the project directory
    /// * `absolute` - If true, use absolute paths for symlinks; otherwise use relative paths
    ///
    /// # Returns
    /// The created or existing Vault
    pub fn init(&self, project_dir: &Path, absolute: bool) -> ApplicationResult<Vault> {
        debug!(
            "init: project_dir={}, absolute={}",
            project_dir.display(),
            absolute
        );
        // Canonicalize project_dir for consistent path handling
        let project_dir =
            self.fs
                .canonicalize(project_dir)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("canonicalize project dir: {}", project_dir.display()),
                    source: Box::new(e),
                })?;

        // Check if already initialized
        if let Some(vault) = self.get(&project_dir)? {
            debug!("init: already initialized at {}", vault.path.display());
            return Ok(vault);
        }

        // Generate sentinel ID: projectname-shortid
        let project_name = project_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project");
        let short_id = Self::generate_short_id();
        let sentinel_id = format!("{}-{}", project_name, short_id);

        // Create vault directory
        let vault_path = self.settings.vaults_dir().join(&sentinel_id);
        debug!("init: creating vault at {}", vault_path.display());
        self.fs
            .create_dir_all(&vault_path)
            .map_err(|e| ApplicationError::OperationFailed {
                context: format!("create vault directory: {}", vault_path.display()),
                source: Box::new(e),
            })?;

        // Canonicalize vault path for consistency with get()
        let vault_path =
            self.fs
                .canonicalize(&vault_path)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("canonicalize vault path: {}", vault_path.display()),
                    source: Box::new(e),
                })?;

        // Handle existing .envrc: move to vault as dot.envrc (preserving user content)
        let envrc_link = project_dir.join(".envrc");
        let dot_envrc_path = vault_path.join("dot.envrc");
        let relative = !absolute;

        if self.fs.exists(&envrc_link) {
            if self.fs.is_symlink(&envrc_link) {
                // Remove existing symlink, create empty dot.envrc
                self.fs.remove_file(&envrc_link).map_err(|e| {
                    ApplicationError::OperationFailed {
                        context: format!(
                            "remove existing .envrc symlink: {}",
                            envrc_link.display()
                        ),
                        source: Box::new(e),
                    }
                })?;
                self.fs.write(&dot_envrc_path, "").map_err(|e| {
                    ApplicationError::OperationFailed {
                        context: format!("create dot.envrc: {}", dot_envrc_path.display()),
                        source: Box::new(e),
                    }
                })?;
            } else {
                // MOVE existing .envrc to vault as dot.envrc (preserving user content!)
                self.fs.rename(&envrc_link, &dot_envrc_path).map_err(|e| {
                    ApplicationError::OperationFailed {
                        context: format!("move existing .envrc to {}", dot_envrc_path.display()),
                        source: Box::new(e),
                    }
                })?;
            }
        } else {
            // No existing .envrc - create empty dot.envrc
            self.fs
                .write(&dot_envrc_path, "")
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("create dot.envrc: {}", dot_envrc_path.display()),
                    source: Box::new(e),
                })?;
        }

        // Inject rsenv section into dot.envrc (preserves existing content)
        let section_data =
            Self::generate_rsenv_section(&sentinel_id, &project_dir, &vault_path, relative);
        crate::application::envrc::update_dot_envrc(&self.fs, &dot_envrc_path, &section_data)?;

        // Create vault subdirectories and default env files
        self.create_vault_subdirectories(&vault_path)?;
        self.create_default_env_files(&vault_path)?;

        // Create .envrc symlink in project pointing to vault's dot.envrc
        let symlink_result = if absolute {
            self.fs.symlink(&dot_envrc_path, &envrc_link)
        } else {
            self.fs.symlink_relative(&dot_envrc_path, &envrc_link)
        };
        symlink_result.map_err(|e| ApplicationError::OperationFailed {
            context: format!(
                "create .envrc symlink: {} -> {}",
                envrc_link.display(),
                dot_envrc_path.display()
            ),
            source: Box::new(e),
        })?;

        Ok(Vault {
            path: vault_path,
            sentinel_id,
        })
    }

    /// Get the vault for a project, if one exists.
    ///
    /// Checks if the project has a .envrc symlink pointing to a vault.
    ///
    /// # Arguments
    /// * `project_dir` - Path to the project directory
    ///
    /// # Returns
    /// Some(Vault) if initialized, None otherwise
    pub fn get(&self, project_dir: &Path) -> ApplicationResult<Option<Vault>> {
        debug!("get: project_dir={}", project_dir.display());
        // Canonicalize project_dir for consistent path handling
        let project_dir = match self.fs.canonicalize(project_dir) {
            Ok(p) => p,
            Err(_) => {
                debug!("get: project dir does not exist");
                return Ok(None);
            }
        };
        let envrc_path = project_dir.join(".envrc");

        // Check if .envrc exists and is a symlink
        if !self.fs.exists(&envrc_path) || !self.fs.is_symlink(&envrc_path) {
            debug!("get: no .envrc symlink found");
            return Ok(None);
        }

        // Read symlink target
        let target =
            self.fs
                .read_link(&envrc_path)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("read .envrc symlink: {}", envrc_path.display()),
                    source: Box::new(e),
                })?;

        // Target should be dot.envrc in a vault directory
        if !target.ends_with("dot.envrc") {
            return Ok(None);
        }

        // Resolve relative symlink target to absolute path
        let resolved_target = if target.is_relative() {
            project_dir.join(&target)
        } else {
            target.clone()
        };

        // Canonicalize to get clean absolute path
        let resolved_target = self.fs.canonicalize(&resolved_target).map_err(|e| {
            ApplicationError::OperationFailed {
                context: format!("resolve vault path: {}", resolved_target.display()),
                source: Box::new(e),
            }
        })?;

        // Get vault directory (parent of dot.envrc)
        let vault_path =
            resolved_target
                .parent()
                .ok_or_else(|| ApplicationError::OperationFailed {
                    context: format!("invalid vault path: {}", resolved_target.display()),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "cannot determine vault directory",
                    )),
                })?;

        // Extract sentinel_id from vault directory name
        let sentinel_id = vault_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| ApplicationError::OperationFailed {
                context: format!("invalid vault name: {}", vault_path.display()),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "cannot determine sentinel ID",
                )),
            })?
            .to_string();

        debug!("get: found vault at {}", vault_path.display());
        Ok(Some(Vault {
            path: vault_path.to_path_buf(),
            sentinel_id,
        }))
    }

    /// Whether `project_dir` exists and its `.envrc` leads to the vault at `vault_path`.
    pub fn is_used_by(&self, vault_path: &Path, project_dir: &Path) -> bool {
        self.get(project_dir)
            .ok()
            .flatten()
            .is_some_and(|v| same_dir(&v.path, vault_path))
    }

    /// Reconnect a project to its vault by re-creating the .envrc symlink.
    ///
    /// Use this when the .envrc symlink is deleted or when the project has moved.
    /// Updates state.sourceDir in dot.envrc if the project path has changed.
    ///
    /// # Arguments
    /// * `dot_envrc_path` - Path to the dot.envrc file in the vault
    /// * `project_dir` - Path to the project directory (may be new location)
    ///
    /// # Returns
    /// The Vault that was reconnected
    pub fn reconnect(&self, dot_envrc_path: &Path, project_dir: &Path) -> ApplicationResult<Vault> {
        debug!(
            "reconnect: dot_envrc={}, project_dir={}",
            dot_envrc_path.display(),
            project_dir.display()
        );
        // Verify dot.envrc exists
        if !self.fs.exists(dot_envrc_path) {
            return Err(ApplicationError::OperationFailed {
                context: format!("dot.envrc not found: {}", dot_envrc_path.display()),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "file not found",
                )),
            });
        }

        // Read and parse metadata
        let content = self.fs.read_to_string(dot_envrc_path).map_err(|e| {
            ApplicationError::OperationFailed {
                context: format!("read dot.envrc: {}", dot_envrc_path.display()),
                source: Box::new(e),
            }
        })?;

        let metadata =
            crate::application::envrc::parse_rsenv_metadata(&content).ok_or_else(|| {
                ApplicationError::OperationFailed {
                    context: format!("no rsenv section in: {}", dot_envrc_path.display()),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "not an rsenv-managed file",
                    )),
                }
            })?;

        // Canonicalize project_dir
        let project_dir =
            self.fs
                .canonicalize(project_dir)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("canonicalize project dir: {}", project_dir.display()),
                    source: Box::new(e),
                })?;

        // Get vault path (parent of dot.envrc)
        let dot_envrc_path = self.fs.canonicalize(dot_envrc_path).map_err(|e| {
            ApplicationError::OperationFailed {
                context: format!("canonicalize dot.envrc: {}", dot_envrc_path.display()),
                source: Box::new(e),
            }
        })?;

        let vault_path =
            dot_envrc_path
                .parent()
                .ok_or_else(|| ApplicationError::OperationFailed {
                    context: format!("invalid vault path: {}", dot_envrc_path.display()),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "cannot determine vault directory",
                    )),
                })?;

        // The record may use $HOME; compare what it means, and write it back the same way.
        let record_project_dir = || {
            if Path::new(&expand_env_vars(&metadata.source_dir)) == project_dir {
                return Ok(());
            }
            let home_dir = std::env::var("HOME").unwrap_or_default();
            crate::application::envrc::update_source_dir(
                &self.fs,
                &dot_envrc_path,
                &home_relative(&project_dir, &home_dir),
            )
        };

        // Check if .envrc already exists in project
        let envrc_link = project_dir.join(".envrc");
        if self.fs.is_symlink(&envrc_link) {
            let resolved = self.fs.canonicalize(&envrc_link).ok();
            if resolved.as_ref() == Some(&dot_envrc_path) {
                // A relative link survives a move to a sibling path; the record does not.
                record_project_dir()?;
                return Ok(Vault {
                    path: vault_path.to_path_buf(),
                    sentinel_id: metadata.sentinel,
                });
            }
            // Dangling after a move, but still naming this vault: replace it. A link that
            // names another vault is never ours to drop, whether or not it resolves.
            let names_this_vault = vault_path.file_name().is_some_and(|id| {
                self.fs
                    .read_link(&envrc_link)
                    .is_ok_and(|target| target.ends_with(Path::new(id).join("dot.envrc")))
            });
            if resolved.is_some() || !names_this_vault {
                return Err(ApplicationError::OperationFailed {
                    context: format!(
                        ".envrc symlink exists but points elsewhere: {}",
                        envrc_link.display()
                    ),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "symlink points to different target",
                    )),
                });
            }
            self.fs
                .remove_file(&envrc_link)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("remove dangling .envrc symlink: {}", envrc_link.display()),
                    source: Box::new(e),
                })?;
        } else if self.fs.exists(&envrc_link) {
            // Regular file exists - cannot overwrite
            return Err(ApplicationError::OperationFailed {
                context: format!(
                    "cannot overwrite existing .envrc file: {}",
                    envrc_link.display()
                ),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "regular file exists",
                )),
            });
        }

        // Create .envrc symlink (relative or absolute based on metadata)
        let symlink_result = if metadata.relative {
            self.fs.symlink_relative(&dot_envrc_path, &envrc_link)
        } else {
            self.fs.symlink(&dot_envrc_path, &envrc_link)
        };
        symlink_result.map_err(|e| ApplicationError::OperationFailed {
            context: format!(
                "create .envrc symlink: {} -> {}",
                envrc_link.display(),
                dot_envrc_path.display()
            ),
            source: Box::new(e),
        })?;

        record_project_dir()?;

        Ok(Vault {
            path: vault_path.to_path_buf(),
            sentinel_id: metadata.sentinel,
        })
    }

    /// Generate a short ID for the vault (8 hex characters).
    fn generate_short_id() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{:08x}", (timestamp as u32) ^ std::process::id())
    }

    /// Create vault subdirectories (guarded, swap, envs).
    fn create_vault_subdirectories(&self, vault_dir: &Path) -> ApplicationResult<()> {
        for subdir in ["guarded", "swap", "envs"] {
            self.fs
                .create_dir_all(&vault_dir.join(subdir))
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!(
                        "create vault subdirectory: {}/{}",
                        vault_dir.display(),
                        subdir
                    ),
                    source: Box::new(e),
                })?;
        }
        Ok(())
    }

    /// Create default environment files in the envs subdirectory.
    fn create_default_env_files(&self, vault_dir: &Path) -> ApplicationResult<()> {
        let envs_dir = vault_dir.join("envs");
        for env in DEFAULT_ENVS {
            let path = envs_dir.join(format!("{}.env", env));
            self.fs
                .write(&path, &default_env_content(env))
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("create env file: {}", path.display()),
                    source: Box::new(e),
                })?;
        }
        Ok(())
    }

    /// Generate the rsenv section content (without delimiters).
    ///
    /// The content is meant to be injected via `update_dot_envrc()` which
    /// adds the section delimiters and handles existing content preservation.
    fn generate_rsenv_section(
        sentinel_id: &str,
        project_dir: &Path,
        vault_path: &Path,
        relative: bool,
    ) -> String {
        use chrono::Utc;

        let timestamp = Utc::now().to_rfc3339();

        // Convert paths to use $HOME for portability
        let home_dir = std::env::var("HOME").unwrap_or_default();
        let source_dir = home_relative(project_dir, &home_dir);
        let vault_var = home_relative(vault_path, &home_dir);

        format!(
            r#"# config.relative = {relative}
# config.version = 2
# state.sentinel = '{sentinel_id}'
# state.timestamp = '{timestamp}'
# state.sourceDir = '{source_dir}'
export RSENV_VAULT={vault_var}
{vars_marker}"#,
            sentinel_id = sentinel_id,
            relative = relative,
            timestamp = timestamp,
            source_dir = source_dir,
            vault_var = vault_var,
            vars_marker = crate::application::envrc::VARS_SECTION_DELIMITER,
        )
    }

    /// Project-relative paths of the vault's guarded files, sorted.
    ///
    /// `guarded/` holds dot-names (`dot.secret`) and, once encrypted, ciphertexts
    /// (`dot.secret.<hash8>.enc`) next to them; `sops clean` may have removed the
    /// plaintext. Each such group is ONE guarded file, reported under its project name.
    pub fn guarded_paths(&self, vault: &Vault) -> ApplicationResult<Vec<PathBuf>> {
        let guarded_dir = vault.path.join("guarded");
        if !self.fs.exists(&guarded_dir) {
            return Ok(Vec::new());
        }
        let mut paths = std::collections::BTreeSet::new();
        for entry in walkdir::WalkDir::new(&guarded_dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| !e.file_type().is_dir())
        {
            let Ok(rel) = entry.path().strip_prefix(&guarded_dir) else {
                continue;
            };
            let vault_rel = match parse_encrypted_filename(rel) {
                Some((name, _hash)) => rel.with_file_name(name),
                None if is_old_enc_format(rel) => rel.with_extension(""),
                None => rel.to_path_buf(),
            };
            paths.insert(restore_path(&vault_rel));
        }
        Ok(paths.into_iter().collect())
    }

    /// Guard a file by moving it to the vault and creating a symlink.
    ///
    /// # Arguments
    /// * `file` - Path to the file to guard (must be within an initialized project)
    /// * `absolute` - If true, use absolute paths for symlinks; otherwise use relative paths
    ///
    /// # Returns
    /// GuardedFile with project and vault paths
    pub fn guard(&self, file: &Path, absolute: bool) -> ApplicationResult<GuardedFile> {
        debug!("guard: file={}, absolute={}", file.display(), absolute);
        // Check if file is already guarded (symlink to vault)
        if self.fs.is_symlink(file) {
            if let Ok(target) = self.fs.read_link(file) {
                if target.to_string_lossy().contains("/guarded/") {
                    return Err(ApplicationError::AlreadyGuarded(file.to_path_buf()));
                }
            }
        }

        // Canonicalize file path for consistent path handling
        let file = self
            .fs
            .canonicalize(file)
            .map_err(|e| ApplicationError::OperationFailed {
                context: format!("canonicalize file: {}", file.display()),
                source: Box::new(e),
            })?;

        // Find the project directory by looking for .envrc symlink
        let project_dir = self.find_project_dir(&file)?;
        let vault = self
            .get(&project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.clone()))?;

        // Compute relative path within project
        let relative_path =
            file.strip_prefix(&project_dir)
                .map_err(|_| ApplicationError::OperationFailed {
                    context: format!(
                        "file {} is not within project {}",
                        file.display(),
                        project_dir.display()
                    ),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "file not in project",
                    )),
                })?;

        // Create vault path with same structure, but neutralize dotfiles
        // (.gitignore -> dot.gitignore) to prevent them from affecting vault
        let neutralized_relative = neutralize_path(relative_path);
        let vault_path = vault.path.join("guarded").join(&neutralized_relative);

        // Create parent directories in vault
        self.fs
            .ensure_parent(&vault_path)
            .with_path_context("create vault directory for", &vault_path)?;

        // Move file to vault
        debug!(
            "guard: moving {} to {}",
            file.display(),
            vault_path.display()
        );
        self.fs
            .rename(&file, &vault_path)
            .map_err(|e| ApplicationError::OperationFailed {
                context: format!("move file {} to {}", file.display(), vault_path.display()),
                source: Box::new(e),
            })?;

        // Create symlink in project (relative by default)
        debug!("guard: creating symlink at {}", file.display());
        let symlink_result = if absolute {
            self.fs.symlink(&vault_path, &file)
        } else {
            self.fs.symlink_relative(&vault_path, &file)
        };
        symlink_result.map_err(|e| ApplicationError::OperationFailed {
            context: format!(
                "create symlink {} -> {}",
                file.display(),
                vault_path.display()
            ),
            source: Box::new(e),
        })?;

        Ok(GuardedFile {
            project_path: file,
            vault_path,
            encrypted: false,
        })
    }

    /// Unguard a file by restoring it from the vault.
    ///
    /// # Arguments
    /// * `file` - Path to the symlink in the project
    ///
    /// # Returns
    /// Ok(()) on success
    pub fn unguard(&self, file: &Path) -> ApplicationResult<()> {
        debug!("unguard: file={}", file.display());
        // Verify it's a symlink
        if !self.fs.is_symlink(file) {
            return Err(ApplicationError::OperationFailed {
                context: format!("not a guarded file (not a symlink): {}", file.display()),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "not a symlink",
                )),
            });
        }

        // Read symlink target
        let link_target =
            self.fs
                .read_link(file)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("read symlink: {}", file.display()),
                    source: Box::new(e),
                })?;

        // Resolve relative symlink target to absolute path
        let vault_path = if link_target.is_relative() {
            let file_parent = file.parent().unwrap_or(Path::new("."));
            self.fs
                .canonicalize(&file_parent.join(&link_target))
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("resolve symlink target: {}", link_target.display()),
                    source: Box::new(e),
                })?
        } else {
            link_target
        };

        // Verify vault file exists
        if !self.fs.exists(&vault_path) {
            return Err(ApplicationError::OperationFailed {
                context: format!("vault file not found: {}", vault_path.display()),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "vault file missing",
                )),
            });
        }

        // Remove symlink
        self.fs
            .remove_file(file)
            .map_err(|e| ApplicationError::OperationFailed {
                context: format!("remove symlink: {}", file.display()),
                source: Box::new(e),
            })?;

        // Move file from vault back to project
        debug!("unguard: restoring {} from vault", file.display());
        self.fs
            .rename(&vault_path, file)
            .map_err(|e| ApplicationError::OperationFailed {
                context: format!(
                    "restore file from {} to {}",
                    vault_path.display(),
                    file.display()
                ),
                source: Box::new(e),
            })?;

        Ok(())
    }

    /// Validate a `guard delete` and describe what it would remove. Changes nothing.
    ///
    /// Unlike `guard restore`, which brings the file back into the project, delete
    /// leaves no trace: vault copy, its ciphertexts and the project link all go.
    ///
    /// The vault path is computed from the project path, never read from the link, so
    /// an entry whose link was removed or dangles (after `sops clean`) can still be
    /// deleted. A project path that is not our guard link is never touched.
    ///
    /// All-or-nothing: every refused path is collected into one `DeleteRefused`.
    pub fn plan_guard_delete(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<GuardDeletion>> {
        let vault = self
            .get(project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.to_path_buf()))?;
        let guarded_dir = vault.path.join("guarded");
        debug!(
            "plan_guard_delete: project_dir={}, files={:?}",
            project_dir.display(),
            files
        );

        let mut plan = Vec::new();
        let mut problems = Vec::new();

        for file in files {
            let project_path = if file.is_absolute() {
                file.clone()
            } else {
                project_dir.join(file)
            };
            let relative = project_path
                .strip_prefix(project_dir)
                .map_err(|_| ApplicationError::OperationFailed {
                    context: format!(
                        "file {} is not within project {}",
                        project_path.display(),
                        project_dir.display()
                    ),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "file not in project",
                    )),
                })?
                .to_path_buf();

            let neutralized = neutralize_path(&relative);
            let vault_path = guarded_dir.join(&neutralized);
            let has_vault_file = self.fs.exists_or_is_symlink(&vault_path);
            let encrypted = encrypted_siblings(&vault_path);
            let vault_side = has_vault_file || !encrypted.is_empty();

            let project_side = self.fs.exists_or_is_symlink(&project_path);
            // ponytail: suffix match on the link target, because the target may dangle
            // and so cannot be canonicalized. Ceiling: a link into ANOTHER vault's
            // `guarded/<same rel>` would pass; compare canonical vault roots if that matters.
            let has_link = self.fs.is_symlink(&project_path)
                && self
                    .fs
                    .read_link(&project_path)
                    .is_ok_and(|t| t.ends_with(Path::new("guarded").join(&neutralized)));

            if project_side && !has_link {
                problems.push(if vault_side {
                    DeleteProblem::NotGuardLink { path: relative }
                } else {
                    DeleteProblem::NotManaged {
                        path: relative,
                        list_cmd: "rsenv guard list",
                    }
                });
                continue;
            }
            if !vault_side && !has_link {
                problems.push(DeleteProblem::NotManaged {
                    path: relative,
                    list_cmd: "rsenv guard list",
                });
                continue;
            }

            plan.push(GuardDeletion {
                project_path,
                relative,
                vault_path,
                has_vault_file,
                has_link,
                encrypted,
            });
        }

        if !problems.is_empty() {
            return Err(ApplicationError::DeleteRefused { problems });
        }
        Ok(plan)
    }

    /// Carry out a plan from [`Self::plan_guard_delete`]. The link goes first, so an
    /// interrupted run never leaves a link pointing at nothing it did not already.
    pub fn apply_guard_delete(&self, plan: &[GuardDeletion]) -> ApplicationResult<()> {
        for entry in plan {
            debug!("apply_guard_delete: {}", entry.relative.display());
            if entry.has_link {
                self.fs
                    .remove_file(&entry.project_path)
                    .with_path_context("remove guard link", &entry.project_path)?;
            }
            if entry.has_vault_file {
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
        Ok(())
    }

    /// Delete guarded files for good: [`Self::plan_guard_delete`] then
    /// [`Self::apply_guard_delete`], without asking.
    pub fn guard_delete(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
    ) -> ApplicationResult<Vec<GuardDeletion>> {
        let plan = self.plan_guard_delete(project_dir, files)?;
        self.apply_guard_delete(&plan)?;
        Ok(plan)
    }

    /// Reset a vault: restore all guarded files and remove .envrc symlink.
    ///
    /// This operation:
    /// 1. Restores all guarded files from the vault back to the project
    /// 2. Removes the .envrc symlink from the project
    /// 3. Restores the original .envrc content (from backup or dot.envrc)
    ///
    /// The vault directory is NOT deleted - user must remove it manually.
    ///
    /// # Arguments
    /// * `project_dir` - Path to the project directory
    ///
    /// # Returns
    /// Number of files restored
    pub fn reset(&self, project_dir: &Path) -> ApplicationResult<usize> {
        debug!("reset: project_dir={}", project_dir.display());
        use walkdir::WalkDir;

        // Canonicalize project_dir for consistent path handling
        let project_dir =
            self.fs
                .canonicalize(project_dir)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("canonicalize project dir: {}", project_dir.display()),
                    source: Box::new(e),
                })?;

        // Get vault for project (error if not initialized)
        let vault = self
            .get(&project_dir)?
            .ok_or_else(|| ApplicationError::VaultNotInitialized(project_dir.clone()))?;

        // Collect and restore all guarded files
        let guarded_dir = vault.path.join("guarded");
        debug!("reset: guarded_dir={}", guarded_dir.display());
        let mut restored_count = 0;

        if self.fs.exists(&guarded_dir) {
            // Walk the guarded directory to find all files
            let guarded_files: Vec<_> = WalkDir::new(&guarded_dir)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .map(|e| e.path().to_path_buf())
                .collect();

            for vault_path in guarded_files {
                // Compute project path: strip guarded/ prefix, undo dot-names, add project_dir
                if let Ok(relative) = vault_path.strip_prefix(&guarded_dir) {
                    let project_path = project_dir.join(restore_path(relative));

                    // Only unguard if the project path is a symlink pointing to vault
                    if self.fs.is_symlink(&project_path) {
                        match self.unguard(&project_path) {
                            Ok(()) => restored_count += 1,
                            Err(e) => {
                                // Log warning but continue with other files
                                eprintln!(
                                    "Warning: Failed to restore {}: {}",
                                    project_path.display(),
                                    e
                                );
                            }
                        }
                    }
                }
            }
        }

        // Handle .envrc restoration
        let envrc_path = project_dir.join(".envrc");
        let backup_path = vault.path.join("envrc.backup");
        let dot_envrc_path = vault.path.join("dot.envrc");

        // Remove .envrc symlink if it exists
        if self.fs.is_symlink(&envrc_path) {
            self.fs
                .remove_file(&envrc_path)
                .map_err(|e| ApplicationError::OperationFailed {
                    context: format!("remove .envrc symlink: {}", envrc_path.display()),
                    source: Box::new(e),
                })?;
        }

        // Restore .envrc content
        if self.fs.exists(&backup_path) {
            // If backup exists, restore it
            self.fs.rename(&backup_path, &envrc_path).map_err(|e| {
                ApplicationError::OperationFailed {
                    context: format!("restore .envrc backup from {}", backup_path.display()),
                    source: Box::new(e),
                }
            })?;
        } else if self.fs.exists(&dot_envrc_path) {
            // Move dot.envrc to project as .envrc
            self.fs.rename(&dot_envrc_path, &envrc_path).map_err(|e| {
                ApplicationError::OperationFailed {
                    context: format!("move dot.envrc to .envrc from {}", dot_envrc_path.display()),
                    source: Box::new(e),
                }
            })?;

            // Remove the rsenv section from the restored .envrc
            crate::application::envrc::delete_section(&self.fs, &envrc_path)?;
        }

        debug!("reset: restored {} files", restored_count);
        Ok(restored_count)
    }

    /// Find the project directory for a file by searching up for .envrc symlink.
    fn find_project_dir(&self, file: &Path) -> ApplicationResult<std::path::PathBuf> {
        let mut current = file.parent();
        while let Some(dir) = current {
            let envrc = dir.join(".envrc");
            if self.fs.is_symlink(&envrc) {
                return Ok(dir.to_path_buf());
            }
            current = dir.parent();
        }

        Err(ApplicationError::VaultNotInitialized(file.to_path_buf()))
    }
}

/// Compare directories by identity: recorded paths and resolved paths may differ by
/// symlinks (`/tmp` vs `/private/tmp`).
fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// `path` with a leading `home` written as `$HOME`, for portable paths in `dot.envrc`.
///
/// Only a leading match of whole components counts: a plain string replace turned
/// `/Users/ab` into `$HOMEb` (an unset variable when sourced) and `/private/tmp/h` into
/// `/private$HOME`.
fn home_relative(path: &Path, home: &str) -> String {
    if home.is_empty() {
        return path.to_string_lossy().into_owned();
    }
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "$HOME".to_string(),
        Ok(rest) => format!("$HOME/{}", rest.to_string_lossy()),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod home_relative_tests {
    use super::*;

    #[test]
    fn given_path_under_home_when_home_relative_then_prefix_becomes_dollar_home() {
        assert_eq!(
            home_relative(Path::new("/Users/a/.rsenv/vaults/x"), "/Users/a"),
            "$HOME/.rsenv/vaults/x"
        );
    }

    #[test]
    fn given_path_equal_to_home_when_home_relative_then_dollar_home() {
        assert_eq!(home_relative(Path::new("/Users/a"), "/Users/a"), "$HOME");
    }

    /// A plain string replace turned `/Users/ab/x` into `$HOMEb/x`: the shell reads
    /// `$HOMEb`, an unset variable, so the path expanded to `/x`.
    #[test]
    fn given_sibling_dir_sharing_home_as_string_prefix_when_home_relative_then_unchanged() {
        assert_eq!(
            home_relative(Path::new("/Users/ab/x"), "/Users/a"),
            "/Users/ab/x"
        );
    }

    /// macOS: HOME=/tmp/h but paths canonicalize to /private/tmp/h. Only a LEADING
    /// match counts, so no `/private$HOME`.
    #[test]
    fn given_home_inside_path_not_at_start_when_home_relative_then_unchanged() {
        assert_eq!(
            home_relative(Path::new("/private/tmp/h/.rsenv"), "/tmp/h"),
            "/private/tmp/h/.rsenv"
        );
    }

    #[test]
    fn given_trailing_slash_in_home_when_home_relative_then_still_matches() {
        assert_eq!(
            home_relative(Path::new("/Users/a/p"), "/Users/a/"),
            "$HOME/p"
        );
    }

    #[test]
    fn given_no_home_when_home_relative_then_unchanged() {
        assert_eq!(home_relative(Path::new("/Users/a/p"), ""), "/Users/a/p");
    }
}
