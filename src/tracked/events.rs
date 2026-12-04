//! The callbacks and warnings the tracked layer emits instead of printing.
//!
//! The types live here rather than in [`crate::api`] so the tracked layer,
//! which discovers most of these conditions, can name them; the API
//! re-exports them, and that is the path a wrapper uses. Nothing in this
//! module or its callers writes to the terminal: [`Events`] is the only
//! channel out, and [`Warning`] is the data that flows through it.

use std::{path::PathBuf, sync::Arc};

/// Where a create or snapshot run is, for a caller that shows progress.
///
/// The phases of one operation are emitted in order and never overlap.
/// `Importing` is not necessarily every entry: it counts the units the
/// run knows about before it starts (create counts its host additions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Walking a host tree to measure it.
    Scanning,
    /// Fetching and applying a base image (engine or registry).
    Pulling,
    /// Importing host content; `done` of `total` units are complete.
    Importing { done: u64, total: u64 },
    /// Streaming image content into a snapshot commit.
    Streaming,
    /// Writing refs and the sidecar.
    Publishing,
}

/// Callbacks a caller may observe a run with.
///
/// The defaults do nothing, so an implementer only overrides what it
/// needs. Callbacks run inline with the work, on whatever thread called
/// the operation; they must return quickly and must not assume a
/// thread-local or an active runtime. Calls never overlap.
pub trait Events: Send + Sync {
    /// Something went wrong without failing the operation.
    fn warning(&self, _warning: &Warning) {}

    /// The run entered a phase.
    fn phase(&self, _phase: Phase) {}
}

/// Every warning the library used to print, as data.
///
/// Wrappers branch on the variant; the display text is for people. No
/// variant carries a CLI flag, and a variant is added rather than reusing
/// a catch-all, so a wrapper's exhaustive match is checked by the
/// compiler when the library grows a case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Warning {
    // --- create: tracking ---
    /// Tracking failed after the image was written, and the caller asked
    /// for the create to continue untracked
    /// (`TrackingOptions::allow_untracked`). The image exists;
    /// `CreateReport::tracking` is `None`.
    TrackingUnavailable { image: PathBuf, reason: String },
    /// A stale snapshot report could not be removed while retiring the old
    /// tracking state. The report is derived data, so this never fails the
    /// create.
    StaleReportNotRemoved { path: PathBuf, reason: String },
    /// An explicit size is below the base image's own estimate. The image
    /// is still built at the requested size.
    SizeBelowEstimate {
        requested_mib: u64,
        estimate_mib: u64,
    },
    /// A base ref this run created could not be removed after tracking
    /// failed, so a retry has to delete it.
    PartialRefCleanup { repo: String, reason: String },
    /// Tracking failed after the image was written and the image could not
    /// be removed, so it was left on disk.
    ImageNotRemoved { image: PathBuf, reason: String },
    /// The output's sidecar records a different image's UUID, so its refs
    /// are not this image's and are left alone.
    ForeignSidecar {
        image: PathBuf,
        recorded: String,
        found: String,
    },
    /// Git is not on `PATH`, so this image is not tracked.
    GitNotOnPath { image: PathBuf },
    /// Two `--add` targets overlap in the image, so this image is not
    /// tracked.
    OverlappingTargets { image: PathBuf },
    /// Two tracked host sources overlap inside one repository, so this
    /// image is not tracked.
    OverlappingHostPaths { image: PathBuf },
    /// A host source is not inside any git repository, so its mapping is
    /// not tracked.
    MappingNotInRepository { source: PathBuf },
    /// A host source could not be placed under the repository git found
    /// (a drive alias spells the paths differently), so its mapping is not
    /// tracked.
    MappingOutsideRepository {
        source: PathBuf,
        repository: PathBuf,
    },
    /// The repository had uncommitted changes at create; they are part of
    /// the baseline and block `cherry-pick` until committed or stashed.
    DirtyAtCreate { repo: String },
    /// A well-known build artifact directory is neither ignored nor
    /// tracked, so it will appear in every snapshot diff.
    ArtifactDirectoryNotIgnored { repo: String, directory: String },
    /// The final snapshot published a crash-recovered image without a
    /// freeze guarantee.
    FinalSnapshotWithoutFreeze { image: PathBuf },
    /// The final snapshot could not publish in every repository; the
    /// re-create continued only because unsnapshotted changes were
    /// discarded.
    FinalSnapshotFailed { image: PathBuf, reason: String },
    /// No final snapshot could be taken at all; the re-create continued
    /// only because unsnapshotted changes were discarded.
    FinalSnapshotNotTaken { image: PathBuf, reason: String },
    /// Unsnapshotted changes in the old image are being discarded.
    DiscardingUnsnapshotted { image: PathBuf },
    /// A repository recorded in the sidecar no longer exists, so its
    /// previous refs cannot be moved.
    RepositoryMissing { root: String, label: String },
    /// Git is not on `PATH`, so the old label's refs were left in place
    /// instead of moved under `previous/`.
    RefsLeftInPlace { image: PathBuf, label: String },
    // --- core ---
    /// The output file could not be marked sparse, so it was written
    /// dense: correct, but slower and larger on disk.
    SparseFallback { path: PathBuf, reason: String },
    /// A file's extended attribute was skipped because its name or value
    /// cannot be represented in the image.
    UnsupportedXattr { name: String },
}

/// Collects warnings for the report and forwards them to the caller's
/// [`Events`] as they happen.
///
/// The report keeps every warning even when no callback is installed, so
/// a caller that only inspects `CreateReport::warnings` sees the same
/// list a caller with an `Events` implementation observed.
#[derive(Default)]
pub(crate) struct Reporter {
    events: Option<Arc<dyn Events>>,
    warnings: Vec<Warning>,
}

impl Reporter {
    pub(crate) fn new(events: Option<Arc<dyn Events>>) -> Self {
        Self {
            events,
            warnings: Vec::new(),
        }
    }

    /// Records `warning` and hands it to the callback, if any.
    pub(crate) fn warn(&mut self, warning: Warning) {
        if let Some(events) = &self.events {
            events.warning(&warning);
        }
        self.warnings.push(warning);
    }

    /// Reports progress.
    pub(crate) fn phase(&self, phase: Phase) {
        if let Some(events) = &self.events {
            events.phase(phase);
        }
    }

    /// The warnings recorded so far.
    pub(crate) fn into_warnings(self) -> Vec<Warning> {
        self.warnings
    }
}
