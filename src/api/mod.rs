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

pub mod create;

pub use create::{
    BaseImage, CreateOptions, CreateReport, HostPath, ReplacePolicy, RepoBase, RetiredReport,
    TrackingOptions, TrackingReport, create,
};

use std::path::PathBuf;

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

/// Something that went wrong without failing the operation.
///
/// Wrappers branch on the variant; the display text is for people. No
/// variant carries a CLI flag: advice about which flag to pass belongs to
/// the binary that defines the flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Warning {
    /// Tracking failed after the image was written, and the caller asked
    /// for the create to continue untracked (`TrackingOptions::allow_untracked`).
    /// The image exists; `CreateReport::tracking` is `None`.
    TrackingUnavailable {
        /// The image that was written.
        image: PathBuf,
        /// Why the base refs or the sidecar could not be written.
        reason: String,
    },
    /// A stale snapshot report could not be removed while retiring the old
    /// tracking state. The report is derived data, so this never fails the
    /// create.
    StaleReportNotRemoved {
        /// The report that remains on disk.
        path: PathBuf,
        reason: String,
    },
    /// An explicit size is below the base image's own estimate. The image
    /// is still built at the requested size.
    SizeBelowEstimate {
        requested_mib: u64,
        estimate_mib: u64,
    },
    /// A base ref this run created could not be removed after tracking
    /// failed, so a retry has to delete it.
    PartialRefCleanup {
        /// The repository whose ref remains.
        repo: String,
        reason: String,
    },
}
