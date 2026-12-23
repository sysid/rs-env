//! Tests for VaultCommitService (`rsenv vault commit`)
//!
//! The command does NOT swap: it requires the project to be swapped out already and
//! refuses otherwise. It then makes ONE commit scoped to that project's vault directory,
//! whose message carries the project's HEAD commit hash as the join key back to the
//! project.
//!
//! These tests drive REAL git in tempdirs: there is no MockCommandRunner in this
//! repo (see TODO.md), and real git is the authority on git behaviour anyway.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tempfile::TempDir;

use rsenv::application::services::{
    CommitOptions, SopsService, SwapService, VaultCommitService, VaultService,
};
use rsenv::application::ApplicationError;
use rsenv::config::Settings;
use rsenv::infrastructure::traits::{RealCommandRunner, RealFileSystem};

// ============================================================
// Fixtures
// ============================================================

/// Layout mirrors production: a git repo at the vault base (`~/.rsenv`)
/// containing `vaults/<id>/`, and a separate git repo for the project.
struct Fixture {
    _temp: TempDir,
    vault_base: PathBuf,
    project_dir: PathBuf,
    vault_path: PathBuf,
    service: VaultCommitService,
    swap: Arc<SwapService>,
}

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

fn git_init(dir: &Path) {
    // `--template=` skips copying hook templates into `.git/hooks`: some sandboxes deny
    // writes there, and nothing here depends on the sample hooks.
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["init", "--template=", "-b", "main"])
        .output()
        .unwrap();
    assert!(out.status.success(), "git init failed in {}", dir.display());
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
}

fn test_settings(base_dir: PathBuf, encrypt_on_commit: bool) -> Settings {
    Settings {
        base_dir,
        editor: "vim".to_string(),
        worktree: Default::default(),
        sops: rsenv::config::SopsConfig {
            encrypt_on_commit,
            ..Default::default()
        },
    }
}

/// Build a project + vault, both under git, with the vault base repo holding
/// one empty initial commit so HEAD exists.
fn setup(project_is_git_repo: bool) -> Fixture {
    // These tests are about git/commit semantics; encryption has its own tests below
    // and would need a real SOPS key here.
    setup_with(project_is_git_repo, false)
}

fn setup_with(project_is_git_repo: bool, encrypt_on_commit: bool) -> Fixture {
    let temp = TempDir::new().unwrap();
    let vault_base = temp.path().join("rsenv");
    let project_dir = temp.path().join("proj");
    std::fs::create_dir_all(&vault_base).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();

    if project_is_git_repo {
        git_init(&project_dir);
        // rsenv drops a .envrc symlink into the project; keep the project tree clean
        // so "dirty" in a commit message means real project changes.
        std::fs::write(project_dir.join(".gitignore"), ".envrc\nthoughts/\n").unwrap();
        git(&project_dir, &["add", ".gitignore"]);
        git(&project_dir, &["commit", "-m", "initial"]);
    }

    let settings = Arc::new(test_settings(vault_base.clone(), encrypt_on_commit));
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let vault = vault_service.init(&project_dir, false).unwrap();

    git_init(&vault_base);
    // Mirrors the real ~/.rsenv/.gitignore: encrypted files are committable,
    // plaintext env files are not.
    std::fs::write(vault_base.join(".gitignore"), "!*.enc\n*.env\n*.envrc\n").unwrap();
    git(&vault_base, &["add", ".gitignore"]);
    git(&vault_base, &["commit", "-m", "init vault"]);

    let swap = Arc::new(SwapService::new(
        fs,
        vault_service.clone(),
        settings.clone(),
    ));
    let cmd = Arc::new(RealCommandRunner);
    let sops = Arc::new(SopsService::new(
        Arc::new(RealFileSystem),
        cmd.clone(),
        settings.clone(),
    ));
    let service = VaultCommitService::new(swap.clone(), vault_service, sops, cmd, settings);

    Fixture {
        _temp: temp,
        vault_base,
        project_dir,
        vault_path: vault.path,
        service,
        swap,
    }
}

/// Put `thoughts/` under swap management, swap it in, edit it in the project, swap out.
///
/// This leaves the state `vault commit` requires: the live edit has landed in the vault
/// and the project is swapped out. Swapping out is the USER's job now, so the tests do it
/// explicitly rather than relying on the command to do it for them.
fn swap_in_edit_then_out(fx: &Fixture) {
    swap_in_thoughts_with_edit(fx);

    fx.swap
        .swap_out_vault(&fx.project_dir)
        .expect("swap out before committing");
}

/// Swap `thoughts/` in and edit it, leaving the project SWAPPED IN.
///
/// Only the refusal test stops here; everything else continues with
/// `swap_in_edit_then_out`.
fn swap_in_thoughts_with_edit(fx: &Fixture) {
    let thoughts = fx.project_dir.join("thoughts");
    std::fs::create_dir_all(&thoughts).unwrap();
    std::fs::write(thoughts.join("notes.md"), "original\n").unwrap();

    fx.swap
        .swap_init(&fx.project_dir, std::slice::from_ref(&thoughts))
        .unwrap();
    fx.swap
        .swap_in(&fx.project_dir, std::slice::from_ref(&thoughts))
        .unwrap();

    // Live edit that exists ONLY in the project directory until swap-out.
    std::fs::write(thoughts.join("notes.md"), "edited in project\n").unwrap();
}

fn auto() -> CommitOptions {
    CommitOptions {
        auto: true,
        push: false,
        no_encrypt: false,
    }
}

fn head_message(repo: &Path) -> String {
    git(repo, &["log", "-1", "--format=%B"])
}

fn commit_count(repo: &Path) -> usize {
    git(repo, &["rev-list", "--count", "HEAD"]).parse().unwrap()
}

// ============================================================
// commit() — the happy path
// ============================================================

#[test]
fn given_swapped_in_changes_when_commit_auto_then_vault_repo_gains_one_commit() {
    // Arrange
    let fx = setup(true);
    swap_in_edit_then_out(&fx);
    let before = commit_count(&fx.vault_base);

    // Act
    let outcome = fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    assert_eq!(commit_count(&fx.vault_base), before + 1);
    assert!(outcome.commit.is_some(), "expected a commit sha");

    let files = git(
        &fx.vault_base,
        &["show", "--name-only", "--format=", "HEAD"],
    );
    assert!(!files.is_empty(), "commit touched no files");
    let vault_id = fx.vault_path.file_name().unwrap().to_str().unwrap();
    for line in files.lines() {
        assert!(
            line.starts_with(&format!("vaults/{}/", vault_id)),
            "commit escaped this project's vault: {}",
            line
        );
    }
}

#[test]
fn given_swapped_in_changes_when_commit_auto_then_live_edit_reaches_the_vault() {
    // Arrange — the whole point: live work is in NO repo until swap-out.
    let fx = setup(true);
    swap_in_edit_then_out(&fx);

    // Act
    fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    let vault_id = fx.vault_path.file_name().unwrap().to_str().unwrap();
    let spec = format!("HEAD:vaults/{}/swap/thoughts/notes.md", vault_id);
    let committed = git(&fx.vault_base, &["show", &spec]);
    assert_eq!(committed, "edited in project");
}

#[test]
fn given_clean_project_when_commit_auto_then_message_carries_project_head_hash() {
    // Arrange
    let fx = setup(true);
    let project_head = git(&fx.project_dir, &["rev-parse", "HEAD"]);
    swap_in_edit_then_out(&fx);

    // Act
    fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    let msg = head_message(&fx.vault_base);
    assert!(
        msg.contains(&project_head),
        "project HEAD {} missing from vault commit message:\n{}",
        project_head,
        msg
    );
    assert!(msg.contains("(main)"), "branch missing:\n{}", msg);
    assert!(
        !msg.contains("dirty"),
        "clean project marked dirty:\n{}",
        msg
    );
}

#[test]
fn given_dirty_project_when_commit_auto_then_message_marks_it_dirty() {
    // Arrange
    let fx = setup(true);
    swap_in_edit_then_out(&fx);
    std::fs::write(
        fx.project_dir.join(".gitignore"),
        ".envrc\nthoughts/\nextra\n",
    )
    .unwrap();

    // Act
    fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    let msg = head_message(&fx.vault_base);
    assert!(
        msg.contains("dirty"),
        "dirty project not marked in message:\n{}",
        msg
    );
}

#[test]
fn given_project_without_git_when_commit_auto_then_commits_and_says_so() {
    // Arrange
    let fx = setup(false);
    swap_in_edit_then_out(&fx);

    // Act
    let outcome = fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    assert!(
        outcome.commit.is_some(),
        "should still commit without project git"
    );
    let msg = head_message(&fx.vault_base);
    assert!(
        msg.contains("not a git repository"),
        "absence of project repo not stated:\n{}",
        msg
    );
}

#[test]
fn given_nothing_changed_when_commit_auto_then_no_commit_is_created() {
    // Arrange — a freshly initialised vault holds nothing committable
    // (empty dirs, and dot.envrc is gitignored). Nothing swapped in, no edits.
    let fx = setup(true);
    let before = commit_count(&fx.vault_base);

    // Act
    let outcome = fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    assert!(outcome.commit.is_none(), "committed with nothing to commit");
    assert_eq!(commit_count(&fx.vault_base), before);
}

// ============================================================
// The core promise: one commit, one project
// ============================================================

#[test]
fn given_another_dirty_vault_when_commit_then_that_vault_stays_uncommitted() {
    // Arrange — a second project's vault with pending changes, as on a real machine.
    let fx = setup(true);
    swap_in_edit_then_out(&fx);

    let other_vault = fx.vault_base.join("vaults/other-deadbeef");
    std::fs::create_dir_all(other_vault.join("swap")).unwrap();
    std::fs::write(other_vault.join("swap/OTHER.md"), "do not commit me\n").unwrap();

    // Act
    fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    let files = git(
        &fx.vault_base,
        &["show", "--name-only", "--format=", "HEAD"],
    );
    assert!(
        !files.contains("other-deadbeef"),
        "swept in an unrelated vault:\n{}",
        files
    );
    let untracked = git(&fx.vault_base, &["status", "--porcelain"]);
    assert!(
        untracked.contains("other-deadbeef"),
        "other vault should still be pending:\n{}",
        untracked
    );
}

// ============================================================
// Safety gate
// ============================================================

#[test]
fn given_plaintext_in_guarded_when_commit_then_aborts_without_committing() {
    // Arrange — guarded/ is NOT covered by the global vault .gitignore; only
    // per-file entries protect it. A stale entry must not leak plaintext.
    let fx = setup(true);
    swap_in_edit_then_out(&fx);
    std::fs::create_dir_all(fx.vault_path.join("guarded")).unwrap();
    std::fs::write(fx.vault_path.join("guarded/id_rsa"), "PRIVATE KEY\n").unwrap();
    let before = commit_count(&fx.vault_base);

    // Act
    let err = fx.service.commit(&fx.project_dir, &auto()).unwrap_err();

    // Assert
    assert!(
        err.to_string().contains("id_rsa"),
        "error must name the offending path: {}",
        err
    );
    assert_eq!(
        commit_count(&fx.vault_base),
        before,
        "aborted run must not commit"
    );
}

/// A leftover in the index would go out with the next plain `git commit` in the vault repo.
#[test]
fn given_plaintext_in_guarded_when_commit_refused_then_nothing_stays_staged() {
    // Arrange
    let fx = setup(true);
    std::fs::create_dir_all(fx.vault_path.join("guarded")).unwrap();
    std::fs::write(fx.vault_path.join("guarded/db.cred"), "PASSWORD\n").unwrap();

    // Act
    let err = fx.service.commit(&fx.project_dir, &auto()).unwrap_err();

    // Assert
    assert!(
        matches!(err, ApplicationError::UnencryptedVaultSecrets { .. }),
        "{err}"
    );
    assert_eq!(
        git(&fx.vault_base, &["diff", "--cached", "--name-only"]),
        ""
    );
    assert!(fx.vault_path.join("guarded/db.cred").exists());
}

#[test]
fn given_encrypted_file_in_guarded_when_commit_then_it_is_allowed() {
    // Arrange — .enc files are the whole point of the vault being committable.
    let fx = setup(true);
    swap_in_edit_then_out(&fx);
    std::fs::create_dir_all(fx.vault_path.join("guarded")).unwrap();
    std::fs::write(
        fx.vault_path.join("guarded/id_rsa.a1b2c3d4.enc"),
        "cipher\n",
    )
    .unwrap();

    // Act
    let outcome = fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    assert!(outcome.commit.is_some());
    let files = git(
        &fx.vault_base,
        &["show", "--name-only", "--format=", "HEAD"],
    );
    assert!(files.contains("id_rsa.a1b2c3d4.enc"), "missing:\n{}", files);
}

// ============================================================
// Failure modes
// ============================================================

#[test]
fn given_vault_base_not_a_git_repo_when_commit_then_git_failed_error() {
    // Arrange
    let fx = setup(true);
    swap_in_edit_then_out(&fx);
    std::fs::remove_dir_all(fx.vault_base.join(".git")).unwrap();

    // Act
    let err = fx.service.commit(&fx.project_dir, &auto()).unwrap_err();

    // Assert
    assert!(
        matches!(err, ApplicationError::GitFailed { .. }),
        "expected GitFailed, got: {:?}",
        err
    );
}

#[test]
fn given_uninitialized_project_when_commit_then_vault_not_initialized_error() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path().join("bare");
    std::fs::create_dir_all(&project_dir).unwrap();
    let settings = Arc::new(test_settings(temp.path().join("rsenv"), false));
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let swap = Arc::new(SwapService::new(
        fs.clone(),
        vault_service.clone(),
        settings.clone(),
    ));
    let cmd = Arc::new(RealCommandRunner);
    let sops = Arc::new(SopsService::new(fs, cmd.clone(), settings.clone()));
    let service = VaultCommitService::new(swap, vault_service, sops, cmd, settings);

    // Act
    let err = service.commit(&project_dir, &auto()).unwrap_err();

    // Assert
    assert!(
        matches!(err, ApplicationError::VaultNotInitialized(_)),
        "expected VaultNotInitialized, got: {:?}",
        err
    );
}

// ============================================================
// --push
// ============================================================

#[test]
fn given_push_flag_when_commit_then_remote_receives_the_commit() {
    // Arrange
    let fx = setup(true);
    let remote = fx.vault_base.parent().unwrap().join("remote.git");
    let out = Command::new("git")
        .args(["init", "--bare", "--template=", "-b", "main"])
        .arg(&remote)
        .output()
        .unwrap();
    assert!(out.status.success());
    git(
        &fx.vault_base,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&fx.vault_base, &["push", "-u", "origin", "main"]);

    swap_in_edit_then_out(&fx);

    // Act
    let outcome = fx
        .service
        .commit(
            &fx.project_dir,
            &CommitOptions {
                auto: true,
                push: true,
                no_encrypt: false,
            },
        )
        .unwrap();

    // Assert
    assert!(outcome.pushed);
    let local = git(&fx.vault_base, &["rev-parse", "HEAD"]);
    let pushed = git(&remote, &["rev-parse", "main"]);
    assert_eq!(local, pushed, "remote did not receive the commit");
}

// ============================================================
// Interactive (non-auto) path
// ============================================================

#[test]
fn given_interactive_mode_when_editor_accepts_then_prefilled_message_is_committed() {
    // Arrange — `true` accepts the prefilled message unchanged.
    let fx = setup(true);
    let project_head = git(&fx.project_dir, &["rev-parse", "HEAD"]);
    swap_in_edit_then_out(&fx);
    std::env::set_var("GIT_EDITOR", "true");

    // Act
    let outcome = fx
        .service
        .commit(
            &fx.project_dir,
            &CommitOptions {
                auto: false,
                push: false,
                no_encrypt: false,
            },
        )
        .unwrap();

    // Assert
    std::env::remove_var("GIT_EDITOR");
    assert!(
        outcome.commit.is_some(),
        "editor accepted but nothing committed"
    );
    assert!(
        head_message(&fx.vault_base).contains(&project_head),
        "prefill lost the project hash"
    );
}

#[test]
fn given_interactive_mode_when_editor_aborts_then_nothing_is_committed() {
    // Arrange — `false` exits non-zero, which git treats as an aborted commit.
    let fx = setup(true);
    swap_in_edit_then_out(&fx);
    let before = commit_count(&fx.vault_base);
    std::env::set_var("GIT_EDITOR", "false");

    // Act
    let outcome = fx
        .service
        .commit(
            &fx.project_dir,
            &CommitOptions {
                auto: false,
                push: false,
                no_encrypt: false,
            },
        )
        .unwrap();

    // Assert
    std::env::remove_var("GIT_EDITOR");
    assert!(
        outcome.commit.is_none(),
        "aborted editor still produced a commit"
    );
    assert_eq!(commit_count(&fx.vault_base), before);
}

// ============================================================
// sops.encrypt_on_commit
//
// Without this, `vault commit` stages whatever `.enc` happens to exist, so a plaintext
// edit made while swapped in is committed as stale ciphertext.
// ============================================================

#[test]
fn given_encrypt_on_commit_enabled_and_no_key_when_commit_then_fails_without_committing() {
    // Arrange
    let fx = setup_with(true, true);
    swap_in_edit_then_out(&fx);
    let before = commit_count(&fx.vault_base);

    // Act - the vault holds a plaintext dot.envrc, so encryption is attempted
    let err = fx
        .service
        .commit(&fx.project_dir, &auto())
        .expect_err("commit must fail when it cannot encrypt");

    // Assert - loud failure, not a commit of stale ciphertext
    assert!(
        matches!(err, ApplicationError::Config { .. }),
        "expected a config error about the missing key, got: {:?}",
        err
    );
    assert_eq!(
        commit_count(&fx.vault_base),
        before,
        "nothing may be committed when encryption fails"
    );
}

#[test]
fn given_encrypt_on_commit_disabled_when_commit_then_commits_without_encrypting() {
    // Arrange
    let fx = setup_with(true, false);
    swap_in_edit_then_out(&fx);
    let before = commit_count(&fx.vault_base);

    // Act
    let outcome = fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    assert!(
        outcome.commit.is_some(),
        "disabling encrypt_on_commit must leave committing untouched"
    );
    assert_eq!(commit_count(&fx.vault_base), before + 1);
}

#[test]
fn given_no_encrypt_flag_when_commit_then_skips_encryption_despite_config() {
    // Arrange - config says encrypt, but there is no key to encrypt with
    let fx = setup_with(true, true);
    swap_in_edit_then_out(&fx);
    let before = commit_count(&fx.vault_base);

    // Act
    let outcome = fx
        .service
        .commit(
            &fx.project_dir,
            &CommitOptions {
                auto: true,
                push: false,
                no_encrypt: true,
            },
        )
        .expect("--no-encrypt must bypass encryption entirely");

    // Assert - the same setup fails without the flag, so this proves the override
    assert!(outcome.encrypted.is_empty(), "nothing may be encrypted");
    assert!(outcome.commit.is_some(), "the commit must still happen");
    assert_eq!(commit_count(&fx.vault_base), before + 1);
}

// ============================================================
// Committing while swapped in: sync first, then encrypt, then commit
//
// The vault copy stays in place while swapped in; `commit` syncs the live project
// content into it first, so the commit records what the user is working on.
// ============================================================

fn lock_file(fx: &Fixture, entry: &str) -> PathBuf {
    let host = hostname::get().unwrap().to_string_lossy().to_string();
    fx.vault_path
        .join("swap")
        .join(format!("{entry}@@{host}@@rsenv_active"))
}

#[test]
fn given_project_still_swapped_in_when_commit_then_live_edit_is_committed_and_stays_swapped_in() {
    // Arrange - swapped IN, deliberately not swapped back out
    let fx = setup(true);
    swap_in_thoughts_with_edit(&fx);
    let before = commit_count(&fx.vault_base);

    // Act
    let outcome = fx
        .service
        .commit(&fx.project_dir, &auto())
        .expect("commit must work while swapped in");

    // Assert
    assert!(outcome.commit.is_some());
    assert_eq!(commit_count(&fx.vault_base), before + 1);
    let vault_id = fx.vault_path.file_name().unwrap().to_str().unwrap();
    let spec = format!("HEAD:vaults/{}/swap/thoughts/notes.md", vault_id);
    assert_eq!(git(&fx.vault_base, &["show", &spec]), "edited in project");
    // SC-001: the commit names the vault copy's file, and nothing under a lock path
    let files = git(
        &fx.vault_base,
        &["show", "--name-only", "--format=", "HEAD"],
    );
    assert!(
        files
            .lines()
            .any(|l| l == format!("vaults/{vault_id}/swap/thoughts/notes.md")),
        "{files}"
    );
    assert!(
        !files.lines().any(|l| l.contains("@@rsenv_active/")),
        "{files}"
    );
    assert!(lock_file(&fx, "thoughts").is_file(), "still swapped in");
    assert_eq!(
        fx.swap.swapped_in_here(&fx.project_dir).unwrap().len(),
        1,
        "still swapped in"
    );
}

#[test]
fn given_commit_while_swapped_in_when_swap_log_then_it_shows_that_commit() {
    // Arrange - SC-002: the history of the live work is reachable from the project
    let fx = setup(true);
    swap_in_thoughts_with_edit(&fx);
    let sha = fx
        .service
        .commit(&fx.project_dir, &auto())
        .unwrap()
        .commit
        .unwrap();
    let log = rsenv::application::services::SwapLogService::new(
        fx.swap.clone(),
        Arc::new(RealCommandRunner),
    );

    // Act
    let out = log
        .log(
            &fx.project_dir,
            &[],
            &rsenv::application::services::LogOptions {
                patch: false,
                color: false,
            },
        )
        .unwrap();

    // Assert
    assert!(out.contains(&sha), "{out}");
    assert!(out.contains("thoughts/notes.md"), "{out}");
}

#[test]
fn given_vault_copy_changed_behind_lock_when_commit_then_refuses_and_commits_nothing() {
    // Arrange - the vault copy was edited after swap-in (e.g. a `git pull`)
    let fx = setup(true);
    swap_in_thoughts_with_edit(&fx);
    std::fs::write(
        fx.vault_path.join("swap/thoughts/notes.md"),
        "pulled from elsewhere\n",
    )
    .unwrap();
    let before = commit_count(&fx.vault_base);

    // Act
    let err = fx.service.commit(&fx.project_dir, &auto()).unwrap_err();

    // Assert
    assert!(
        matches!(err, ApplicationError::SyncConflict(_)),
        "expected SyncConflict, got {err:?}"
    );
    assert_eq!(commit_count(&fx.vault_base), before, "nothing committed");
    assert_eq!(
        std::fs::read_to_string(fx.vault_path.join("swap/thoughts/notes.md")).unwrap(),
        "pulled from elsewhere\n"
    );
}

/// Stands in for `sops --encrypt`: writes ciphertext that differs on every call, as real
/// sops does (random data key), so a needless re-encryption shows up as a git change.
/// Fails for an input named `unencryptable.env`, like sops with no matching key rule.
struct FakeSops {
    calls: std::sync::atomic::AtomicUsize,
}

impl rsenv::infrastructure::traits::CommandRunner for FakeSops {
    fn run(&self, _cmd: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
        use std::os::unix::process::ExitStatusExt;
        if args
            .last()
            .is_some_and(|a| a.ends_with("unencryptable.env"))
        {
            return Err(std::io::Error::other("no matching creation rule"));
        }
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let output = args[args.iter().position(|a| *a == "--output").unwrap() + 1];
        std::fs::write(output, format!("ciphertext #{n}\n"))?;
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: vec![],
            stderr: vec![],
        })
    }

    fn run_with_stdin(
        &self,
        _cmd: &str,
        _args: &[&str],
        _stdin: &str,
    ) -> std::io::Result<std::process::Output> {
        unimplemented!("not used by encrypt")
    }

    fn run_interactive(
        &self,
        _cmd: &str,
        _args: &[&str],
    ) -> std::io::Result<std::process::ExitStatus> {
        unimplemented!("not used by encrypt")
    }
}

/// Fixture whose commit encrypts with [`FakeSops`]; `thoughts/` is swapped in and holds
/// `secret.env` (a pattern file) with its ciphertext.
fn setup_swapped_in_secret() -> Fixture {
    let fx = setup(true);
    let mut settings = test_settings(fx.vault_base.clone(), true);
    settings.sops.gpg_key = Some("test-key".to_string());
    let settings = Arc::new(settings);
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let sops = Arc::new(SopsService::new(
        fs,
        Arc::new(FakeSops {
            calls: Default::default(),
        }),
        settings.clone(),
    ));
    let service = VaultCommitService::new(
        fx.swap.clone(),
        vault_service,
        sops,
        Arc::new(RealCommandRunner),
        settings,
    );
    let fx = Fixture { service, ..fx };

    let thoughts = fx.project_dir.join("thoughts");
    std::fs::create_dir_all(&thoughts).unwrap();
    std::fs::write(thoughts.join("secret.env"), "KEY=1\n").unwrap();
    fx.swap
        .swap_init(&fx.project_dir, std::slice::from_ref(&thoughts))
        .unwrap();
    // First commit encrypts secret.env; swap-in then carries the ciphertext along.
    fx.service.commit(&fx.project_dir, &auto()).unwrap();
    fx.swap
        .swap_in(&fx.project_dir, std::slice::from_ref(&thoughts))
        .unwrap();
    fx
}

fn enc_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".enc"))
        .collect();
    names.sort();
    names
}

#[test]
fn given_swapped_in_secret_edited_when_commit_then_project_copy_gets_the_new_ciphertext() {
    // Arrange
    let fx = setup_swapped_in_secret();
    let project = fx.project_dir.join("thoughts");
    let old = enc_files(&project);
    assert_eq!(old.len(), 1, "swap-in carries the ciphertext: {old:?}");
    std::fs::write(project.join("secret.env"), "KEY=2\n").unwrap();

    // Act
    fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    let vault = fx.vault_path.join("swap/thoughts");
    let new = enc_files(&project);
    assert_eq!(new, enc_files(&vault), "project and vault agree");
    assert_eq!(new.len(), 1, "{new:?}");
    assert_ne!(new, old, "stale ciphertext replaced");
    assert_eq!(
        std::fs::read(project.join(&new[0])).unwrap(),
        std::fs::read(vault.join(&new[0])).unwrap()
    );
}

#[test]
fn given_one_secret_fails_to_encrypt_when_commit_then_later_sync_is_not_refused() {
    // Arrange: secret.env re-encrypts into the vault copy, unencryptable.env fails.
    // The ciphertext written before the failure must not look like an outside edit.
    let fx = setup_swapped_in_secret();
    let project = fx.project_dir.join("thoughts");
    std::fs::write(project.join("secret.env"), "KEY=2\n").unwrap();
    std::fs::write(project.join("unencryptable.env"), "KEY=3\n").unwrap();

    // Act
    let commit = fx.service.commit(&fx.project_dir, &auto());
    let sync = fx.swap.sync(&fx.project_dir, &[], false);

    // Assert
    assert!(commit.is_err(), "the encrypt failure is reported");
    assert!(
        sync.is_ok(),
        "rsenv's own ciphertext is no conflict: {sync:?}"
    );
    assert_eq!(
        enc_files(&project),
        enc_files(&fx.vault_path.join("swap/thoughts")),
        "project copy got the new ciphertext"
    );
}

#[test]
fn given_secret_reencrypted_by_commit_when_commit_again_then_no_new_commit() {
    // Arrange - without bringing ciphertext back, every later commit would re-encrypt
    let fx = setup_swapped_in_secret();
    std::fs::write(fx.project_dir.join("thoughts/secret.env"), "KEY=2\n").unwrap();
    fx.service.commit(&fx.project_dir, &auto()).unwrap();
    let before = commit_count(&fx.vault_base);

    // Act
    let outcome = fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Assert
    assert!(
        outcome.commit.is_none(),
        "noise commit: {:?}",
        outcome.staged
    );
    assert_eq!(commit_count(&fx.vault_base), before);
}

#[test]
fn given_secret_reencrypted_by_commit_when_sync_then_not_refused() {
    // Arrange - encryption wrote into the vault copy after the sync
    let fx = setup_swapped_in_secret();
    std::fs::write(fx.project_dir.join("thoughts/secret.env"), "KEY=2\n").unwrap();
    fx.service.commit(&fx.project_dir, &auto()).unwrap();

    // Act
    let result = fx.swap.sync(&fx.project_dir, &[], false);

    // Assert
    assert!(result.is_ok(), "lock must be re-recorded: {result:?}");
}

#[test]
fn given_entry_swapped_in_by_another_host_when_commit_then_it_proceeds() {
    // Arrange - a sentinel naming a DIFFERENT machine, as arrives via the vault repo.
    // `swap out` refuses to touch those, so blocking on them would leave no way forward;
    // `swap diff` already skips them for the same reason.
    let fx = setup(true);
    swap_in_edit_then_out(&fx);

    let foreign = fx
        .vault_path
        .join("swap")
        .join("thoughts@@otherhost@@rsenv_active");
    std::fs::write(
        &foreign,
        rsenv::application::swap_lock::SwapLock::new("a".repeat(64)).render(),
    )
    .unwrap();
    let before = commit_count(&fx.vault_base);

    // Act
    let outcome = fx
        .service
        .commit(&fx.project_dir, &auto())
        .expect("a foreign-host sentinel must not block this host's commit");

    // Assert
    assert!(outcome.commit.is_some(), "expected a commit sha");
    assert_eq!(commit_count(&fx.vault_base), before + 1);
}

// ============================================================
// vault commit --global: one commit per dirty vault, failures isolated
// ============================================================

struct Fleet {
    _temp: TempDir,
    base: PathBuf,
    projects: Vec<PathBuf>,
    vaults: Vec<PathBuf>,
    service: VaultCommitService,
    swap: Arc<SwapService>,
}

impl Fleet {
    fn vaults_dir(&self) -> PathBuf {
        self.base.join("vaults")
    }

    fn vault_dir_name(&self, i: usize) -> String {
        self.vaults[i]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }
}

/// `count` projects (`p0`, `p1`, ...), each with a vault holding `swap/notes/n.md`, all
/// committed once in one base repo.
fn fleet(count: usize) -> Fleet {
    let temp = TempDir::new().unwrap();
    let base = temp.path().join("rsenv");
    std::fs::create_dir_all(&base).unwrap();
    let settings = Arc::new(test_settings(base.clone(), false));
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let swap = Arc::new(SwapService::new(
        fs.clone(),
        vault_service.clone(),
        settings.clone(),
    ));

    let mut projects = Vec::new();
    let mut vaults = Vec::new();
    for i in 0..count {
        let project = temp.path().join(format!("p{i}"));
        std::fs::create_dir_all(project.join("notes")).unwrap();
        std::fs::write(project.join("notes/n.md"), format!("p{i}\n")).unwrap();
        let vault = vault_service.init(&project, false).unwrap();
        swap.swap_init(&project, &[project.join("notes")]).unwrap();
        projects.push(project);
        vaults.push(vault.path);
    }

    git_init(&base);
    std::fs::write(base.join(".gitignore"), "*.env\n*.envrc\n").unwrap();
    git(&base, &["add", "-A", "."]);
    git(&base, &["commit", "-m", "fleet"]);

    let cmd = Arc::new(RealCommandRunner);
    let sops = Arc::new(SopsService::new(fs, cmd.clone(), settings.clone()));
    let service = VaultCommitService::new(swap.clone(), vault_service, sops, cmd, settings);
    Fleet {
        _temp: temp,
        base,
        projects,
        vaults,
        service,
        swap,
    }
}

fn files_of(repo: &Path, rev: &str) -> Vec<String> {
    git(repo, &["show", "--name-only", "--format=", rev])
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn given_two_dirty_vaults_one_swapped_in_when_commit_global_then_one_commit_per_vault() {
    // Arrange - SC-004: p0 edits a swapped-in entry, p1 changed its vault directly
    let f = fleet(2);
    f.swap
        .swap_in(&f.projects[0], &[PathBuf::from("notes")])
        .unwrap();
    std::fs::write(f.projects[0].join("notes/n.md"), "live edit\n").unwrap();
    std::fs::write(f.vaults[1].join("swap/notes/n.md"), "vault edit\n").unwrap();
    let before = commit_count(&f.base);

    // Act
    let outcome = f.service.commit_global(&f.vaults_dir(), &auto()).unwrap();

    // Assert
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    assert_eq!(commit_count(&f.base), before + 2);
    for rev in ["HEAD", "HEAD~1"] {
        let files = files_of(&f.base, rev);
        let owner: Vec<usize> = (0..2)
            .filter(|&i| {
                files
                    .iter()
                    .all(|l| l.starts_with(&format!("vaults/{}/", f.vault_dir_name(i))))
            })
            .collect();
        assert_eq!(
            owner.len(),
            1,
            "{rev} must touch exactly one vault: {files:?}"
        );
        let message = git(&f.base, &["log", "-1", "--format=%B", rev]);
        assert!(message.contains("project-commit:"), "{message}");
    }
    let statuses = f.swap.status_all_vaults(&f.vaults_dir()).unwrap();
    assert_eq!(statuses.len(), 1, "p0 stays swapped in: {statuses:?}");
}

#[test]
fn given_one_clean_vault_when_commit_global_then_no_commit_for_it() {
    // Arrange
    let f = fleet(2);
    std::fs::write(f.vaults[1].join("swap/notes/n.md"), "vault edit\n").unwrap();
    let before = commit_count(&f.base);

    // Act
    let outcome = f.service.commit_global(&f.vaults_dir(), &auto()).unwrap();

    // Assert
    assert_eq!(commit_count(&f.base), before + 1);
    assert_eq!(outcome.committed.len(), 1, "{:?}", outcome.committed);
    assert!(files_of(&f.base, "HEAD")
        .iter()
        .all(|l| l.starts_with(&format!("vaults/{}/", f.vault_dir_name(1)))));
}

#[test]
fn given_vault_with_stale_source_dir_when_commit_global_then_skipped_and_others_committed() {
    // Arrange - p0's project directory is gone
    let f = fleet(2);
    std::fs::write(f.vaults[0].join("swap/notes/n.md"), "orphan edit\n").unwrap();
    std::fs::write(f.vaults[1].join("swap/notes/n.md"), "vault edit\n").unwrap();
    std::fs::remove_dir_all(&f.projects[0]).unwrap();
    let before = commit_count(&f.base);

    // Act
    let outcome = f.service.commit_global(&f.vaults_dir(), &auto()).unwrap();

    // Assert
    assert_eq!(outcome.skipped, vec![f.vault_dir_name(0)]);
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    assert_eq!(commit_count(&f.base), before + 1);
}

#[test]
fn given_sync_conflict_in_one_vault_when_commit_global_then_others_committed_and_failure_reported()
{
    // Arrange - three vaults; p1's vault copy changed behind its lock
    let f = fleet(3);
    for i in 0..3 {
        f.swap
            .swap_in(&f.projects[i], &[PathBuf::from("notes")])
            .unwrap();
        std::fs::write(f.projects[i].join("notes/n.md"), "live edit\n").unwrap();
    }
    std::fs::write(f.vaults[1].join("swap/notes/n.md"), "pulled\n").unwrap();
    let before = commit_count(&f.base);

    // Act
    let outcome = f.service.commit_global(&f.vaults_dir(), &auto()).unwrap();

    // Assert
    assert_eq!(outcome.failures.len(), 1, "{:?}", outcome.failures);
    assert_eq!(outcome.failures[0].0, f.vault_dir_name(1));
    assert!(matches!(
        outcome.failures[0].1,
        ApplicationError::SyncConflict(_)
    ));
    assert_eq!(commit_count(&f.base), before + 2, "p0 and p2 committed");
    assert_eq!(
        std::fs::read_to_string(f.vaults[1].join("swap/notes/n.md")).unwrap(),
        "pulled\n",
        "the failed vault is left as it was"
    );
}

fn add_bare_remote(f: &Fleet) -> PathBuf {
    let remote = f.base.parent().unwrap().join("remote.git");
    let out = Command::new("git")
        .args(["init", "--bare", "--template=", "-b", "main"])
        .arg(&remote)
        .output()
        .unwrap();
    assert!(out.status.success());
    git(
        &f.base,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&f.base, &["push", "-u", "origin", "main"]);
    remote
}

fn push_auto() -> CommitOptions {
    CommitOptions {
        push: true,
        ..auto()
    }
}

#[test]
fn given_push_when_commit_global_then_remote_receives_every_commit() {
    // Arrange
    let f = fleet(2);
    let remote = add_bare_remote(&f);
    std::fs::write(f.vaults[0].join("swap/notes/n.md"), "a\n").unwrap();
    std::fs::write(f.vaults[1].join("swap/notes/n.md"), "b\n").unwrap();

    // Act
    let outcome = f
        .service
        .commit_global(&f.vaults_dir(), &push_auto())
        .unwrap();

    // Assert
    assert!(outcome.pushed);
    assert_eq!(
        git(&remote, &["rev-parse", "main"]),
        git(&f.base, &["rev-parse", "HEAD"])
    );
    assert_eq!(commit_count(&remote), commit_count(&f.base));
}

#[test]
fn given_push_and_a_failing_vault_when_commit_global_then_nothing_pushed() {
    // Arrange
    let f = fleet(2);
    let remote = add_bare_remote(&f);
    let remote_before = git(&remote, &["rev-parse", "main"]);
    f.swap
        .swap_in(&f.projects[0], &[PathBuf::from("notes")])
        .unwrap();
    std::fs::write(f.vaults[0].join("swap/notes/n.md"), "pulled\n").unwrap();
    std::fs::write(f.vaults[1].join("swap/notes/n.md"), "b\n").unwrap();

    // Act
    let outcome = f
        .service
        .commit_global(&f.vaults_dir(), &push_auto())
        .unwrap();

    // Assert
    assert_eq!(outcome.failures.len(), 1);
    assert!(!outcome.pushed);
    assert_eq!(git(&remote, &["rev-parse", "main"]), remote_before);
}

#[test]
fn given_secret_reencrypted_by_commit_global_when_sync_then_not_refused() {
    // Arrange - FR-034 through the global path
    let fx = setup_swapped_in_secret();
    std::fs::write(fx.project_dir.join("thoughts/secret.env"), "KEY=2\n").unwrap();

    // Act
    let outcome = fx
        .service
        .commit_global(&fx.vault_base.join("vaults"), &auto())
        .unwrap();

    // Assert
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    assert_eq!(outcome.committed.len(), 1);
    assert!(fx.swap.sync(&fx.project_dir, &[], false).is_ok());
}
