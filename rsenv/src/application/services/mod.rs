//! Application services
//!
//! Concrete service implementations that orchestrate domain logic.
//! Services depend on I/O boundary traits (FileSystem, CommandRunner, etc.)
//! but are themselves concrete structs, not traits.

mod environment;
mod gitignore;
mod sops;
mod swap;
mod swap_log;
mod vault;
mod vault_commit;
mod worktree;

pub use environment::{EnvHierarchy, EnvOutput, EnvironmentService, MultiParentFile};
pub use gitignore::{GitignoreDiff, GitignoreService, GitignoreStatus, VaultGitignoreStatus};
pub use sops::{DecryptOutcome, DecryptReport, SopsService};
pub use swap::{
    is_binary, GlobalSwapOut, RecordedVault, SwapChange, SwapChangeKind, SwapDeletion,
    SwapEntryDiff, SwapService, VaultLinkState, VaultListing,
};
pub use swap_log::{LogOptions, SwapLogService};
pub use vault::{GuardDeletion, VaultService};
pub use vault_commit::{
    CommitOptions, CommitOutcome, GlobalCommitOutcome, ProjectCommit, StagedChange,
    VaultCommitService,
};
pub use worktree::{
    AttachItem, AttachPlan, DetachReport, Problem, Severity, SkipReason, WorktreeService,
};
