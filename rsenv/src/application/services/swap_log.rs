//! Swap log service: `rsenv swap log`.
//!
//! Shows the vault repo's history of one project's swap entries, from the project dir.
//! git does all the work — filtering by pathspec, stripping the `vaults/<id>/swap/` prefix
//! with `--relative`, formatting. This service only computes where to look.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tracing::{debug, instrument};

use crate::application::error::{ApplicationError, ApplicationResult};
use crate::application::services::SwapService;
use crate::infrastructure::traits::CommandRunner;

/// How `swap log` renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogOptions {
    /// Show patches instead of the per-commit file summary.
    pub patch: bool,
    /// Ask git for colored output (callers pass true only for a terminal).
    pub color: bool,
}

/// History of a project's swap entries in the vault repo.
pub struct SwapLogService {
    swap: Arc<SwapService>,
    cmd: Arc<dyn CommandRunner>,
}

impl SwapLogService {
    pub fn new(swap: Arc<SwapService>, cmd: Arc<dyn CommandRunner>) -> Self {
        Self { swap, cmd }
    }

    /// Render the log of the project's swap entries selected by `files` (all if empty).
    ///
    /// Paths in the output are relative to the vault's `swap/` directory and keep their
    /// vault names (`dot.claude/...`): rewriting git's output to restore dot-names would be
    /// fragile, and the vault name is unambiguous.
    #[instrument(skip(self))]
    pub fn log(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
        opts: &LogOptions,
    ) -> ApplicationResult<String> {
        let (vault_path, specs) = self.swap.log_pathspecs(project_dir, files)?;

        let (ok, stdout, _) = self.git(&vault_path, &["rev-parse", "--show-toplevel"])?;
        if !ok {
            return Err(ApplicationError::VaultNotVersioned(vault_path));
        }
        let repo_root = PathBuf::from(stdout.trim());

        // git reports the root with symlinks resolved (macOS: /tmp -> /private/tmp), so
        // the vault path must be resolved too before it can be made relative.
        let vault_real =
            std::fs::canonicalize(&vault_path).map_err(|e| ApplicationError::OperationFailed {
                context: format!("resolve vault path {}", vault_path.display()),
                source: Box::new(e),
            })?;
        let prefix = vault_real
            .join("swap")
            .strip_prefix(&repo_root)
            .map_err(|_| ApplicationError::OperationFailed {
                context: format!(
                    "vault {} is not below its repo root {}",
                    vault_real.display(),
                    repo_root.display()
                ),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "vault outside repo",
                )),
            })?
            .to_path_buf();

        let relative = format!("--relative={}/", prefix.display());
        let color = if opts.color {
            "--color=always"
        } else {
            "--color=never"
        };
        let format = if opts.patch { "-p" } else { "--stat" };
        let pathspecs: Vec<String> = specs
            .iter()
            .map(|s| prefix.join(s).display().to_string())
            .collect();

        let mut args = vec!["log", relative.as_str(), format, color, "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        debug!("swap log: git {:?} in {}", args, repo_root.display());

        let (ok, stdout, stderr) = self.git(&repo_root, &args)?;
        if !ok {
            return Err(ApplicationError::GitFailed {
                command: "log".to_string(),
                stderr,
            });
        }
        Ok(stdout)
    }

    /// Run `git -C <dir> <args>` and return (success, stdout, stderr).
    fn git(&self, dir: &Path, args: &[&str]) -> ApplicationResult<(bool, String, String)> {
        let dir_arg = dir.display().to_string();
        let mut full = vec!["-C", dir_arg.as_str()];
        full.extend_from_slice(args);
        let out = self
            .cmd
            .run("git", &full)
            .map_err(|e| ApplicationError::OperationFailed {
                context: format!("run git {}", args.join(" ")),
                source: Box::new(e),
            })?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        ))
    }
}
