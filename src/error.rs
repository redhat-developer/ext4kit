//! The typed error and refusal vocabulary shared by every library layer.
//!
//! A wrapper branches on these values; the display text is for people.
//! Nothing here names a CLI flag: the text states the fact and, for a
//! [`Gate`], the guest-side remedy, while the flag advice lives in the
//! `ext4kit` binary, next to the flags it describes.
//!
//! The module is deliberately a leaf: the filesystem, tracked and API
//! layers all use [`Error`] and [`Gate`], so it may not depend on them.

use std::{fmt, io, path::PathBuf};

/// Why a snapshot must not be published.
///
/// The display text states the fact only; [`Gate::remedy`] carries the
/// guest-side advice a person needs to act on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The image is mounted and not frozen (a journaled image's
    /// `needs_recovery` is set), or the freeze was lost during the run.
    FreezeLost,
    /// The jbd2 journal still holds unreplayed or uncheckpointed
    /// transactions.
    JournalNotEmpty,
    /// The wrapper's `before_publish` hook refused publication, because
    /// its own freeze lease is gone.
    BeforePublish,
    /// An inode the walk visited changed while the run was reading.
    Unstable,
}

impl Gate {
    /// The guest-side advice for a fired gate, without any CLI flag.
    ///
    /// A caller with a CLI prints this next to its own flag advice; a
    /// wrapper forwards it to its user or acts on it itself.
    pub fn remedy(self) -> &'static str {
        match self {
            Self::FreezeLost => {
                "freeze the guest filesystem and retry, or run e2fsck -f once the VM is stopped"
            }
            Self::JournalNotEmpty => {
                "quiesce the guest with fsfreeze (sync is not enough) or boot the image once \
                 so the kernel replays it"
            }
            Self::BeforePublish => "re-establish the wrapper's freeze lease and retry",
            Self::Unstable => "quiesce the guest and retry",
        }
    }
}

impl fmt::Display for Gate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FreezeLost => write!(
                formatter,
                "the image is mounted or the guest freeze was lost (needs_recovery is set)"
            ),
            Self::JournalNotEmpty => write!(formatter, "the journal is not empty"),
            Self::BeforePublish => {
                write!(formatter, "the wrapper's freeze lease is gone")
            }
            Self::Unstable => write!(formatter, "paths changed while they were being read"),
        }
    }
}

/// The image UUID and the sidecar's disagree.
///
/// A match is the normal case: the sidecar is the file that ties an image
/// to its refs. A mismatch — a copied sidecar, a wrapper mix-up — is
/// refused unless the caller accepts it, and then it is recorded in the
/// report and in every commit message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UuidMismatch {
    /// The UUID the sidecar records, lowercase hex.
    pub expected: String,
    /// The UUID the image's superblock holds, lowercase hex.
    pub found: String,
}

impl fmt::Display for UuidMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the image UUID {} does not match the tracking sidecar's {}",
            self.found, self.expected
        )
    }
}

/// A base ref a failed tracked create could not delete.
///
/// The SHA lets a retry delete by SHA, as the create's cleanup does, so a
/// foreign ref of the same name is never touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftoverRef {
    /// The repository holding the ref.
    pub repo: PathBuf,
    /// The full ref name, e.g. `refs/ext4kit/out/base`.
    pub name: String,
    /// The commit the ref pointed at when the delete failed.
    pub sha: String,
}

/// Everything a library entry point can refuse, classify or fail with.
///
/// The variants are exhaustive on purpose: a wrapper's `match` must fail
/// to compile when the library grows a case. No variant stores a typed
/// `std::io::Error` field except [`Error::Io`] (an `anyhow::Error` inside
/// [`Error::TrackingFailed`], [`Error::Oci`] or [`Error::Internal`] may
/// still chain to one), and no variant's display text repeats its
/// `source()`, so `{:#}` prints each cause once.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Caller-provided data is malformed: a host path, image reference,
    /// size, label or sidecar field.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The file or record the call names does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// The image cannot hold what was asked of it.
    #[error("the image is too small")]
    NoSpace,
    /// A filesystem or device operation failed; `context` says what was
    /// being done, `source` why it failed.
    #[error("{context}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    /// The image uses features, a layout or a container format ext4kit
    /// does not read or write.
    #[error("unsupported image: {0}")]
    UnsupportedImage(String),
    /// The image's own metadata disagrees with itself, or it was left in
    /// a state that needs repair before it can be read.
    #[error("inconsistent image: {0}")]
    InconsistentImage(String),
    /// A run-level refusal before the repository loop starts. The state
    /// gates yield at most one of `FreezeLost` or `JournalNotEmpty`.
    #[error("refusing to snapshot: {0}")]
    Refused(Gate),
    /// The image UUID and the sidecar's disagree.
    #[error("UUID mismatch: {0}")]
    UuidMismatch(UuidMismatch),
    /// A create-time tracking preflight refused before anything was
    /// written: a label in use, or unsnapshotted work that cannot be
    /// retired.
    #[error("tracking refused: {0}")]
    TrackingRefused(String),
    /// Tracking failed after the image was written. `leftover_refs` is
    /// empty when the cleanup could remove every ref this run created.
    /// `image_removed` says whether the image just written was removed;
    /// when it is false an [`crate::tracked::events::Warning::ImageNotRemoved`]
    /// carries the reason.
    #[error("tracking failed")]
    TrackingFailed {
        leftover_refs: Vec<LeftoverRef>,
        image_removed: bool,
        #[source]
        source: anyhow::Error,
    },
    /// Git is required for this operation and is not on `PATH`.
    #[error("git is not available")]
    GitUnavailable,
    /// An OCI or local-engine import failed.
    #[error("OCI import failed")]
    Oci(#[source] anyhow::Error),
    /// An error outside the typed categories. A library entry point
    /// converts an `anyhow` error here while its bail sites are
    /// classified.
    #[error(transparent)]
    Internal(anyhow::Error),
}

impl Error {
    /// Whether a fresh freeze and run may succeed without user input.
    ///
    /// The run-level refusals worth retrying are a lost freeze; per-repo
    /// retries are [`crate::tracked::snapshot::RepoFailure::is_retryable`].
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Refused(Gate::FreezeLost))
    }

    /// The full message chain, for a caller that stores text rather than
    /// the typed value (warnings, notes, a report's reason field). Each
    /// cause appears once.
    pub fn chain(&self) -> String {
        let mut text = self.to_string();
        let mut source = std::error::Error::source(self);
        while let Some(cause) = source {
            text.push_str(": ");
            text.push_str(&cause.to_string());
            source = cause.source();
        }
        text
    }
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_cause_once(error: Error, cause: &str) {
        let text = format!("{:#}", anyhow::Error::from(error));
        assert_eq!(text.matches(cause).count(), 1, "{text}");
    }

    #[test]
    fn gate_display_states_the_fact_and_the_remedy_advises() {
        for gate in [
            Gate::FreezeLost,
            Gate::JournalNotEmpty,
            Gate::BeforePublish,
            Gate::Unstable,
        ] {
            let fact = gate.to_string();
            let remedy = gate.remedy();
            assert!(!fact.is_empty(), "{gate:?}");
            assert!(!remedy.is_empty(), "{gate:?}");
            // The remedy is separate advice, never part of the fact.
            assert_ne!(fact, remedy, "{gate:?}");
        }
        assert_eq!(
            Gate::FreezeLost.to_string(),
            "the image is mounted or the guest freeze was lost (needs_recovery is set)"
        );
        assert_eq!(
            Gate::JournalNotEmpty.to_string(),
            "the journal is not empty"
        );
        assert_eq!(
            Gate::Unstable.to_string(),
            "paths changed while they were being read"
        );
        assert_eq!(
            Gate::BeforePublish.to_string(),
            "the wrapper's freeze lease is gone"
        );
    }

    #[test]
    fn is_retryable_only_for_a_lost_freeze() {
        assert!(Error::Refused(Gate::FreezeLost).is_retryable());
        for error in [
            Error::Refused(Gate::JournalNotEmpty),
            Error::Refused(Gate::Unstable),
            Error::Refused(Gate::BeforePublish),
            Error::InvalidInput(String::new()),
            Error::GitUnavailable,
        ] {
            assert!(!error.is_retryable(), "{error:?}");
        }
    }

    #[test]
    fn no_cause_is_printed_twice() {
        assert_cause_once(Error::InvalidInput("bad input CAUSE".to_owned()), "CAUSE");
        assert_cause_once(Error::NotFound("missing CAUSE".to_owned()), "CAUSE");
        assert_cause_once(Error::NoSpace, "the image is too small");
        assert_cause_once(
            Error::Io {
                context: "cannot open out.img".to_owned(),
                source: io::Error::other("CAUSE"),
            },
            "CAUSE",
        );
        assert_cause_once(Error::UnsupportedImage("feature CAUSE".to_owned()), "CAUSE");
        assert_cause_once(
            Error::InconsistentImage("counter CAUSE".to_owned()),
            "CAUSE",
        );
        assert_cause_once(Error::Refused(Gate::FreezeLost), "freeze was lost");
        assert_cause_once(
            Error::UuidMismatch(UuidMismatch {
                expected: "a".repeat(32),
                found: "b".repeat(32),
            }),
            "does not match the tracking sidecar",
        );
        assert_cause_once(Error::TrackingRefused("label CAUSE".to_owned()), "CAUSE");
        assert_cause_once(
            Error::TrackingFailed {
                leftover_refs: Vec::new(),
                image_removed: true,
                source: anyhow::anyhow!("sidecar CAUSE"),
            },
            "CAUSE",
        );
        assert_cause_once(Error::GitUnavailable, "git is not available");
        assert_cause_once(Error::Oci(anyhow::anyhow!("layer CAUSE")), "CAUSE");
        assert_cause_once(Error::Internal(anyhow::anyhow!("inner CAUSE")), "CAUSE");
    }

    #[test]
    fn an_internal_error_keeps_its_anyhow_chain() {
        let error = Error::Internal(anyhow::anyhow!("the cause").context("the outer context"));
        let text = format!("{:#}", anyhow::Error::from(error));
        assert_eq!(text, "the outer context: the cause");
    }

    #[test]
    fn chain_carries_every_anyhow_context() {
        let nested = || {
            anyhow::anyhow!("the root cause")
                .context("the middle context")
                .context("the outer context")
        };
        // `Internal` is transparent, so its display is the anyhow error's
        // own outermost context; the source walk has to reach the contexts
        // below it rather than stopping at the adapter.
        let cases = [
            (
                Error::Internal(nested()),
                "the outer context: the middle context: the root cause",
            ),
            (
                Error::Oci(nested()),
                "OCI import failed: the outer context: the middle context: the root cause",
            ),
            (
                Error::TrackingFailed {
                    leftover_refs: Vec::new(),
                    image_removed: true,
                    source: nested(),
                },
                "tracking failed: the outer context: the middle context: the root cause",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.chain(), expected);
        }
    }

    #[test]
    fn a_wrapped_anyhow_context_is_printed_once() {
        let nested = || {
            anyhow::anyhow!("the root cause")
                .context("the middle context")
                .context("the outer context")
        };
        for error in [
            Error::Oci(nested()),
            Error::TrackingFailed {
                leftover_refs: Vec::new(),
                image_removed: false,
                source: nested(),
            },
        ] {
            let text = format!("{:#}", anyhow::Error::from(error));
            assert_eq!(text.matches("the root cause").count(), 1, "{text}");
            assert_eq!(text.matches("the middle context").count(), 1, "{text}");
            assert_eq!(text.matches("the outer context").count(), 1, "{text}");
        }
    }
}
