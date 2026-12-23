//! Domain entities: core data structures

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// A project linked to a vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub project_dir: PathBuf,
    pub vault: Vault,
}

/// Secure storage location for a project.
/// Unifies confguard's "sentinel directory" and rplc's "mirror directory".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vault {
    /// Absolute path to the vault directory
    pub path: PathBuf,
    /// Unique identifier, e.g., "myproject-a1b2c3d4"
    pub sentinel_id: String,
}

/// Environment file with optional parent links.
/// Supports DAG structure (multiple parents via `# rsenv: parent1.env, parent2.env`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvFile {
    /// Path to this env file
    pub path: PathBuf,
    /// Parent env files (supports DAG with multiple parents)
    pub parents: Vec<PathBuf>,
    /// Parsed environment variables
    pub variables: BTreeMap<String, String>,
    /// Keys whose source value was single-quoted and must be emitted as a
    /// literal (no shell expansion). Keys absent here keep the legacy
    /// double-quoted/unquoted behavior (expansion preserved).
    pub literal_keys: BTreeSet<String>,
}

impl EnvFile {
    /// Parse env file content.
    ///
    /// Extracts:
    /// - Parent links from `# rsenv: parent.env` or `# rsenv: a.env b.env`
    /// - Environment variables from `export KEY=value` lines
    ///
    /// # Arguments
    /// * `content` - File content to parse
    /// * `file_path` - Path to the file (used to resolve relative parent paths)
    pub fn parse(content: &str, file_path: PathBuf) -> Result<Self, EnvFileParseError> {
        let mut parents = Vec::new();
        let mut variables = BTreeMap::new();
        let mut literal_keys = BTreeSet::new();

        let parent_dir = file_path.parent();

        for line in content.lines() {
            let trimmed = line.trim();

            // Skip empty lines
            if trimmed.is_empty() {
                continue;
            }

            // Check for rsenv directive
            if let Some(directive) = trimmed.strip_prefix("# rsenv:") {
                let parent_specs = directive.trim();
                // v1 compatibility: space-separated parents (not comma)
                for parent_spec in parent_specs.split_whitespace() {
                    if !parent_spec.is_empty() {
                        // Expand environment variables in path (v1 behavior)
                        let expanded = expand_env_vars(parent_spec);
                        let parent_path = PathBuf::from(&expanded);
                        // If relative, resolve against file's directory
                        let resolved = if parent_path.is_absolute() {
                            parent_path
                        } else if let Some(dir) = parent_dir {
                            dir.join(parent_path)
                        } else {
                            parent_path
                        };
                        parents.push(resolved);
                    }
                }
                continue;
            }

            // Skip other comments
            if trimmed.starts_with('#') {
                continue;
            }

            // v1 compatibility: only parse "export VAR=value" lines
            if let Some(rest) = trimmed.strip_prefix("export ") {
                if let Some((key, value, single_quoted)) = parse_env_line(rest) {
                    if single_quoted {
                        literal_keys.insert(key.to_string());
                    }
                    variables.insert(key.to_string(), value);
                }
            }
        }

        Ok(Self {
            path: file_path,
            parents,
            variables,
            literal_keys,
        })
    }
}

/// Parse a single environment variable line.
/// Returns (key, value, single_quoted) with trailing comments and quotes
/// stripped from value. `single_quoted` records whether the source value was
/// wrapped in single quotes (literal intent) so the writer can reproduce it.
fn parse_env_line(line: &str) -> Option<(&str, String, bool)> {
    let eq_pos = line.find('=')?;
    let key = line[..eq_pos].trim();
    let value = line[eq_pos + 1..].trim();

    // Strip trailing comment (outside quotes) before inspecting/stripping quotes
    let value = strip_trailing_comment(value);

    // Record quote style before stripping (single quote = literal, no expansion)
    let single_quoted = is_single_quoted(value);

    // Strip surrounding quotes
    let value = strip_quotes(value);

    Some((key, value, single_quoted))
}

/// Whether a (comment-stripped) value is wrapped in single quotes.
fn is_single_quoted(s: &str) -> bool {
    let s = s.trim();
    s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'')
}

/// Strip trailing comment from a value, respecting quotes.
/// `'value'  # comment` → `'value'`
/// `value  # comment` → `value`
/// `'val#ue'` → `'val#ue'` (# inside quotes is not a comment)
fn strip_trailing_comment(s: &str) -> &str {
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut in_single_quote = false;
    let mut in_double_quote = false;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double_quote => in_single_quote = !in_single_quote,
            b'"' if !in_single_quote => in_double_quote = !in_double_quote,
            b'#' if !in_single_quote && !in_double_quote => {
                return s[..i].trim_end();
            }
            _ => {}
        }
    }
    s
}

/// Strip surrounding quotes (single or double) from a value.
fn strip_quotes(s: &str) -> String {
    let s = s.trim();
    if ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
        && s.len() >= 2
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

/// Error parsing an env file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvFileParseError {
    pub message: String,
}

/// Expand environment variables in a path string.
///
/// Supports:
/// - `$VAR` syntax
/// - `${VAR}` syntax
/// - `~` for home directory
///
/// Uses shellexpand crate for robust expansion.
pub fn expand_env_vars(path: &str) -> String {
    shellexpand::full(path)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| path.to_string())
}

/// File managed by guard (symlinked into project).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardedFile {
    /// Where the symlink lives in the project
    pub project_path: PathBuf,
    /// Where the actual file lives in the vault
    pub vault_path: PathBuf,
    /// Whether the file is SOPS-encrypted
    pub encrypted: bool,
}

/// File managed by the swap mechanism.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapFile {
    /// Path in the project directory
    pub project_path: PathBuf,
    /// Path in the vault (override version)
    pub vault_path: PathBuf,
    /// Current swap state
    pub state: SwapState,
}

/// State of a swappable file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapState {
    /// Original in project, override in vault
    Out,
    /// Override in project, original backed up
    In { hostname: String },
}

/// Status of swaps across a single vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultSwapStatus {
    /// Vault sentinel ID (directory name)
    pub vault_id: String,
    /// Vault path
    pub vault_path: PathBuf,
    /// Associated project path (from dot.envrc metadata)
    pub project_path: Option<PathBuf>,
    /// Files that are currently swapped in
    pub active_swaps: Vec<SwapFile>,
}

/// SOPS encryption status for a directory.
///
/// Uses content-addressed filenames: `{name}.{hash8}.enc`
/// This enables reliable staleness detection by comparing hashes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SopsStatus {
    /// Files that need encryption (matching patterns, no .enc exists)
    pub pending_encrypt: Vec<PathBuf>,
    /// Files with stale encryption (plaintext changed since last encrypt)
    pub stale: Vec<StaleFile>,
    /// Files with current encryption (hash matches)
    pub current: Vec<PathBuf>,
    /// Orphaned .enc files (no matching plaintext exists)
    pub orphaned: Vec<PathBuf>,
}

impl SopsStatus {
    /// Check if any files need encryption (pending or stale).
    pub fn needs_encryption(&self) -> bool {
        !self.pending_encrypt.is_empty() || !self.stale.is_empty()
    }

    /// Add the files of another directory's status.
    pub fn merge(&mut self, other: SopsStatus) {
        self.pending_encrypt.extend(other.pending_encrypt);
        self.stale.extend(other.stale);
        self.current.extend(other.current);
        self.orphaned.extend(other.orphaned);
    }

    /// Total number of files that need attention.
    pub fn pending_count(&self) -> usize {
        self.pending_encrypt.len() + self.stale.len()
    }
}

/// File with stale encryption (plaintext changed since last encrypt).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleFile {
    /// Path to the plaintext file
    pub plaintext: PathBuf,
    /// Path to the outdated encrypted file
    pub old_encrypted: PathBuf,
    /// Hash embedded in the old encrypted filename
    pub old_hash: String,
    /// Current hash of the plaintext content
    pub new_hash: String,
}

/// Quote a value for shell export if it contains spaces or special characters.
///
/// `literal` selects the quoting strategy, mirroring the source's intent:
/// - `false` (value was double-quoted or unquoted): wrap in double quotes,
///   leaving `$`, backticks etc. for the shell to expand on source. Legacy
///   behavior.
/// - `true` (value was single-quoted): wrap in POSIX single quotes so the
///   shell treats the value as a literal — no expansion, no command
///   substitution. An embedded single quote becomes `'\''`.
pub fn shell_quote(value: &str, literal: bool) -> String {
    // Characters that require quoting
    let needs_quoting = value.is_empty()
        || value.contains(|c: char| c.is_whitespace() || "\"'`$\\!;&|()<>".contains(c));

    if !needs_quoting {
        return value.to_string();
    }

    if literal {
        format!("'{}'", value.replace('\'', "'\\''"))
    } else {
        format!("\"{}\"", value)
    }
}
