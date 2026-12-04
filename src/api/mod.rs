//! The embeddable API used by wrappers such as sluice.
//!
//! Each entry point takes plain data and returns a typed report, so a
//! wrapper never shells out to the `ext4kit` binary, parses its output or
//! reads an image, a sidecar or a ref layout itself. The modules here sit
//! above [`crate::tracked`] and deliberately hold no filesystem format
//! knowledge of their own.
//!
//! [`create`] currently owns the create flow. The snapshot and inspect
//! entry points join it in a later step.
//!
//! [`Events`], [`Phase`] and [`Warning`] are defined in
//! [`crate::tracked::events`], so the tracked layer that discovers the
//! conditions can emit them; they are re-exported here as the public
//! path a wrapper uses. The error vocabulary lives in [`crate::error`] for
//! the same reason: every layer below builds its refusals where they fire.

pub mod create;

pub use crate::error::{Error, Gate, LeftoverRef, UuidMismatch};
pub use crate::tracked::commit::BudgetExceeded;
pub use crate::tracked::events::{Events, Phase, Warning};
pub use crate::tracked::snapshot::RepoFailure;
pub use create::{
    BaseImage, CreateOptions, CreateReport, HostPath, ReplacePolicy, RepoBase, RetiredReport,
    TrackingOptions, TrackingReport, create,
};

/// The full ref names of one repository's snapshot chain.
///
/// Every report that names a repository carries one, so a wrapper never
/// formats a ref name. The *namespace* is the prefix shared by every
/// label (`refs/ext4kit`); a *chain* is one label's refs under it
/// (`<namespace>/<label>/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedRefs {
    /// The base commit create wrote: `refs/ext4kit/<label>/base`.
    pub base: String,
    /// The tip of the snapshot chain: `refs/ext4kit/<label>/head`.
    pub head: String,
    /// The whole chain, with its trailing slash, for listing or deleting
    /// `previous/` and `pending/` with it: `refs/ext4kit/<label>/`.
    pub chain: String,
}

impl TrackedRefs {
    /// The ref names of `label` under the default `refs/ext4kit` namespace.
    pub(crate) fn for_label(label: &str) -> Self {
        Self {
            base: format!("refs/ext4kit/{label}/base"),
            head: format!("refs/ext4kit/{label}/head"),
            chain: format!("refs/ext4kit/{label}/"),
        }
    }
}
