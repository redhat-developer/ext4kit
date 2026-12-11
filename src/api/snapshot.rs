//! Snapshot and dry-run entry points for a wrapper.
//!
//! [`snapshot`] appends the image's current state to its tracking chain
//! and returns a typed [`SnapshotReport`]; [`plan_snapshot`] is the CLI's
//! dry run, planning every repository without writing anything. Both own
//! the run-level checks (sidecar, UUID, freeze gates) and return typed
//! [`Error`](crate::error::Error)s, so a caller never reads the image, the
//! sidecar or the ref layout itself.
//!
//! The implementation lives in [`crate::tracked::snapshot`], which builds
//! the same report the CLI renders; the re-exports here are the public
//! path a wrapper uses.

pub use crate::tracked::snapshot::{
    DEFAULT_MAX_BLOB_BYTES, PlannedChanges, PublishGate, RepoChanges, RepoFailure, RepoOutcome,
    RepoPhases, RepoPlan, RepoReport, ReviewCommand, ReviewLine, SnapshotOptions, SnapshotPlan,
    SnapshotReport, plan_snapshot, report_path, snapshot,
};
