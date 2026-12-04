//! The create-time orchestration of folder tracking: the checks that run
//! before the output is truncated (old-image gates, overlap, repository
//! discovery, the dirty check, the label), the retirement of an old
//! image's tracking, and the base refs and sidecar written once the
//! image exists.
//!
//! Nothing here writes to the terminal: every warning goes to the
//! caller's [`Reporter`], and results the caller renders (the final
//! snapshot's outcomes, the baseline lines, notes) travel in the returned
//! structs.

use super::{
    Mapping, MappingKind, canonical_normalized,
    commit::{self, BaseOptions},
    events::{Reporter, Warning},
    normalize_host_path, relative_to, same_repository,
    sidecar::{self, RepoRecord, Sidecar},
    snapshot::{self, RepoOutcome, SnapshotOptions},
    unix_now,
};
use crate::error::{Error, Gate, LeftoverRef};
use crate::ext4::reader::ImageReader;
use crate::host::git::{self, Repo};
use anyhow::{Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// One `--add` source whose imported content may be tracked, already
/// classified by the caller: the host source, the image-side target it
/// lands at, and whether it is a directory. A library type, so the
/// library never sees the CLI's own addition parsing.
pub struct TrackedSource {
    pub source: PathBuf,
    pub target: String,
    pub is_dir: bool,
}

/// The create-time tracking switches, bundled to keep the create flow
/// callable.
#[derive(Debug, Default)]
pub struct TrackingFlags {
    /// Whether the user asked for tracking at all. Without it nothing
    /// below the old-image gates runs — no git call, no dirty check, no
    /// base refs, no sidecar — while the gates and the retirement of an
    /// existing sidecar keep working.
    pub track: bool,
    pub label: Option<String>,
    pub include_ignored: bool,
    pub replace_mounted: bool,
    /// Discard the old image's unsnapshotted changes instead of refusing to
    /// re-create when the final snapshot cannot publish.
    pub discard_unsnapshotted: bool,
}

/// The tracking state `create` carries between its pure checks and the
/// base refs written after the image exists.
#[derive(Debug)]
pub struct TrackingPrepared {
    label: String,
    include_ignored: bool,
    /// Every `--add` mapping; untracked ones carry `repo: None`.
    mappings: Vec<Mapping>,
    /// The repositories to write a base ref into, in mapping order.
    repos: Vec<PendingRepo>,
}

impl TrackingPrepared {
    /// The tracking label the image will use.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether files git ignores are part of the baseline.
    pub fn include_ignored(&self) -> bool {
        self.include_ignored
    }

    /// Every `--add` mapping, untracked ones included (`repo: None`).
    pub fn mappings(&self) -> &[Mapping] {
        &self.mappings
    }

    /// The repositories that need a base ref, in mapping order.
    pub fn repos(&self) -> &[PendingRepo] {
        &self.repos
    }
}

/// One repository discovered through the mappings. Its root is
/// normalized like the mapping host paths, so it compares equal to the
/// `Mapping::repo` that produced it.
#[derive(Debug)]
pub struct PendingRepo {
    root: String,
    dirty_at_create: bool,
}

impl PendingRepo {
    /// The repository root, normalized like the mapping host paths.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Whether the working tree was dirty at create time, which blocks
    /// `cherry-pick` until the user commits or stashes.
    pub fn dirty_at_create(&self) -> bool {
        self.dirty_at_create
    }
}

/// The output's existing sidecar, with whether it actually describes
/// this output's image: a foreign sidecar owns no refs here.
#[derive(Debug)]
pub struct OldTracking {
    sidecar: Sidecar,
    foreign: bool,
}

/// The create-time tracking checks that run before the output is
/// truncated: the two-sided overlap check, repo discovery, the dirty
/// check with the artifact advisory, and the label. A returned `None`
/// means this image is not tracked (no `--add`, no git, overlapping
/// targets, or every mapping outside a repository). The old sidecar is
/// handed back so the caller can retire it after the network work —
/// a registry pull failure must leave the old image exactly as it was,
/// still tracked.
pub(crate) fn prepare_tracking(
    sources: &[TrackedSource],
    output: &Path,
    flags: &TrackingFlags,
    reporter: &mut Reporter,
) -> Result<(Option<TrackingPrepared>, Option<OldTracking>), Error> {
    let sidecar_path = Sidecar::path_for(output);
    let old_sidecar = if sidecar_path.exists() {
        Some(Sidecar::load(output)?)
    } else {
        None
    };
    // The old image's refusals gate every path from here on, including
    // the ones that cannot track: without this, a missing git would let a
    // live tracked image be truncated with no mounted check at all.
    let ownership = check_old_image_state(output, old_sidecar.as_ref(), flags)?;
    let old_tracking = old_sidecar.map(|sidecar| OldTracking {
        sidecar,
        foreign: matches!(ownership, SidecarOwnership::Foreign { .. }),
    });
    if let SidecarOwnership::Foreign { found, expected } = ownership {
        reporter.warn(Warning::ForeignSidecar {
            image: output.to_path_buf(),
            recorded: expected,
            found,
        });
    }
    // A final snapshot needs git, and git availability cannot change during
    // the run, so refuse before a --from pull downloads gigabytes that the
    // retirement would then throw away. The retirement repeats the check:
    // it is the one that must never truncate the image without a snapshot.
    if output.exists()
        && old_tracking.as_ref().is_some_and(|old| !old.foreign)
        && !flags.discard_unsnapshotted
        && !git::git_available()
    {
        return Err(no_git_refusal());
    }

    if !flags.track {
        // Tracking is opt-in: without the flag, create only writes the
        // image. The gates above still ran (they need no git), and an
        // existing sidecar is still retired by the caller.
        return Ok((None, old_tracking));
    }
    if sources.is_empty() {
        // No --add content: nothing to track, but an existing sidecar
        // still has to be retired with its refs.
        return Ok((None, old_tracking));
    }
    if !git::git_available() {
        reporter.warn(Warning::GitNotOnPath {
            image: output.to_path_buf(),
        });
        return Ok((None, old_tracking));
    }

    // Step 1: overlap — image side and host side. Overlaps disable
    // tracking but do not fail the create.
    let image_overlap = sources.iter().any(|a| {
        sources
            .iter()
            .any(|b| a.target != b.target && relative_to(&a.target, &b.target).is_some())
    });
    if image_overlap {
        reporter.warn(Warning::OverlappingTargets {
            image: output.to_path_buf(),
        });
        return Ok((None, old_tracking));
    }

    // Step 2: repository discovery per mapping.
    let mut mappings: Vec<Mapping> = Vec::new();
    let mut untracked = Vec::new();
    for source in sources {
        let repo = match git::discover_repo(&source.source)? {
            Some(repo) => Some(repo),
            None => {
                untracked.push(source.source.clone());
                None
            }
        };
        let (repo, repo_relative) = match &repo {
            Some(repo) => match repo_relative_path(&source.source, &repo.root) {
                Some(repo_relative) => (Some(normalize_host_path(&repo.root)), repo_relative),
                // A drive alias (Windows `subst`) that git and
                // `fs::canonicalize` spell differently would otherwise
                // turn the whole host path into a bogus git path.
                None => {
                    reporter.warn(Warning::MappingOutsideRepository {
                        source: source.source.clone(),
                        repository: repo.root.clone(),
                    });
                    (None, String::new())
                }
            },
            None => (None, String::new()),
        };
        mappings.push(Mapping {
            host: normalize_host_path(&source.source),
            image: source.target.clone(),
            kind: if source.is_dir {
                MappingKind::Dir
            } else {
                MappingKind::File
            },
            repo,
            repo_relative,
        });
    }
    for source in untracked {
        reporter.warn(Warning::MappingNotInRepository { source });
    }
    let host_overlap = mappings.iter().enumerate().any(|(a, first)| {
        mappings.iter().enumerate().any(|(b, second)| {
            a < b
                && first.repo.is_some()
                && first.repo == second.repo
                && (relative_to(&second.repo_relative, &first.repo_relative).is_some()
                    || relative_to(&first.repo_relative, &second.repo_relative).is_some())
        })
    });
    if host_overlap {
        reporter.warn(Warning::OverlappingHostPaths {
            image: output.to_path_buf(),
        });
        return Ok((None, old_tracking));
    }
    if !mappings.iter().any(|mapping| mapping.repo.is_some()) {
        // Every mapping is outside a repository: nothing to track, and
        // the notes above already said so.
        return Ok((None, old_tracking));
    }

    // Step 3: the dirty check (never writing the index) and the
    // artifact-directory advisory, per repository.
    let mut repos: Vec<PendingRepo> = Vec::new();
    for mapping in &mappings {
        let Some(root) = &mapping.repo else {
            continue;
        };
        if repos.iter().any(|repo| &repo.root == root) {
            continue;
        }
        let repo = Repo::at(root);
        let subtrees: Vec<String> = mappings
            .iter()
            .filter(|m| m.repo.as_deref() == Some(root.as_str()))
            .map(|m| m.repo_relative.clone())
            .filter(|path| !path.is_empty())
            .collect();
        let dirty = !repo.dirty_paths(&subtrees)?.is_empty();
        if dirty {
            reporter.warn(Warning::DirtyAtCreate { repo: root.clone() });
        }
        advise_artifact_directories(&repo, &mappings, root, reporter);
        repos.push(PendingRepo {
            root: root.clone(),
            dirty_at_create: dirty,
        });
    }

    // Step 4: the label. An explicit --label is validated — the user
    // chose it — while the default is derived by transformation, so an
    // image named "My Repo.img" or "con.img" never fails a create over
    // its own file name. Refs the old sidecar owns are moved away by the
    // retirement below, so they do not collide — but only in the
    // repositories that sidecar actually tracked, and never when the
    // sidecar is foreign: in any other case a same-named ref belongs to a
    // different image and must collide.
    let label = match flags.label.as_deref() {
        Some(label) => sidecar::sanitize_label(label)?,
        None => sidecar::derived_label(&default_label(output)),
    };
    for repo in &repos {
        let handle = Repo::at(&repo.root);
        // A foreign sidecar owns no refs, so it exempts nothing: a
        // same-named ref then belongs to a different image and collides.
        let owned_by_old_sidecar = old_tracking
            .as_ref()
            .filter(|old| !old.foreign)
            .is_some_and(|old| {
                old.sidecar.label == label
                    && old
                        .sidecar
                        .repos
                        .iter()
                        .any(|record| same_repository(&record.root, &repo.root))
            });
        if handle.label_in_use(&label)? && !owned_by_old_sidecar {
            return Err(Error::TrackingRefused(format!(
                "label {label} is in use in {}; choose another label",
                handle.root.display()
            )));
        }
    }

    Ok((
        Some(TrackingPrepared {
            label,
            include_ignored: flags.include_ignored,
            mappings,
            repos,
        }),
        old_tracking,
    ))
}

/// Adds the old-image/sidecar context to a reader failure while keeping
/// its classification: an [`Error::Io`] stays I/O, an unsupported or
/// inconsistent image stays so, and only the context text is added.
fn with_old_image_context(output: &Path, error: Error) -> Error {
    let context = format!(
        "cannot inspect the old image {} while the sidecar {} still records its \
         tracked folders; stop the process using the image or restore it, or \
         delete the sidecar if its tracking is no longer needed",
        output.display(),
        Sidecar::path_for(output).display()
    );
    match error {
        Error::Io {
            context: inner,
            source,
        } => Error::Io {
            context: format!("{context}: {inner}"),
            source,
        },
        Error::UnsupportedImage(message) => {
            Error::UnsupportedImage(format!("{message} ({context})"))
        }
        Error::InconsistentImage(message) => {
            Error::InconsistentImage(format!("{message} ({context})"))
        }
        Error::Internal(source) => Error::Internal(source.context(context)),
        other => other,
    }
}

/// The label an image gets when `--label` is absent: its file name
/// without the extension, so `out.img` tracks as `out`.
fn default_label(output: &Path) -> String {
    output.file_stem().map_or_else(
        || output.to_string_lossy().into_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    )
}

/// The host source's path relative to its repository root, normalized;
/// empty when the source is the root. Both sides are canonicalized
/// first, so a drive alias that git and `fs::canonicalize` spell
/// differently still strips. `None` when the source cannot be placed
/// under the root: the caller then leaves the mapping untracked rather
/// than writing the whole host path as a git path.
fn repo_relative_path(source: &Path, repo_root: &Path) -> Option<String> {
    let source = canonical_normalized(source);
    let root = canonical_normalized(repo_root);
    let relative = source.strip_prefix(&root)?;
    if relative.is_empty() {
        return Some(String::new());
    }
    // The separator check keeps a shared name prefix (`repo2` under
    // `repo`) from becoming a relative path, except at a drive/root
    // whose normalized form already ends in `/`.
    let relative = if root.ends_with('/') {
        relative
    } else {
        relative.strip_prefix('/')?
    };
    Some(relative.to_owned())
}

/// Well-known artifact directories the advisory looks for: display only,
/// because the repository's declared policy is the only policy.
const ARTIFACT_DIRECTORIES: [&str; 6] = [
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".venv",
];

fn advise_artifact_directories(
    repo: &Repo,
    mappings: &[Mapping],
    root: &str,
    reporter: &mut Reporter,
) {
    for mapping in mappings.iter().filter(|m| m.repo.as_deref() == Some(root)) {
        if mapping.kind != MappingKind::Dir {
            continue;
        }
        for name in ARTIFACT_DIRECTORIES {
            let host_dir = Path::new(&mapping.host).join(name);
            if !host_dir.is_dir() {
                continue;
            }
            let repo_relative = if mapping.repo_relative.is_empty() {
                name.to_owned()
            } else {
                format!("{}/{}", mapping.repo_relative, name)
            };
            let ignored = repo.is_ignored(&repo_relative).unwrap_or(false);
            let tracked = repo.tracked_in_head(&repo_relative).unwrap_or(false);
            if !ignored && !tracked {
                reporter.warn(Warning::ArtifactDirectoryNotIgnored {
                    repo: root.to_owned(),
                    directory: name.to_owned(),
                });
            }
        }
    }
}

/// Whether the output's existing sidecar describes this output's image.
#[derive(Debug)]
enum SidecarOwnership {
    /// No sidecar, no image to compare against, or a matching UUID: the
    /// refs it lists belong to this image.
    Owned,
    /// The sidecar records a different image's UUID — a copied sidecar or
    /// a wrapper mix-up. Its refs are not this image's and are never
    /// moved or discarded.
    Foreign { found: String, expected: String },
}

/// The state and refusal that guard the output's existing tracked state:
/// the mounted check, the UUID ownership check, and the journal check
/// that a `--replace-mounted` crash cannot pass. These run before every
/// path through `prepare_tracking` — including the ones that cannot track
/// (no `--add`, no git) — because truncating a mounted image must never
/// happen silently. Needs no git: only the image and the sidecar are
/// read.
fn check_old_image_state(
    output: &Path,
    old_sidecar: Option<&Sidecar>,
    flags: &TrackingFlags,
) -> Result<SidecarOwnership, Error> {
    let Some(sidecar) = old_sidecar else {
        return Ok(SidecarOwnership::Owned);
    };
    // The state check runs before anything is published: taking a final
    // snapshot of a live filesystem first would be reading torn state.
    if output.exists() {
        // A corrupt or busy image fails safe, but the raw reader error
        // never mentions the sidecar that is keeping the gate closed; a
        // user with an unrecoverable image needs the manual way out. The
        // reader's classification is preserved: a busy or unreadable file
        // must not be reported as corrupt metadata.
        let (reader, state) =
            ImageReader::open(output).map_err(|error| with_old_image_context(output, error))?;
        if state.mounted && !flags.replace_mounted {
            // A journal with unreplayed transactions needs the kernel to
            // replay it before any override can publish; naming the wrong
            // remedy would send the user through the pull to a second
            // refusal.
            let gate = if state.journal_empty {
                Gate::FreezeLost
            } else {
                Gate::JournalNotEmpty
            };
            return Err(Error::Refused(gate));
        }
        // A sidecar whose UUID does not match the image describes another
        // image's tracking: refusing to re-create over it would block on
        // work this image never held, while retiring its refs would
        // destroy another image's history. It is reported and ignored.
        let found = sidecar::uuid_hex(&reader.fs_uuid());
        if found != sidecar.image_uuid {
            return Ok(SidecarOwnership::Foreign {
                found,
                expected: sidecar.image_uuid.clone(),
            });
        }
        // A crash override says the VM is dead, but it cannot replay a
        // journal: the final snapshot would refuse after the network
        // pull, so refuse now instead of downloading gigabytes first.
        if flags.replace_mounted && !state.journal_empty && !flags.discard_unsnapshotted {
            return Err(Error::Refused(Gate::JournalNotEmpty));
        }
        return Ok(SidecarOwnership::Owned);
    }
    Ok(SidecarOwnership::Owned)
}

/// What retiring the old tracking state did, for a wrapper that drives
/// create as a library and chains the published commits without parsing
/// the printed report.
#[derive(Debug, Default)]
pub struct RetiredTracking {
    /// The old image's tracking label, for the caller's report.
    pub label: String,
    /// The snapshot driver's outcome when it ran. `Some` even when a
    /// repository failed and the run was allowed to continue only by
    /// `--discard-unsnapshotted`, so a caller must check
    /// [`snapshot::SnapshotOutcome::failure`] rather than trust the
    /// presence of the outcome. `None` when no snapshot ran at all: a
    /// missing image, no git, or a run-level refusal that was discarded.
    pub snapshot: Option<snapshot::SnapshotOutcome>,
    /// The refs moved to `previous/<unix-ts>/`, as `(ref, sha)` pairs. A
    /// run without git leaves them in place, so this is empty there.
    pub previous: Vec<(String, String)>,
}

/// Retires the output's existing tracked state before the image is
/// truncated: a final snapshot of the old image is appended to the label's
/// chain first, so the work an agent did inside the VM is not lost, and
/// then the label's refs move to `previous/<unix-ts>/` and the old sidecar
/// is removed.
///
/// The final snapshot is taken after the network work and before the
/// output is opened, and any refusal leaves the old image byte-identical
/// and still tracked. When the snapshot cannot publish — a mounted image,
/// a non-empty journal, an unstable image, a failed repository — the
/// re-create is refused unless the user passes `--discard-unsnapshotted`,
/// which drops the unsnapshotted changes and retires the refs anyway.
/// Publication is not atomic across repositories: a repository that
/// published before another failed keeps its commit, and a retry finds it
/// unchanged. Without git nothing can be snapshotted: the run refuses
/// unless the user discards, and with it warns and leaves the refs in
/// place.
///
/// A missing image has nothing to snapshot, so its refs are simply moved
/// away. A foreign sidecar describes another image's tracking, so only its
/// file goes — its refs are never moved.
pub(crate) fn retire_old_tracking(
    output: &Path,
    old: Option<&OldTracking>,
    flags: &TrackingFlags,
    reporter: &mut Reporter,
) -> Result<RetiredTracking, Error> {
    let Some(old) = old else {
        return Ok(RetiredTracking::default());
    };
    if old.foreign {
        remove_tracking_files(output, reporter)?;
        return Ok(RetiredTracking::default());
    }
    let sidecar = &old.sidecar;
    if !output.exists() {
        // A deleted image cannot be read, so there is no final snapshot;
        // the refs are still retired so a later create is not blocked.
        let previous = if git::git_available() {
            move_label_refs_to_previous(sidecar, reporter)?
        } else {
            warn_refs_left_in_place(output, sidecar, reporter);
            Vec::new()
        };
        remove_tracking_files(output, reporter)?;
        return Ok(RetiredTracking {
            label: sidecar.label.clone(),
            snapshot: None,
            previous,
        });
    }
    if !git::git_available() {
        if !flags.discard_unsnapshotted {
            return Err(no_git_refusal());
        }
        warn_refs_left_in_place(output, sidecar, reporter);
        announce_discard(output, reporter);
        remove_tracking_files(output, reporter)?;
        return Ok(RetiredTracking {
            label: sidecar.label.clone(),
            ..RetiredTracking::default()
        });
    }

    // The final snapshot publishes the agent's work before the image is
    // truncated. `crash_recovery_ok` carries `--replace-mounted` into the
    // gate: a crash with an empty journal is the marker of a dead VM, not
    // a lost freeze.
    let options = final_snapshot_options(output, flags.replace_mounted)?;
    let (snapshot, refused) = match snapshot::snapshot(output, &options) {
        Ok(outcome) => {
            // Warn from the outcome, not the pre-pull state: only the run
            // itself knows whether the crash override actually suppressed
            // the freeze gate, and the note in the history must not
            // disagree with the terminal. A cleanly unmounted image keeps
            // its proof even when the flag is set; warning on every
            // re-create would train the user to ignore the real one.
            if outcome.crash_recovered {
                reporter.warn(Warning::FinalSnapshotWithoutFreeze {
                    image: output.to_path_buf(),
                });
            }
            // Every repository that published or had nothing to do is
            // reported by the caller from the returned outcome: publication
            // is not atomic across repositories, so a later failure does
            // not undo an earlier publication.
            let refused = outcome_failure_reason(&outcome);
            (Some(outcome), refused)
        }
        Err(error) => (None, Some(error_reason(&error))),
    };
    if let Some(reason) = refused {
        // The reason is neutral library text: it carries the remedy for a
        // journal or freeze problem, while the CLI adds the flag that
        // overrides the refusal.
        if !flags.discard_unsnapshotted {
            // Publication is not atomic across repositories: name the ones
            // that kept their final snapshot, so a refusal over one
            // repository does not hide another's published commit.
            let published: Vec<String> = snapshot
                .as_ref()
                .map(|outcome| {
                    outcome
                        .repos
                        .iter()
                        .filter_map(|report| match &report.outcome {
                            RepoOutcome::Published(sha) => {
                                Some(format!("{sha} in {}", report.root))
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let published = if published.is_empty() {
                ", and no repository published its final snapshot".to_owned()
            } else {
                format!(
                    "; the final snapshot was published in {}",
                    published.join(", ")
                )
            };
            return Err(Error::TrackingRefused(format!(
                "cannot take a final snapshot of {} before re-creating it: {reason}. \
                 The old image and its sidecar stay in place{published}; retry once \
                 the snapshot can publish, or discard the unsnapshotted changes",
                output.display()
            )));
        }
        // The discard override covers a failed publish, never a live image
        // or another image's sidecar. Between the pre-pull check and now
        // the VM may have mounted the image, or another process may have
        // replaced it, so re-run the pre-truncation gates before trusting
        // the override with the file. This is the only extra open, on the
        // failure-plus-discard path.
        match check_old_image_state(output, Some(sidecar), flags)? {
            SidecarOwnership::Foreign { found, expected } => {
                reporter.warn(Warning::ForeignSidecar {
                    image: output.to_path_buf(),
                    recorded: expected,
                    found,
                });
                remove_tracking_files(output, reporter)?;
                return Ok(RetiredTracking::default());
            }
            SidecarOwnership::Owned => {}
        }
        if snapshot.is_some() {
            reporter.warn(Warning::FinalSnapshotFailed {
                image: output.to_path_buf(),
                reason,
            });
        } else {
            reporter.warn(Warning::FinalSnapshotNotTaken {
                image: output.to_path_buf(),
                reason,
            });
        }
        announce_discard(output, reporter);
    }
    let previous = move_label_refs_to_previous(sidecar, reporter)?;
    remove_tracking_files(output, reporter)?;
    Ok(RetiredTracking {
        label: sidecar.label.clone(),
        snapshot,
        previous,
    })
}

/// The final snapshot's failure reason, with each fired gate's remedy
/// appended next to the repository that fired it: [`Gate::Display`] states
/// the fact only, so the guest-side advice has to be carried separately, and
/// a remedy collected at the tail of the message would be detached from the
/// repository it belongs to when more than one failed.
///
/// [`snapshot::SnapshotOutcome::failure`] aggregates the same facts without
/// remedies for callers that only need the error, so the per-repository
/// wording is repeated here rather than post-processed.
fn outcome_failure_reason(outcome: &snapshot::SnapshotOutcome) -> Option<String> {
    let problems: Vec<String> = outcome
        .repos
        .iter()
        .filter_map(|report| match &report.outcome {
            RepoOutcome::Failed(failure) => {
                let mut problem = format!("{}: {failure}", report.root);
                let remedies = failure.remedies();
                if !remedies.is_empty() {
                    problem.push_str("; ");
                    problem.push_str(&remedies.join("; "));
                }
                Some(problem)
            }
            RepoOutcome::Concurrent => Some(format!(
                "{}: head moved while the snapshot was being built",
                report.root
            )),
            RepoOutcome::Published(_) | RepoOutcome::NoChanges | RepoOutcome::Planned(_) => None,
        })
        .collect();
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "{} of {} repositories did not snapshot: {}",
        problems.len(),
        outcome.repos.len(),
        problems.join("; ")
    ))
}

/// Why a run-level snapshot error happened, with a refused gate's remedy.
fn error_reason(error: &Error) -> String {
    let mut reason = error.chain();
    if let Error::Refused(gate) = error {
        reason.push_str("; ");
        reason.push_str(gate.remedy());
    }
    reason
}

/// Why an owned sidecar cannot be retired on a machine without git: no
/// final snapshot and no ref move are possible, so only an explicit
/// discard can proceed.
fn no_git_refusal() -> Error {
    Error::GitUnavailable
}

/// The final snapshot's switches: the `snapshot` verb's defaults, with the
/// image bounding what one run may stream and the crash-recovery override
/// coming from `--replace-mounted`.
fn final_snapshot_options(image: &Path, crash_recovery_ok: bool) -> Result<SnapshotOptions> {
    let image_bytes = fs::metadata(image)
        .with_context(|| {
            format!(
                "cannot read {}: no final snapshot is possible",
                image.display()
            )
        })?
        .len();
    Ok(SnapshotOptions {
        max_blob_bytes: snapshot::DEFAULT_MAX_BLOB_BYTES,
        max_total_bytes: image_bytes,
        unix_time: unix_now(),
        allow_unstable: false,
        ignore_uuid: false,
        crash_recovery_ok,
        before_publish: None,
        after_build: None,
        dry_run: false,
    })
}

/// Moves the old label's refs to `previous/<unix-ts>/` and returns them
/// as `(ref, sha)` pairs, so the caller can show that the agent's last
/// commit stays recoverable after the image itself is destroyed.
fn move_label_refs_to_previous(
    sidecar: &Sidecar,
    reporter: &mut Reporter,
) -> Result<Vec<(String, String)>> {
    let timestamp = unix_now();
    let mut previous = Vec::new();
    for record in &sidecar.repos {
        // A checkout that was deleted or is offline has no refs to move;
        // say so instead of spawning git against it.
        if !Path::new(&record.root).is_dir() {
            reporter.warn(Warning::RepositoryMissing {
                root: record.root.clone(),
                label: sidecar.label.clone(),
            });
            continue;
        }
        let repo = Repo::at(&record.root);
        previous.extend(repo.move_label_refs_to_previous(&sidecar.label, timestamp)?);
    }
    Ok(previous)
}

fn warn_refs_left_in_place(output: &Path, sidecar: &Sidecar, reporter: &mut Reporter) {
    reporter.warn(Warning::RefsLeftInPlace {
        image: output.to_path_buf(),
        label: sidecar.label.clone(),
    });
}

fn announce_discard(output: &Path, reporter: &mut Reporter) {
    reporter.warn(Warning::DiscardingUnsnapshotted {
        image: output.to_path_buf(),
    });
}

/// Removes the old sidecar and the snapshot report derived from it. The
/// report names the old image's UUID, label and head SHAs, so leaving it
/// after the truncation would present a destroyed image as current; it is
/// derived data, though, so a removal failure is a warning rather than a
/// failed create.
fn remove_tracking_files(output: &Path, reporter: &mut Reporter) -> Result<()> {
    let report = snapshot::report::path_for(output);
    match fs::remove_file(&report) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => reporter.warn(Warning::StaleReportNotRemoved {
            path: report,
            reason: error.to_string(),
        }),
    }
    fs::remove_file(Sidecar::path_for(output)).map_err(|error| {
        anyhow::anyhow!(
            "cannot remove the old sidecar {}: {error}",
            Sidecar::path_for(output).display()
        )
    })
}

/// Deletes the base refs this run created, by SHA, and returns them as
/// [`LeftoverRef`]s when a delete fails.
///
/// Deleting by SHA means a foreign ref that happens to carry the same
/// name, or a ref that moved after this run wrote it, is never removed.
/// Each failure is also warned through the reporter with git's reason.
fn remove_created_base_refs(
    repos: &[commit::RepoBase],
    reference: &str,
    reporter: &mut Reporter,
) -> Vec<LeftoverRef> {
    let mut leftover_refs = Vec::new();
    for base in repos {
        let owned = [(reference.to_owned(), base.base_commit.clone())];
        if let Err(cleanup) = Repo::at(&base.root).delete_refs_exact(&owned) {
            // The one failure that leaves state behind: report each ref,
            // so a retry can delete it by SHA.
            reporter.warn(Warning::PartialRefCleanup {
                repo: base.root.clone(),
                reason: format!("{reference} at {}: {cleanup:#}", base.base_commit),
            });
            leftover_refs.push(LeftoverRef {
                repo: PathBuf::from(&base.root),
                name: reference.to_owned(),
                sha: base.base_commit.clone(),
            });
        }
    }
    leftover_refs
}

/// What [`finish_tracking`] wrote, for the API's create report.
#[derive(Debug)]
pub struct FinishedTracking {
    pub sidecar_path: PathBuf,
    pub label: String,
    pub repos: Vec<FinishedRepo>,
    /// Human-readable notes the baseline recorded.
    pub notes: Vec<String>,
    /// How long writing the refs and the sidecar took.
    pub elapsed: Duration,
}

/// One repository's base ref, as written by [`finish_tracking`].
#[derive(Debug)]
pub struct FinishedRepo {
    pub root: String,
    pub base_commit: String,
    pub dirty_at_create: bool,
}

/// Steps 6 and 7: the base refs (one commit per repository, parented on
/// HEAD) and the sidecar.
///
/// A failed ref write is rolled back by [`commit::write_base_refs`] and
/// reported as [`Error::TrackingFailed`] with no leftover refs. A sidecar
/// write that fails after the refs exist removes those refs by SHA, so a
/// foreign ref of the same name is never touched; when that removal fails
/// too, the error's `leftover_refs` names exactly what remains.
pub(crate) fn finish_tracking(
    output: &Path,
    uuid: [u8; 16],
    prepared: &TrackingPrepared,
    image_size_mib: usize,
    reporter: &mut Reporter,
) -> Result<FinishedTracking, Error> {
    let started = Instant::now();
    let options = BaseOptions {
        label: prepared.label.clone(),
        include_ignored: prepared.include_ignored,
        // The image is the only source of the bytes, so it bounds them:
        // a sparse or crafted file cannot make the run stream more than
        // an image's worth of data.
        max_blob_bytes: snapshot::DEFAULT_MAX_BLOB_BYTES,
        max_total_bytes: image_size_mib as u64 * 1024 * 1024,
        unix_time: unix_now(),
    };
    // write_base_refs removes the refs it created before failing, so
    // there is nothing left to clean up here.
    let outcome =
        commit::write_base_refs(output, &prepared.mappings, &options).map_err(|source| {
            Error::TrackingFailed {
                leftover_refs: Vec::new(),
                image_removed: false,
                source,
            }
        })?;
    // Announcing the baseline waits for the sidecar: it is the sidecar
    // that publishes the refs, so a failed write must not leave the user
    // reading about a baseline that is then removed again.
    let baseline_elapsed = started.elapsed();
    let mut records: Vec<RepoRecord> = Vec::new();
    let mut by_root: Vec<(String, String)> = Vec::new();
    for base in &outcome.repos {
        by_root.push((base.root.clone(), base.base_commit.clone()));
    }
    for repo in &prepared.repos {
        // Both lists derive from the same mappings, so a missing base is
        // a write_base_refs bug. An empty base_commit in the sidecar
        // would be worse than failing: the snapshot layer would treat it
        // as a ref it can restore.
        let base_commit = by_root
            .iter()
            .find(|(root, _)| root == &repo.root)
            .map(|(_, sha)| sha.clone())
            .expect("every prepared repository has a base commit");
        records.push(RepoRecord {
            root: repo.root.clone(),
            base_commit,
            dirty_at_create: repo.dirty_at_create,
        });
    }
    let finished_repos: Vec<FinishedRepo> = records
        .iter()
        .map(|record| FinishedRepo {
            root: record.root.clone(),
            base_commit: record.base_commit.clone(),
            dirty_at_create: record.dirty_at_create,
        })
        .collect();
    let sidecar = Sidecar {
        tool: format!("ext4kit {}", env!("CARGO_PKG_VERSION")),
        created_unix: options.unix_time,
        image_uuid: sidecar::uuid_hex(&uuid),
        label: prepared.label.clone(),
        include_ignored: prepared.include_ignored,
        mappings: prepared.mappings.clone(),
        repos: records,
    };
    if let Err(error) = sidecar.write(output) {
        // Remove the refs this run created, by SHA: a foreign ref that
        // happens to carry the same label must survive our failure. Each
        // repository gets only its own pair: update-ref transactions are
        // atomic, and one that names the same ref twice, or another
        // repository's SHA, fails as a whole and deletes nothing.
        let reference = format!("refs/ext4kit/{}/base", prepared.label);
        let leftover_refs = remove_created_base_refs(&outcome.repos, &reference, reporter);
        return Err(Error::TrackingFailed {
            leftover_refs,
            image_removed: false,
            source: error,
        });
    }
    Ok(FinishedTracking {
        sidecar_path: Sidecar::path_for(output),
        label: prepared.label.clone(),
        repos: finished_repos,
        notes: outcome.notes,
        elapsed: baseline_elapsed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::format::EXT4_FEATURE_INCOMPAT_RECOVER;
    use crate::host::git::test_support::repo_fixture;
    use crate::tracked::sidecar::RepoRecord;

    /// Writes a 16 MiB image at `path` and returns its filesystem UUID.
    /// `mounted` sets the journal's needs-recovery bit, the state a VM
    /// that still has the image open leaves behind.
    fn image(path: &Path, mounted: bool) -> [u8; 16] {
        let mut builder = crate::ext4::test_support::fresh_builder().unwrap();
        if mounted {
            builder.superblock.s_feature_incompat |= EXT4_FEATURE_INCOMPAT_RECOVER;
        }
        let uuid = builder.superblock.s_uuid;
        builder.write_to_file(path.to_str().unwrap()).unwrap();
        uuid
    }

    fn sidecar_of(image_uuid: &[u8; 16], label: &str) -> Sidecar {
        Sidecar {
            tool: "ext4kit test".to_owned(),
            created_unix: 0,
            image_uuid: sidecar::uuid_hex(image_uuid),
            label: label.to_owned(),
            include_ignored: false,
            mappings: Vec::new(),
            repos: Vec::new(),
        }
    }

    fn source(path: &Path, target: &str) -> TrackedSource {
        TrackedSource {
            source: path.to_owned(),
            target: target.to_owned(),
            is_dir: true,
        }
    }

    fn flags() -> TrackingFlags {
        TrackingFlags {
            track: true,
            ..Default::default()
        }
    }

    /// Runs one git command in `repo`; true on success.
    fn git(repo: &Repo, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(args)
            .output()
            .expect("git runs")
            .status
            .success()
    }

    fn head(repo: &Repo) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn refs(repo: &Repo) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["for-each-ref", "--format=%(refname)", "refs/ext4kit/"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn tracking_is_opt_in() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        let src = directory.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let (prepared, old) = prepare_tracking(
            &[source(&src, "/opt/src")],
            &output,
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(prepared.is_none());
        assert!(old.is_none());
    }

    #[test]
    fn no_sources_prepare_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        let (prepared, old) =
            prepare_tracking(&[], &output, &flags(), &mut Reporter::default()).unwrap();
        assert!(prepared.is_none());
        assert!(old.is_none());
    }

    #[test]
    fn an_owned_sidecar_hands_back_for_retirement() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        sidecar_of(&image(&output, false), "out")
            .write(&output)
            .unwrap();

        // The unsnapshotted work no longer blocks prepare: retirement takes
        // the final snapshot instead, so the sidecar is handed back with or
        // without --discard-unsnapshotted.
        for flags in [
            TrackingFlags::default(),
            TrackingFlags {
                discard_unsnapshotted: true,
                ..Default::default()
            },
        ] {
            let (prepared, old) =
                prepare_tracking(&[], &output, &flags, &mut Reporter::default()).unwrap();
            assert!(prepared.is_none());
            let old = old.expect("the old sidecar is handed back for retirement");
            assert_eq!(old.sidecar.label, "out");
            assert!(!old.foreign);
            assert!(Sidecar::path_for(&output).exists());
        }
    }

    #[test]
    fn a_sidecar_recording_another_image_owns_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        let _uuid = image(&output, false);
        sidecar_of(&[0x11; 16], "other").write(&output).unwrap();

        // The foreign check returns before any snapshot: the work this
        // sidecar describes is not this image's to discard.
        let (prepared, old) = prepare_tracking(
            &[],
            &output,
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(prepared.is_none());
        let old = old.expect("the foreign sidecar is reported");
        assert!(old.foreign);
        // Retirement removes the file; a foreign sidecar's refs are never
        // moved, so retirement needs no git at all.
        retire_old_tracking(
            &output,
            Some(&old),
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(!Sidecar::path_for(&output).exists());
    }

    #[test]
    fn a_mounted_old_image_is_refused_until_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        sidecar_of(&image(&output, true), "out")
            .write(&output)
            .unwrap();

        let error = prepare_tracking(
            &[],
            &output,
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Refused(Gate::FreezeLost)), "{error}");
        assert!(error.to_string().contains("mounted"), "{error}");
        // Discarding is not a way past the mounted gate.
        let discard = TrackingFlags {
            discard_unsnapshotted: true,
            ..Default::default()
        };
        assert!(prepare_tracking(&[], &output, &discard, &mut Reporter::default()).is_err());
        // --replace-mounted alone passes: the final snapshot treats the
        // crash marker as a dead VM, not a lost freeze.
        let replace = TrackingFlags {
            replace_mounted: true,
            ..Default::default()
        };
        let (prepared, old) =
            prepare_tracking(&[], &output, &replace, &mut Reporter::default()).unwrap();
        assert!(prepared.is_none());
        assert!(old.is_some());
    }

    #[test]
    fn retiring_without_an_old_sidecar_does_nothing() {
        let directory = tempfile::tempdir().unwrap();
        retire_old_tracking(
            &directory.path().join("out.img"),
            None,
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap();
    }

    /// A 16 MiB image holding the repository's `a.txt` at `/opt/src`, with
    /// its base ref and the sidecar create leaves behind.
    fn tracked_image(directory: &Path, repo: &Repo) -> PathBuf {
        use crate::ext4::{PosixMetadata, format::EXT4_ROOT_INO};

        let mut builder = crate::ext4::test_support::fresh_builder().unwrap();
        let meta = PosixMetadata::default();
        let opt = builder.mkdir(EXT4_ROOT_INO, "opt", None).unwrap();
        let src = builder.mkdir(opt, "src", None).unwrap();
        builder.add_file(src, "a.txt", b"a\n", &meta).unwrap();
        let image = directory.join("out.img");
        let uuid = builder.superblock.s_uuid;
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();

        let root = normalize_host_path(&repo.root);
        let mapping = Mapping {
            host: root.clone(),
            image: "/opt/src".to_owned(),
            kind: MappingKind::Dir,
            repo: Some(root.clone()),
            repo_relative: String::new(),
        };
        let options = BaseOptions {
            label: "out".to_owned(),
            include_ignored: false,
            max_blob_bytes: 1 << 20,
            max_total_bytes: 16 << 20,
            unix_time: 0,
        };
        let outcome =
            commit::write_base_refs(&image, std::slice::from_ref(&mapping), &options).unwrap();
        Sidecar {
            tool: "ext4kit test".to_owned(),
            created_unix: 0,
            image_uuid: sidecar::uuid_hex(&uuid),
            label: "out".to_owned(),
            include_ignored: false,
            mappings: vec![mapping],
            repos: vec![RepoRecord {
                root,
                base_commit: outcome.repos[0].base_commit.clone(),
                dirty_at_create: false,
            }],
        }
        .write(&image)
        .unwrap();
        image
    }

    /// Rewrites `/opt/src/a.txt` in the image, the agent work a final
    /// snapshot must capture.
    fn change_image_file(image: &Path) {
        use crate::ext4::Ext4ImageBuilder;

        let mut builder = Ext4ImageBuilder::open(image).unwrap();
        let directory = builder
            .resolve_directory("/opt/src")
            .unwrap()
            .expect("the directory was written");
        let ino = builder
            .lookup_dir_entry(directory, "a.txt")
            .unwrap()
            .expect("the file was written");
        builder
            .replace_file_contents(ino, &b"changed\n"[..], 8)
            .unwrap();
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();
    }

    #[test]
    fn retiring_publishes_a_final_snapshot_first() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let image = tracked_image(directory.path(), &repo);
        change_image_file(&image);
        let sidecar = Sidecar::load(&image).unwrap();

        let retired = retire_old_tracking(
            &image,
            Some(&OldTracking {
                sidecar,
                foreign: false,
            }),
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap();

        assert!(!Sidecar::path_for(&image).exists());
        // The structured result carries the commit a wrapper can chain on.
        let outcome = retired.snapshot.expect("the final snapshot ran");
        assert_eq!(outcome.repos.len(), 1);
        assert!(matches!(
            outcome.repos[0].outcome,
            RepoOutcome::Published(_)
        ));
        assert_eq!(retired.previous.len(), 2, "base and head retired");
        // The unsnapshotted work moved into previous/, not into the void.
        let moved = refs(&repo);
        let previous_head = moved
            .lines()
            .find(|reference| reference.ends_with("/head"))
            .unwrap_or_else(|| panic!("no previous head in {moved}"));
        assert!(previous_head.starts_with("refs/ext4kit/out/previous/"));
        let shown = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["show", &format!("{previous_head}:a.txt")])
            .output()
            .unwrap();
        assert!(shown.status.success());
        assert_eq!(shown.stdout, b"changed\n");
        assert!(!repo.label_in_use("out").unwrap());
    }

    /// The sidecar of an image whose repository still exists but which maps
    /// no paths, so its final snapshot cannot publish.
    fn unmappable_tracked_image(directory: &Path, repo: &Repo) -> (PathBuf, Sidecar) {
        let output = directory.join("out.img");
        let mut record = sidecar_of(&image(&output, false), "out");
        record.repos.push(RepoRecord {
            root: normalize_host_path(&repo.root),
            base_commit: head(repo),
            dirty_at_create: false,
        });
        record.write(&output).unwrap();
        (output, record)
    }

    #[test]
    fn each_remedy_stays_next_to_its_repository() {
        fn report(root: &str, failure: snapshot::RepoFailure) -> snapshot::RepoReport {
            snapshot::RepoReport {
                root: root.to_owned(),
                outcome: RepoOutcome::Failed(failure),
                notes: Vec::new(),
                phases: Default::default(),
                gates: Vec::new(),
                changed_paths: Vec::new(),
                changes: Default::default(),
                details: Default::default(),
                unborn: false,
            }
        }
        let outcome = snapshot::SnapshotOutcome {
            repos: vec![
                report(
                    "/one",
                    snapshot::RepoFailure::Refused {
                        gates: vec![Gate::JournalNotEmpty],
                        changed_paths: Vec::new(),
                    },
                ),
                report(
                    "/two",
                    snapshot::RepoFailure::Refused {
                        gates: vec![Gate::FreezeLost],
                        changed_paths: Vec::new(),
                    },
                ),
            ],
            notes: Vec::new(),
            gates: Vec::new(),
            uuid_mismatch: None,
            crash_recovered: false,
            elapsed: Duration::ZERO,
        };

        let reason = outcome_failure_reason(&outcome).expect("two repositories failed");
        assert!(
            reason.starts_with("2 of 2 repositories did not snapshot"),
            "{reason}"
        );
        // Each fact, then its own remedy, then the next repository.
        let one = reason.find("/one").unwrap();
        let journal = reason.find("the journal is not empty").unwrap();
        let journal_remedy = reason.find(Gate::JournalNotEmpty.remedy()).unwrap();
        let two = reason.find("/two").unwrap();
        let freeze = reason.find("needs_recovery").unwrap();
        let freeze_remedy = reason.find(Gate::FreezeLost.remedy()).unwrap();
        assert!(one < journal && journal < journal_remedy && journal_remedy < two);
        assert!(two < freeze && freeze < freeze_remedy);
    }

    #[test]
    fn a_failed_final_snapshot_refuses_retirement() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let (output, sidecar) = unmappable_tracked_image(directory.path(), &repo);
        let base = head(&repo);
        assert!(git(&repo, &["update-ref", "refs/ext4kit/out/base", &base]));

        let error = retire_old_tracking(
            &output,
            Some(&OldTracking {
                sidecar,
                foreign: false,
            }),
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap_err();
        assert!(matches!(error, Error::TrackingRefused(_)), "{error}");
        let error = error.to_string();
        assert!(
            error.contains("discard the unsnapshotted changes"),
            "{error}"
        );
        // The wrapper names the repository's reason, not a journal remedy
        // that cannot fix an unmappable sidecar.
        assert!(error.contains("maps no paths"), "{error}");
        assert!(!error.contains("e2fsck"), "{error}");
        // Failing safe: the sidecar and every ref are exactly as they were.
        assert!(Sidecar::path_for(&output).exists());
        assert!(repo.label_in_use("out").unwrap());
        assert!(!refs(&repo).contains("previous/"), "{}", refs(&repo));
    }

    #[test]
    fn discarding_retires_when_the_final_snapshot_cannot_publish() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let (output, sidecar) = unmappable_tracked_image(directory.path(), &repo);
        let base = head(&repo);
        assert!(git(&repo, &["update-ref", "refs/ext4kit/out/base", &base]));
        let flags = TrackingFlags {
            discard_unsnapshotted: true,
            ..Default::default()
        };

        retire_old_tracking(
            &output,
            Some(&OldTracking {
                sidecar,
                foreign: false,
            }),
            &flags,
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(!Sidecar::path_for(&output).exists());
        assert!(!repo.label_in_use("out").unwrap());
        assert!(refs(&repo).contains("refs/ext4kit/out/previous/"));
    }

    #[test]
    fn a_repository_mapping_is_planned_with_its_dirty_state() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("Out.img");
        let sources = [source(directory.path(), "/opt/src")];
        let (prepared, old) =
            prepare_tracking(&sources, &output, &flags(), &mut Reporter::default()).unwrap();
        assert!(old.is_none());
        let prepared = prepared.expect("a mapping inside a repository is tracked");
        // The default label is derived from the image name.
        assert_eq!(prepared.label(), "out");
        assert!(!prepared.include_ignored());
        assert_eq!(prepared.repos().len(), 1);
        // Git and the fixture may spell the same root differently (8.3
        // short names on a Windows runner); compare spellings canonically.
        let expected = normalize_host_path(&repo.root);
        assert!(same_repository(prepared.repos()[0].root(), &expected));
        assert!(!prepared.repos()[0].dirty_at_create());
        assert!(same_repository(
            prepared.mappings()[0].repo.as_deref().unwrap(),
            &expected
        ));

        // An uncommitted file makes the working tree dirty at create.
        std::fs::write(directory.path().join("b.txt"), "b\n").unwrap();
        let (prepared, _) =
            prepare_tracking(&sources, &output, &flags(), &mut Reporter::default()).unwrap();
        assert!(prepared.unwrap().repos()[0].dirty_at_create());
    }

    #[test]
    fn a_mapping_outside_a_repository_is_not_tracked() {
        let Some(_) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let outside = tempfile::tempdir().unwrap();
        let output = outside.path().join("out.img");
        let (prepared, old) = prepare_tracking(
            &[source(outside.path(), "/opt/x")],
            &output,
            &flags(),
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(prepared.is_none());
        assert!(old.is_none());
    }

    #[test]
    fn overlapping_targets_disable_tracking() {
        let Some((directory, _repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("out.img");
        let sources = [
            source(directory.path(), "/opt"),
            source(directory.path(), "/opt/sub"),
        ];
        let (prepared, _) =
            prepare_tracking(&sources, &output, &flags(), &mut Reporter::default()).unwrap();
        assert!(prepared.is_none());
    }

    #[test]
    fn overlapping_host_paths_disable_tracking() {
        let Some((directory, _repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        std::fs::create_dir_all(directory.path().join("sub/deep")).unwrap();
        let output = directory.path().join("out.img");
        let sources = [
            source(&directory.path().join("sub"), "/opt/a"),
            source(&directory.path().join("sub/deep"), "/opt/b"),
        ];
        let (prepared, _) =
            prepare_tracking(&sources, &output, &flags(), &mut Reporter::default()).unwrap();
        assert!(prepared.is_none());
    }

    #[test]
    fn a_label_in_use_is_refused() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let base = head(&repo);
        assert!(git(&repo, &["update-ref", "refs/ext4kit/out/base", &base]));
        let output = directory.path().join("out.img");
        let error = prepare_tracking(
            &[source(directory.path(), "/opt/src")],
            &output,
            &flags(),
            &mut Reporter::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("label out is in use"), "{error}");
    }

    #[test]
    fn the_old_sidecar_exempts_its_own_label() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("out.img");
        let base = head(&repo);
        assert!(git(&repo, &["update-ref", "refs/ext4kit/out/base", &base]));
        let mut record = sidecar_of(&image(&output, false), "out");
        record.repos.push(RepoRecord {
            root: normalize_host_path(&repo.root),
            base_commit: base,
            dirty_at_create: false,
        });
        record.write(&output).unwrap();
        let flags = TrackingFlags {
            discard_unsnapshotted: true,
            ..flags()
        };
        let (prepared, old) = prepare_tracking(
            &[source(directory.path(), "/opt/src")],
            &output,
            &flags,
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(prepared.is_some());
        assert!(!old.unwrap().foreign);
    }

    #[test]
    fn a_foreign_sidecar_does_not_exempt_the_label() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("out.img");
        let _uuid = image(&output, false);
        let base = head(&repo);
        assert!(git(&repo, &["update-ref", "refs/ext4kit/out/base", &base]));
        let mut record = sidecar_of(&[0x22; 16], "out");
        record.repos.push(RepoRecord {
            root: normalize_host_path(&repo.root),
            base_commit: base,
            dirty_at_create: false,
        });
        record.write(&output).unwrap();
        let error = prepare_tracking(
            &[source(directory.path(), "/opt/src")],
            &output,
            &flags(),
            &mut Reporter::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("label out is in use"), "{error}");
    }

    #[test]
    fn an_explicit_label_is_validated() {
        let Some((directory, _repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("out.img");
        let flags = TrackingFlags {
            label: Some("bad/label".to_owned()),
            ..flags()
        };
        let error = prepare_tracking(
            &[source(directory.path(), "/opt/src")],
            &output,
            &flags,
            &mut Reporter::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("not usable as a git ref component"),
            "{error}"
        );
    }

    #[test]
    fn default_labels_come_from_the_file_stem() {
        assert_eq!(default_label(Path::new("out.img")), "out");
        assert_eq!(
            sidecar::derived_label(&default_label(Path::new("My Repo.img"))),
            "my-repo"
        );
    }

    #[test]
    fn repo_relative_paths_strip_the_repository_root() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("lib");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            repo_relative_path(&nested, directory.path()),
            Some("lib".to_owned())
        );
        assert_eq!(
            repo_relative_path(directory.path(), directory.path()),
            Some(String::new())
        );

        // A shared name prefix is not a directory boundary.
        let sibling = directory.path().join("lib2");
        std::fs::create_dir_all(&sibling).unwrap();
        assert_eq!(repo_relative_path(&sibling, &nested), None);
        // A path outside the root never becomes a git path.
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(repo_relative_path(outside.path(), directory.path()), None);
    }

    #[test]
    fn repository_spellings_compare_by_their_canonical_form() {
        let directory = tempfile::tempdir().unwrap();
        let child = directory.path().join("child");
        std::fs::create_dir_all(&child).unwrap();
        let dotted = child.join("..");
        assert!(same_repository(
            &normalize_host_path(directory.path()),
            &normalize_host_path(&dotted)
        ));
        // A sibling with a shared name prefix is a different checkout.
        let sibling = directory.path().join("child2");
        std::fs::create_dir_all(&sibling).unwrap();
        assert!(!same_repository(
            &normalize_host_path(&child),
            &normalize_host_path(&sibling)
        ));
    }

    #[test]
    fn a_corrupt_image_names_the_sidecar_and_its_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        sidecar_of(&image(&output, false), "out")
            .write(&output)
            .unwrap();
        std::fs::write(&output, b"not an ext4 image").unwrap();

        let error = prepare_tracking(
            &[],
            &output,
            &TrackingFlags::default(),
            &mut Reporter::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(".ext4kit-tracked"), "{error}");
        assert!(error.contains("delete the sidecar"), "{error}");
        // Failing safe: the sidecar is untouched.
        assert!(Sidecar::path_for(&output).exists());
    }

    #[test]
    fn a_refused_final_snapshot_keeps_the_gate_remedy() {
        let reason = error_reason(&Error::Refused(Gate::JournalNotEmpty));
        assert!(reason.contains("the journal is not empty"), "{reason}");
        assert!(reason.contains("boot the image once"), "{reason}");
        assert!(!reason.contains("--"), "{reason}");
    }

    #[test]
    fn old_image_context_preserves_the_error_classification() {
        let io_error = with_old_image_context(
            Path::new("out.img"),
            Error::Io {
                context: "cannot open out.img".to_owned(),
                source: std::io::Error::other("the file is busy"),
            },
        );
        assert!(matches!(io_error, Error::Io { .. }), "{io_error:?}");
        assert!(
            io_error.chain().contains("the file is busy"),
            "{io_error:?}"
        );

        let unsupported = with_old_image_context(
            Path::new("out.img"),
            Error::UnsupportedImage("not an ext4 image".to_owned()),
        );
        assert!(
            matches!(unsupported, Error::UnsupportedImage(_)),
            "{unsupported:?}"
        );
        assert!(unsupported.chain().contains(".ext4kit-tracked"));
    }

    #[test]
    fn a_failed_cleanup_reports_each_leftover_ref() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let reference = "refs/ext4kit/out/base";
        let sha = head(&repo);
        assert!(git(&repo, &["update-ref", reference, &sha]));

        // A SHA the ref does not hold: the delete-by-SHA refuses and must
        // leave the ref in place, so a retry can remove exactly that SHA.
        let bogus = "0".repeat(40);
        let root = normalize_host_path(&repo.root);
        let repos = [commit::RepoBase {
            root: root.clone(),
            base_commit: bogus.clone(),
        }];
        let leftover = remove_created_base_refs(&repos, reference, &mut Reporter::default());
        assert_eq!(
            leftover,
            vec![LeftoverRef {
                repo: PathBuf::from(&root),
                name: reference.to_owned(),
                sha: bogus,
            }]
        );
        assert_eq!(repo.rev_parse_optional(reference).unwrap(), Some(sha));
    }

    #[test]
    fn discarding_never_truncates_an_image_mounted_since_prepare() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("out.img");
        let base = head(&repo);
        assert!(git(&repo, &["update-ref", "refs/ext4kit/out/base", &base]));
        // The VM mounted the image after the pre-pull check: the snapshot's
        // FreezeLost is no longer covered by --discard-unsnapshotted.
        let mut record = sidecar_of(&image(&output, true), "out");
        record.repos.push(RepoRecord {
            root: normalize_host_path(&repo.root),
            base_commit: base,
            dirty_at_create: false,
        });
        record.write(&output).unwrap();

        let error = retire_old_tracking(
            &output,
            Some(&OldTracking {
                sidecar: record,
                foreign: false,
            }),
            &TrackingFlags {
                discard_unsnapshotted: true,
                ..Default::default()
            },
            &mut Reporter::default(),
        )
        .unwrap_err();
        assert!(matches!(error, Error::Refused(Gate::FreezeLost)), "{error}");
        assert!(Sidecar::path_for(&output).exists());
        assert!(!refs(&repo).contains("previous/"), "{}", refs(&repo));
    }

    #[test]
    fn discarding_after_a_midpull_image_swap_leaves_the_refs_alone() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("out.img");
        let _uuid = image(&output, false);
        let base = head(&repo);
        assert!(git(&repo, &["update-ref", "refs/ext4kit/out/base", &base]));
        // Another process replaced the image after the pre-pull check, so
        // the sidecar now names a different filesystem. Retiring its refs
        // would move another image's history: only its files go.
        let mut record = sidecar_of(&[0x11; 16], "out");
        record.repos.push(RepoRecord {
            root: normalize_host_path(&repo.root),
            base_commit: base.clone(),
            dirty_at_create: false,
        });
        record.write(&output).unwrap();

        let retired = retire_old_tracking(
            &output,
            Some(&OldTracking {
                sidecar: record,
                foreign: false,
            }),
            &TrackingFlags {
                discard_unsnapshotted: true,
                ..Default::default()
            },
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(retired.snapshot.is_none());
        assert!(retired.previous.is_empty());
        assert!(!Sidecar::path_for(&output).exists());
        assert!(refs(&repo).contains("refs/ext4kit/out/base"));
        assert!(!refs(&repo).contains("previous/"), "{}", refs(&repo));
    }

    #[test]
    fn a_vanished_repository_root_does_not_block_retirement() {
        let Some((directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output = directory.path().join("out.img");
        let vanished = directory.path().join("deleted-checkout");
        let mut record = sidecar_of(&image(&output, false), "out");
        record.repos.push(RepoRecord {
            root: normalize_host_path(&vanished),
            base_commit: head(&repo),
            dirty_at_create: false,
        });
        record.write(&output).unwrap();

        // Nothing can be moved from a checkout that is gone; its failed
        // snapshot is discarded with the override, so the sidecar is still
        // retired and a later create is not blocked.
        retire_old_tracking(
            &output,
            Some(&OldTracking {
                sidecar: record,
                foreign: false,
            }),
            &TrackingFlags {
                discard_unsnapshotted: true,
                ..Default::default()
            },
            &mut Reporter::default(),
        )
        .unwrap();
        assert!(!Sidecar::path_for(&output).exists());
    }
}
