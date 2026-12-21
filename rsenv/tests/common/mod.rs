//! Helpers shared by the CLI tests, which run the rsenv binary with HOME in a temp dir.

use std::path::{Path, PathBuf};

/// rsenv's global config dir for HOME=`home`, as `directories::ProjectDirs` resolves it
/// with XDG_CONFIG_HOME unset (the CLI tests remove it): macOS uses
/// `~/Library/Application Support/rsenv`, Linux `~/.config/rsenv`.
pub fn global_config_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/rsenv")
    } else {
        home.join(".config/rsenv")
    }
}
