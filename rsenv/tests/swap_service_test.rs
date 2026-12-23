//! Tests for SwapService
//!
//! These tests verify the swap behavior:
//! - Lock files go to vault: `vault/swap/<rel_path>@@<hostname>@@rsenv_active`
//! - Backup files go to vault: `vault/swap/<rel_path>.rsenv_original`
//! - The lock records the vault copy's content hash, not the content
//! - swap_in COPIES vault to project (vault copy stays)
//! - sync / swap_out mirror project modifications back into the vault copy

use std::fs::FileTimes;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

use rsenv::application::services::{SwapChangeKind, SwapService, VaultService};
use rsenv::application::{ApplicationError, DeleteProblem};
use rsenv::config::Settings;
use rsenv::domain::SwapState;
use rsenv::infrastructure::traits::RealFileSystem;

/// Helper to create test settings with custom base_dir
fn test_settings(base_dir: PathBuf) -> Settings {
    Settings {
        base_dir,
        editor: "vim".to_string(),
        worktree: Default::default(),
        sops: Default::default(),
    }
}

/// Helper to set up a project with vault
fn setup_project(temp: &TempDir) -> (PathBuf, PathBuf, Arc<Settings>) {
    let base_dir = temp.path().to_path_buf();
    let project_dir = temp.path().join("myproject");
    std::fs::create_dir_all(&project_dir).unwrap();

    let settings = Arc::new(test_settings(base_dir));
    let fs = Arc::new(RealFileSystem);
    let vault_service = VaultService::new(fs, settings.clone());
    let vault = vault_service.init(&project_dir, false).unwrap();

    (project_dir, vault.path, settings)
}

/// Get the current hostname
fn get_hostname() -> String {
    hostname::get().unwrap().to_string_lossy().to_string()
}

// ============================================================
// swap_in() tests
// ============================================================

#[test]
fn given_file_with_vault_override_when_swap_in_then_replaces_project_file() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    // Create original file in project
    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    // Create override in vault's swap directory
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let vault_file = swap_dir.join("config.yml");
    std::fs::write(&vault_file, "override: dev-value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let swapped = service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(swapped.len(), 1);
    assert_eq!(
        swapped[0].state,
        SwapState::In {
            hostname: hostname.clone()
        }
    );

    // Project file should have override content
    let content = std::fs::read_to_string(&project_file).unwrap();
    assert!(
        content.contains("override: dev-value"),
        "project file should have override content"
    );

    // Vault copy stays in place (copied, not moved)
    assert!(
        vault_file.exists(),
        "vault file should be copied, not moved"
    );

    // Backup should be in VAULT, not project
    let backup_in_vault = swap_dir.join("config.yml.rsenv_original");
    assert!(backup_in_vault.exists(), "backup should be in vault");
    let backup_content = std::fs::read_to_string(&backup_in_vault).unwrap();
    assert!(
        backup_content.contains("original: value"),
        "backup should contain original content"
    );

    // Sentinel should be in VAULT as a lock file, not a content copy
    let sentinel_in_vault = swap_dir.join(format!("config.yml@@{}@@rsenv_active", hostname));
    assert!(sentinel_in_vault.is_file(), "sentinel should be in vault");
    let sentinel_content = std::fs::read_to_string(&sentinel_in_vault).unwrap();
    assert!(
        rsenv::application::swap_lock::SwapLock::parse(&sentinel_content).is_some(),
        "sentinel should be a swap lock, got: {sentinel_content}"
    );

    // Old wrong locations should NOT exist
    let wrong_backup = project_dir.join("config.yml.rsenv_original");
    assert!(
        !wrong_backup.exists(),
        "backup should NOT be in project dir"
    );
    let wrong_sentinel = project_dir.join(format!("config.yml@@{}@@rsenv_active", hostname));
    assert!(
        !wrong_sentinel.exists(),
        "sentinel should NOT be in project dir"
    );
}

#[test]
fn given_already_swapped_file_when_swap_in_then_succeeds_idempotently() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap in twice
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();
    let result = service.swap_in(&project_dir, &[project_file]);

    // Assert - second swap should succeed (idempotent) with empty result
    assert!(result.is_ok());
    assert!(
        result.unwrap().is_empty(),
        "no files should be swapped on second call"
    );
}

#[test]
fn given_swapped_by_different_host_when_swap_in_then_returns_error() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    // Create sentinel file from different host IN VAULT (correct location)
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let sentinel = swap_dir.join("config.yml@@other-host@@rsenv_active");
    std::fs::write(&sentinel, "override content").unwrap();

    // Also need vault file for swap_in to find
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.swap_in(&project_dir, &[project_file]);

    // Assert - should fail due to different host
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("other-host"),
        "error should mention the other host"
    );
}

// ============================================================
// swap_out() tests
// ============================================================

#[test]
fn given_swapped_file_when_swap_out_then_restores_original() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in first
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Act - swap out
    let swapped = service
        .swap_out(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(swapped.len(), 1);
    assert_eq!(swapped[0].state, SwapState::Out);

    // Project file should have original content
    let content = std::fs::read_to_string(&project_file).unwrap();
    assert!(
        content.contains("original: value"),
        "project file should have original content restored"
    );

    // Vault file should be restored
    let vault_file = swap_dir.join("config.yml");
    assert!(vault_file.exists(), "vault file should be restored");

    // Backup should be removed from vault
    let backup = swap_dir.join("config.yml.rsenv_original");
    assert!(!backup.exists(), "backup should be removed after swap-out");

    // Sentinel should be removed from vault
    let sentinel = swap_dir.join(format!("config.yml@@{}@@rsenv_active", hostname));
    assert!(
        !sentinel.exists(),
        "sentinel should be removed after swap-out"
    );
}

#[test]
fn given_modified_file_when_swap_out_then_modifications_captured_in_vault() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in first
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // MODIFY the swapped-in file (this should be captured on swap-out!)
    std::fs::write(&project_file, "override: MODIFIED!\n").unwrap();

    // Act - swap out
    service
        .swap_out(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert - vault file should have MODIFIED content (captured changes!)
    let vault_file = swap_dir.join("config.yml");
    let vault_content = std::fs::read_to_string(&vault_file).unwrap();
    assert!(
        vault_content.contains("MODIFIED"),
        "vault should capture modifications from project"
    );

    // Project file should have ORIGINAL content restored
    let project_content = std::fs::read_to_string(&project_file).unwrap();
    assert!(
        project_content.contains("original: value"),
        "project should have original restored"
    );
}

#[test]
fn given_not_swapped_file_when_swap_out_then_succeeds_idempotently() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    // Vault has file but no sentinel (not swapped in)
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap out without swapping in
    let result = service.swap_out(&project_dir, &[project_file]);

    // Assert - should succeed (idempotent) with empty result
    assert!(result.is_ok());
    assert!(result.unwrap().is_empty(), "no files should be swapped out");
}

// ============================================================
// swap_init() tests
// ============================================================

#[test]
fn given_project_file_without_vault_when_swap_init_then_moves_to_vault() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    let project_file = project_dir.join("new_config.yml");
    std::fs::write(&project_file, "new: content\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - initialize (move project to vault)
    let initialized = service
        .swap_init(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(initialized.len(), 1);

    // Project file should be GONE
    assert!(
        !project_file.exists(),
        "project file should be moved to vault"
    );

    // Vault file should have the content
    let vault_file = vault_path.join("swap/new_config.yml");
    assert!(vault_file.exists(), "vault should have the file");
    let content = std::fs::read_to_string(&vault_file).unwrap();
    assert!(content.contains("new: content"));

    // No sentinel or backup created for init
    let sentinel = vault_path.join(format!("swap/new_config.yml@@{}@@rsenv_active", hostname));
    let backup = vault_path.join("swap/new_config.yml.rsenv_original");
    assert!(!sentinel.exists(), "no sentinel for init");
    assert!(!backup.exists(), "no backup for init");
}

#[test]
fn given_vault_already_has_file_when_swap_init_then_returns_error() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "project content\n").unwrap();

    // Vault already has this file
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "vault content\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.swap_init(&project_dir, &[project_file]);

    // Assert - should fail because vault already has file
    assert!(result.is_err());
}

#[test]
fn given_project_file_not_exists_when_swap_init_then_returns_error() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, _, settings) = setup_project(&temp);

    let project_file = project_dir.join("nonexistent.yml");
    // Don't create the file

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.swap_init(&project_dir, &[project_file]);

    // Assert - should fail because project file doesn't exist
    assert!(result.is_err());
}

// ============================================================
// status() tests
// ============================================================

#[test]
fn given_sentinel_in_vault_when_status_then_shows_swapped_in() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    // Create vault file
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs.clone(), vault_service, settings);

    // Swap in to create sentinel in vault
    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original").unwrap();
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Verify sentinel is in vault (not project)
    let sentinel_in_vault = swap_dir.join(format!("config.yml@@{}@@rsenv_active", hostname));
    assert!(
        sentinel_in_vault.exists(),
        "sentinel should be in vault for status test"
    );

    // Act
    let status = service.status(&project_dir).unwrap();

    // Assert - should find the swapped-in file
    assert_eq!(status.len(), 1);
    assert!(matches!(status[0].state, SwapState::In { .. }));
}

#[test]
fn given_mixed_swap_states_when_status_then_categorizes_correctly() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // File 1: will be swapped in
    let file1 = project_dir.join("config1.yml");
    std::fs::write(&file1, "value1").unwrap();

    // File 2: not swapped (vault has override but not applied)
    let file2 = project_dir.join("config2.yml");
    std::fs::write(&file2, "value2").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config1.yml"), "override1").unwrap();
    std::fs::write(swap_dir.join("config2.yml"), "override2").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in file1
    service.swap_in(&project_dir, &[file1]).unwrap();

    // Act
    let status = service.status(&project_dir).unwrap();

    // Assert
    assert_eq!(status.len(), 2);
    let swapped_in: Vec<_> = status
        .iter()
        .filter(|s| matches!(s.state, SwapState::In { .. }))
        .collect();
    let swapped_out: Vec<_> = status
        .iter()
        .filter(|s| matches!(s.state, SwapState::Out))
        .collect();
    assert_eq!(swapped_in.len(), 1);
    assert_eq!(swapped_out.len(), 1);
}

#[test]
fn given_no_swap_files_when_status_then_returns_empty() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, _, settings) = setup_project(&temp);

    // Just a regular file, no vault override
    std::fs::write(project_dir.join("config.yml"), "value").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let status = service.status(&project_dir).unwrap();

    // Assert
    assert!(status.is_empty());
}

// ============================================================
// Nested path tests
// ============================================================

#[test]
fn given_nested_path_when_swap_in_then_sentinel_preserves_structure() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    // Create nested structure in project
    let nested_dir = project_dir.join("src/main/resources");
    std::fs::create_dir_all(&nested_dir).unwrap();
    let project_file = nested_dir.join("application.yml");
    std::fs::write(&project_file, "original: nested\n").unwrap();

    // Create override in vault's swap directory with same structure
    let swap_dir = vault_path.join("swap/src/main/resources");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let vault_file = swap_dir.join("application.yml");
    std::fs::write(&vault_file, "override: nested\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let swapped = service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(swapped.len(), 1);

    // Sentinel should be at: vault/swap/src/main/resources/application.yml.<host>.rsenv_active
    let sentinel = swap_dir.join(format!("application.yml@@{}@@rsenv_active", hostname));
    assert!(
        sentinel.exists(),
        "sentinel should preserve nested structure in vault"
    );

    // Backup should be at: vault/swap/src/main/resources/application.yml.rsenv_original
    let backup = swap_dir.join("application.yml.rsenv_original");
    assert!(
        backup.exists(),
        "backup should preserve nested structure in vault"
    );
}

// ============================================================
// Directory swap tests
// ============================================================

#[test]
fn given_directory_in_vault_when_swap_in_then_swaps_entire_directory() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    // Create original directory in project
    let project_subdir = project_dir.join("config");
    std::fs::create_dir_all(&project_subdir).unwrap();
    std::fs::write(project_subdir.join("app.yml"), "original: app\n").unwrap();
    std::fs::create_dir_all(project_subdir.join("nested")).unwrap();
    std::fs::write(project_subdir.join("nested/db.yml"), "original: db\n").unwrap();

    // Create override directory in vault's swap directory
    let swap_dir = vault_path.join("swap");
    let vault_config_dir = swap_dir.join("config");
    std::fs::create_dir_all(&vault_config_dir).unwrap();
    std::fs::write(vault_config_dir.join("app.yml"), "override: app\n").unwrap();
    std::fs::create_dir_all(vault_config_dir.join("nested")).unwrap();
    std::fs::write(vault_config_dir.join("nested/db.yml"), "override: db\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let swapped = service
        .swap_in(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Assert
    assert_eq!(swapped.len(), 1);
    assert_eq!(
        swapped[0].state,
        SwapState::In {
            hostname: hostname.clone()
        }
    );

    // Project directory should have override content
    let app_content = std::fs::read_to_string(project_subdir.join("app.yml")).unwrap();
    assert!(
        app_content.contains("override: app"),
        "project app.yml should have override content"
    );
    let db_content = std::fs::read_to_string(project_subdir.join("nested/db.yml")).unwrap();
    assert!(
        db_content.contains("override: db"),
        "project nested/db.yml should have override content"
    );

    // Vault directory stays in place (copied, not moved)
    assert!(
        vault_config_dir.exists(),
        "vault config dir should be copied, not moved"
    );

    // Backup should be in VAULT
    let backup_dir = swap_dir.join("config.rsenv_original");
    assert!(backup_dir.exists(), "backup directory should be in vault");
    assert!(
        backup_dir.join("app.yml").exists(),
        "backup should have app.yml"
    );
    assert!(
        backup_dir.join("nested/db.yml").exists(),
        "backup should have nested/db.yml"
    );

    // Sentinel for a directory is a single lock file, not a directory copy
    let sentinel = swap_dir.join(format!("config@@{}@@rsenv_active", hostname));
    assert!(
        sentinel.is_file(),
        "sentinel should be a lock file in vault"
    );
    let sentinel_content = std::fs::read_to_string(&sentinel).unwrap();
    assert!(
        rsenv::application::swap_lock::SwapLock::parse(&sentinel_content).is_some(),
        "sentinel should be a swap lock, got: {sentinel_content}"
    );
}

#[test]
fn given_directory_swapped_in_when_swap_out_then_restores_original() {
    // Arrange: setup project with directory swapped in
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    // Create original directory in project
    let project_subdir = project_dir.join("config");
    std::fs::create_dir_all(&project_subdir).unwrap();
    std::fs::write(project_subdir.join("app.yml"), "original: app\n").unwrap();
    std::fs::create_dir_all(project_subdir.join("nested")).unwrap();
    std::fs::write(project_subdir.join("nested/db.yml"), "original: db\n").unwrap();

    // Create override directory in vault's swap directory
    let swap_dir = vault_path.join("swap");
    let vault_config_dir = swap_dir.join("config");
    std::fs::create_dir_all(&vault_config_dir).unwrap();
    std::fs::write(vault_config_dir.join("app.yml"), "override: app\n").unwrap();
    std::fs::create_dir_all(vault_config_dir.join("nested")).unwrap();
    std::fs::write(vault_config_dir.join("nested/db.yml"), "override: db\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // First swap in
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Verify swapped in state - check sentinel exists
    let sentinel_dir = swap_dir.join(format!("config@@{}@@rsenv_active", hostname));
    assert!(sentinel_dir.exists(), "sentinel should exist after swap in");

    // Act: swap out
    let swapped = service
        .swap_out(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Assert
    assert_eq!(swapped.len(), 1);
    assert_eq!(swapped[0].state, SwapState::Out);

    // Project directory should have original content restored
    let app_content = std::fs::read_to_string(project_subdir.join("app.yml")).unwrap();
    assert!(
        app_content.contains("original: app"),
        "project app.yml should have original content after swap out"
    );
    let db_content = std::fs::read_to_string(project_subdir.join("nested/db.yml")).unwrap();
    assert!(
        db_content.contains("original: db"),
        "project nested/db.yml should have original content after swap out"
    );

    // Vault should have override content back
    assert!(
        vault_config_dir.exists(),
        "vault config dir should be restored"
    );
    let vault_app = std::fs::read_to_string(vault_config_dir.join("app.yml")).unwrap();
    assert!(
        vault_app.contains("override: app"),
        "vault app.yml should have override content"
    );

    // Sentinel and backup should be cleaned up
    assert!(
        !sentinel_dir.exists(),
        "sentinel should be removed after swap out"
    );
    let backup_dir = swap_dir.join("config.rsenv_original");
    assert!(
        !backup_dir.exists(),
        "backup should be removed after swap out"
    );
}

#[test]
fn given_directory_swapped_in_when_status_then_shows_swapped_in() {
    // Arrange: setup project with directory swapped in
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    // Create original directory in project
    let project_subdir = project_dir.join("thoughts");
    std::fs::create_dir_all(project_subdir.join("nested")).unwrap();
    std::fs::write(project_subdir.join("nested/note.md"), "original\n").unwrap();

    // Create override directory in vault's swap directory
    let swap_dir = vault_path.join("swap");
    let vault_thoughts = swap_dir.join("thoughts");
    std::fs::create_dir_all(vault_thoughts.join("nested")).unwrap();
    std::fs::write(vault_thoughts.join("nested/note.md"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in the directory
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Act: check status
    let status = service.status(&project_dir).unwrap();

    // Assert: should show directory as swapped in
    assert_eq!(status.len(), 1, "should have exactly one swap entry");
    assert_eq!(status[0].project_path, project_subdir);
    assert!(
        matches!(&status[0].state, SwapState::In { hostname: h } if h == &hostname),
        "directory should be shown as swapped in by current host"
    );
}

// ============================================================
// dot.envrc stability across swap state
//
// dot.envrc is content-addressed (`dot.envrc.<sha256-prefix>.enc`) and SOPS-encrypted.
// Anything that varies with swap state would flip that hash on every swap in/out,
// making `sops status` permanently stale and churning the vault repo. Swap state is
// therefore DERIVED (`rsenv swap status --silent`), never written here.
// ============================================================

#[test]
fn given_swap_in_when_successful_then_dot_envrc_is_untouched() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let dot_envrc = vault_path.join("dot.envrc");
    let before = std::fs::read(&dot_envrc).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    let after = std::fs::read(&dot_envrc).unwrap();
    assert_eq!(
        before, after,
        "swap_in must not modify dot.envrc - its content hash is baked into the .enc filename"
    );
}

#[test]
fn given_full_swap_cycle_when_complete_then_dot_envrc_is_untouched() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let dot_envrc = vault_path.join("dot.envrc");
    let before = std::fs::read(&dot_envrc).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - full in/out cycle
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();
    service
        .swap_out(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    let after = std::fs::read(&dot_envrc).unwrap();
    assert_eq!(
        before, after,
        "a swap in/out cycle must leave dot.envrc byte-identical"
    );
}

#[test]
fn given_partial_swap_out_when_files_remain_then_dot_envrc_is_untouched() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let file1 = project_dir.join("config1.yml");
    let file2 = project_dir.join("config2.yml");
    std::fs::write(&file1, "original1\n").unwrap();
    std::fs::write(&file2, "original2\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config1.yml"), "override1\n").unwrap();
    std::fs::write(swap_dir.join("config2.yml"), "override2\n").unwrap();

    let dot_envrc = vault_path.join("dot.envrc");
    let before = std::fs::read(&dot_envrc).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, std::slice::from_ref(&file1))
        .unwrap();
    service
        .swap_in(&project_dir, std::slice::from_ref(&file2))
        .unwrap();

    // Act - swap out only one; the other stays swapped in
    service
        .swap_out(&project_dir, std::slice::from_ref(&file1))
        .unwrap();

    // Assert
    let after = std::fs::read(&dot_envrc).unwrap();
    assert_eq!(
        before, after,
        "a partial swap_out must not modify dot.envrc either"
    );
}

#[test]
fn given_swap_cycle_when_complete_then_no_swapped_marker_is_written() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert - the legacy hardcoded marker must never reappear
    let content = std::fs::read_to_string(vault_path.join("dot.envrc")).unwrap();
    assert!(
        !content.contains("export RSENV_SWAPPED=1"),
        "RSENV_SWAPPED must be derived at direnv load time, never stored in dot.envrc"
    );
}

// ============================================================
// direnv refresh across shells
//
// A swap performed in ONE shell must refresh `RSENV_SWAPPED` in every OTHER shell
// sitting in the project - a child process cannot write its parent's environment, so
// direnv has to re-evaluate. direnv reloads when a watched file's mtime changes and
// always watches the project's `.envrc`, which is a symlink to the vault's dot.envrc.
// Bumping its mtime is therefore the only handle rsenv has; the bytes stay identical
// (see the section above), so neither the SOPS hash nor `direnv allow` is affected.
// ============================================================

/// A fixed point in the past, so "was the mtime bumped?" has an unambiguous answer.
fn backdate(path: &Path) -> SystemTime {
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(past)).unwrap();
    past
}

fn mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn given_vault_override_when_swap_in_then_dot_envrc_mtime_is_bumped() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let dot_envrc = vault_path.join("dot.envrc");
    let before = backdate(&dot_envrc);

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    service.swap_in(&project_dir, &[project_file]).unwrap();

    // Assert
    assert!(
        mtime(&dot_envrc) > before,
        "swap_in must bump dot.envrc's mtime so direnv reloads and re-derives RSENV_SWAPPED"
    );
}

#[test]
fn given_swapped_in_file_when_swap_out_then_dot_envrc_mtime_is_bumped() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    let dot_envrc = vault_path.join("dot.envrc");
    let before = backdate(&dot_envrc);

    // Act
    service.swap_out(&project_dir, &[project_file]).unwrap();

    // Assert
    assert!(
        mtime(&dot_envrc) > before,
        "swap_out must bump dot.envrc's mtime - this is the `swap out -g` staleness bug"
    );
}

/// The first entry did change state, whatever happened to the second.
#[test]
fn given_second_entry_fails_when_swap_in_then_dot_envrc_mtime_is_bumped() {
    // Arrange - one.yml has a vault variant, missing.yml has none
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("one.yml"), "variant\n").unwrap();
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    let dot_envrc = vault_path.join("dot.envrc");
    let before = backdate(&dot_envrc);

    // Act
    let result = service.swap_in(
        &project_dir,
        &[PathBuf::from("one.yml"), PathBuf::from("missing.yml")],
    );

    // Assert
    assert!(result.is_err());
    assert!(
        project_dir.join("one.yml").exists(),
        "one.yml is swapped in"
    );
    assert!(mtime(&dot_envrc) > before, "open shells show stale state");
}

#[test]
fn given_second_entry_conflicts_when_swap_out_then_dot_envrc_mtime_is_bumped() {
    // Arrange - two.yml's vault copy changes behind the lock, so its swap-out is refused
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("one.yml"), "variant\n").unwrap();
    std::fs::write(swap_dir.join("two.yml"), "variant\n").unwrap();
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    let both = [PathBuf::from("one.yml"), PathBuf::from("two.yml")];
    service.swap_in(&project_dir, &both).unwrap();
    std::fs::write(swap_dir.join("two.yml"), "edited in the vault\n").unwrap();
    std::fs::write(project_dir.join("two.yml"), "edited in the project\n").unwrap();
    let dot_envrc = vault_path.join("dot.envrc");
    let before = backdate(&dot_envrc);

    // Act
    let result = service.swap_out(&project_dir, &both);

    // Assert
    assert!(result.is_err());
    assert!(
        !project_dir.join("one.yml").exists(),
        "one.yml is swapped out"
    );
    assert!(mtime(&dot_envrc) > before, "open shells show stale state");
}

#[test]
fn given_nothing_swapped_in_when_swap_out_vault_then_dot_envrc_mtime_is_unchanged() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    let dot_envrc = vault_path.join("dot.envrc");
    let before = backdate(&dot_envrc);

    // Act
    let swapped = service.swap_out_vault(&project_dir).unwrap();

    // Assert - a no-op swap must not churn direnv in every shell
    assert!(swapped.is_empty());
    assert_eq!(
        mtime(&dot_envrc),
        before,
        "a swap that changes nothing must not trigger a direnv reload"
    );
}

#[test]
fn given_two_vaults_when_swap_out_all_vaults_then_each_dot_envrc_mtime_is_bumped() {
    // Arrange - two projects, both swapped in, as `rsenv swap out -g` finds them
    let temp = TempDir::new().unwrap();
    let settings = Arc::new(test_settings(temp.path().to_path_buf()));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = VaultService::new(fs.clone(), settings.clone());

    let project1 = temp.path().join("project1");
    std::fs::create_dir_all(&project1).unwrap();
    let vault1 = vault_service.init(&project1, false).unwrap();
    std::fs::write(project1.join("config.yml"), "original1\n").unwrap();
    std::fs::create_dir_all(vault1.path.join("swap")).unwrap();
    std::fs::write(vault1.path.join("swap/config.yml"), "override1\n").unwrap();

    let project2 = temp.path().join("project2");
    std::fs::create_dir_all(&project2).unwrap();
    let vault2 = vault_service.init(&project2, false).unwrap();
    std::fs::write(project2.join("other.yml"), "original2\n").unwrap();
    std::fs::create_dir_all(vault2.path.join("swap")).unwrap();
    std::fs::write(vault2.path.join("swap/other.yml"), "override2\n").unwrap();

    let service = SwapService::new(fs, Arc::new(vault_service), settings);
    service
        .swap_in(&project1, &[project1.join("config.yml")])
        .unwrap();
    service
        .swap_in(&project2, &[project2.join("other.yml")])
        .unwrap();

    let dot_envrc1 = vault1.path.join("dot.envrc");
    let dot_envrc2 = vault2.path.join("dot.envrc");
    let before1 = backdate(&dot_envrc1);
    let before2 = backdate(&dot_envrc2);

    // Act
    service.swap_out_all_vaults(&vaults_dir).unwrap();

    // Assert - every affected project's shells must learn about it, not just one
    assert!(mtime(&dot_envrc1) > before1, "project1 was not refreshed");
    assert!(mtime(&dot_envrc2) > before2, "project2 was not refreshed");
}

#[test]
fn given_swap_cycle_when_complete_then_dot_envrc_mtime_moves_but_bytes_do_not() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original: value\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let dot_envrc = vault_path.join("dot.envrc");
    let bytes_before = std::fs::read(&dot_envrc).unwrap();
    let mtime_before = backdate(&dot_envrc);

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();
    service.swap_out(&project_dir, &[project_file]).unwrap();

    // Assert - the whole design rests on this pair holding simultaneously
    assert!(mtime(&dot_envrc) > mtime_before, "direnv would not reload");
    assert_eq!(
        bytes_before,
        std::fs::read(&dot_envrc).unwrap(),
        "content must stay byte-identical: its hash is baked into the .enc filename"
    );
}

// ============================================================
// Dot-file neutralization tests
// ============================================================

#[test]
fn given_directory_with_gitignore_when_swap_init_then_gitignore_neutralized() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create directory with .gitignore in project
    let project_subdir = project_dir.join("config");
    std::fs::create_dir_all(&project_subdir).unwrap();
    std::fs::write(project_subdir.join("app.yml"), "app: config\n").unwrap();
    std::fs::write(project_subdir.join(".gitignore"), "*.local\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - init (move project dir to vault)
    service
        .swap_init(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Assert - .gitignore should be neutralized in vault
    let swap_dir = vault_path.join("swap");
    let vault_config = swap_dir.join("config");

    // .gitignore should NOT exist (neutralized)
    assert!(
        !vault_config.join(".gitignore").exists(),
        ".gitignore should be neutralized in vault"
    );

    // Neutralized form should exist
    assert!(
        vault_config.join("dot.gitignore").exists(),
        "dot.gitignore should exist in vault"
    );

    // Content should be preserved
    let content = std::fs::read_to_string(vault_config.join("dot.gitignore")).unwrap();
    assert!(content.contains("*.local"), "content should be preserved");
}

#[test]
fn given_directory_with_nested_gitignore_when_swap_out_then_gitignore_neutralized() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create original directory in project (no .gitignore initially)
    let project_subdir = project_dir.join("config");
    std::fs::create_dir_all(project_subdir.join("nested")).unwrap();
    std::fs::write(project_subdir.join("app.yml"), "original: app\n").unwrap();
    std::fs::write(project_subdir.join("nested/db.yml"), "original: db\n").unwrap();

    // Create override directory in vault's swap directory
    let swap_dir = vault_path.join("swap");
    let vault_config_dir = swap_dir.join("config");
    std::fs::create_dir_all(vault_config_dir.join("nested")).unwrap();
    std::fs::write(vault_config_dir.join("app.yml"), "override: app\n").unwrap();
    std::fs::write(vault_config_dir.join("nested/db.yml"), "override: db\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Add .gitignore files while swapped in (simulating user adding them)
    std::fs::write(project_subdir.join(".gitignore"), "root-ignore\n").unwrap();
    std::fs::write(project_subdir.join("nested/.gitignore"), "nested-ignore\n").unwrap();

    // Act - swap out (should neutralize .gitignore in vault)
    service
        .swap_out(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Assert - .gitignore should be neutralized in vault
    let vault_config = swap_dir.join("config");

    // Root .gitignore neutralized
    assert!(
        !vault_config.join(".gitignore").exists(),
        "root .gitignore should be neutralized"
    );
    assert!(
        vault_config.join("dot.gitignore").exists(),
        "root dot.gitignore should exist"
    );

    // Nested .gitignore neutralized
    assert!(
        !vault_config.join("nested/.gitignore").exists(),
        "nested .gitignore should be neutralized"
    );
    assert!(
        vault_config.join("nested/dot.gitignore").exists(),
        "nested dot.gitignore should exist"
    );
}

#[test]
fn given_neutralized_gitignore_in_vault_when_swap_in_then_gitignore_restored() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create original directory in project
    let project_subdir = project_dir.join("config");
    std::fs::create_dir_all(&project_subdir).unwrap();
    std::fs::write(project_subdir.join("app.yml"), "original: app\n").unwrap();

    // Create override directory in vault with NEUTRALIZED .gitignore
    let swap_dir = vault_path.join("swap");
    let vault_config_dir = swap_dir.join("config");
    std::fs::create_dir_all(&vault_config_dir).unwrap();
    std::fs::write(vault_config_dir.join("app.yml"), "override: app\n").unwrap();
    // Note: dot.gitignore (not .gitignore)
    std::fs::write(vault_config_dir.join("dot.gitignore"), "*.local\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap in (should restore .gitignore)
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Assert - .gitignore should be restored in project
    assert!(
        project_subdir.join(".gitignore").exists(),
        ".gitignore should be restored in project"
    );
    assert!(
        !project_subdir.join("dot.gitignore").exists(),
        "dot.gitignore should NOT exist in project"
    );

    // Content preserved
    let content = std::fs::read_to_string(project_subdir.join(".gitignore")).unwrap();
    assert!(content.contains("*.local"), "content should be preserved");
}

#[test]
fn given_standalone_gitignore_when_swap_init_then_neutralized() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create standalone .gitignore in project
    let project_gitignore = project_dir.join("subdir/.gitignore");
    std::fs::create_dir_all(project_dir.join("subdir")).unwrap();
    std::fs::write(&project_gitignore, "*.tmp\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - init standalone .gitignore
    service
        .swap_init(&project_dir, std::slice::from_ref(&project_gitignore))
        .unwrap();

    // Assert - should be neutralized in vault
    let swap_dir = vault_path.join("swap/subdir");

    assert!(
        !swap_dir.join(".gitignore").exists(),
        "bare .gitignore should NOT exist in vault"
    );
    assert!(
        swap_dir.join("dot.gitignore").exists(),
        "dot.gitignore should exist in vault"
    );
}

#[test]
fn given_standalone_neutralized_gitignore_when_swap_in_then_gitignore_restored() {
    // This is the bug scenario: after swap_init, standalone .gitignore becomes
    // dot.gitignore in vault. swap_in should find it and restore it.
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create original .gitignore in project (for backup)
    let project_gitignore = project_dir.join("subdir/.gitignore");
    std::fs::create_dir_all(project_dir.join("subdir")).unwrap();
    std::fs::write(&project_gitignore, "original\n").unwrap();

    // Create NEUTRALIZED .gitignore in vault (simulating after swap_init)
    let swap_dir = vault_path.join("swap/subdir");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("dot.gitignore"), "override content\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap in standalone .gitignore (neutralized form)
    let result = service.swap_in(&project_dir, std::slice::from_ref(&project_gitignore));

    // Assert - should succeed and .gitignore should exist in project with vault content
    assert!(result.is_ok(), "swap_in should succeed: {:?}", result.err());
    assert!(
        project_gitignore.exists(),
        ".gitignore should exist in project"
    );
    let content = std::fs::read_to_string(&project_gitignore).unwrap();
    assert!(
        content.contains("override"),
        "should have vault content, got: {}",
        content
    );
}

#[test]
fn given_bare_gitignore_in_vault_when_swap_in_then_rejects_with_error() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create project file
    let project_file = project_dir.join("config/.gitignore");
    std::fs::create_dir_all(project_dir.join("config")).unwrap();
    std::fs::write(&project_file, "original\n").unwrap();

    // Create vault with BARE .gitignore (not neutralized - user mistake)
    let swap_dir = vault_path.join("swap/config");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join(".gitignore"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap in should be rejected
    let result = service.swap_in(&project_dir, std::slice::from_ref(&project_file));

    // Assert - should fail with informative error
    assert!(result.is_err(), "swap_in should reject bare .gitignore");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains(".gitignore") && err.contains("dot.gitignore"),
        "error should mention expected rename: {}",
        err
    );
}

#[test]
fn given_bare_gitignore_in_vault_dir_when_swap_in_then_rejects_with_error() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create project directory
    let project_subdir = project_dir.join("config");
    std::fs::create_dir_all(&project_subdir).unwrap();
    std::fs::write(project_subdir.join("app.yml"), "original\n").unwrap();

    // Create vault directory with BARE .gitignore (not neutralized)
    let swap_dir = vault_path.join("swap/config");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("app.yml"), "override\n").unwrap();
    std::fs::write(swap_dir.join(".gitignore"), "should-be-disabled\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap in should be rejected
    let result = service.swap_in(&project_dir, std::slice::from_ref(&project_subdir));

    // Assert - should fail with informative error
    assert!(
        result.is_err(),
        "swap_in should reject bare .gitignore in directory"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains(".gitignore"),
        "error should mention .gitignore: {}",
        err
    );
}

#[test]
fn given_gitignore_full_cycle_when_swap_in_out_then_content_preserved() {
    // Full cycle: init (neutralize) -> swap_in (restore) -> modify -> swap_out (neutralize)
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create directory with .gitignore in project
    let project_subdir = project_dir.join("myconfig");
    std::fs::create_dir_all(&project_subdir).unwrap();
    std::fs::write(project_subdir.join("app.yml"), "app: original\n").unwrap();
    std::fs::write(project_subdir.join(".gitignore"), "*.local\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Step 1: Init (moves to vault, neutralizes .gitignore)
    service
        .swap_init(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    let swap_dir = vault_path.join("swap/myconfig");
    assert!(
        swap_dir.join("dot.gitignore").exists(),
        "after init: .gitignore should be neutralized"
    );

    // Step 2: Swap in (restores .gitignore to project)
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    assert!(
        project_subdir.join(".gitignore").exists(),
        "after swap_in: .gitignore should be restored in project"
    );
    let content = std::fs::read_to_string(project_subdir.join(".gitignore")).unwrap();
    assert!(
        content.contains("*.local"),
        "content preserved after swap_in"
    );

    // Step 3: Modify .gitignore while swapped in
    std::fs::write(project_subdir.join(".gitignore"), "*.local\n*.tmp\n").unwrap();

    // Step 4: Swap out (neutralizes modified .gitignore back to vault)
    service
        .swap_out(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    assert!(
        swap_dir.join("dot.gitignore").exists(),
        "after swap_out: .gitignore should be neutralized again"
    );

    // Verify modifications were captured
    let vault_content = std::fs::read_to_string(swap_dir.join("dot.gitignore")).unwrap();
    assert!(
        vault_content.contains("*.tmp"),
        "modifications should be captured in vault"
    );
}

#[test]
fn given_standalone_gitignore_full_cycle_when_init_swap_in_swap_out_then_works() {
    // Full cycle for STANDALONE .gitignore file (not inside a directory)
    // This is the exact scenario that was broken: init -> swap_in -> modify -> swap_out
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create standalone .gitignore in project subdirectory
    let project_gitignore = project_dir.join("subdir/.gitignore");
    std::fs::create_dir_all(project_dir.join("subdir")).unwrap();
    std::fs::write(&project_gitignore, "*.local\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Step 1: Init (moves standalone .gitignore to vault, neutralizes it)
    service
        .swap_init(&project_dir, std::slice::from_ref(&project_gitignore))
        .unwrap();

    let swap_dir = vault_path.join("swap/subdir");
    assert!(
        !swap_dir.join(".gitignore").exists(),
        "after init: bare .gitignore should NOT exist in vault"
    );
    assert!(
        swap_dir.join("dot.gitignore").exists(),
        "after init: .gitignore should be neutralized in vault"
    );
    assert!(
        !project_gitignore.exists(),
        "after init: .gitignore should be gone from project"
    );

    // Step 2: Swap in (finds neutralized form and restores .gitignore to project)
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_gitignore))
        .unwrap();

    assert!(
        project_gitignore.exists(),
        "after swap_in: .gitignore should exist in project"
    );
    let content = std::fs::read_to_string(&project_gitignore).unwrap();
    assert!(
        content.contains("*.local"),
        "after swap_in: content should be preserved"
    );

    // Step 3: Modify while swapped in
    std::fs::write(&project_gitignore, "*.local\n*.tmp\n").unwrap();

    // Step 4: Swap out (moves modified .gitignore back to vault, neutralizes it)
    service
        .swap_out(&project_dir, std::slice::from_ref(&project_gitignore))
        .unwrap();

    assert!(
        swap_dir.join("dot.gitignore").exists(),
        "after swap_out: .gitignore should be neutralized in vault"
    );
    assert!(
        !swap_dir.join(".gitignore").exists(),
        "after swap_out: bare .gitignore should NOT exist in vault"
    );

    // Verify modifications were captured
    let vault_content = std::fs::read_to_string(swap_dir.join("dot.gitignore")).unwrap();
    assert!(
        vault_content.contains("*.tmp"),
        "modifications should be captured in vault"
    );
}

// ============================================================
// delete() tests
// ============================================================

#[test]
fn given_swapped_out_file_when_delete_then_removes_vault_artifacts() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "project content\n").unwrap();

    // Create vault override
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let vault_file = swap_dir.join("config.yml");
    std::fs::write(&vault_file, "vault override\n").unwrap();

    // Create backup (simulate previous swap-in/out cycle)
    let backup_file = swap_dir.join("config.yml.rsenv_original");
    std::fs::write(&backup_file, "backup content\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let deleted = service
        .delete(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(deleted.len(), 1);
    assert!(!vault_file.exists(), "vault override should be deleted");
    assert!(!backup_file.exists(), "backup should be deleted");
    assert!(project_file.exists(), "project file should NOT be touched");
}

#[test]
fn given_swapped_in_file_when_delete_then_original_restored_and_vault_cleared() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();
    std::fs::write(&project_file, "override, edited while swapped in\n").unwrap();

    // Act
    let deleted = service
        .delete(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert: project is back to its pre-swap state, the vault holds nothing for it
    assert_eq!(deleted.len(), 1);
    assert_eq!(
        std::fs::read_to_string(&project_file).unwrap(),
        "original\n"
    );
    assert!(
        !swap_dir.join("config.yml").exists(),
        "override must be gone"
    );
    assert!(
        !swap_dir.join("config.yml.rsenv_original").exists(),
        "backup must have moved back to the project"
    );
    assert!(
        !swap_dir
            .join(format!("config.yml@@{}@@rsenv_active", hostname))
            .exists(),
        "sentinel must be gone"
    );
    assert!(service.status(&project_dir).unwrap().is_empty());
}

#[test]
fn given_swapped_in_file_without_original_when_delete_then_project_path_absent() {
    // Arrange: the override was swapped in where the project had no file at all
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("local.yml");
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("local.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();
    assert!(project_file.exists());

    // Act
    service
        .delete(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert!(!project_file.exists(), "nothing existed before swap-in");
    assert!(service.status(&project_dir).unwrap().is_empty());
}

#[test]
fn given_swapped_in_dotfile_dir_when_delete_then_original_restored_under_real_name() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_github = project_dir.join(".github");
    std::fs::create_dir_all(&project_github).unwrap();
    std::fs::write(project_github.join("ci.yml"), "original ci\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("dot.github")).unwrap();
    std::fs::write(swap_dir.join("dot.github/ci.yml"), "override ci\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_github))
        .unwrap();

    // Act
    service
        .delete(&project_dir, std::slice::from_ref(&project_github))
        .unwrap();

    // Assert
    assert_eq!(
        std::fs::read_to_string(project_github.join("ci.yml")).unwrap(),
        "original ci\n"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&swap_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        leftovers.is_empty(),
        "swap dir should be empty, got {:?}",
        leftovers
    );
}

#[test]
fn given_swapped_in_entry_when_plan_delete_then_modified_reflects_edits_since_swap_in() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let clean = project_dir.join("clean.yml");
    let edited = project_dir.join("edited.yml");
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("clean.yml"), "override\n").unwrap();
    std::fs::write(swap_dir.join("edited.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    service
        .swap_in(&project_dir, &[clean.clone(), edited.clone()])
        .unwrap();
    std::fs::write(&edited, "override plus local edit\n").unwrap();

    // Act
    let plan = service
        .plan_delete(&project_dir, &[clean.clone(), edited.clone()])
        .unwrap();

    // Assert: planning changes nothing, and only the edited entry would lose work
    assert_eq!(plan.len(), 2);
    assert!(
        plan[0].swapped_in() && !plan[0].modified,
        "clean.yml untouched"
    );
    assert!(
        plan[1].swapped_in() && plan[1].modified,
        "edited.yml has local edits"
    );
    assert!(
        edited.exists() && clean.exists(),
        "plan must not delete anything"
    );
}

#[test]
fn given_swapped_in_by_other_host_when_delete_then_fails_with_that_hostname() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");

    // Create sentinel from different host manually
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let sentinel = swap_dir.join("config.yml@@other-workstation@@rsenv_active");
    std::fs::write(&sentinel, "sentinel content").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.delete(&project_dir, &[project_file]);

    // Assert
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("other-workstation"),
        "error should mention the other host"
    );
}

#[test]
fn given_multiple_files_one_swapped_in_elsewhere_when_delete_then_no_deletions_occur() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let file1 = project_dir.join("config1.yml");
    let file2 = project_dir.join("config2.yml");

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config1.yml"), "override1\n").unwrap();
    // config2 is swapped in on another machine
    std::fs::write(
        swap_dir.join("config2.yml@@other-workstation@@rsenv_active"),
        "override2\n",
    )
    .unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - try to delete both
    let result = service.delete(&project_dir, &[file1.clone(), file2.clone()]);

    // Assert - should fail, AND file1's vault file should NOT be deleted
    assert!(result.is_err());
    assert!(
        swap_dir.join("config1.yml").exists(),
        "file1 vault should NOT be deleted due to all-or-nothing"
    );
}

#[test]
fn given_unmanaged_path_when_delete_then_refused_as_not_managed() {
    // Regression: deleting a path the vault knows nothing about used to report
    // "Deleted 1 files", so a typo looked like success.
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_file = project_dir.join("config.yml");
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.delete(&project_dir, &[project_file]);

    // Assert
    match result {
        Err(ApplicationError::DeleteRefused { problems }) => assert_eq!(
            problems,
            vec![DeleteProblem::NotManaged {
                path: PathBuf::from("config.yml"),
                list_cmd: "rsenv swap status",
            }]
        ),
        other => panic!("expected DeleteRefused, got {:?}", other),
    }
}

#[test]
fn given_two_typos_and_one_managed_path_when_delete_then_both_typos_reported_and_nothing_deleted() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.delete(
        &project_dir,
        &[
            project_dir.join("confg.yml"),
            project_dir.join("config.yml"),
            project_dir.join("config.yaml"),
        ],
    );

    // Assert
    let err = result.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("confg.yml") && msg.contains("config.yaml"),
        "{msg}"
    );
    assert!(
        swap_dir.join("config.yml").exists(),
        "valid entry must survive"
    );
}

#[test]
fn given_swapped_out_file_with_ciphertext_when_delete_then_ciphertext_removed() {
    // Without this, the next `sops decrypt` resurrects the deleted override.
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("dot.env"), "A=1\n").unwrap();
    std::fs::write(swap_dir.join("dot.env.a1b2c3d4.enc"), "cipher\n").unwrap();
    std::fs::write(swap_dir.join("dot.env.local.a1b2c3d4.enc"), "other\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    service
        .delete(&project_dir, &[project_dir.join(".env")])
        .unwrap();

    // Assert
    assert!(!swap_dir.join("dot.env").exists());
    assert!(!swap_dir.join("dot.env.a1b2c3d4.enc").exists());
    assert!(
        swap_dir.join("dot.env.local.a1b2c3d4.enc").exists(),
        "ciphertext of a different plaintext must survive"
    );
}

#[test]
fn given_only_ciphertext_in_vault_when_delete_then_counts_as_managed_and_removed() {
    // After `sops clean` the override exists only as ciphertext.
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("app.env.0badcafe.enc"), "cipher\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let deleted = service
        .delete(&project_dir, &[project_dir.join("app.env")])
        .unwrap();

    // Assert
    assert_eq!(deleted.len(), 1);
    assert!(!swap_dir.join("app.env.0badcafe.enc").exists());
}

#[test]
fn given_directory_in_vault_when_delete_then_removes_entire_directory() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let project_subdir = project_dir.join("config");

    // Create vault directory with contents
    let swap_dir = vault_path.join("swap");
    let vault_config = swap_dir.join("config");
    std::fs::create_dir_all(vault_config.join("nested")).unwrap();
    std::fs::write(vault_config.join("app.yml"), "app config").unwrap();
    std::fs::write(vault_config.join("nested/db.yml"), "db config").unwrap();

    // Also create backup directory
    let backup_dir = swap_dir.join("config.rsenv_original");
    std::fs::create_dir_all(&backup_dir).unwrap();
    std::fs::write(backup_dir.join("app.yml"), "original app").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let deleted = service
        .delete(&project_dir, std::slice::from_ref(&project_subdir))
        .unwrap();

    // Assert
    assert_eq!(deleted.len(), 1);
    assert!(!vault_config.exists(), "vault config dir should be deleted");
    assert!(!backup_dir.exists(), "backup dir should be deleted");
}

#[test]
fn given_dotfile_path_when_delete_then_removes_neutralized_vault_artifact() {
    // Regression: `swap delete .github/...` reported success but left the vault
    // entry behind, because delete() did not neutralize the path (.github →
    // dot.github) the way swap in/out/init do. Caller passes the PROJECT path.
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Caller-facing project path uses the real dot segment.
    let project_file = project_dir.join(".github/skills/tw-cucumber-to-http");

    // Vault stores it neutralized: .github → dot.github
    let swap_dir = vault_path.join("swap");
    let vault_file = swap_dir.join("dot.github/skills/tw-cucumber-to-http");
    std::fs::create_dir_all(vault_file.parent().unwrap()).unwrap();
    std::fs::write(&vault_file, "vault override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let deleted = service
        .delete(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(deleted.len(), 1);
    assert!(
        !vault_file.exists(),
        "neutralized vault entry should be deleted"
    );
}

// ============================================================
// move_path() tests (FileSystem trait)
// ============================================================

#[test]
fn given_file_when_move_path_then_moves_atomically() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let src = temp.path().join("source.txt");
    let dst = temp.path().join("dest.txt");
    std::fs::write(&src, "test content").unwrap();

    let fs = RealFileSystem;

    // Act
    fs.move_path(&src, &dst).unwrap();

    // Assert
    assert!(!src.exists(), "source should be removed");
    assert!(dst.exists(), "destination should exist");
    assert_eq!(
        std::fs::read_to_string(&dst).unwrap(),
        "test content",
        "content should be preserved"
    );
}

#[test]
fn given_directory_when_move_path_then_moves_entire_tree() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let src = temp.path().join("srcdir");
    let dst = temp.path().join("dstdir");
    std::fs::create_dir_all(src.join("nested")).unwrap();
    std::fs::write(src.join("file.txt"), "root file").unwrap();
    std::fs::write(src.join("nested/inner.txt"), "nested file").unwrap();

    let fs = RealFileSystem;

    // Act
    fs.move_path(&src, &dst).unwrap();

    // Assert
    assert!(!src.exists(), "source dir should be removed");
    assert!(dst.exists(), "destination dir should exist");
    assert_eq!(
        std::fs::read_to_string(dst.join("file.txt")).unwrap(),
        "root file"
    );
    assert_eq!(
        std::fs::read_to_string(dst.join("nested/inner.txt")).unwrap(),
        "nested file"
    );
}

use rsenv::infrastructure::traits::FileSystem;

// ============================================================
// Hostname with dots tests (FQDN support)
// ============================================================

#[test]
fn given_sentinel_with_dotted_hostname_when_status_then_parses_correctly() {
    // Arrange - simulates hostname like "MacBookAir.fritz.box"
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let dotted_hostname = "MacBookAir.fritz.box";

    // Create sentinel with NEW @@ format: {base_name}@@{hostname}@@rsenv_active
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();

    // A swapped-in directory: its vault copy and the lock beside it
    std::fs::create_dir_all(swap_dir.join("thoughts")).unwrap();
    std::fs::write(swap_dir.join("thoughts/test.txt"), "content").unwrap();
    let sentinel = swap_dir.join(format!("thoughts@@{}@@rsenv_active", dotted_hostname));
    std::fs::write(
        &sentinel,
        rsenv::application::swap_lock::SwapLock::new("a".repeat(64)).render(),
    )
    .unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let status = service.status(&project_dir).unwrap();

    // Assert - should find exactly one swapped item with correct base_name
    assert_eq!(status.len(), 1, "should find exactly one swap entry");

    let entry = &status[0];
    assert_eq!(
        entry.project_path,
        project_dir.join("thoughts"),
        "base_name should be 'thoughts', not 'thoughts.MacBookAir.fritz'"
    );

    // Verify the state contains the full hostname
    match &entry.state {
        SwapState::In { hostname } => {
            assert_eq!(
                hostname, dotted_hostname,
                "hostname should be full FQDN '{}'",
                dotted_hostname
            );
        }
        other => panic!("expected SwapState::In, got {:?}", other),
    }
}

#[test]
fn given_dotted_hostname_when_swap_in_then_creates_correct_sentinel() {
    // This test verifies that swap_in creates sentinels with @@ delimiters
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create vault file to swap in
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let project_file = project_dir.join("config.yml");
    service.swap_in(&project_dir, &[project_file]).unwrap();

    // Assert - sentinel should use @@ format
    let hostname = get_hostname();
    let expected_sentinel = swap_dir.join(format!("config.yml@@{}@@rsenv_active", hostname));

    assert!(
        expected_sentinel.exists(),
        "sentinel should exist at {:?}",
        expected_sentinel
    );

    // Old format should NOT exist
    let old_format_sentinel = swap_dir.join(format!("config.yml.{}.rsenv_active", hostname));
    assert!(
        !old_format_sentinel.exists(),
        "old format sentinel should NOT exist at {:?}",
        old_format_sentinel
    );
}

// ============================================================
// status_all_vaults() tests
// ============================================================

#[test]
fn given_no_vaults_when_status_all_vaults_then_returns_empty() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().to_path_buf();

    let settings = Arc::new(test_settings(base_dir));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let statuses = service.status_all_vaults(&vaults_dir).unwrap();

    // Assert
    assert!(
        statuses.is_empty(),
        "should return empty when no vaults exist"
    );
}

#[test]
fn given_vault_with_no_active_swaps_when_status_all_vaults_then_returns_empty() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_base = settings.vaults_dir();

    // Create vault file (but don't swap in - state is Out)
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();

    // Project has original file
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let statuses = service.status_all_vaults(&vault_base).unwrap();

    // Assert - no active swaps (state is Out), so empty result
    assert!(
        statuses.is_empty(),
        "should return empty when no files are swapped in"
    );
}

#[test]
fn given_vault_with_active_swap_when_status_all_vaults_then_returns_that_vault() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_base = settings.vaults_dir();

    let project_file = project_dir.join("config.yml");
    std::fs::write(&project_file, "original\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in to create active swap
    service.swap_in(&project_dir, &[project_file]).unwrap();

    // Act
    let statuses = service.status_all_vaults(&vault_base).unwrap();

    // Assert
    assert_eq!(
        statuses.len(),
        1,
        "should return one vault with active swap"
    );
    assert_eq!(statuses[0].active_swaps.len(), 1);
    assert!(matches!(
        statuses[0].active_swaps[0].state,
        SwapState::In { .. }
    ));
}

#[test]
fn given_multiple_vaults_when_status_all_vaults_then_returns_only_those_with_swaps() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().to_path_buf();

    let settings = Arc::new(test_settings(base_dir));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = VaultService::new(fs.clone(), settings.clone());

    // Create project 1 with active swap
    let project1 = temp.path().join("project1");
    std::fs::create_dir_all(&project1).unwrap();
    let vault1 = vault_service.init(&project1, false).unwrap();
    std::fs::write(project1.join("config.yml"), "original1\n").unwrap();
    let swap_dir1 = vault1.path.join("swap");
    std::fs::create_dir_all(&swap_dir1).unwrap();
    std::fs::write(swap_dir1.join("config.yml"), "override1\n").unwrap();

    // Create project 2 with NO active swap (file in vault but not swapped in)
    let project2 = temp.path().join("project2");
    std::fs::create_dir_all(&project2).unwrap();
    let vault2 = vault_service.init(&project2, false).unwrap();
    std::fs::write(project2.join("other.yml"), "original2\n").unwrap();
    let swap_dir2 = vault2.path.join("swap");
    std::fs::create_dir_all(&swap_dir2).unwrap();
    std::fs::write(swap_dir2.join("other.yml"), "override2\n").unwrap();

    let vault_service = Arc::new(vault_service);
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in only project1's file
    service
        .swap_in(&project1, &[project1.join("config.yml")])
        .unwrap();

    // Act
    let statuses = service.status_all_vaults(&vaults_dir).unwrap();

    // Assert - only project1 should be reported (it has active swap)
    assert_eq!(
        statuses.len(),
        1,
        "should return only vaults with active swaps"
    );
    assert!(
        statuses[0]
            .vault_path
            .to_string_lossy()
            .contains("project1"),
        "should be project1's vault"
    );
}

#[test]
fn given_vault_without_valid_dot_envrc_when_status_all_vaults_then_skips_gracefully() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().to_path_buf();

    let settings = Arc::new(test_settings(base_dir));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    // Create a directory that looks like a vault but has invalid dot.envrc
    let fake_vault = vaults_dir.join("fake-vault-abc123");
    std::fs::create_dir_all(&fake_vault).unwrap();
    std::fs::write(fake_vault.join("dot.envrc"), "# not valid rsenv metadata\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - should not panic or error
    let result = service.status_all_vaults(&vaults_dir);

    // Assert - should succeed and return empty (invalid vault skipped)
    assert!(result.is_ok(), "should not error on invalid vault");
    assert!(
        result.unwrap().is_empty(),
        "should skip invalid vaults gracefully"
    );
}

// ============================================================
// swap_out_vault() tests
// ============================================================

#[test]
fn given_no_swapped_files_when_swap_out_vault_then_returns_empty() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create vault swap file but don't swap in (state is Out)
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.swap_out_vault(&project_dir).unwrap();

    // Assert
    assert!(
        result.is_empty(),
        "should return empty when no files swapped in"
    );
}

#[test]
fn given_swapped_files_when_swap_out_vault_then_swaps_all_out() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create two files in vault swap dir
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override1\n").unwrap();
    std::fs::write(swap_dir.join("settings.yml"), "override2\n").unwrap();

    // Create originals in project
    std::fs::write(project_dir.join("config.yml"), "original1\n").unwrap();
    std::fs::write(project_dir.join("settings.yml"), "original2\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap both in
    service
        .swap_in(
            &project_dir,
            &[
                project_dir.join("config.yml"),
                project_dir.join("settings.yml"),
            ],
        )
        .unwrap();

    // Act - swap out ALL via vault-out
    let result = service.swap_out_vault(&project_dir).unwrap();

    // Assert
    assert_eq!(result.len(), 2, "should swap out both files");

    // Verify files are back to original
    let config_content = std::fs::read_to_string(project_dir.join("config.yml")).unwrap();
    let settings_content = std::fs::read_to_string(project_dir.join("settings.yml")).unwrap();
    assert_eq!(config_content, "original1\n");
    assert_eq!(settings_content, "original2\n");
}

#[test]
fn given_dotfile_swapped_in_when_swap_out_vault_then_restores_correctly() {
    // Regression test: status_impl must use restore_path() when building project_path
    // from neutralized vault paths. Without this, swap_out_vault would try to move
    // project/dot.claude instead of project/.claude
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create .claude/config.json in project (dotfile directory)
    let claude_dir = project_dir.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let project_file = claude_dir.join("config.json");
    std::fs::write(&project_file, "original\n").unwrap();

    // Create override at NEUTRALIZED path in vault (dot.claude)
    let swap_dir = vault_path.join("swap");
    let vault_claude_dir = swap_dir.join("dot.claude");
    std::fs::create_dir_all(&vault_claude_dir).unwrap();
    std::fs::write(vault_claude_dir.join("config.json"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in via explicit path
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Verify swap in worked
    let content = std::fs::read_to_string(&project_file).unwrap();
    assert!(content.contains("override"), "should have override content");

    // Act - swap out via vault-out (discovery path, not explicit)
    // This exercises status_impl -> swap_out with discovered paths
    let result = service.swap_out_vault(&project_dir).unwrap();

    // Assert
    assert_eq!(result.len(), 1, "should swap out one file");

    // The key assertion: project_path in result should be .claude, not dot.claude
    assert_eq!(
        result[0].project_path, project_file,
        "project_path should be .claude/config.json, not dot.claude/config.json"
    );

    // Verify file is back to original content
    let final_content = std::fs::read_to_string(&project_file).unwrap();
    assert_eq!(final_content, "original\n", "should restore original");
}

#[test]
fn given_no_vault_when_swap_out_vault_then_returns_empty() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path().join("no-vault-project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let settings = Arc::new(test_settings(temp.path().to_path_buf()));
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.swap_out_vault(&project_dir).unwrap();

    // Assert
    assert!(
        result.is_empty(),
        "should return empty for project without vault"
    );
}

// ============================================================
// swap_out_all_vaults() tests
// ============================================================

#[test]
fn given_no_vaults_when_swap_out_all_vaults_then_returns_empty() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().to_path_buf();

    let settings = Arc::new(test_settings(base_dir));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let results = service
        .swap_out_all_vaults(&vaults_dir)
        .unwrap()
        .swapped_out;

    // Assert
    assert!(results.is_empty(), "should return empty when no vaults");
}

#[test]
fn given_vault_with_swapped_files_when_swap_out_all_vaults_then_swaps_out() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_base = settings.vaults_dir();

    // Create and swap in a file
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("config.yml")])
        .unwrap();

    // Verify it's swapped in
    let status_before = service.status_all_vaults(&vault_base).unwrap();
    assert_eq!(status_before.len(), 1, "should have one vault with swap");

    // Act
    let results = service
        .swap_out_all_vaults(&vault_base)
        .unwrap()
        .swapped_out;

    // Assert
    assert_eq!(results.len(), 1, "should process one vault");
    assert_eq!(
        results[0].active_swaps.len(),
        1,
        "should have swapped out one file"
    );

    // Verify it's now clean
    let status_after = service.status_all_vaults(&vault_base).unwrap();
    assert!(
        status_after.is_empty(),
        "should be clean after swap_out_all_vaults"
    );
}

#[test]
fn given_multiple_vaults_when_swap_out_all_vaults_then_swaps_out_all() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().to_path_buf();

    let settings = Arc::new(test_settings(base_dir));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = VaultService::new(fs.clone(), settings.clone());

    // Create two projects with swapped files
    let project1 = temp.path().join("project1");
    std::fs::create_dir_all(&project1).unwrap();
    let vault1 = vault_service.init(&project1, false).unwrap();
    std::fs::write(project1.join("file1.yml"), "orig1\n").unwrap();
    let swap_dir1 = vault1.path.join("swap");
    std::fs::create_dir_all(&swap_dir1).unwrap();
    std::fs::write(swap_dir1.join("file1.yml"), "override1\n").unwrap();

    let project2 = temp.path().join("project2");
    std::fs::create_dir_all(&project2).unwrap();
    let vault2 = vault_service.init(&project2, false).unwrap();
    std::fs::write(project2.join("file2.yml"), "orig2\n").unwrap();
    let swap_dir2 = vault2.path.join("swap");
    std::fs::create_dir_all(&swap_dir2).unwrap();
    std::fs::write(swap_dir2.join("file2.yml"), "override2\n").unwrap();

    let vault_service = Arc::new(vault_service);
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in both
    service
        .swap_in(&project1, &[project1.join("file1.yml")])
        .unwrap();
    service
        .swap_in(&project2, &[project2.join("file2.yml")])
        .unwrap();

    // Verify both swapped
    let status_before = service.status_all_vaults(&vaults_dir).unwrap();
    assert_eq!(status_before.len(), 2, "should have two vaults with swaps");

    // Act
    let results = service
        .swap_out_all_vaults(&vaults_dir)
        .unwrap()
        .swapped_out;

    // Assert
    assert_eq!(results.len(), 2, "should process both vaults");

    // Verify all clean
    let status_after = service.status_all_vaults(&vaults_dir).unwrap();
    assert!(status_after.is_empty(), "should be all clean after");
}

// ============================================================
// Stale sourceDir tests (vault metadata points to non-existent project)
// ============================================================

/// Helper to create a valid dot.envrc with custom sourceDir
fn create_dot_envrc_content(source_dir: &str, sentinel_id: &str, vault_path: &str) -> String {
    format!(
        r#"#------------------------------- rsenv start --------------------------------
# config.relative = true
# config.version = 2
# state.sentinel = '{sentinel_id}'
# state.timestamp = '2024-01-01T00:00:00.000000+00:00'
# state.sourceDir = '{source_dir}'
export RSENV_VAULT={vault_path}
#-------------------------------- rsenv vars --------------------------------
#-------------------------------- rsenv end ---------------------------------"#,
        sentinel_id = sentinel_id,
        source_dir = source_dir,
        vault_path = vault_path,
    )
}

#[test]
fn given_vault_with_stale_source_dir_when_status_all_vaults_then_still_detects_swaps() {
    // Arrange
    // This tests the bug: status_all_vaults should detect swapped-in files
    // even when state.sourceDir in dot.envrc points to non-existent path
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().to_path_buf();

    let settings = Arc::new(test_settings(base_dir));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    // Create a vault directory with swap files
    let vault_path = vaults_dir.join("test-vault-abc123");
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();

    // Create dot.envrc with sourceDir pointing to NON-EXISTENT path
    let non_existent_project = temp.path().join("this-project-does-not-exist");
    let dot_envrc_content = create_dot_envrc_content(
        &non_existent_project.to_string_lossy(),
        "test-vault-abc123",
        &vault_path.to_string_lossy(),
    );
    std::fs::write(vault_path.join("dot.envrc"), &dot_envrc_content).unwrap();

    // Create a swap file that is "swapped in" (has sentinel marker)
    let hostname = get_hostname();
    std::fs::write(
        swap_dir.join("config.yml.rsenv_original"),
        "original content\n",
    )
    .unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override content\n").unwrap();
    std::fs::write(
        swap_dir.join(format!("config.yml@@{}@@rsenv_active", hostname)),
        rsenv::application::swap_lock::SwapLock::new("a".repeat(64)).render(),
    )
    .unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let statuses = service.status_all_vaults(&vaults_dir).unwrap();

    // Assert - should detect the swap even though sourceDir doesn't exist
    assert_eq!(
        statuses.len(),
        1,
        "should detect vault with active swap despite stale sourceDir"
    );
    assert_eq!(
        statuses[0].active_swaps.len(),
        1,
        "should detect one active swap"
    );
    assert!(
        matches!(statuses[0].active_swaps[0].state, SwapState::In { .. }),
        "swap should be in 'In' state"
    );
}

#[test]
fn given_vault_with_stale_source_dir_when_swap_out_all_vaults_then_warns_and_skips() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let base_dir = temp.path().to_path_buf();

    let settings = Arc::new(test_settings(base_dir));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();

    let vault_path = vaults_dir.join("test-vault-abc123");
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();

    // Create dot.envrc with stale sourceDir
    let non_existent_project = temp.path().join("this-project-does-not-exist");
    let dot_envrc_content = create_dot_envrc_content(
        &non_existent_project.to_string_lossy(),
        "test-vault-abc123",
        &vault_path.to_string_lossy(),
    );
    std::fs::write(vault_path.join("dot.envrc"), &dot_envrc_content).unwrap();

    // Create "swapped in" file
    let hostname = get_hostname();
    std::fs::write(swap_dir.join("config.yml.rsenv_original"), "original\n").unwrap();
    std::fs::write(
        swap_dir.join(format!("config.yml@@{}@@rsenv_active", hostname)),
        "override\n",
    )
    .unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap_out_all_vaults should gracefully handle stale sourceDir
    let results = service
        .swap_out_all_vaults(&vaults_dir)
        .unwrap()
        .swapped_out;

    // Assert - should return empty (skipped because can't swap without valid project)
    // but should NOT error
    assert!(
        results.is_empty(),
        "should skip vaults with stale sourceDir (can't swap without valid project path)"
    );
}

// ============================================================
// Metadata validation tests
// ============================================================

#[test]
fn given_mismatched_source_dir_when_status_then_still_works() {
    // This tests that status() works even when vault metadata has wrong sourceDir
    // The warning is printed but operation succeeds
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create a swap file
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();

    // Manually corrupt the sourceDir in dot.envrc to simulate stale metadata
    let dot_envrc_path = vault_path.join("dot.envrc");
    let content = std::fs::read_to_string(&dot_envrc_path).unwrap();
    let corrupted = content.replace(
        &project_dir.to_string_lossy().to_string(),
        "/some/nonexistent/path",
    );
    std::fs::write(&dot_envrc_path, corrupted).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - status should still work despite mismatched metadata
    let status = service.status(&project_dir).unwrap();

    // Assert - should find the swap file
    assert_eq!(
        status.len(),
        1,
        "should still find swap file despite metadata mismatch"
    );
}

// ============================================================
// Dotfile path neutralization tests
// ============================================================

#[test]
fn given_dotfile_path_when_swap_init_then_creates_neutralized_vault_path() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create .github/copilot-instructions.md in project
    let github_dir = project_dir.join(".github");
    std::fs::create_dir_all(&github_dir).unwrap();
    let project_file = github_dir.join("copilot-instructions.md");
    std::fs::write(&project_file, "# Instructions\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let initialized = service
        .swap_init(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(initialized.len(), 1);

    // Vault should have dot.github/copilot-instructions.md (neutralized)
    let swap_dir = vault_path.join("swap");
    let neutralized_path = swap_dir.join("dot.github").join("copilot-instructions.md");
    assert!(
        neutralized_path.exists(),
        "vault should have neutralized path: {}",
        neutralized_path.display()
    );

    // Non-neutralized path should NOT exist
    let non_neutralized = swap_dir.join(".github").join("copilot-instructions.md");
    assert!(
        !non_neutralized.exists(),
        "non-neutralized path should NOT exist: {}",
        non_neutralized.display()
    );

    // Project file should be removed
    assert!(
        !project_file.exists(),
        "project file should be moved to vault"
    );
}

#[test]
fn given_nested_dotfile_path_when_swap_init_then_neutralizes_all_segments() {
    // Test: .hidden/.secret/config.yml → dot.hidden/dot.secret/config.yml
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create nested dotfile path
    let nested_dir = project_dir.join(".hidden").join(".secret");
    std::fs::create_dir_all(&nested_dir).unwrap();
    let project_file = nested_dir.join("config.yml");
    std::fs::write(&project_file, "secret: value\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    service
        .swap_init(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert - all dotfile segments should be neutralized
    let swap_dir = vault_path.join("swap");
    let neutralized_path = swap_dir
        .join("dot.hidden")
        .join("dot.secret")
        .join("config.yml");
    assert!(
        neutralized_path.exists(),
        "all dotfile segments should be neutralized: {}",
        neutralized_path.display()
    );
}

#[test]
fn given_dotfile_in_vault_when_swap_in_then_finds_neutralized_path() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    // Create original in project
    let github_dir = project_dir.join(".github");
    std::fs::create_dir_all(&github_dir).unwrap();
    let project_file = github_dir.join("config.md");
    std::fs::write(&project_file, "original\n").unwrap();

    // Create override at NEUTRALIZED path in vault
    let swap_dir = vault_path.join("swap");
    let vault_dotgithub = swap_dir.join("dot.github");
    std::fs::create_dir_all(&vault_dotgithub).unwrap();
    std::fs::write(vault_dotgithub.join("config.md"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let swapped = service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert
    assert_eq!(swapped.len(), 1);
    assert_eq!(
        swapped[0].state,
        SwapState::In {
            hostname: hostname.clone()
        }
    );

    // Project file should have override content
    let content = std::fs::read_to_string(&project_file).unwrap();
    assert!(content.contains("override"), "should have override content");

    // Sentinel should be at neutralized path
    let sentinel = vault_dotgithub.join(format!("config.md@@{}@@rsenv_active", hostname));
    assert!(
        sentinel.exists(),
        "sentinel should be at neutralized path: {}",
        sentinel.display()
    );
}

#[test]
fn given_dotfile_swapped_in_when_swap_out_then_restores_to_neutralized_path() {
    // Full round-trip test for dotfile paths
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create .github/config.md in project
    let github_dir = project_dir.join(".github");
    std::fs::create_dir_all(&github_dir).unwrap();
    let project_file = github_dir.join("config.md");
    std::fs::write(&project_file, "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Initialize (move to vault)
    service
        .swap_init(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Swap in
    service
        .swap_in(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Modify the file
    std::fs::write(&project_file, "modified\n").unwrap();

    // Act - swap out
    service
        .swap_out(&project_dir, std::slice::from_ref(&project_file))
        .unwrap();

    // Assert - vault file should be at neutralized path with modifications
    let swap_dir = vault_path.join("swap");
    let vault_file = swap_dir.join("dot.github").join("config.md");
    assert!(
        vault_file.exists(),
        "vault file should be at neutralized path: {}",
        vault_file.display()
    );

    let vault_content = std::fs::read_to_string(&vault_file).unwrap();
    assert!(
        vault_content.contains("modified"),
        "vault should capture modifications"
    );

    // Non-neutralized path should NOT exist
    let wrong_path = swap_dir.join(".github").join("config.md");
    assert!(
        !wrong_path.exists(),
        "non-neutralized path should NOT exist"
    );
}

// ============================================================
// Broken symlink tests
// ============================================================

#[test]
fn given_broken_symlink_in_vault_when_swap_in_then_succeeds() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create original in project
    let project_file = project_dir.join("link.md");
    std::fs::write(&project_file, "original\n").unwrap();

    // Create a BROKEN symlink in vault (target doesn't exist)
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let vault_link = swap_dir.join("link.md");

    #[cfg(unix)]
    std::os::unix::fs::symlink("../nonexistent-target.md", &vault_link).unwrap();

    // Verify the symlink is broken (target doesn't exist)
    assert!(
        vault_link.symlink_metadata().is_ok(),
        "symlink should exist"
    );
    assert!(
        !vault_link.exists(),
        "symlink target should NOT exist (broken)"
    );

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act - swap in should work with broken symlink
    let result = service.swap_in(&project_dir, std::slice::from_ref(&project_file));

    // Assert - should succeed
    assert!(
        result.is_ok(),
        "swap_in should work with broken symlink: {:?}",
        result.err()
    );
    let swapped = result.unwrap();
    assert_eq!(swapped.len(), 1);

    // Project should now have the symlink
    assert!(
        project_file.symlink_metadata().is_ok(),
        "project should have the symlink"
    );
}

#[test]
fn given_broken_symlink_when_swap_init_then_preserves_symlink() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create a broken symlink in project
    let project_link = project_dir.join("broken-link.md");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../nonexistent.md", &project_link).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let result = service.swap_init(&project_dir, std::slice::from_ref(&project_link));

    // Assert - should succeed and preserve symlink
    assert!(result.is_ok(), "swap_init should work with broken symlink");

    // Vault should have the symlink
    let swap_dir = vault_path.join("swap");
    let vault_link = swap_dir.join("broken-link.md");
    assert!(
        vault_link.symlink_metadata().is_ok(),
        "vault should have the symlink"
    );

    // Should still be a symlink
    assert!(
        vault_link
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "vault file should be a symlink"
    );
}

#[test]
fn given_broken_symlink_with_dotpath_when_full_roundtrip_then_works() {
    // Full test: .github/instructions.md (symlink) → dot.github/instructions.md
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create .github directory and a broken symlink inside
    let github_dir = project_dir.join(".github");
    std::fs::create_dir_all(&github_dir).unwrap();
    let project_link = github_dir.join("instructions.md");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../AGENTS.md", &project_link).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act 1: swap init
    let init_result = service.swap_init(&project_dir, std::slice::from_ref(&project_link));
    assert!(
        init_result.is_ok(),
        "swap_init failed: {:?}",
        init_result.err()
    );

    // Assert: vault has neutralized path with symlink
    let swap_dir = vault_path.join("swap");
    let vault_link = swap_dir.join("dot.github").join("instructions.md");
    assert!(
        vault_link.symlink_metadata().is_ok(),
        "vault should have symlink at neutralized path: {}",
        vault_link.display()
    );

    // Act 2: swap in
    let in_result = service.swap_in(&project_dir, std::slice::from_ref(&project_link));
    assert!(in_result.is_ok(), "swap_in failed: {:?}", in_result.err());

    // Assert: project has the symlink back
    assert!(
        project_link.symlink_metadata().is_ok(),
        "project should have symlink after swap_in"
    );

    // Act 3: swap out
    let out_result = service.swap_out(&project_dir, std::slice::from_ref(&project_link));
    assert!(
        out_result.is_ok(),
        "swap_out failed: {:?}",
        out_result.err()
    );

    // Assert: vault has symlink at neutralized path
    assert!(
        vault_link.symlink_metadata().is_ok(),
        "vault should have symlink at neutralized path after swap_out"
    );
}

// ============================================================
// status_quiet() tests — silent mode without metadata warnings
// ============================================================

#[test]
fn given_no_vault_when_status_quiet_then_returns_empty() {
    // Arrange: project dir with no vault (no .envrc symlink)
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path().join("unmanaged");
    std::fs::create_dir_all(&project_dir).unwrap();

    let base_dir = temp.path().to_path_buf();
    let settings = Arc::new(test_settings(base_dir));
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let status = service.status_quiet(&project_dir).unwrap();

    // Assert
    assert!(
        status.is_empty(),
        "unmanaged project should return empty status"
    );
}

#[test]
fn given_managed_project_when_status_quiet_then_returns_status_without_warnings() {
    // Arrange: managed project with a swap file in "out" state
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create vault swap file (not swapped in — state is Out)
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override content\n").unwrap();

    // Create project file
    std::fs::write(project_dir.join("config.yml"), "original content\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act — status_quiet should return status without calling validate_metadata
    let status = service.status_quiet(&project_dir).unwrap();

    // Assert: should find the swap file in "out" state
    assert_eq!(status.len(), 1, "should find one swappable file");
    assert!(
        matches!(status[0].state, SwapState::Out),
        "file should be in Out state"
    );
}

// ============================================================
// Silent mode exit code logic tests (project-level)
// These test the data conditions that drive CLI exit codes:
//   vault_service.get() = None  → exit 2 (unmanaged)
//   status_quiet() all Out/empty → exit 0 (clean)
//   status_quiet() any In        → exit 1 (dirty)
// ============================================================

#[test]
fn given_unmanaged_dir_when_silent_status_then_exit_2() {
    // Arrange: directory with no vault — simulates exit code 2
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path().join("no_vault");
    std::fs::create_dir_all(&project_dir).unwrap();

    let base_dir = temp.path().to_path_buf();
    let settings = Arc::new(test_settings(base_dir));
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));

    // Act: check vault existence (what CLI does before status_quiet)
    let vault = vault_service.get(&project_dir).unwrap();

    // Assert: no vault → CLI would exit 2
    assert!(vault.is_none(), "unmanaged dir should have no vault");
}

#[test]
fn given_managed_clean_when_silent_status_then_exit_0() {
    // Arrange: managed project, swap file in Out state → exit 0 (clean)
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Vault has swap file but NOT swapped in
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("app.conf"), "override\n").unwrap();
    std::fs::write(project_dir.join("app.conf"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let status = service.status_quiet(&project_dir).unwrap();

    // Assert: no SwapState::In → CLI would exit 0
    let has_active = status
        .iter()
        .any(|f| matches!(&f.state, SwapState::In { .. }));
    assert!(!has_active, "clean project should have no active swaps");
}

#[test]
fn given_managed_dirty_when_silent_status_then_exit_1() {
    // Arrange: managed project, swap in a file → exit 1 (dirty)
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    // Create swap file in vault
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("settings.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("settings.yml"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in to make it dirty
    service
        .swap_in(&project_dir, &[project_dir.join("settings.yml")])
        .unwrap();

    // Act
    let status = service.status_quiet(&project_dir).unwrap();

    // Assert: has SwapState::In → CLI would exit 1
    let has_active = status
        .iter()
        .any(|f| matches!(&f.state, SwapState::In { .. }));
    assert!(has_active, "dirty project should have active swaps");
}

// ============================================================
// Global silent mode regression tests (--global --silent)
// These verify backward compatibility: exit 0 (no active swaps)
// and exit 1 (has active swaps) are preserved unchanged.
// ============================================================

#[test]
fn given_global_silent_no_swaps_when_status_then_exit_0() {
    // Arrange: managed project with swap file in Out state
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_base = settings.vaults_dir();

    // Vault has swap file but NOT swapped in
    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("app.conf"), "override\n").unwrap();
    std::fs::write(project_dir.join("app.conf"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act: same call as --global --silent CLI path
    let statuses = service.status_all_vaults(&vault_base).unwrap();
    let has_active = !statuses.is_empty();

    // Assert: no active swaps → CLI would exit 0
    assert!(
        !has_active,
        "clean global state should have no active swaps (exit 0)"
    );
}

#[test]
fn given_global_silent_active_swaps_when_status_then_exit_1() {
    // Arrange: managed project with a file swapped in
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_base = settings.vaults_dir();

    let project_file = project_dir.join("docker-compose.yml");
    std::fs::write(&project_file, "original\n").unwrap();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("docker-compose.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Swap in to create active state
    service.swap_in(&project_dir, &[project_file]).unwrap();

    // Act: same call as --global --silent CLI path
    let statuses = service.status_all_vaults(&vault_base).unwrap();
    let has_active = !statuses.is_empty();

    // Assert: has active swaps → CLI would exit 1
    assert!(
        has_active,
        "dirty global state should have active swaps (exit 1)"
    );
}

// ============================================================
// swap diff - neutralization inside swapped directories
//
// The vault stores dotfiles neutralized (.gitignore -> dot.gitignore) at EVERY path
// component, recursively inside a swapped directory. The sentinel is a verbatim copy of
// that neutralized tree, while the project holds the restored names. Every test in this
// group fails against an implementation that compares names verbatim.
// ============================================================

#[test]
fn given_swapped_in_dir_with_neutralized_dotfile_when_diff_then_reports_clean() {
    // Arrange: vault override directory holding a NEUTRALIZED dotfile
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/dot.gitignore"), "target\n").unwrap();
    std::fs::write(swap_dir.join("appdir/regular.txt"), "plain\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Sanity: project side is restored, sentinel side stays neutralized
    assert!(project_dir.join("appdir/.gitignore").exists());

    // Act: nothing has been edited since swap-in
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: a verbatim comparison would report Deleted(dot.gitignore) + Added(.gitignore)
    assert_eq!(diffs.len(), 1);
    assert!(
        diffs[0].changes.is_empty(),
        "expected clean, got {:?}",
        diffs[0].changes
    );
}

#[test]
fn given_swapped_in_dir_with_modified_dotfile_when_diff_then_reports_modified_with_restored_name() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/dot.gitignore"), "target\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act: edit the restored dotfile in the project
    std::fs::write(project_dir.join("appdir/.gitignore"), "target\nbuild\n").unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: reported under the PROJECT-side name, not the vault-side one
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].changes.len(), 1);
    assert_eq!(diffs[0].changes[0].kind, SwapChangeKind::Modified);
    assert_eq!(
        diffs[0].changes[0].relative_path,
        PathBuf::from(".gitignore"),
        "must report the project name, not dot.gitignore"
    );
}

#[test]
fn given_nested_dot_directories_when_diff_then_all_components_restored() {
    // Arrange: dotfile neutralization applies to EVERY component, not just the basename
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir/dot.config/dot.local")).unwrap();
    std::fs::write(
        swap_dir.join("appdir/dot.config/dot.local/settings.json"),
        "{}\n",
    )
    .unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();
    assert!(project_dir
        .join("appdir/.config/.local/settings.json")
        .exists());

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: catches an implementation that only restores the basename
    assert_eq!(diffs.len(), 1);
    assert!(
        diffs[0].changes.is_empty(),
        "expected clean, got {:?}",
        diffs[0].changes
    );
}

#[test]
fn given_dot_directory_root_when_diff_then_maps_sentinel_root() {
    // Arrange: the swapped ROOT is itself a dotfile, so the sentinel root is
    // `dot.claude@@<host>@@rsenv_active`
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("dot.claude")).unwrap();
    std::fs::write(swap_dir.join("dot.claude/settings.json"), "{}\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join(".claude")])
        .unwrap();
    assert!(project_dir.join(".claude/settings.json").exists());

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: catches stripping the @@ suffix without also restoring the name
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].project_path, project_dir.join(".claude"));
    assert!(
        diffs[0].changes.is_empty(),
        "expected clean, got {:?}",
        diffs[0].changes
    );
}

#[test]
fn given_deleted_dotfile_in_swapped_dir_when_diff_then_reports_deleted_with_restored_name() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/dot.gitignore"), "target\n").unwrap();
    std::fs::write(swap_dir.join("appdir/keep.txt"), "keep\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act: delete the restored dotfile from the project
    std::fs::remove_file(project_dir.join("appdir/.gitignore")).unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].changes.len(), 1);
    assert_eq!(diffs[0].changes[0].kind, SwapChangeKind::Deleted);
    assert_eq!(
        diffs[0].changes[0].relative_path,
        PathBuf::from(".gitignore")
    );
}

#[test]
fn given_added_file_in_swapped_dir_when_diff_then_reports_added() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/existing.txt"), "old\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act: write a new file into the swapped directory
    std::fs::write(project_dir.join("appdir/notes.md"), "new\n").unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].changes.len(), 1);
    assert_eq!(diffs[0].changes[0].kind, SwapChangeKind::Added);
    assert_eq!(diffs[0].changes[0].relative_path, PathBuf::from("notes.md"));
}

// ============================================================
// swap diff - path filtering
//
// A path argument follows git pathspec semantics: it selects everything at or below it.
// It may name a swap unit, a path INSIDE one, or an ancestor of one.
// ============================================================

#[test]
fn given_changed_path_inside_swapped_dir_when_diff_then_reports_only_that_file() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("thoughts")).unwrap();
    std::fs::write(swap_dir.join("thoughts/concepts.md"), "one\n").unwrap();
    std::fs::write(swap_dir.join("thoughts/other.md"), "two\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("thoughts")])
        .unwrap();

    // Both files change, but only one is asked for
    std::fs::write(project_dir.join("thoughts/concepts.md"), "one edited\n").unwrap();
    std::fs::write(project_dir.join("thoughts/other.md"), "two edited\n").unwrap();

    // Act: filter by a path INSIDE the swapped directory
    let diffs = service
        .diff(&project_dir, &[project_dir.join("thoughts/concepts.md")])
        .unwrap();

    // Assert: the containing entry is found, narrowed to the requested file
    assert_eq!(diffs.len(), 1, "got {:?}", diffs);
    assert_eq!(diffs[0].project_path, project_dir.join("thoughts"));
    assert_eq!(diffs[0].changes.len(), 1, "got {:?}", diffs[0].changes);
    assert_eq!(
        diffs[0].changes[0].relative_path,
        PathBuf::from("concepts.md")
    );
}

#[test]
fn given_unchanged_path_inside_swapped_dir_when_diff_then_reports_entry_with_no_changes() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("thoughts")).unwrap();
    std::fs::write(swap_dir.join("thoughts/concepts.md"), "one\n").unwrap();
    std::fs::write(swap_dir.join("thoughts/other.md"), "two\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("thoughts")])
        .unwrap();

    // A different file changed; the requested one did not
    std::fs::write(project_dir.join("thoughts/other.md"), "two edited\n").unwrap();

    // Act
    let diffs = service
        .diff(&project_dir, &[project_dir.join("thoughts/concepts.md")])
        .unwrap();

    // Assert: the entry IS reported (so the CLI can say "no changes" rather than
    // wrongly claiming nothing is swapped in), with the unrelated change filtered out
    assert_eq!(diffs.len(), 1, "got {:?}", diffs);
    assert!(
        diffs[0].changes.is_empty(),
        "expected clean, got {:?}",
        diffs[0].changes
    );
}

#[test]
fn given_subdirectory_of_swapped_dir_when_diff_then_reports_changes_below_it() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("thoughts/research")).unwrap();
    std::fs::write(swap_dir.join("thoughts/research/a.md"), "a\n").unwrap();
    std::fs::write(swap_dir.join("thoughts/top.md"), "top\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("thoughts")])
        .unwrap();

    std::fs::write(project_dir.join("thoughts/research/a.md"), "a edited\n").unwrap();
    std::fs::write(project_dir.join("thoughts/top.md"), "top edited\n").unwrap();

    // Act: filter by a SUBDIRECTORY of the swapped entry
    let diffs = service
        .diff(&project_dir, &[project_dir.join("thoughts/research")])
        .unwrap();

    // Assert: only changes at or below that subdirectory
    assert_eq!(diffs.len(), 1, "got {:?}", diffs);
    assert_eq!(diffs[0].changes.len(), 1, "got {:?}", diffs[0].changes);
    assert_eq!(
        diffs[0].changes[0].relative_path,
        PathBuf::from("research/a.md")
    );
}

#[test]
fn given_path_not_under_any_swapped_entry_when_diff_then_empty() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("thoughts")).unwrap();
    std::fs::write(swap_dir.join("thoughts/concepts.md"), "one\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("thoughts")])
        .unwrap();
    std::fs::create_dir_all(project_dir.join("src")).unwrap();
    std::fs::write(project_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    // Act
    let diffs = service
        .diff(&project_dir, &[project_dir.join("src/main.rs")])
        .unwrap();

    // Assert
    assert!(diffs.is_empty(), "got {:?}", diffs);
}

#[test]
fn given_project_dir_as_filter_when_diff_then_reports_all_entries() {
    // Arrange: an ancestor of every swap unit selects them all, like `git diff .`
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("thoughts")).unwrap();
    std::fs::write(swap_dir.join("thoughts/concepts.md"), "one\n").unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(
            &project_dir,
            &[project_dir.join("thoughts"), project_dir.join("config.yml")],
        )
        .unwrap();

    // Act
    let diffs = service
        .diff(&project_dir, std::slice::from_ref(&project_dir))
        .unwrap();

    // Assert
    assert_eq!(diffs.len(), 2, "got {:?}", diffs);
}

// ============================================================
// swap diff - the non-injectivity trap
//
// neutralize_name is NOT injective: both ".foo" and a literal "dot.foo" map to "dot.foo".
// These tests pin the rule that only the vault->project direction (restore_path) is used.
// ============================================================

#[test]
fn given_new_literal_dot_file_alongside_restored_dotfile_when_diff_then_distinguishes_them() {
    // Arrange: sentinel holds `dot.env`, which swap-in restores to `.env`
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/dot.env"), "A=1\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();
    assert!(project_dir.join("appdir/.env").exists());

    // Act: create a NEW file literally named `dot.env` beside the restored `.env`
    std::fs::write(project_dir.join("appdir/dot.env"), "literal\n").unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: an implementation that neutralizes the PROJECT side collides both onto
    // `dot.env` and reports the opposite of this.
    assert_eq!(diffs.len(), 1);
    assert_eq!(
        diffs[0].changes.len(),
        1,
        "only the literal dot.env is new, got {:?}",
        diffs[0].changes
    );
    assert_eq!(diffs[0].changes[0].kind, SwapChangeKind::Added);
    assert_eq!(diffs[0].changes[0].relative_path, PathBuf::from("dot.env"));
}

// ============================================================
// swap diff - input set and host filtering
// ============================================================

#[test]
fn given_sentinel_from_other_host_when_diff_then_skipped() {
    // Arrange: a sentinel written by a different machine describes that machine's
    // baseline - diffing it against our project is meaningless.
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();
    std::fs::write(
        swap_dir.join("config.yml@@otherhost@@rsenv_active"),
        rsenv::application::swap_lock::SwapLock::new("a".repeat(64)).render(),
    )
    .unwrap();
    std::fs::write(project_dir.join("config.yml"), "override\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert
    assert!(
        diffs.is_empty(),
        "foreign-host sentinel must not be diffed, got {:?}",
        diffs
    );
}

#[test]
fn given_file_named_like_lock_inside_swapped_out_dir_when_swap_in_then_refuses_naming_it() {
    // Arrange: a swapped-out entry's content cannot be told apart from swap state, so a
    // lock-named file that holds no lock is refused rather than guessed about.
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let hostname = get_hostname();

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(
        swap_dir.join(format!("appdir/x@@{}@@rsenv_active", hostname)),
        "decoy\n",
    )
    .unwrap();
    let service = swap_service(settings);

    // Act
    let err = service
        .swap_in(&project_dir, &[PathBuf::from("appdir")])
        .unwrap_err();

    // Assert
    assert!(err.to_string().contains("x@@"), "{err}");
    assert!(!project_dir.join("appdir").exists(), "nothing swapped in");
}

#[test]
fn given_lock_with_merge_conflict_when_sync_then_refuses_naming_it() {
    // Arrange: two hosts committed the lock; `git pull` left conflict markers in it.
    // Skipping it would let `vault commit` run without syncing the project's edits.
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(project_dir.join("thoughts/a.md"), "unsynced edit\n").unwrap();
    std::fs::write(
        lock_path(&vault_path, "thoughts"),
        "<<<<<<< HEAD\nversion = 1\n=======\nversion = 1\n>>>>>>> origin/main\n",
    )
    .unwrap();

    // Act
    let err = service.sync(&project_dir, &[], false).unwrap_err();

    // Assert
    assert!(err.to_string().contains("rsenv_active"), "{err}");
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/thoughts/a.md")).unwrap(),
        "a\n"
    );
}

#[test]
fn given_entry_swapped_in_by_older_rsenv_when_sync_then_refuses_naming_it() {
    // Arrange: rsenv 7 MOVED the override out of the vault and kept a content copy as
    // the sentinel. Treating that as "not swapped in" would let `vault commit` record the
    // override as deleted.
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(lock_path(&vault_path, "config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "override\n").unwrap();
    let service = swap_service(settings);

    // Act
    let err = service.sync(&project_dir, &[], false).unwrap_err();

    // Assert
    assert!(err.to_string().contains("config.yml@@"), "{err}");
}

#[test]
fn given_no_swapped_in_files_when_diff_then_empty() {
    // Arrange: vault override exists but was never swapped in
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: a swapped-OUT file has no baseline to diff against
    assert!(diffs.is_empty(), "got {:?}", diffs);
}

// ============================================================
// swap diff - symlinks, type changes, binary content
// ============================================================

#[test]
fn given_broken_relative_symlink_in_swapped_dir_when_diff_then_reports_clean() {
    // Arrange: vault trees routinely carry relative symlinks that only resolve at the
    // project location, so the sentinel copy is dangling where it sits.
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::os::unix::fs::symlink("../../nowhere", swap_dir.join("appdir/link")).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: catches fs.exists() (false for dangling links) and read_to_string on a symlink
    assert_eq!(diffs.len(), 1);
    assert!(
        diffs[0].changes.is_empty(),
        "expected clean, got {:?}",
        diffs[0].changes
    );
}

#[test]
fn given_symlink_target_changed_when_diff_then_reports_modified() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::os::unix::fs::symlink("original-target", swap_dir.join("appdir/link")).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act: repoint the symlink in the project
    std::fs::remove_file(project_dir.join("appdir/link")).unwrap();
    std::os::unix::fs::symlink("new-target", project_dir.join("appdir/link")).unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].changes.len(), 1);
    assert_eq!(diffs[0].changes[0].kind, SwapChangeKind::Modified);
    assert_eq!(diffs[0].changes[0].relative_path, PathBuf::from("link"));
}

#[test]
fn given_file_replaced_by_directory_when_diff_then_reports_type_changed() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/thing"), "i am a file\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act: replace the file with a directory of the same name
    std::fs::remove_file(project_dir.join("appdir/thing")).unwrap();
    std::fs::create_dir(project_dir.join("appdir/thing")).unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert
    assert_eq!(diffs.len(), 1);
    let thing = diffs[0]
        .changes
        .iter()
        .find(|c| c.relative_path == Path::new("thing"))
        .expect("expected a change for `thing`");
    assert_eq!(thing.kind, SwapChangeKind::TypeChanged);
}

#[test]
fn given_binary_file_changed_when_diff_then_reports_modified() {
    // Arrange: real swapped trees carry media and git object files
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/blob.bin"), [0xFFu8, 0xFE, 0x00, 0x01]).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act: change the binary content
    std::fs::write(project_dir.join("appdir/blob.bin"), [0x00u8, 0x01, 0x02]).unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: a read_to_string comparator errors on this content instead
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].changes.len(), 1);
    assert_eq!(diffs[0].changes[0].kind, SwapChangeKind::Modified);
    assert!(
        diffs[0].changes[0].is_binary,
        "non-UTF-8 content must be flagged binary so --patch skips rendering"
    );
}

#[test]
fn given_unchanged_binary_file_when_diff_then_reports_clean() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(swap_dir.join("appdir")).unwrap();
    std::fs::write(swap_dir.join("appdir/blob.bin"), [0xFFu8, 0xFE, 0x00, 0x01]).unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("appdir")])
        .unwrap();

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert
    assert_eq!(diffs.len(), 1);
    assert!(
        diffs[0].changes.is_empty(),
        "expected clean, got {:?}",
        diffs[0].changes
    );
}

#[test]
fn given_swapped_in_flat_file_when_modified_then_diff_reports_modified() {
    // Arrange: the single-file case, where the swapped unit is not a directory
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);

    let swap_dir = vault_path.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    std::fs::write(swap_dir.join("config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    service
        .swap_in(&project_dir, &[project_dir.join("config.yml")])
        .unwrap();

    // Act
    std::fs::write(project_dir.join("config.yml"), "override\nedited\n").unwrap();
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: for a flat file the change is the unit itself
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].changes.len(), 1);
    assert_eq!(diffs[0].changes[0].kind, SwapChangeKind::Modified);
}

// ============================================================
// Paths given by their vault (neutralized) name
// ============================================================

/// Vault holds `swap/dot.myconf/settings.json`, the project the original `.myconf/`.
fn setup_dot_dir_override(temp: &TempDir) -> (PathBuf, PathBuf, SwapService) {
    let (project_dir, vault_path, settings) = setup_project(temp);
    let vault_dir = vault_path.join("swap/dot.myconf");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("settings.json"), "override\n").unwrap();
    std::fs::create_dir_all(project_dir.join(".myconf")).unwrap();
    std::fs::write(project_dir.join(".myconf/settings.json"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    (project_dir, vault_path, service)
}

#[test]
fn given_dir_swapped_in_by_vault_name_when_swap_out_by_vault_name_then_restored_without_orphan() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_dot_dir_override(&temp);
    service
        .swap_in(&project_dir, &[PathBuf::from("dot.myconf")])
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(project_dir.join(".myconf/settings.json")).unwrap(),
        "override\n",
        "the variant must land under the project-side name"
    );
    std::fs::write(project_dir.join(".myconf/settings.json"), "edited\n").unwrap();

    // Act
    service
        .swap_out(&project_dir, &[PathBuf::from("dot.myconf")])
        .unwrap();

    // Assert
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/dot.myconf/settings.json")).unwrap(),
        "edited\n",
        "edits must reach the vault"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir.join(".myconf/settings.json")).unwrap(),
        "original\n",
        "the original must be restored"
    );
    assert!(
        !project_dir.join("dot.myconf").exists(),
        "no orphan dot.myconf"
    );
    let status = service.status(&project_dir).unwrap();
    assert!(
        status.iter().all(|f| f.state == SwapState::Out),
        "nothing may stay swapped in: {:?}",
        status
    );
}

#[test]
fn given_dir_swapped_in_by_vault_name_when_swap_out_by_project_name_then_restored_without_orphan() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_dot_dir_override(&temp);
    service
        .swap_in(&project_dir, &[PathBuf::from("dot.myconf")])
        .unwrap();
    std::fs::write(project_dir.join(".myconf/settings.json"), "edited\n").unwrap();

    // Act
    service
        .swap_out(&project_dir, &[PathBuf::from(".myconf")])
        .unwrap();

    // Assert
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/dot.myconf/settings.json")).unwrap(),
        "edited\n"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir.join(".myconf/settings.json")).unwrap(),
        "original\n"
    );
    assert!(
        !project_dir.join("dot.myconf").exists(),
        "no orphan dot.myconf"
    );
}

#[test]
fn given_file_swapped_in_by_vault_name_when_status_then_reports_project_side_path() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(vault_path.join("swap/dot.gitignore"), "override\n").unwrap();
    std::fs::write(project_dir.join(".gitignore"), "original\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    service
        .swap_in(&project_dir, &[PathBuf::from("dot.gitignore")])
        .unwrap();
    let status = service.status(&project_dir).unwrap();

    // Assert
    assert_eq!(
        std::fs::read_to_string(project_dir.join(".gitignore")).unwrap(),
        "override\n",
        "the variant must land under the project-side name"
    );
    assert!(
        !project_dir.join("dot.gitignore").exists(),
        "no file under the vault name"
    );
    let entry = status
        .iter()
        .find(|f| matches!(f.state, SwapState::In { .. }))
        .expect("one entry swapped in");
    assert_eq!(entry.project_path, project_dir.join(".gitignore"));
}

// ============================================================
// Dot-name collisions: `.foo` next to a literal `dot.foo`
// ============================================================

#[test]
fn given_dir_with_dot_name_collision_when_swap_init_then_refuses_and_keeps_both() {
    // Arrange: neutralizing `.foo` would rename it onto the existing `dot.foo`
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let app = project_dir.join("appdir");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join(".foo"), "dotfile\n").unwrap();
    std::fs::write(app.join("dot.foo"), "literal\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);

    // Act
    let err = service
        .swap_init(&project_dir, &[PathBuf::from("appdir")])
        .unwrap_err();

    // Assert
    let msg = err.to_string();
    assert!(msg.contains(".foo"), "error must name the dot-file: {msg}");
    assert!(
        msg.contains("dot.foo"),
        "error must name the literal: {msg}"
    );
    assert_eq!(
        std::fs::read_to_string(app.join(".foo")).unwrap(),
        "dotfile\n"
    );
    assert_eq!(
        std::fs::read_to_string(app.join("dot.foo")).unwrap(),
        "literal\n"
    );
    assert!(
        !vault_path.join("swap/appdir").exists(),
        "nothing may be moved into the vault"
    );
}

#[test]
fn given_swapped_in_dir_that_gained_a_collision_when_swap_out_then_refuses_and_keeps_both() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_app = vault_path.join("swap/appdir");
    std::fs::create_dir_all(&vault_app).unwrap();
    std::fs::write(vault_app.join("dot.foo"), "dotfile\n").unwrap();

    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let service = SwapService::new(fs, vault_service, settings);
    service
        .swap_in(&project_dir, &[PathBuf::from("appdir")])
        .unwrap();
    let app = project_dir.join("appdir");
    std::fs::write(app.join("dot.foo"), "literal\n").unwrap();

    // Act
    let err = service
        .swap_out(&project_dir, &[PathBuf::from("appdir")])
        .unwrap_err();

    // Assert
    let msg = err.to_string();
    assert!(msg.contains("dot.foo"), "error must name the pair: {msg}");
    assert_eq!(
        std::fs::read_to_string(app.join(".foo")).unwrap(),
        "dotfile\n"
    );
    assert_eq!(
        std::fs::read_to_string(app.join("dot.foo")).unwrap(),
        "literal\n"
    );
}

// ============================================================
// Copy-on-swap: the vault copy stays canonical while swapped in
// ============================================================

fn swap_service(settings: Arc<Settings>) -> SwapService {
    let fs = Arc::new(RealFileSystem);
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    SwapService::new(fs, vault_service, settings)
}

fn lock_path(vault_path: &Path, vault_name: &str) -> PathBuf {
    vault_path.join(format!(
        "swap/{}@@{}@@rsenv_active",
        vault_name,
        get_hostname()
    ))
}

fn read_lock(vault_path: &Path, vault_name: &str) -> rsenv::application::swap_lock::SwapLock {
    let text = std::fs::read_to_string(lock_path(vault_path, vault_name)).unwrap();
    rsenv::application::swap_lock::SwapLock::parse(&text)
        .unwrap_or_else(|| panic!("not a swap lock: {text}"))
}

#[test]
fn given_file_override_when_swap_in_then_vault_copy_stays_unchanged() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(vault_path.join("swap/config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();
    let service = swap_service(settings);

    // Act
    service
        .swap_in(&project_dir, &[PathBuf::from("config.yml")])
        .unwrap();

    // Assert
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/config.yml")).unwrap(),
        "override\n",
        "vault copy must stay in place"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir.join("config.yml")).unwrap(),
        "override\n"
    );
}

#[test]
fn given_dir_override_with_dotfiles_when_swap_in_then_vault_copy_stays_neutralized() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_dir = vault_path.join("swap/thoughts");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("notes.md"), "notes\n").unwrap();
    std::fs::write(vault_dir.join("dot.hidden"), "hidden\n").unwrap();
    let service = swap_service(settings);

    // Act
    service
        .swap_in(&project_dir, &[PathBuf::from("thoughts")])
        .unwrap();

    // Assert
    assert!(vault_dir.join("notes.md").exists());
    assert!(
        vault_dir.join("dot.hidden").exists(),
        "vault copy keeps vault names"
    );
    assert!(!vault_dir.join(".hidden").exists());
    assert_eq!(
        std::fs::read_to_string(project_dir.join("thoughts/.hidden")).unwrap(),
        "hidden\n",
        "project copy gets dot-names restored"
    );
}

#[test]
fn given_swap_in_when_done_then_sentinel_is_a_lock_holding_the_vault_copy_hash() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_dir = vault_path.join("swap/thoughts");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::write(vault_dir.join("notes.md"), "notes\n").unwrap();
    let service = swap_service(settings);

    // Act
    service
        .swap_in(&project_dir, &[PathBuf::from("thoughts")])
        .unwrap();

    // Assert
    let sentinel = lock_path(&vault_path, "thoughts");
    assert!(
        sentinel.is_file(),
        "sentinel must be a lock file, not a copy"
    );
    let expected = rsenv::application::hash::tree_hash(&RealFileSystem, &vault_dir).unwrap();
    assert_eq!(read_lock(&vault_path, "thoughts").vault_hash, expected);
}

#[test]
fn given_swapped_in_dir_with_vault_copy_present_when_status_then_one_entry_swapped_in() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    let vault_dir = vault_path.join("swap/thoughts");
    std::fs::create_dir_all(vault_dir.join("sub")).unwrap();
    std::fs::write(vault_dir.join("a.md"), "a\n").unwrap();
    std::fs::write(vault_dir.join("sub/b.md"), "b\n").unwrap();
    let service = swap_service(settings.clone());
    service
        .swap_in(&project_dir, &[PathBuf::from("thoughts")])
        .unwrap();

    // Act
    let status = service.status(&project_dir).unwrap();
    let quiet = service.status_quiet(&project_dir).unwrap();
    let global = service.status_all_vaults(&settings.vaults_dir()).unwrap();

    // Assert
    for (label, files) in [("status", &status), ("status_quiet", &quiet)] {
        assert_eq!(files.len(), 1, "{label}: {files:?}");
        assert_eq!(
            files[0].project_path,
            project_dir.join("thoughts"),
            "{label}"
        );
        assert!(
            matches!(files[0].state, SwapState::In { .. }),
            "{label}: {files:?}"
        );
    }
    assert_eq!(global.len(), 1, "{global:?}");
    assert_eq!(global[0].active_swaps.len(), 1, "{global:?}");
    // Global status reports the project via the vault's recorded (canonical) sourceDir.
    assert_eq!(
        global[0].active_swaps[0].project_path,
        project_dir.canonicalize().unwrap().join("thoughts")
    );
}

#[test]
fn given_lock_of_another_host_when_swap_in_then_refuses() {
    // Arrange: a lock that reached this machine through the vault repo
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(vault_path.join("swap/config.yml"), "override\n").unwrap();
    let foreign = rsenv::application::swap_lock::SwapLock::new("a".repeat(64));
    std::fs::write(
        vault_path.join("swap/config.yml@@other-host@@rsenv_active"),
        foreign.render(),
    )
    .unwrap();
    let service = swap_service(settings);

    // Act
    let err = service
        .swap_in(&project_dir, &[PathBuf::from("config.yml")])
        .unwrap_err();

    // Assert
    assert!(err.to_string().contains("other-host"), "{err}");
    assert!(!project_dir.join("config.yml").exists());
}

// ============================================================
// No nested swaps
// ============================================================

/// Vault holds `.github/` with `ci.yml` and a `skills/` subtree; both are swappable.
fn setup_nested(temp: &TempDir) -> (PathBuf, PathBuf, SwapService) {
    let (project_dir, vault_path, settings) = setup_project(temp);
    let github = vault_path.join("swap/dot.github");
    std::fs::create_dir_all(github.join("skills")).unwrap();
    std::fs::write(github.join("ci.yml"), "ci\n").unwrap();
    std::fs::write(github.join("skills/s.md"), "skill\n").unwrap();
    (project_dir, vault_path, swap_service(settings))
}

#[test]
fn given_ancestor_swapped_in_when_swap_in_nested_entry_then_refuses_naming_it() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_nested(&temp);
    service
        .swap_in(&project_dir, &[PathBuf::from(".github")])
        .unwrap();

    // Act
    let err = service
        .swap_in(&project_dir, &[PathBuf::from(".github/skills")])
        .unwrap_err();

    // Assert
    assert!(err.to_string().contains(".github"), "{err}");
    assert!(
        !vault_path
            .join(format!(
                "swap/dot.github/skills@@{}@@rsenv_active",
                get_hostname()
            ))
            .exists(),
        "no lock may be written"
    );
}

#[test]
fn given_nested_entry_swapped_in_when_swap_in_ancestor_then_refuses_naming_it() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_nested(&temp);
    service
        .swap_in(&project_dir, &[PathBuf::from(".github/skills")])
        .unwrap();

    // Act
    let err = service
        .swap_in(&project_dir, &[PathBuf::from(".github")])
        .unwrap_err();

    // Assert
    assert!(err.to_string().contains("skills"), "{err}");
    assert!(
        !lock_path(&vault_path, "dot.github").exists(),
        "no lock may be written"
    );
    assert!(
        !project_dir.join(".github/ci.yml").exists(),
        "nothing may be copied"
    );
}

// ============================================================
// swap sync / swap out via sync / diff and delete against the vault copy
// ============================================================

/// `thoughts/` swapped in, with `a.md`, `sub/b.md` and `dot.hidden` in the vault copy.
fn setup_swapped_in_dir(temp: &TempDir) -> (PathBuf, PathBuf, SwapService) {
    let (project_dir, vault_path, settings) = setup_project(temp);
    let vault_dir = vault_path.join("swap/thoughts");
    std::fs::create_dir_all(vault_dir.join("sub")).unwrap();
    std::fs::write(vault_dir.join("a.md"), "a\n").unwrap();
    std::fs::write(vault_dir.join("sub/b.md"), "b\n").unwrap();
    std::fs::write(vault_dir.join("dot.hidden"), "hidden\n").unwrap();
    let service = swap_service(settings);
    service
        .swap_in(&project_dir, &[PathBuf::from("thoughts")])
        .unwrap();
    (project_dir, vault_path, service)
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn given_project_edits_when_sync_then_vault_copy_mirrors_them_and_stays_swapped_in() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    let project = project_dir.join("thoughts");
    std::fs::write(project.join("a.md"), "edited\n").unwrap();
    std::fs::write(project.join(".new-dot"), "dot\n").unwrap();
    std::fs::remove_file(project.join("sub/b.md")).unwrap();

    // Act
    let synced = service.sync(&project_dir, &[], false).unwrap();

    // Assert
    assert_eq!(synced.len(), 1, "{synced:?}");
    let vault_dir = vault_path.join("swap/thoughts");
    assert_eq!(
        std::fs::read_to_string(vault_dir.join("a.md")).unwrap(),
        "edited\n"
    );
    assert!(!vault_dir.join("sub/b.md").exists(), "deletion mirrored");
    assert!(
        vault_dir.join("dot.new-dot").exists(),
        "dot-names neutralized"
    );
    assert!(!vault_dir.join(".new-dot").exists());
    assert!(project.join(".hidden").exists(), "project copy untouched");
    assert!(
        lock_path(&vault_path, "thoughts").is_file(),
        "still swapped in"
    );
    assert_eq!(
        names_in(&vault_path.join("swap")),
        vec![
            "thoughts".to_string(),
            format!("thoughts@@{}@@rsenv_active", get_hostname())
        ],
        "no sync leftovers"
    );
}

#[test]
fn given_sync_when_done_then_lock_records_new_vault_copy_hash() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(project_dir.join("thoughts/a.md"), "edited\n").unwrap();

    // Act
    service.sync(&project_dir, &[], false).unwrap();

    // Assert: and a second sync is not refused
    let expected =
        rsenv::application::hash::tree_hash(&RealFileSystem, &vault_path.join("swap/thoughts"))
            .unwrap();
    assert_eq!(read_lock(&vault_path, "thoughts").vault_hash, expected);
    assert!(service.sync(&project_dir, &[], false).is_ok());
}

#[test]
fn given_vault_copy_changed_behind_lock_when_sync_then_refuses_and_keeps_vault_copy() {
    // Arrange: e.g. a `git pull` brought another machine's edit
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    let vault_file = vault_path.join("swap/thoughts/a.md");
    std::fs::write(&vault_file, "pulled\n").unwrap();
    std::fs::write(project_dir.join("thoughts/a.md"), "local\n").unwrap();

    // Act
    let err = service.sync(&project_dir, &[], false).unwrap_err();

    // Assert
    assert!(
        matches!(err, ApplicationError::SyncConflict(_)),
        "expected SyncConflict, got {err:?}"
    );
    let message = err.to_string();
    assert!(message.contains("swap diff"), "{message}");
    assert!(message.contains("--force"), "{message}");
    assert_eq!(std::fs::read_to_string(&vault_file).unwrap(), "pulled\n");
}

#[test]
fn given_vault_copy_changed_behind_lock_when_sync_force_then_project_wins() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    let vault_file = vault_path.join("swap/thoughts/a.md");
    std::fs::write(&vault_file, "pulled\n").unwrap();
    std::fs::write(project_dir.join("thoughts/a.md"), "local\n").unwrap();

    // Act
    service.sync(&project_dir, &[], true).unwrap();

    // Assert
    assert_eq!(std::fs::read_to_string(&vault_file).unwrap(), "local\n");
    assert!(
        service.sync(&project_dir, &[], false).is_ok(),
        "lock re-recorded"
    );
}

#[test]
fn given_unreadable_project_file_when_sync_then_old_vault_copy_and_lock_survive() {
    // Arrange: copying the project content fails halfway
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    let blocked = project_dir.join("thoughts/blocked.md");
    std::fs::write(&blocked, "x\n").unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let lock_before = std::fs::read_to_string(lock_path(&vault_path, "thoughts")).unwrap();

    // Act
    let result = service.sync(&project_dir, &[], false);
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Assert
    assert!(result.is_err(), "copy of an unreadable file must fail");
    let vault_dir = vault_path.join("swap/thoughts");
    assert_eq!(names_in(&vault_dir), vec!["a.md", "dot.hidden", "sub"]);
    assert_eq!(
        std::fs::read_to_string(lock_path(&vault_path, "thoughts")).unwrap(),
        lock_before
    );
    assert_eq!(
        names_in(&vault_path.join("swap")).len(),
        2,
        "no sync leftovers: {:?}",
        names_in(&vault_path.join("swap"))
    );
}

#[test]
fn given_path_matching_no_swapped_in_entry_when_sync_then_error() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, _vault_path, service) = setup_swapped_in_dir(&temp);

    // Act
    let result = service.sync(&project_dir, &[PathBuf::from("README.md")], false);

    // Assert
    let err = result.unwrap_err();
    assert!(err.to_string().contains("README.md"), "{err}");
}

#[test]
fn given_path_inside_entry_when_sync_then_syncs_that_entry() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(project_dir.join("thoughts/sub/b.md"), "edited\n").unwrap();

    // Act
    let synced = service
        .sync(&project_dir, &[PathBuf::from("thoughts/sub")], false)
        .unwrap();

    // Assert
    assert_eq!(synced.len(), 1);
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/thoughts/sub/b.md")).unwrap(),
        "edited\n"
    );
}

#[test]
fn given_entry_swapped_in_by_another_host_when_sync_then_skipped_or_refused_by_name() {
    // Arrange: a foreign lock, as arrives through the vault repo
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(vault_path.join("swap/config.yml"), "override\n").unwrap();
    let foreign = rsenv::application::swap_lock::SwapLock::new("a".repeat(64));
    std::fs::write(
        vault_path.join("swap/config.yml@@other-host@@rsenv_active"),
        foreign.render(),
    )
    .unwrap();
    let service = swap_service(settings);

    // Act
    let all = service.sync(&project_dir, &[], false).unwrap();
    let named = service.sync(&project_dir, &[PathBuf::from("config.yml")], false);

    // Assert
    assert!(all.is_empty(), "{all:?}");
    let err = named.unwrap_err();
    assert!(err.to_string().contains("other-host"), "{err}");
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/config.yml")).unwrap(),
        "override\n"
    );
}

#[test]
fn given_project_gained_dot_name_collision_when_sync_then_refuses() {
    // Arrange: `.x` and `dot.x` both in the project would collapse onto one vault name
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(project_dir.join("thoughts/dot.hidden"), "literal\n").unwrap();

    // Act
    let err = service.sync(&project_dir, &[], false).unwrap_err();

    // Assert
    assert!(err.to_string().contains("dot.hidden"), "{err}");
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/thoughts/dot.hidden")).unwrap(),
        "hidden\n"
    );
}

#[test]
fn given_project_edits_when_swap_out_then_vault_has_them_and_original_returns() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(vault_path.join("swap/config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();
    let service = swap_service(settings);
    service
        .swap_in(&project_dir, &[PathBuf::from("config.yml")])
        .unwrap();
    std::fs::write(project_dir.join("config.yml"), "edited\n").unwrap();

    // Act
    service
        .swap_out(&project_dir, &[PathBuf::from("config.yml")])
        .unwrap();

    // Assert
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/config.yml")).unwrap(),
        "edited\n"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir.join("config.yml")).unwrap(),
        "original\n"
    );
    assert!(!lock_path(&vault_path, "config.yml").exists());
}

#[test]
fn given_vault_copy_changed_behind_lock_when_swap_out_then_refuses_and_changes_nothing() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(vault_path.join("swap/thoughts/a.md"), "pulled\n").unwrap();
    std::fs::write(project_dir.join("thoughts/a.md"), "local\n").unwrap();

    // Act
    let err = service
        .swap_out(&project_dir, &[PathBuf::from("thoughts")])
        .unwrap_err();

    // Assert
    assert!(matches!(err, ApplicationError::SyncConflict(_)), "{err:?}");
    assert_eq!(
        std::fs::read_to_string(project_dir.join("thoughts/a.md")).unwrap(),
        "local\n"
    );
    assert!(
        lock_path(&vault_path, "thoughts").is_file(),
        "still swapped in"
    );
}

#[test]
fn given_project_copy_deleted_when_swap_out_then_vault_copy_is_kept() {
    // Arrange: a missing project path must never be mirrored as "delete everything"
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::remove_dir_all(project_dir.join("thoughts")).unwrap();

    // Act
    service
        .swap_out(&project_dir, &[PathBuf::from("thoughts")])
        .unwrap();

    // Assert
    assert_eq!(
        names_in(&vault_path.join("swap/thoughts")),
        vec!["a.md", "dot.hidden", "sub"]
    );
    assert!(!lock_path(&vault_path, "thoughts").exists());
}

#[test]
fn given_undeletable_project_content_when_swap_out_then_vault_copy_stays_complete() {
    // Arrange: `sub/` is readable (sync can copy it) but its entries cannot be unlinked,
    // so deleting the project copy fails halfway. A half-deleted project copy must never
    // be what the next sync mirrors into the vault.
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    for i in 0..20 {
        std::fs::write(project_dir.join(format!("thoughts/n{i}.md")), "n\n").unwrap();
    }
    let sub = project_dir.join("thoughts/sub");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();

    // Act
    let result = service.swap_out(&project_dir, &[PathBuf::from("thoughts")]);
    let leftover_sub = project_dir.join("thoughts.rsenv_removing/sub");
    for dir in [&sub, &leftover_sub] {
        if dir.exists() {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    // Assert: swapped out, nothing lost, the undeletable rest set aside under a clear name
    assert!(result.is_ok(), "{result:?}");
    let vault_dir = vault_path.join("swap/thoughts");
    assert_eq!(names_in(&vault_dir).len(), 23, "{:?}", names_in(&vault_dir));
    assert_eq!(
        std::fs::read_to_string(vault_dir.join("sub/b.md")).unwrap(),
        "b\n"
    );
    assert!(!lock_path(&vault_path, "thoughts").exists());
    assert!(
        !project_dir.join("thoughts").exists(),
        "project path is free"
    );
    assert!(
        leftover_sub.join("b.md").exists(),
        "undeletable rest kept aside"
    );
}

#[test]
fn given_vault_copy_missing_after_interrupted_sync_when_diff_then_flags_it_and_all_is_added() {
    // Arrange: a crash between sync's two renames leaves only the `@@rsenv_sync_old` copy
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::rename(
        vault_path.join("swap/thoughts"),
        vault_path.join("swap/thoughts@@rsenv_sync_old"),
    )
    .unwrap();

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: never refused; everything in the project would be written by a sync
    assert_eq!(diffs.len(), 1);
    assert!(diffs[0].vault_changed, "{diffs:?}");
    let added: Vec<String> = diffs[0]
        .changes
        .iter()
        .filter(|c| c.kind == SwapChangeKind::Added)
        .map(|c| c.relative_path.display().to_string())
        .collect();
    assert_eq!(added, vec![".hidden", "a.md", "sub", "sub/b.md"]);
    assert_eq!(diffs[0].changes.len(), 4, "{:?}", diffs[0].changes);
}

#[test]
fn given_path_inside_swapped_in_entry_when_swap_init_then_refuses_and_changes_nothing() {
    // Arrange: the vault copy of a swapped-in entry is locked; init must not write into it
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(project_dir.join("thoughts/new.md"), "new\n").unwrap();

    // Act
    let err = service
        .swap_init(&project_dir, &[PathBuf::from("thoughts/new.md")])
        .unwrap_err();

    // Assert
    assert!(err.to_string().contains("swapped in"), "{err}");
    assert!(project_dir.join("thoughts/new.md").exists());
    assert!(!vault_path.join("swap/thoughts/new.md").exists());
}

#[test]
fn given_path_inside_swapped_in_entry_when_plan_delete_then_refuses_and_changes_nothing() {
    // Arrange: `thoughts/a.md` is content of the locked vault copy, not an entry of its own
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);

    // Act
    let result = service.delete(&project_dir, &[PathBuf::from("thoughts/a.md")]);

    // Assert
    let err = result.unwrap_err();
    assert!(err.to_string().contains("swapped in"), "{err}");
    assert!(vault_path.join("swap/thoughts/a.md").exists());
    assert!(project_dir.join("thoughts/a.md").exists());
}

#[test]
fn given_literal_dot_name_in_project_when_swap_init_then_refuses_and_changes_nothing() {
    // Arrange: `dot.config` is the vault form of `.config`, so every later swap command
    // would resolve it to `.config` - a different project file.
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::write(project_dir.join("dot.config"), "literal\n").unwrap();
    let service = swap_service(settings);

    // Act
    let err = service
        .swap_init(&project_dir, &[PathBuf::from("dot.config")])
        .unwrap_err();

    // Assert
    assert!(err.to_string().contains("dot.config"), "{err}");
    assert!(project_dir.join("dot.config").exists());
    assert!(!vault_path.join("swap/dot.config").exists());
}

#[test]
fn given_vault_copy_changed_behind_lock_when_diff_then_flags_it_and_compares_vault_copy() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(vault_path.join("swap/thoughts/a.md"), "pulled\n").unwrap();

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert: never refused; the project's a.md differs from the current vault copy
    assert_eq!(diffs.len(), 1);
    assert!(diffs[0].vault_changed, "{diffs:?}");
    assert_eq!(diffs[0].changes.len(), 1, "{:?}", diffs[0].changes);
}

#[test]
fn given_clean_swapped_in_entry_when_diff_then_not_flagged() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, _vault_path, service) = setup_swapped_in_dir(&temp);

    // Act
    let diffs = service.diff(&project_dir, &[]).unwrap();

    // Assert
    assert_eq!(diffs.len(), 1);
    assert!(!diffs[0].vault_changed);
    assert!(diffs[0].changes.is_empty(), "{:?}", diffs[0].changes);
}

#[test]
fn given_swapped_in_entry_when_delete_then_no_vault_copy_no_lock_and_original_back() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(vault_path.join("swap/config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "original\n").unwrap();
    let service = swap_service(settings);
    service
        .swap_in(&project_dir, &[PathBuf::from("config.yml")])
        .unwrap();

    // Act
    let plan = service
        .delete(&project_dir, &[PathBuf::from("config.yml")])
        .unwrap();

    // Assert
    assert!(!plan[0].modified, "unedited entry is not modified");
    assert!(!vault_path.join("swap/config.yml").exists());
    assert!(!lock_path(&vault_path, "config.yml").exists());
    assert_eq!(
        std::fs::read_to_string(project_dir.join("config.yml")).unwrap(),
        "original\n"
    );
}

#[test]
fn given_edited_swapped_in_entry_when_plan_delete_then_reported_modified() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (project_dir, _vault_path, service) = setup_swapped_in_dir(&temp);
    std::fs::write(project_dir.join("thoughts/a.md"), "unsynced edit\n").unwrap();

    // Act
    let plan = service
        .plan_delete(&project_dir, &[PathBuf::from("thoughts")])
        .unwrap();

    // Assert
    assert!(plan[0].modified, "{plan:?}");
}

#[test]
fn given_lock_of_another_host_when_swap_out_then_refuses_and_changes_nothing() {
    // Arrange: the entry is in use on another machine; this host has a plain project file
    let temp = TempDir::new().unwrap();
    let (project_dir, vault_path, settings) = setup_project(&temp);
    std::fs::create_dir_all(vault_path.join("swap")).unwrap();
    std::fs::write(vault_path.join("swap/config.yml"), "override\n").unwrap();
    std::fs::write(project_dir.join("config.yml"), "local\n").unwrap();
    let foreign_lock = vault_path.join("swap/config.yml@@other-host@@rsenv_active");
    std::fs::write(
        &foreign_lock,
        rsenv::application::swap_lock::SwapLock::new("a".repeat(64)).render(),
    )
    .unwrap();
    let service = swap_service(settings);

    // Act
    let err = service
        .swap_out(&project_dir, &[PathBuf::from("config.yml")])
        .unwrap_err();

    // Assert
    assert!(err.to_string().contains("other-host"), "{err}");
    assert!(foreign_lock.exists());
    assert_eq!(
        std::fs::read_to_string(vault_path.join("swap/config.yml")).unwrap(),
        "override\n"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir.join("config.yml")).unwrap(),
        "local\n"
    );
}

// ============================================================
// swap out --global: failures isolated per vault
// ============================================================

/// Projects `p0..p{count}` under one base dir, each with `notes.md` swapped in.
fn swapped_in_fleet(
    temp: &TempDir,
    count: usize,
) -> (PathBuf, Vec<PathBuf>, Vec<PathBuf>, SwapService) {
    let settings = Arc::new(test_settings(temp.path().join("base")));
    let vaults_dir = settings.vaults_dir();
    std::fs::create_dir_all(&vaults_dir).unwrap();
    let vault_service = VaultService::new(Arc::new(RealFileSystem), settings.clone());
    let mut projects = Vec::new();
    let mut vaults = Vec::new();
    for i in 0..count {
        let project = temp.path().join(format!("p{i}"));
        std::fs::create_dir_all(&project).unwrap();
        let vault = vault_service.init(&project, false).unwrap();
        std::fs::create_dir_all(vault.path.join("swap")).unwrap();
        std::fs::write(vault.path.join("swap/notes.md"), "override\n").unwrap();
        projects.push(project);
        vaults.push(vault.path);
    }
    let service = swap_service(settings);
    for project in &projects {
        service
            .swap_in(project, &[PathBuf::from("notes.md")])
            .unwrap();
    }
    (vaults_dir, projects, vaults, service)
}

#[test]
fn given_sync_conflict_in_middle_vault_when_swap_out_all_vaults_then_others_out_and_failure_reported(
) {
    // Arrange
    let temp = TempDir::new().unwrap();
    let (vaults_dir, projects, vaults, service) = swapped_in_fleet(&temp, 3);
    std::fs::write(vaults[1].join("swap/notes.md"), "pulled\n").unwrap();
    let failing_id = vaults[1].file_name().unwrap().to_string_lossy().to_string();

    // Act
    let outcome = service.swap_out_all_vaults(&vaults_dir).unwrap();

    // Assert
    assert_eq!(outcome.swapped_out.len(), 2, "{:?}", outcome.swapped_out);
    assert_eq!(outcome.failures.len(), 1, "{:?}", outcome.failures);
    assert_eq!(outcome.failures[0].0, failing_id);
    assert!(matches!(
        outcome.failures[0].1,
        ApplicationError::SyncConflict(_)
    ));
    for i in [0, 2] {
        assert!(!projects[i].join("notes.md").exists(), "p{i} swapped out");
    }
    assert!(projects[1].join("notes.md").exists(), "p1 stays swapped in");
    assert_eq!(service.status_all_vaults(&vaults_dir).unwrap().len(), 1);
}

#[test]
fn given_lock_of_another_host_when_swap_out_all_vaults_then_skipped_without_failure() {
    // Arrange: another machine's entry is not ours to swap out
    let temp = TempDir::new().unwrap();
    let (vaults_dir, projects, vaults, service) = swapped_in_fleet(&temp, 1);
    service
        .swap_out(&projects[0], &[PathBuf::from("notes.md")])
        .unwrap();
    std::fs::write(
        vaults[0].join("swap/notes.md@@other-host@@rsenv_active"),
        rsenv::application::swap_lock::SwapLock::new("a".repeat(64)).render(),
    )
    .unwrap();

    // Act
    let outcome = service.swap_out_all_vaults(&vaults_dir).unwrap();

    // Assert
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    assert!(outcome.swapped_out.is_empty(), "{:?}", outcome.swapped_out);
    assert!(vaults[0]
        .join("swap/notes.md@@other-host@@rsenv_active")
        .exists());
}
