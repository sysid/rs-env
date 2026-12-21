//! Tests for `tree_hash`: the content identity of a swap entry's vault copy.
//!
//! The swap lock records this hash; a different hash later means something other than
//! rsenv changed the vault copy. So the hash must change for every content change and for
//! nothing else.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use rsenv::application::hash::tree_hash;
use rsenv::infrastructure::traits::RealFileSystem;

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn hash(root: &Path) -> String {
    tree_hash(&RealFileSystem, root).unwrap()
}

/// `notes/a.md`, `notes/sub/b.md`, `notes/link -> a.md`
fn sample_tree(temp: &TempDir, name: &str) -> PathBuf {
    let root = temp.path().join(name);
    write(&root.join("a.md"), "alpha\n");
    write(&root.join("sub/b.md"), "beta\n");
    symlink("a.md", root.join("link")).unwrap();
    root
}

#[test]
fn given_identical_trees_built_in_different_order_when_tree_hash_then_equal() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let first = sample_tree(&temp, "first");
    let second = temp.path().join("second");
    symlink("a.md", {
        std::fs::create_dir_all(&second).unwrap();
        second.join("link")
    })
    .unwrap();
    write(&second.join("sub/b.md"), "beta\n");
    write(&second.join("a.md"), "alpha\n");

    // Act / Assert
    assert_eq!(hash(&first), hash(&second));
}

#[test]
fn given_changed_byte_when_tree_hash_then_differs() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let root = sample_tree(&temp, "t");
    let before = hash(&root);

    // Act
    write(&root.join("sub/b.md"), "betA\n");

    // Assert
    assert_ne!(hash(&root), before);
}

#[test]
fn given_renamed_file_when_tree_hash_then_differs() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let root = sample_tree(&temp, "t");
    let before = hash(&root);

    // Act
    std::fs::rename(root.join("sub/b.md"), root.join("sub/c.md")).unwrap();

    // Assert
    assert_ne!(hash(&root), before);
}

#[test]
fn given_added_or_deleted_file_when_tree_hash_then_differs() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let root = sample_tree(&temp, "t");
    let before = hash(&root);

    // Act / Assert
    write(&root.join("new.md"), "");
    let added = hash(&root);
    assert_ne!(added, before, "an added empty file must count");
    std::fs::remove_file(root.join("new.md")).unwrap();
    assert_eq!(hash(&root), before, "back to the original content");
    std::fs::remove_file(root.join("a.md")).unwrap();
    assert_ne!(hash(&root), before, "a deleted file must count");
}

#[test]
fn given_added_empty_directory_when_tree_hash_then_differs() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let root = sample_tree(&temp, "t");
    let before = hash(&root);

    // Act
    std::fs::create_dir_all(root.join("empty")).unwrap();

    // Assert
    assert_ne!(hash(&root), before);
}

#[test]
fn given_changed_symlink_target_when_tree_hash_then_differs() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let root = sample_tree(&temp, "t");
    let before = hash(&root);

    // Act
    std::fs::remove_file(root.join("link")).unwrap();
    symlink("sub/b.md", root.join("link")).unwrap();

    // Assert
    assert_ne!(hash(&root), before);
}

#[test]
fn given_dangling_symlink_when_tree_hash_then_hashes_without_following() {
    // Arrange: vault copies carry relative links that only resolve in the project
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("t");
    std::fs::create_dir_all(&root).unwrap();
    symlink("../../nowhere", root.join("dangling")).unwrap();

    // Act
    let result = tree_hash(&RealFileSystem, &root);

    // Assert
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn given_single_file_root_when_tree_hash_then_tracks_its_content() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let file = temp.path().join("CLAUDE.md");
    write(&file, "one\n");
    let before = hash(&file);

    // Act
    write(&file, "two\n");

    // Assert
    assert_ne!(hash(&file), before);
}

#[test]
fn given_file_and_directory_with_same_content_when_tree_hash_then_differ() {
    // Arrange: a file `x` holding "a" vs a directory `x/` holding a file named "a"
    let temp = TempDir::new().unwrap();
    let file = temp.path().join("as-file");
    write(&file, "");
    let dir = temp.path().join("as-dir");
    std::fs::create_dir_all(&dir).unwrap();

    // Act / Assert
    assert_ne!(hash(&file), hash(&dir));
}

#[test]
fn given_root_that_is_a_dangling_symlink_when_tree_hash_then_hashes_the_link() {
    // Arrange: a swap entry can itself be a relative link that only resolves in the project
    let temp = TempDir::new().unwrap();
    let link = temp.path().join("link.md");
    symlink("../elsewhere/target.md", &link).unwrap();
    let before = tree_hash(&RealFileSystem, &link).unwrap();

    // Act
    std::fs::remove_file(&link).unwrap();
    symlink("../elsewhere/other.md", &link).unwrap();

    // Assert
    assert_ne!(tree_hash(&RealFileSystem, &link).unwrap(), before);
}
