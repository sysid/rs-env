//! CLI wiring and output wording: the three rsenv-managed `.gitignore` files must
//! never be reported as "global gitignore", which reads as git's core.excludesFile.

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use clap::CommandFactory;
use rsenv::cli::Cli;
use tempfile::TempDir;

#[test]
fn given_cli_definition_when_debug_asserted_then_valid() {
    Cli::command().debug_assert();
}

struct Home {
    _temp: TempDir,
    home: PathBuf,
    base_dir: PathBuf,
}

/// HOME in a temp dir with a global config whose base_dir is also in there.
fn home() -> Home {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let base_dir = temp.path().join("base");
    fs::create_dir_all(&base_dir).unwrap();
    let config_dir = common::global_config_dir(&home);
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("rsenv.toml"),
        format!(
            "base_dir = \"{}\"\n[sops]\nfile_extensions_enc = [\"env\"]\n",
            base_dir.display()
        ),
    )
    .unwrap();
    Home {
        _temp: temp,
        home,
        base_dir,
    }
}

fn rsenv(home: &Home, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rsenv"))
        .args(args)
        .env("HOME", &home.home)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("run rsenv")
}

#[test]
fn given_base_dir_gitignore_in_sync_when_gitignore_sync_global_then_message_names_file() {
    // Arrange
    let home = home();
    let first = rsenv(&home, &["sops", "gitignore-sync", "--global", "-y"]);
    assert!(first.status.success(), "{first:?}");

    // Act
    let output = rsenv(&home, &["sops", "gitignore-sync", "--global", "-y"]);

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    let gitignore = home.base_dir.join(".gitignore");
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout.contains("Base-dir .gitignore"),
        "must not say 'global gitignore': {stdout}"
    );
    assert!(
        stdout.contains(&gitignore.display().to_string()),
        "must name the file: {stdout}"
    );
    assert!(!stdout.contains("Global gitignore"), "{stdout}");
}

#[test]
fn given_base_dir_gitignore_when_gitignore_status_global_then_header_names_base_dir() {
    // Arrange
    let home = home();

    // Act
    let output = rsenv(&home, &["sops", "gitignore-status", "--global"]);

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("Base-dir .gitignore"), "{stdout}");
    assert!(!stdout.contains("Global Gitignore"), "{stdout}");
}

/// The section headers carry the counts, but on a long list they scroll away: the
/// last line repeats them.
#[test]
fn given_files_in_every_state_when_sops_status_then_last_line_is_count_summary() {
    // Arrange
    let home = home();
    let dir = home.base_dir.join("store");
    fs::create_dir_all(&dir).unwrap();
    let enc = |name: &str, content: &str| {
        format!(
            "{name}.{}.enc",
            rsenv::application::hash::content_hash(content.as_bytes())
        )
    };
    fs::write(dir.join("current.env"), "A=1").unwrap();
    fs::write(dir.join(enc("current.env", "A=1")), "ciphertext").unwrap();
    fs::write(dir.join(enc("orphan.env", "B=1")), "ciphertext").unwrap();
    fs::write(dir.join("pending.env"), "C=1").unwrap();
    fs::write(dir.join("stale.env"), "D=edited").unwrap();
    fs::write(dir.join(enc("stale.env", "D=1")), "ciphertext").unwrap();

    // Act
    let output = rsenv(&home, &["sops", "status", "--dir", dir.to_str().unwrap()]);

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    let last = stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap();
    assert_eq!(
        last, "Summary: 1 current, 1 orphaned, 1 pending, 1 stale",
        "{stdout}"
    );
}

/// A directory with vault data but no `dot.envrc`: nothing records its project, so no
/// `--global` command can reach it.
fn vault_without_dot_envrc(home: &Home, id: &str) -> PathBuf {
    let vault = home.base_dir.join("vaults").join(id);
    for dir in ["envs", "guarded", "swap"] {
        fs::create_dir_all(vault.join(dir)).unwrap();
    }
    vault
}

#[test]
fn given_vault_without_dot_envrc_when_global_command_then_warns_once_and_succeeds() {
    for args in [
        &["swap", "status", "--global"][..],
        &["swap", "out", "--global"][..],
        &["vault", "commit", "--global", "-a"][..],
    ] {
        // Arrange
        let home = home();
        let vault = vault_without_dot_envrc(&home, "lost-1a2b3c4d");

        // Act
        let output = rsenv(&home, args);

        // Assert
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(
            stderr.matches(&vault.display().to_string()).count(),
            1,
            "{args:?} must name the skipped vault once: {stderr}"
        );
    }
}

#[test]
fn given_dot_envrc_without_rsenv_section_when_swap_status_global_then_warns() {
    // Arrange
    let home = home();
    let vault = home.base_dir.join("vaults/plain-1a2b3c4d");
    fs::create_dir_all(&vault).unwrap();
    fs::write(vault.join("dot.envrc"), "export A=1\n").unwrap();

    // Act
    let output = rsenv(&home, &["swap", "status", "--global"]);

    // Assert
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("plain-1a2b3c4d"), "{stderr}");
}

#[test]
fn given_directory_without_vault_data_when_swap_status_global_then_no_warning() {
    // Arrange - tools drop their own directories here, e.g. .claude/
    let home = home();
    fs::create_dir_all(home.base_dir.join("vaults/.claude/cache")).unwrap();

    // Act
    let output = rsenv(&home, &["swap", "status", "--global"]);

    // Assert
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn given_vault_without_dot_envrc_when_swap_status_global_silent_then_prints_nothing() {
    // Arrange
    let home = home();
    vault_without_dot_envrc(&home, "lost-1a2b3c4d");

    // Act
    let output = rsenv(&home, &["swap", "status", "--global", "--silent"]);

    // Assert
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
