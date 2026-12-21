//! Tests for `rsenv swap log`: the vault repo's history of one project's swap entries.
//!
//! Each test builds a scratch base dir that is a real git repo holding two vaults, A and B,
//! and commits swap content into them directly (the swapped-out state). The commit subjects
//! name what each commit touched, so the assertions read as the history they expect.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tempfile::TempDir;

use rsenv::application::services::{LogOptions, SwapLogService, SwapService, VaultService};
use rsenv::application::ApplicationError;
use rsenv::config::Settings;
use rsenv::infrastructure::traits::{RealCommandRunner, RealFileSystem};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn git {:?}: {}", args, e));
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(repo: &Path, subject: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", subject]);
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

struct Fixture {
    _temp: TempDir,
    base_dir: PathBuf,
    project_a: PathBuf,
    service: SwapLogService,
}

/// Base dir as a git repo with vaults for projects A and B, and this history:
///
/// | commit         | touches                                           |
/// |----------------|---------------------------------------------------|
/// | c0-init        | both vaults' scaffolding                          |
/// | c1-a-thoughts  | A `swap/thoughts/a.md`                            |
/// | c2-b-only      | B `swap/thoughts/b-only-file.md`                  |
/// | c3-a-envs      | A `envs/readme.txt` (not swap content)            |
/// | c4-mixed       | A `swap/dot.claude/settings.json`, B `swap/x-of-b.md` |
/// | c5-a-claude-md | A `swap/CLAUDE.md`                                |
fn setup() -> Fixture {
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().join("base");
    std::fs::create_dir_all(&base_dir).unwrap();
    git(&base_dir, &["init", "-q", "--template=", "-b", "main"]);
    git(&base_dir, &["config", "user.email", "test@example.com"]);
    git(&base_dir, &["config", "user.name", "Test User"]);
    git(&base_dir, &["config", "commit.gpgsign", "false"]);
    // Keep the user's global excludes (which may ignore CLAUDE.md or thoughts/) out.
    git(&base_dir, &["config", "core.excludesFile", "/dev/null"]);

    let settings = Arc::new(Settings {
        base_dir: base_dir.clone(),
        editor: "vim".to_string(),
        worktree: Default::default(),
        sops: Default::default(),
    });
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));

    let project_a = temp.path().join("proj-a");
    let project_b = temp.path().join("proj-b");
    std::fs::create_dir_all(&project_a).unwrap();
    std::fs::create_dir_all(&project_b).unwrap();
    let vault_a = vault_service.init(&project_a, false).unwrap().path;
    let vault_b = vault_service.init(&project_b, false).unwrap().path;
    commit_all(&base_dir, "c0-init");

    write(&vault_a.join("swap/thoughts/a.md"), "a\n");
    commit_all(&base_dir, "c1-a-thoughts");
    write(&vault_b.join("swap/thoughts/b-only-file.md"), "b\n");
    commit_all(&base_dir, "c2-b-only");
    write(&vault_a.join("envs/readme.txt"), "envs\n");
    commit_all(&base_dir, "c3-a-envs");
    write(&vault_a.join("swap/dot.claude/settings.json"), "{}\n");
    write(&vault_b.join("swap/x-of-b.md"), "x\n");
    commit_all(&base_dir, "c4-mixed");
    write(&vault_a.join("swap/CLAUDE.md"), "claude\n");
    commit_all(&base_dir, "c5-a-claude-md");

    let swap = Arc::new(SwapService::new(fs, vault_service, settings));
    let service = SwapLogService::new(swap, Arc::new(RealCommandRunner));
    Fixture {
        _temp: temp,
        base_dir,
        project_a,
        service,
    }
}

fn summary() -> LogOptions {
    LogOptions {
        patch: false,
        color: false,
    }
}

#[test]
fn given_project_without_paths_when_log_then_lists_only_commits_touching_its_swap_entries() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx.service.log(&fx.project_a, &[], &summary()).unwrap();

    // Assert
    for subject in ["c1-a-thoughts", "c4-mixed", "c5-a-claude-md"] {
        assert!(out.contains(subject), "missing {subject}:\n{out}");
    }
    for subject in ["c0-init", "c2-b-only", "c3-a-envs"] {
        assert!(!out.contains(subject), "unexpected {subject}:\n{out}");
    }
}

#[test]
fn given_newest_first_when_log_then_commits_appear_in_reverse_order() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx.service.log(&fx.project_a, &[], &summary()).unwrap();

    // Assert
    let c5 = out.find("c5-a-claude-md").unwrap();
    let c4 = out.find("c4-mixed").unwrap();
    let c1 = out.find("c1-a-thoughts").unwrap();
    assert!(c5 < c4 && c4 < c1, "expected newest first:\n{out}");
}

#[test]
fn given_commit_touching_two_vaults_when_log_then_shows_only_this_projects_files() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx.service.log(&fx.project_a, &[], &summary()).unwrap();

    // Assert
    assert!(out.contains("dot.claude/settings.json"), "{out}");
    assert!(!out.contains("x-of-b.md"), "B's file leaked in:\n{out}");
}

#[test]
fn given_any_commit_when_log_then_paths_are_relative_to_the_swap_dir() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx.service.log(&fx.project_a, &[], &summary()).unwrap();

    // Assert
    assert!(out.contains("thoughts/a.md"), "{out}");
    assert!(
        !out.contains("vaults/"),
        "vault prefix not stripped:\n{out}"
    );
}

#[test]
fn given_entry_path_when_log_then_selects_only_that_entry() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx
        .service
        .log(&fx.project_a, &[PathBuf::from("thoughts")], &summary())
        .unwrap();

    // Assert
    assert!(out.contains("c1-a-thoughts"), "{out}");
    assert!(!out.contains("c4-mixed"), "{out}");
    assert!(!out.contains("c5-a-claude-md"), "{out}");
}

#[test]
fn given_path_inside_an_entry_when_log_then_selects_commits_touching_it() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx
        .service
        .log(&fx.project_a, &[PathBuf::from("thoughts/a.md")], &summary())
        .unwrap();

    // Assert
    assert!(out.contains("c1-a-thoughts"), "{out}");
    assert!(!out.contains("c5-a-claude-md"), "{out}");
}

#[test]
fn given_dotfile_entry_by_project_name_when_log_then_maps_to_vault_name() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx
        .service
        .log(&fx.project_a, &[PathBuf::from(".claude")], &summary())
        .unwrap();

    // Assert
    assert!(out.contains("c4-mixed"), "{out}");
    assert!(!out.contains("c1-a-thoughts"), "{out}");
}

#[test]
fn given_ancestor_path_when_log_then_selects_every_entry_below_it() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx
        .service
        .log(&fx.project_a, &[PathBuf::from(".")], &summary())
        .unwrap();

    // Assert
    for subject in ["c1-a-thoughts", "c4-mixed", "c5-a-claude-md"] {
        assert!(out.contains(subject), "missing {subject}:\n{out}");
    }
}

#[test]
fn given_default_options_when_log_then_shows_a_file_summary_without_patches() {
    // Arrange
    let fx = setup();

    // Act
    let out = fx.service.log(&fx.project_a, &[], &summary()).unwrap();

    // Assert
    assert!(out.contains("thoughts/a.md |"), "no stat line:\n{out}");
    assert!(!out.contains("@@ "), "patch shown without -p:\n{out}");
}

#[test]
fn given_patch_option_when_log_then_includes_hunks() {
    // Arrange
    let fx = setup();
    let opts = LogOptions {
        patch: true,
        color: false,
    };

    // Act
    let out = fx.service.log(&fx.project_a, &[], &opts).unwrap();

    // Assert
    assert!(out.contains("@@ "), "no hunk:\n{out}");
    assert!(out.contains("+claude"), "{out}");
}

#[test]
fn given_project_without_vault_when_log_then_fails_with_vault_not_initialized() {
    // Arrange
    let fx = setup();
    let stranger = fx.base_dir.parent().unwrap().join("no-vault");
    std::fs::create_dir_all(&stranger).unwrap();

    // Act
    let err = fx.service.log(&stranger, &[], &summary()).unwrap_err();

    // Assert
    assert!(
        matches!(err, ApplicationError::VaultNotInitialized(_)),
        "{err:?}"
    );
}

#[test]
fn given_base_dir_without_git_when_log_then_fails_naming_the_vault() {
    // Arrange: a vault whose base dir was never made a git repo
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().join("plain-base");
    let project = temp.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let settings = Arc::new(Settings {
        base_dir,
        editor: "vim".to_string(),
        worktree: Default::default(),
        sops: Default::default(),
    });
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    vault_service.init(&project, false).unwrap();
    let swap = Arc::new(SwapService::new(fs, vault_service, settings));
    let service = SwapLogService::new(swap, Arc::new(RealCommandRunner));

    // Act
    let err = service.log(&project, &[], &summary()).unwrap_err();

    // Assert
    assert!(
        matches!(err, ApplicationError::VaultNotVersioned(_)),
        "{err:?}"
    );
}

// ============================================================
// CLI: `rsenv swap log`
// ============================================================

struct CliFixture {
    _temp: TempDir,
    home: PathBuf,
    root: PathBuf,
    project: PathBuf,
}

impl CliFixture {
    fn rsenv(&self, cwd: &Path, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_rsenv"))
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env_remove("XDG_CONFIG_HOME")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run rsenv")
    }
}

/// A project whose vault's `swap/notes.md` has one commit in a git base dir.
fn cli_fixture() -> CliFixture {
    let temp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let home = root.join("home");
    let base_dir = root.join("base");
    let project = root.join("proj");
    std::fs::create_dir_all(&base_dir).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let config_dir = home.join("Library/Application Support/rsenv");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("rsenv.toml"),
        format!("base_dir = \"{}\"\n", base_dir.display()),
    )
    .unwrap();
    git(&base_dir, &["init", "-q", "--template=", "-b", "main"]);
    git(&base_dir, &["config", "user.email", "test@example.com"]);
    git(&base_dir, &["config", "user.name", "Test User"]);
    git(&base_dir, &["config", "commit.gpgsign", "false"]);

    let fx = CliFixture {
        _temp: temp,
        home,
        root,
        project,
    };
    let out = fx.rsenv(&fx.project, &["vault", "init"]);
    assert!(out.status.success(), "vault init: {out:?}");
    let vault_dir = std::fs::read_dir(base_dir.join("vaults"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    write(&vault_dir.join("swap/notes.md"), "first line\n");
    commit_all(&base_dir, "cli-notes");
    fx
}

#[test]
fn given_cli_without_flags_when_swap_log_then_prints_stat_summary() {
    // Arrange
    let fx = cli_fixture();

    // Act
    let out = fx.rsenv(&fx.project, &["swap", "log"]);

    // Assert
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout.contains("cli-notes"), "{stdout}");
    assert!(stdout.contains("notes.md |"), "{stdout}");
    assert!(!stdout.contains("@@ "), "{stdout}");
}

#[test]
fn given_cli_with_patch_flag_when_swap_log_then_prints_hunks() {
    // Arrange
    let fx = cli_fixture();

    // Act
    let out = fx.rsenv(&fx.project, &["swap", "log", "-p"]);

    // Assert
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout.contains("+first line"), "{stdout}");
}

#[test]
fn given_cli_in_dir_without_vault_when_swap_log_then_exits_non_zero() {
    // Arrange
    let fx = cli_fixture();
    let stranger = fx.root.join("stranger");
    std::fs::create_dir_all(&stranger).unwrap();

    // Act
    let out = fx.rsenv(&stranger, &["swap", "log"]);

    // Assert
    assert!(!out.status.success(), "{out:?}");
}
