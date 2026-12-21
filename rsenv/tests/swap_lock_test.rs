//! Tests for the swap lock file: `swap/<entry>@@<host>@@rsenv_active`.
//!
//! The lock replaced the full-copy sentinel. It marks an entry as swapped in on one host
//! (the host lives in the file name) and records the vault copy's content hash as of the
//! last swap-in or sync, so a later mismatch reveals a change rsenv did not make.

use rsenv::application::swap_lock::SwapLock;

const HASH: &str = "4f2b0c5d9e8a7b6c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c";

#[test]
fn given_lock_when_rendered_and_parsed_then_round_trips() {
    // Arrange
    let lock = SwapLock::new(HASH.to_string());

    // Act
    let parsed = SwapLock::parse(&lock.render());

    // Assert
    assert_eq!(parsed, Some(lock));
}

#[test]
fn given_rendered_lock_when_read_then_explains_itself() {
    // Arrange / Act
    let text = SwapLock::new(HASH.to_string()).render();

    // Assert: someone opening the file in the vault must see what it is
    assert!(text.starts_with("# rsenv swap lock"), "{text}");
    assert!(text.contains(HASH), "{text}");
}

#[test]
fn given_content_that_is_not_a_lock_when_parsed_then_none() {
    for text in [
        "",
        "hello world\n",
        "# rsenv swap lock\nversion = 2\n",
        "# rsenv swap lock\nversion = 2\nvault_hash = not-hex\n",
        "# rsenv swap lock\nversion = 99\nvault_hash = 4f2b0c5d9e8a7b6c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c\n",
    ] {
        assert_eq!(SwapLock::parse(text), None, "parsed: {text:?}");
    }
}
