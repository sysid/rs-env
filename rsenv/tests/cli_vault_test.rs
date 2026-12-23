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

// ============================================================
// vault reconnect after moving the project
// ============================================================

fn source_dir_line(vault: &Path) -> String {
    fs::read_to_string(vault.join("dot.envrc"))
        .unwrap()
        .lines()
        .find(|l| l.contains("state.sourceDir"))
        .unwrap()
        .to_string()
}

/// Moved to a sibling path, the relative link still resolves; only the record is wrong.
#[test]
fn given_moved_project_with_working_link_when_reconnect_then_recorded_path_is_updated() {
    // Arrange
    let home = home();
    let (project, vault) = project(&home, "home/before");
    let moved = home.root.join("home/after");
    fs::rename(&project, &moved).unwrap();
    assert!(moved.join(".envrc").exists(), "link must still resolve");

    // Act
    let dot_envrc = vault.join("dot.envrc");
    rsenv_ok(
        &home,
        &moved,
        &["vault", "reconnect", dot_envrc.to_str().unwrap()],
    );

    // Assert
    assert_eq!(
        source_dir_line(&vault),
        "# state.sourceDir = '$HOME/after'",
        "portable, as `vault init` writes it"
    );
}

#[test]
fn given_moved_project_with_dangling_link_when_reconnect_then_link_is_replaced() {
    // Arrange - one level deeper, so the relative link points nowhere
    let home = home();
    let (project, vault) = project(&home, "before");
    let moved = home.root.join("deeper/after");
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::rename(&project, &moved).unwrap();
    assert!(!moved.join(".envrc").exists(), "link must dangle");

    // Act
    let dot_envrc = vault.join("dot.envrc");
    rsenv_ok(
        &home,
        &moved,
        &["vault", "reconnect", dot_envrc.to_str().unwrap()],
    );

    // Assert
    assert_eq!(moved.join(".envrc").canonicalize().unwrap(), dot_envrc);
    let line = source_dir_line(&vault);
    assert!(line.contains(&*moved.to_string_lossy()), "{line}");
}

/// A dangling link to a different vault may belong to one that is just not checked out
/// here; replacing it would silently move the project to another vault.
#[test]
fn given_dangling_link_to_another_vault_when_reconnect_then_refused() {
    // Arrange
    let home = home();
    let (project, vault) = project(&home, "proj");
    let envrc = project.join(".envrc");
    fs::remove_file(&envrc).unwrap();
    std::os::unix::fs::symlink("../base/vaults/other-1a2b3c4d/dot.envrc", &envrc).unwrap();
    let before = source_dir_line(&vault);

    // Act
    let dot_envrc = vault.join("dot.envrc");
    let output = rsenv(
        &home,
        &project,
        &["vault", "reconnect", dot_envrc.to_str().unwrap()],
    );

    // Assert
    assert!(!output.status.success(), "{output:?}");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("points elsewhere"), "{stderr}");
    assert!(envrc.is_symlink());
    assert_eq!(source_dir_line(&vault), before);
}

// ============================================================
// --global applies each vault's own config
// ============================================================

/// Vault config with `cred` as an additional encryption pattern, and a matching secret.
fn vault_with_cred_pattern(vault: &Path) -> PathBuf {
    fs::write(
        vault.join(".rsenv.toml"),
        "[sops]\nfile_extensions_enc = [\"cred\"]\n",
    )
    .unwrap();
    let secret = vault.join("guarded/db.cred");
    fs::write(&secret, "password\n").unwrap();
    secret
}

/// The pre-commit hook of the vault repo runs exactly this check from the base dir.
#[test]
fn given_secret_matching_only_vault_config_when_status_global_check_then_exit_1() {
    // Arrange
    let home = home();
    let (_, vault) = project(&home, "proj");
    let base = home.root.join("base");
    rsenv_ok(&home, &base, &["sops", "status", "--global", "--check"]);
    vault_with_cred_pattern(&vault);

    // Act
    let output = rsenv(&home, &base, &["sops", "status", "--global", "--check"]);

    // Assert
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

#[test]
fn given_vault_pattern_when_status_global_from_that_project_then_other_vaults_unaffected() {
    // Arrange - both vaults hold a *.cred file, only one declares the pattern
    let home = home();
    let (project_a, vault_a) = project(&home, "a");
    let (_, vault_b) = project(&home, "b");
    let secret_a = vault_with_cred_pattern(&vault_a);
    let plain_b = vault_b.join("guarded/db.cred");
    fs::write(&plain_b, "not declared secret\n").unwrap();

    // Act
    let output = rsenv_ok(&home, &project_a, &["sops", "status", "--global"]);

    // Assert
    let stdout = text(&output.stdout);
    assert!(stdout.contains(secret_a.to_str().unwrap()), "{stdout}");
    assert!(!stdout.contains(plain_b.to_str().unwrap()), "{stdout}");
    assert!(
        stdout.contains("Summary: 0 current, 0 orphaned, 1 pending, 0 stale"),
        "each file counts once: {stdout}"
    );
}

/// Unreadable config means unknown patterns: the check must not pass.
#[test]
fn given_broken_vault_config_when_status_global_check_then_fails() {
    // Arrange
    let home = home();
    let (_, vault) = project(&home, "proj");
    fs::write(vault.join(".rsenv.toml"), "[sops\n").unwrap();

    // Act
    let output = rsenv(
        &home,
        &home.root,
        &["sops", "status", "--global", "--check"],
    );

    // Assert
    assert!(!output.status.success(), "{output:?}");
}

#[test]
fn given_vault_pattern_when_commit_global_from_elsewhere_then_secret_is_encrypted_and_committed() {
    // Arrange - a stand-in for sops: "encrypts" by copying to --output
    let home = home();
    let (_, vault) = project(&home, "proj");
    vault_with_cred_pattern(&vault);
    fs::write(vault.join(".gitignore"), "*.cred\n").unwrap();
    let base = home.root.join("base");
    fs::write(base.join(".gitignore"), "*.env\n*.envrc\n").unwrap();
    for args in [
        &["init", "-q", "--template="][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "commit.gpgsign", "false"][..],
    ] {
        let status = Command::new("git").arg("-C").arg(&base).args(args).status();
        assert!(status.unwrap().success());
    }
    let bin = home.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let sops = bin.join("sops");
    fs::write(
        &sops,
        "#!/bin/sh\nwhile [ $# -gt 1 ]; do\n  [ \"$1\" = --output ] && out=$2\n  shift\ndone\ncp \"$1\" \"$out\"\n",
    )
    .unwrap();
    fs::set_permissions(&sops, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    // Act
    let output = Command::new(env!("CARGO_BIN_EXE_rsenv"))
        .args(["vault", "commit", "--global", "-a"])
        .current_dir(&home.root)
        .env("HOME", home.root.join("home"))
        .env_remove("XDG_CONFIG_HOME")
        .env("RSENV__SOPS__GPG_KEY", "test-key")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .output()
        .unwrap();

    // Assert
    assert!(output.status.success(), "{output:?}");
    let files = Command::new("git")
        .arg("-C")
        .arg(&base)
        .args(["ls-files"])
        .output()
        .unwrap();
    let files = text(&files.stdout);
    assert!(files.contains("guarded/db.cred."), "no ciphertext: {files}");
    assert!(!files.contains("guarded/db.cred\n"), "plaintext: {files}");
}

#[test]
fn given_vault_base_when_commit_global_then_that_directory_is_used() {
    // Arrange - an unreachable vault, so the run names the directory it looked at
    let home = home();
    let other = home.root.join("other-vaults");
    let lost = other.join("lost-1a2b3c4d");
    fs::create_dir_all(lost.join("swap")).unwrap();

    // Act
    let output = rsenv(
        &home,
        &home.root,
        &[
            "vault",
            "commit",
            "--global",
            "-a",
            "--vault-base",
            other.to_str().unwrap(),
        ],
    );

    // Assert
    assert!(output.status.success(), "{output:?}");
    let stderr = text(&output.stderr);
    assert!(stderr.contains(lost.to_str().unwrap()), "{stderr}");
}

// ============================================================
// swap --global: warnings and paths
// ============================================================

#[test]
fn given_moved_project_when_swap_global_then_warned_once_with_the_fix() {
    for args in [
        &["swap", "status", "--global"][..],
        &["swap", "out", "--global"][..],
    ] {
        // Arrange - moved away while swapped in, the case that needs attention most
        let home = home();
        let (project, vault) = project(&home, "before");
        fs::write(project.join("app.yml"), "variant\n").unwrap();
        rsenv_ok(&home, &project, &["swap", "init", "app.yml"]);
        rsenv_ok(&home, &project, &["swap", "in", "app.yml"]);
        fs::rename(&project, home.root.join("after")).unwrap();

        // Act
        let output = rsenv(&home, &home.root, args);

        // Assert
        let stderr = text(&output.stderr);
        assert_eq!(stderr.matches("Warning").count(), 1, "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "rsenv vault reconnect {}",
                vault.join("dot.envrc").display()
            )),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn given_moved_project_when_swap_status_global_silent_then_prints_nothing() {
    // Arrange
    let home = home();
    let (project, _) = project(&home, "before");
    fs::rename(&project, home.root.join("after")).unwrap();

    // Act
    let output = rsenv_ok(
        &home,
        &home.root,
        &["swap", "status", "--global", "--silent"],
    );

    // Assert
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn given_absolute_when_swap_status_global_then_full_project_path_is_shown() {
    // Arrange
    let home = home();
    let (project, _) = project(&home, "proj");
    fs::write(project.join("app.yml"), "variant\n").unwrap();
    rsenv_ok(&home, &project, &["swap", "init", "app.yml"]);
    rsenv_ok(&home, &project, &["swap", "in", "app.yml"]);

    // Act
    let output = rsenv_ok(
        &home,
        &home.root,
        &["swap", "status", "--global", "--absolute"],
    );

    // Assert
    let stdout = text(&output.stdout);
    let path = project.join("app.yml");
    assert!(stdout.contains(path.to_str().unwrap()), "{stdout}");
}

// ============================================================
// guard list
// ============================================================

/// One line per guarded file, under the name `guard restore` and `guard delete` take.
#[test]
fn given_encrypted_guarded_dotfile_when_guard_list_then_project_path_listed_once() {
    // Arrange
    let home = home();
    let (project, vault) = project(&home, "proj");
    fs::write(project.join(".secretrc"), "token\n").unwrap();
    rsenv_ok(&home, &project, &["guard", "add", ".secretrc"]);
    fs::write(vault.join("guarded/dot.secretrc.deadbeef.enc"), "cipher").unwrap();

    // Act
    let output = rsenv_ok(&home, &project, &["guard", "list"]);

    // Assert
    let stdout = text(&output.stdout);
    let files: Vec<_> = stdout.lines().skip(1).map(str::trim).collect();
    assert_eq!(files, [".secretrc"], "{stdout}");
}
