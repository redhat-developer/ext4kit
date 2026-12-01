//! Snapshot publication: building one image state into a commit and
//! deciding whether it may be appended to the label's chain.
//!
//! The image is read while the VM runs, so the wrapper freezes the guest
//! filesystem around the call. A snapshot publishes only when the image
//! shows the freeze was in effect — `needs_recovery` clear and the journal
//! empty on a journaled image — and, on journal-less images, when every
//! inode the walk visited still has the same stability fields. A lost
//! freeze therefore costs a snapshot, never a torn commit.
//!
//! The commit is built into a per-run scratch ref and published with one
//! compare-and-swap on `head`; see [`publish`].

pub mod gate;
pub mod publish;

pub use gate::{Gate, GateReport, stability_gates, state_gates};
pub use publish::{RepoOutcome, RepoReport, snapshot_repo};

/// The run-level switches of a snapshot.
///
/// The label and `include_ignored` come from the sidecar, so a snapshot
/// tracks exactly the set create did; the limits and `unix_time` are the
/// same knobs the base commit takes. `before_publish` lets the wrapper
/// re-check its own freeze lease at the last moment, and `after_build` is
/// the test seam between the commit build and the compare-and-swap.
pub struct SnapshotOptions {
    /// The label of the image's ref namespace (`refs/ext4kit/<label>/…`).
    pub label: String,
    /// Whether files git ignores join the commit.
    pub include_ignored: bool,
    /// Per-blob limit; a larger file is reported and left out.
    pub max_blob_bytes: u64,
    /// Per-run budget across every blob.
    pub max_total_bytes: u64,
    pub unix_time: u64,
    /// Publish even when a gate fired, recording what fired in the report.
    pub allow_unstable: bool,
    /// A crash-recovered image (`--replace-mounted`): `needs_recovery` set
    /// with an empty journal is the crash marker, not a lost freeze.
    pub crash_recovery_ok: bool,
    /// Checked immediately before the compare-and-swap; returning `false`
    /// refuses publication with [`Gate::BeforePublish`].
    pub before_publish: Option<Box<dyn Fn() -> bool>>,
    /// Test seam: runs after the commit build and before the gates.
    pub after_build: Option<Box<dyn Fn()>>,
}
