//! The embeddable API used by wrappers such as sluice.
//!
//! Each entry point takes plain data and returns a typed report, so a
//! wrapper never shells out to the `ext4kit` binary, parses its output or
//! reads an image, a sidecar or a ref layout itself. The modules here sit
//! above [`crate::tracked`] and deliberately hold no filesystem format
//! knowledge of their own.
//!
//! [`create`] writes an image and records its tracking baseline;
//! [`snapshot`] and [`plan_snapshot`] append to the tracking chain or plan
//! it; [`image_state`] and [`tracking_info`] inspect an image without
//! changing it.
//!
//! [`Events`], [`Phase`] and [`Warning`] are defined in
//! [`crate::tracked::events`], so the tracked layer that discovers the
//! conditions can emit them; they are re-exported here as the public
//! path a wrapper uses. The error vocabulary lives in [`crate::error`] for
//! the same reason: every layer below builds its refusals where they fire.

pub mod create;
pub mod inspect;
pub mod snapshot;

pub use crate::error::{Error, Gate, LeftoverRef, UuidMismatch};
pub use crate::ext4::reader::ImageState;
pub use crate::tracked::commit::BudgetExceeded;
pub use crate::tracked::events::{Events, Phase, Warning};
pub use crate::tracked::refs::TrackedRefs;
pub use create::{
    BaseImage, CreateOptions, CreateReport, HostPath, ReplacePolicy, RepoBase, RetiredReport,
    TrackingOptions, TrackingReport, create,
};
pub use inspect::{TrackingInfo, TrackingRepo, image_state, tracking_info};
pub use snapshot::{
    DEFAULT_MAX_BLOB_BYTES, PlannedChanges, PublishGate, RepoChanges, RepoFailure, RepoOutcome,
    RepoPhases, RepoPlan, RepoReport, ReviewCommand, ReviewLine, SnapshotOptions, SnapshotPlan,
    SnapshotReport, plan_snapshot, report_path, snapshot,
};
