//! `rsenv vault` and the `--global` commands, run through the binary: what they refuse,
//! which config they apply per vault, and what they warn about.

mod common;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

struct Home {
    _temp: TempDir,
    root: PathBuf,
}

/// HOME in a temp dir. The global config has no encryption patterns, so the default env
/// files of a new vault do not count as unencrypted and each test adds what it needs.
fn home() -> Home {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let config_dir = common::global_config_dir(&root.join("home"));
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("rsenv.toml"),
        format!(
            "base_dir = \"{}\"\n[sops]\nfile_extensions_enc = []\nfile_names_enc = []\n",
            root.join("base").display()
        ),
    )
    .unwrap();
    Home { _temp: temp, root }
}

fn rsenv_with_stdin(home: &Home, dir: &Path, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rsenv"))
        .args(args)
        .current_dir(dir)
        .env("HOME", home.root.join("home"))
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("RSENV_VAULT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run rsenv");
    // The command may exit without reading; that is not this helper's concern.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

fn rsenv(home: &Home, dir: &Path, args: &[&str]) -> Output {
    rsenv_with_stdin(home, dir, args, "")
}

fn rsenv_ok(home: &Home, dir: &Path, args: &[&str]) -> Output {
    let output = rsenv(home, dir, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    output
}

/// A project with a vault; returns (project, vault).
fn project(home: &Home, name: &str) -> (PathBuf, PathBuf) {
    let project = home.root.join(name);
    fs::create_dir_all(&project).unwrap();
    rsenv_ok(home, &project, &["vault", "init"]);
    let dot_envrc = project.join(".envrc").canonicalize().unwrap();
    (project, dot_envrc.parent().unwrap().to_path_buf())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

// ============================================================
// vault reset
// ============================================================

/// After a reset nothing connects project and vault any more, so `swap out` could not
/// bring the original back.
#[test]
fn given_swapped_in_file_when_vault_reset_then_refused_and_nothing_changed() {
    // Arrange
    let home = home();
    let (project, vault) = project(&home, "proj");
    fs::write(project.join("app.yml"), "variant\n").unwrap();
    rsenv_ok(&home, &project, &["swap", "init", "app.yml"]);
    fs::write(project.join("app.yml"), "original\n").unwrap();
    rsenv_ok(&home, &project, &["swap", "in", "app.yml"]);

    // Act
    let output = rsenv_with_stdin(&home, &project, &["vault", "reset"], "y\n");

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(77), "{output:?}");
    assert!(stderr.contains("app.yml"), "{stderr}");
    assert!(stderr.contains("rsenv swap out"), "{stderr}");
    assert!(project.join(".envrc").is_symlink());
    assert!(vault.join("dot.envrc").exists());

    // and the way out works
    rsenv_ok(&home, &project, &["swap", "out"]);
    let retry = rsenv_with_stdin(&home, &project, &["vault", "reset"], "y\n");
    assert!(retry.status.success(), "{retry:?}");
    assert_eq!(
        fs::read_to_string(project.join("app.yml")).unwrap(),
        "original\n"
    );
}

#[test]
fn given_guarded_dotfile_when_vault_reset_then_project_gets_the_file_back() {
    // Arrange - the vault stores it as guarded/dot.secretrc
    let home = home();
    let (project, _) = project(&home, "proj");
    fs::write(project.join(".secretrc"), "token\n").unwrap();
    rsenv_ok(&home, &project, &["guard", "add", ".secretrc"]);

    // Act
    let output = rsenv_with_stdin(&home, &project, &["vault", "reset"], "y\n");

    // Assert
    assert!(output.status.success(), "{output:?}");
    let restored = project.join(".secretrc");
    assert!(!restored.is_symlink(), "still a link into the vault");
    assert_eq!(fs::read_to_string(restored).unwrap(), "token\n");
}
