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
//!
//! [`snapshot`] is the entry point a wrapper calls. It reads the tracking
//! sidecar, checks the image UUID and the freeze state before walking
//! anything, groups the sidecar's mappings by repository and snapshots each
//! repository independently. A repository that fails is reported without
//! rolling back the repositories that already published, because
//! publication is not atomic across repositories. The sidecar is never
//! written here; create owns its lifecycle.
//!
//! [`plan_snapshot`] is the CLI's dry run: the same checks, but every
//! repository is only planned, and nothing is written.

pub mod gate;
pub mod publish;
pub mod report;

use crate::error::{Error, UuidMismatch};
use crate::ext4::reader::ImageReader;
use crate::host::git::discover_repo;
use crate::tracked::{
    Mapping,
    commit::{Budget, NoteSummary},
    events::{Events, Phase},
    normalize_host_path,
    refs::TrackedRefs,
    same_repository,
    sidecar::{self, RepoRecord, Sidecar},
};
use anyhow::{Result, bail};
use std::{
    fmt, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

pub use crate::error::Gate;
pub use gate::{GateReport, stability_gates, state_gates};
pub use publish::{PlannedChanges, RepoChanges, RepoFailure, RepoOutcome, RepoPhases, RepoReport};

/// The largest file one snapshot includes by default. The `snapshot` verb
/// and the final snapshot `create` takes before re-creating share it, so
/// the two defaults cannot drift apart.
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 100 * 1024 * 1024;

/// The durable record of a `--replace-mounted` publish. A crash with an
/// empty journal is publishable on the user's assertion that the VM is
/// dead, but that is not proof the read was torn-free, so the history
/// says so instead of looking like a frozen snapshot.
const CRASH_RECOVERY_NOTE: &str = "the image was not cleanly unmounted; published on \
     the assertion that the VM is dead, without a freeze guarantee";

/// The wrapper's last-moment freeze check.
///
/// A wrapper that freezes a guest must pass a gate tied to its freeze
/// lease. It is checked after the last image read and before each
/// repository's compare-and-swap; `false` refuses that repository with
/// [`Gate::BeforePublish`]. The trait is `Send + Sync` because the wrapper
/// may call from any thread; every `Fn() -> bool` implements it.
pub trait PublishGate: Send + Sync {
    /// Whether publication may proceed.
    fn allow(&self) -> bool;
}

impl<F> PublishGate for F
where
    F: Fn() -> bool + Send + Sync,
{
    fn allow(&self) -> bool {
        self()
    }
}

/// The switches of one snapshot run.
///
/// The label, `include_ignored` and the mappings come from the sidecar, so
/// a snapshot tracks exactly the set create did; these are the switches a
/// caller chooses per run. Every `Option` is `None` for the safe default:
/// the default blob and total limits, the current time, and no JSON
/// report. `before_publish` is the one field whose `None` weakens a
/// guarantee (see [`PublishGate`]); a wrapper that freezes a guest must
/// pass one.
#[derive(Default)]
pub struct SnapshotOptions {
    /// Per-blob limit; a larger file is reported and left out. `None`
    /// means [`DEFAULT_MAX_BLOB_BYTES`].
    pub max_blob_bytes: Option<u64>,
    /// Per-run budget across every blob. `None` means the image file's
    /// own size, so a sparse or crafted image cannot turn a snapshot into
    /// an unbounded copy.
    pub max_total_bytes: Option<u64>,
    /// Stamp every commit and note with this time. `None` means now.
    pub unix_time: Option<u64>,
    /// Publish even when a gate fired, recording what fired in the report.
    pub allow_unstable: bool,
    /// Publish even when the image UUID does not match the sidecar, which
    /// a copied sidecar or a wrapper mix-up produces.
    pub ignore_uuid: bool,
    /// A crash-recovered image: `needs_recovery` set with an empty journal
    /// is the crash marker, not a lost freeze.
    pub crash_recovery_ok: bool,
    /// Checked immediately before the compare-and-swap; returning `false`
    /// refuses publication with [`Gate::BeforePublish`].
    pub before_publish: Option<Arc<dyn PublishGate>>,
    /// Progress callbacks; a snapshot emits [`Phase::Streaming`].
    pub events: Option<Arc<dyn Events>>,
    /// Where to write the machine-readable report. `None` writes none.
    pub report_path: Option<PathBuf>,
    /// Test seam: runs after each commit build and before the gates.
    #[doc(hidden)]
    pub after_build: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// A [`SnapshotOptions`] with every default resolved, shared by the
/// driver and the per-repository build.
pub(crate) struct RunOptions {
    pub max_blob_bytes: u64,
    pub max_total_bytes: u64,
    pub unix_time: u64,
    pub allow_unstable: bool,
    pub crash_recovery_ok: bool,
    pub before_publish: Option<Arc<dyn PublishGate>>,
    pub after_build: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RunOptions {
    /// Resolves the defaults that depend on the image file. The image is
    /// only stat'ed when the caller left the total budget unspecified, so
    /// an explicit cap never touches the file before [`prelude`] does.
    fn resolve(image: &Path, options: &SnapshotOptions) -> Result<Self, Error> {
        let max_total_bytes = match options.max_total_bytes {
            Some(bytes) => bytes,
            None => fs::metadata(image)
                .map_err(|source| Error::Io {
                    context: format!("cannot read {}", image.display()),
                    source,
                })?
                .len(),
        };
        Ok(Self {
            max_blob_bytes: options.max_blob_bytes.unwrap_or(DEFAULT_MAX_BLOB_BYTES),
            max_total_bytes,
            unix_time: options.unix_time.unwrap_or_else(crate::tracked::unix_now),
            allow_unstable: options.allow_unstable,
            crash_recovery_ok: options.crash_recovery_ok,
            before_publish: options.before_publish.clone(),
            after_build: options.after_build.clone(),
        })
    }
}

/// The sidecar facts every repository of one image shares.
///
/// A single image has one label and one create-time `include_ignored`
/// decision, so they are resolved once by [`snapshot`] and handed to each
/// repository's build rather than repeated in [`SnapshotOptions`].
pub(crate) struct RepoSettings<'a> {
    /// The label the commits name.
    pub label: &'a str,
    /// The full ref names of this image's chain.
    pub refs: &'a TrackedRefs,
    /// Whether files git ignores join the commit, as recorded at create.
    pub include_ignored: bool,
    /// Lines appended to every commit message: the warnings that apply to
    /// the whole run, such as a UUID-mismatch override or the up-front
    /// gates an unstable override published despite.
    pub message_note: Option<&'a str>,
}

/// What one run did, across every repository the sidecar records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotReport {
    /// The label of the image's ref chain.
    pub label: String,
    /// One report per repository, in sidecar order.
    pub repos: Vec<RepoReport>,
    /// Run-level notes: untracked mappings, the UUID override, repositories
    /// the sidecar does not map.
    pub notes: Vec<String>,
    /// The run-level gates that fired before the walk. With
    /// `allow_unstable` they are recorded here and in every commit
    /// message, and the run proceeds; without it the run fails before
    /// this report exists.
    pub gates: Vec<Gate>,
    /// Set when the run published despite a UUID mismatch.
    pub uuid_mismatch: Option<UuidMismatch>,
    /// Set when a crash-recovery run published a crash image without a
    /// freeze: `needs_recovery` set with an empty journal. The same fact
    /// is in the notes and every commit message; this field lets a caller
    /// react (the `snapshot` verb never sets it) without matching text.
    pub crash_recovered: bool,
    /// The commands that review and apply each repository's published
    /// commit, ready to render. One entry per repository that published.
    pub review: Vec<ReviewCommand>,
    /// The JSON report could not be written; never fails the run.
    pub report_warning: Option<String>,
    /// Wall-clock time of the whole run.
    pub elapsed: Duration,
}

impl SnapshotReport {
    /// Any repository lost the race for `head`.
    pub fn has_concurrent(&self) -> bool {
        self.repos
            .iter()
            .any(|report| report.outcome == RepoOutcome::Concurrent)
    }

    /// Any repository was concurrent, or failed with a failure a fresh
    /// freeze and run may fix.
    pub fn is_retryable(&self) -> bool {
        self.repos.iter().any(|report| match &report.outcome {
            RepoOutcome::Concurrent => true,
            RepoOutcome::Failed(failure) => failure.is_retryable(),
            _ => false,
        })
    }

    /// Every repository published or had nothing to do. `false` means the
    /// caller must exit non-zero: some repository did not finish its job.
    pub fn is_complete(&self) -> bool {
        self.repos.iter().all(|report| {
            matches!(
                report.outcome,
                RepoOutcome::Published(_) | RepoOutcome::NoChanges
            )
        })
    }
}

/// One line of a [`ReviewCommand`]: a command to run, or a note that
/// belongs next to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewLine {
    /// A shell command, already quoted for copy-paste use.
    Command(String),
    /// An explanatory note for the person reading it.
    Note(String),
}

/// The git commands that review and apply one repository's published
/// snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewCommand {
    /// The repository the commands run in.
    pub root: String,
    /// The commands and notes, in the order a person reads them.
    pub lines: Vec<ReviewLine>,
}

impl fmt::Display for ReviewCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for line in &self.lines {
            match line {
                ReviewLine::Command(command) => writeln!(formatter, "  {command}")?,
                ReviewLine::Note(note) => writeln!(formatter, "{note}")?,
            }
        }
        Ok(())
    }
}

/// The dry-run report: what each repository's commit would contain, with
/// nothing written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotPlan {
    /// The label of the image's ref chain.
    pub label: String,
    /// One plan per repository, in sidecar order.
    pub repos: Vec<RepoPlan>,
    /// The run-level gates the plan ran past.
    pub gates: Vec<Gate>,
    /// Run-level notes, as a real run would report them.
    pub notes: Vec<String>,
    /// Set when the plan ran despite a UUID mismatch.
    pub uuid_mismatch: Option<UuidMismatch>,
    /// Set for a crash-recovery plan.
    pub crash_recovered: bool,
    /// Wall-clock time of the plan.
    pub elapsed: Duration,
}

/// One repository's dry-run plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoPlan {
    pub root: String,
    pub refs: TrackedRefs,
    /// Why this repository could not be planned; `changes` is then empty.
    pub failure: Option<RepoFailure>,
    /// What the commit would stream, leave out and keep.
    pub changes: PlannedChanges,
    pub notes: Vec<String>,
    pub phases: RepoPhases,
    pub unborn: bool,
}

/// The sidecar, reader and run-level facts both [`snapshot`] and
/// [`plan_snapshot`] establish before any repository work.
struct Prelude {
    sidecar: Sidecar,
    reader: ImageReader,
    notes: Vec<String>,
    gates: Vec<Gate>,
    uuid_mismatch: Option<UuidMismatch>,
    crash_recovered: bool,
    message_note: Option<String>,
}

/// Loads the sidecar and the image, checks the UUID and the up-front
/// state gates, and collects the run-level notes and commit message.
///
/// A run-level refusal — a missing sidecar, a UUID mismatch without the
/// override, a fired gate without the override, an unreadable image — is
/// an [`Error`] and writes nothing.
fn prelude(image: &Path, options: &SnapshotOptions) -> Result<Prelude, Error> {
    let sidecar = Sidecar::load(image)?;
    let (reader, state) = ImageReader::open(image)?;

    // The sidecar ties the refs to one filesystem. A mismatch is either a
    // copied sidecar or a wrapper pointing at the wrong image, so no
    // object is written until the caller accepts it.
    let found = sidecar::uuid_hex(&reader.fs_uuid());
    let uuid_mismatch = (found != sidecar.image_uuid).then(|| UuidMismatch {
        expected: sidecar.image_uuid.clone(),
        found,
    });
    if let Some(mismatch) = &uuid_mismatch
        && !options.ignore_uuid
    {
        return Err(Error::UuidMismatch(mismatch.clone()));
    }

    // The reader's state warnings are facts about the image the user must
    // see, but they never refuse a snapshot: the snapshot only reads, and a
    // filesystem the kernel flagged still holds readable state. The one
    // today is `EXT2_ERROR_FS`, which asks for e2fsck once the VM stops.
    let mut notes = state.warnings.clone();
    if let Some(mismatch) = &uuid_mismatch {
        notes.push(format!(
            "the image UUID {} does not match the sidecar's {}; publishing anyway",
            mismatch.found, mismatch.expected
        ));
    }
    // `crash_recovery_ok` suppresses FreezeLost by design, but that must
    // not erase the fact from the history: there is no gate to record, so
    // the run and every commit carry a note instead.
    let crash_recovered = options.crash_recovery_ok && state.mounted && state.journal_empty;
    if crash_recovered {
        notes.push(CRASH_RECOVERY_NOTE.to_owned());
    }

    // The freeze gate runs before any walk: a mounted or journal-dirty
    // image is not read at all unless the caller asks to publish anyway.
    let gates = state_gates(&state, options.crash_recovery_ok);
    if !gates.is_empty() && !options.allow_unstable {
        return Err(Error::Refused(gates[0]));
    }

    let message_note = {
        // Every commit of the run carries the notes that apply to all of
        // them: a UUID override, the up-front gates an allow-unstable run
        // publishes despite, and a crash-recovery publish, which records
        // that no freeze proved the read. Per-repository gates fire after
        // fast-import has finished the commit, so they can only be
        // reported, never committed.
        let mut message_notes = Vec::new();
        if let Some(mismatch) = &uuid_mismatch {
            message_notes.push(format!(
                "the image UUID {} does not match the tracking sidecar's {}; \
                 published anyway",
                mismatch.found, mismatch.expected
            ));
        }
        for gate in &gates {
            message_notes.push(format!("published despite a failed gate: {gate}"));
        }
        if crash_recovered {
            message_notes.push(CRASH_RECOVERY_NOTE.to_owned());
        }
        (!message_notes.is_empty()).then(|| message_notes.join("\n"))
    };

    // Mappings that never joined a repository, or that name a repository
    // the sidecar does not record, are reported once for the run.
    for mapping in &sidecar.mappings {
        match &mapping.repo {
            None => notes.push(format!(
                "mapping {} is not inside a git repository; it is not tracked",
                mapping.host
            )),
            Some(root) if !sidecar.repos.iter().any(|record| &record.root == root) => {
                notes.push(format!(
                    "mapping {} names repository {root}, which the tracking sidecar does \
                     not record; it is not snapshotted",
                    mapping.host
                ));
            }
            Some(_) => {}
        }
    }

    Ok(Prelude {
        sidecar,
        reader,
        notes,
        gates,
        uuid_mismatch,
        crash_recovered,
        message_note,
    })
}

/// The mappings of `sidecar` that live in `root`.
fn mappings_for<'a>(sidecar: &'a Sidecar, root: &str) -> Vec<&'a Mapping> {
    sidecar
        .mappings
        .iter()
        .filter(|mapping| mapping.repo.as_deref() == Some(root))
        .collect()
}

/// Appends the image's current state to the label's chain in every
/// repository the sidecar records.
///
/// The image UUID is checked before anything is written, and the freeze
/// gate runs before any walk. Each repository is then snapshotted
/// independently: its failure is a [`RepoOutcome::Failed`] in the report,
/// never a rollback of the repositories that published. A run-level
/// refusal — a missing sidecar, a UUID mismatch without the override, a
/// fired gate without the override, an unreadable image — is an [`Error`]
/// and writes nothing.
pub fn snapshot(image: &Path, options: &SnapshotOptions) -> Result<SnapshotReport, Error> {
    let started = Instant::now();
    // The sidecar and image checks run first, so a missing or untracked
    // image is reported the same way by this entry point and
    // [`plan_snapshot`].
    let prelude = prelude(image, options)?;
    let run = RunOptions::resolve(image, options)?;
    if let Some(events) = &options.events {
        events.phase(Phase::Streaming);
    }
    let refs = TrackedRefs::for_label(&prelude.sidecar.label);

    let mut repos = Vec::new();
    // One budget for the whole run, so a multi-repository snapshot stays
    // under a single cap.
    let mut budget = Budget::new(run.max_total_bytes);
    for record in &prelude.sidecar.repos {
        let mappings = mappings_for(&prelude.sidecar, &record.root);
        if mappings.is_empty() {
            repos.push(failed(
                record,
                &refs,
                RepoFailure::Repository(
                    "the tracking sidecar maps no paths into this repository".to_owned(),
                ),
            ));
            continue;
        }
        // The root may have moved or vanished since create; snapshotting
        // through a stale root would write into the wrong repository.
        if let Err(error) = check_repository(record) {
            repos.push(failed(
                record,
                &refs,
                RepoFailure::Repository(format!("{error:#}")),
            ));
            continue;
        }
        let settings = RepoSettings {
            label: &prelude.sidecar.label,
            refs: &refs,
            include_ignored: prelude.sidecar.include_ignored,
            message_note: prelude.message_note.as_deref(),
        };
        // Publication is not atomic across repositories: report this
        // repository's failure and let the rest of the run continue.
        match publish::snapshot_repo(
            &prelude.reader,
            record,
            &mappings,
            image,
            &settings,
            &run,
            &mut budget,
        ) {
            Ok(report) => repos.push(report),
            Err(failure) => repos.push(failed(record, &refs, failure)),
        }
    }

    let review = review_commands(&prelude.sidecar, &repos);
    let mut report = SnapshotReport {
        label: prelude.sidecar.label.clone(),
        repos,
        notes: prelude.notes,
        gates: prelude.gates,
        uuid_mismatch: prelude.uuid_mismatch,
        crash_recovered: prelude.crash_recovered,
        review,
        report_warning: None,
        elapsed: started.elapsed(),
    };
    // The JSON report is for a wrapper, not the person reading the
    // terminal: a run that published has already done its work, so a
    // report that cannot be written is a warning, never a failed snapshot.
    if let Some(path) = &options.report_path
        && let Err(error) = report::write(path, image, &prelude.sidecar, &report)
    {
        report.report_warning = Some(format!("cannot write {}: {error:#}", path.display()));
    }
    Ok(report)
}

/// Plans every repository's commit without writing a ref, an object, the
/// sidecar or a report. The CLI's dry run.
///
/// The same run-level checks and refusals as [`snapshot`] apply.
/// `max_total_bytes`, `before_publish`, `events`, `report_path`,
/// `unix_time` and `after_build` have no effect: a plan streams nothing,
/// publishes nothing and writes nothing. `max_blob_bytes` still decides
/// which paths the preview lists as over the limit.
pub fn plan_snapshot(image: &Path, options: &SnapshotOptions) -> Result<SnapshotPlan, Error> {
    let started = Instant::now();
    let prelude = prelude(image, options)?;
    let refs = TrackedRefs::for_label(&prelude.sidecar.label);
    let max_blob_bytes = options.max_blob_bytes.unwrap_or(DEFAULT_MAX_BLOB_BYTES);

    let mut repos = Vec::new();
    for record in &prelude.sidecar.repos {
        let mappings = mappings_for(&prelude.sidecar, &record.root);
        let failure = if mappings.is_empty() {
            Some(RepoFailure::Repository(
                "the tracking sidecar maps no paths into this repository".to_owned(),
            ))
        } else {
            check_repository(record)
                .err()
                .map(|error| RepoFailure::Repository(format!("{error:#}")))
        };
        if let Some(failure) = failure {
            repos.push(RepoPlan {
                root: record.root.clone(),
                refs: refs.clone(),
                failure: Some(failure),
                changes: PlannedChanges::default(),
                notes: Vec::new(),
                phases: RepoPhases::default(),
                unborn: false,
            });
            continue;
        }
        let settings = RepoSettings {
            label: &prelude.sidecar.label,
            refs: &refs,
            include_ignored: prelude.sidecar.include_ignored,
            message_note: None,
        };
        match publish::plan_repo(
            &prelude.reader,
            record,
            &mappings,
            &settings,
            max_blob_bytes,
        ) {
            Ok(plan) => repos.push(RepoPlan {
                root: record.root.clone(),
                refs: refs.clone(),
                failure: None,
                changes: plan.changes,
                notes: plan.notes,
                phases: plan.phases,
                unborn: plan.unborn,
            }),
            Err(failure) => repos.push(RepoPlan {
                root: record.root.clone(),
                refs: refs.clone(),
                failure: Some(failure),
                changes: PlannedChanges::default(),
                notes: Vec::new(),
                phases: RepoPhases::default(),
                unborn: false,
            }),
        }
    }

    Ok(SnapshotPlan {
        label: prelude.sidecar.label.clone(),
        repos,
        gates: prelude.gates,
        notes: prelude.notes,
        uuid_mismatch: prelude.uuid_mismatch,
        crash_recovered: prelude.crash_recovered,
        elapsed: started.elapsed(),
    })
}

/// Reports a repository as failed before its build could start.
fn failed(record: &RepoRecord, refs: &TrackedRefs, failure: RepoFailure) -> RepoReport {
    RepoReport {
        root: record.root.clone(),
        refs: refs.clone(),
        outcome: RepoOutcome::Failed(failure),
        notes: Vec::new(),
        phases: RepoPhases::default(),
        gates: Vec::new(),
        changed_paths: Vec::new(),
        changes: RepoChanges::default(),
        details: NoteSummary::default(),
        unborn: false,
    }
}

/// Confirms that the sidecar's repository root still names the checkout
/// create found, so a moved or deleted directory cannot redirect the refs
/// into another repository.
fn check_repository(record: &RepoRecord) -> Result<()> {
    let root = Path::new(&record.root);
    if !root.is_dir() {
        bail!("the repository root {} no longer exists", record.root);
    }
    match discover_repo(root)? {
        Some(found) if same_repository(&normalize_host_path(&found.root), &record.root) => Ok(()),
        Some(found) => bail!(
            "{} is no longer the root of its git repository ({} is); re-create the image \
             with tracking to start a new chain",
            record.root,
            normalize_host_path(&found.root)
        ),
        None => bail!(
            "{} is no longer a git repository; re-create the image with tracking to start \
             a new chain",
            record.root
        ),
    }
}

/// The review and apply commands for every repository that published.
///
/// Every command names its repository with `-C`, so the lines run from any
/// directory and from either shell. The refs live only in the clone, which
/// is why cleanup is a note rather than a command.
fn review_commands(sidecar: &Sidecar, repos: &[RepoReport]) -> Vec<ReviewCommand> {
    let mut reviews = Vec::new();
    for report in repos {
        let RepoOutcome::Published(sha) = &report.outcome else {
            continue;
        };
        let root = &report.root;
        // Restrict `apply` to the mapped subtrees, so reviewing an image
        // never rewrites paths outside what --add imported. (`cherry-pick`
        // above is bounded the same way: the commit carries every unmapped
        // HEAD path forward unchanged, so its diff touches only mapped
        // paths.) A repository-root mapping covers the whole tree, so any
        // such mapping — root alone or mixed with subtrees — leaves the
        // diff unrestricted; restricting it to the subtree mappings would
        // silently drop the root-mapped changes.
        let mut paths: Vec<String> = sidecar
            .mappings
            .iter()
            .filter(|mapping| mapping.repo.as_deref() == Some(root.as_str()))
            .map(|mapping| mapping.repo_path(""))
            .collect();
        let restriction = if paths.is_empty() || paths.iter().any(|path| path.is_empty()) {
            String::new()
        } else {
            // Two mappings can name the same subtree; one pathspec suffices.
            paths.sort();
            paths.dedup();
            // `:(literal)` keeps a directory whose name holds pathspec magic
            // (`*`, `?`, `[`, or a leading `:`) from matching more than it.
            let quoted: Vec<String> = paths
                .iter()
                .map(|path| format!("\":(literal){path}\""))
                .collect();
            format!(" -- {}", quoted.join(" "))
        };
        let mut lines = vec![
            ReviewLine::Command(format!("git -C \"{root}\" show --stat {sha}")),
            ReviewLine::Command(format!(
                "git -C \"{root}\" diff {} {}",
                report.refs.base, report.refs.head
            )),
        ];
        // `cherry-pick` needs a HEAD. A repository that was unborn at
        // create has none, so the diff/apply route below is the only way
        // to turn its snapshot into the working tree.
        if !report.unborn {
            lines.push(ReviewLine::Command(format!(
                "git -C \"{root}\" cherry-pick {sha}"
            )));
        } else {
            lines.push(ReviewLine::Note(format!(
                "note: {root} had no commits at create, so there is no HEAD to cherry-pick \
                 onto; use the diff/apply command below"
            )));
        }
        // `--binary` carries the blobs of binary files: without it `git diff`
        // writes "Binary files differ" and the piped `git apply -3` cannot
        // reconstruct them, so an image holding any binary asset would not
        // apply.
        // `~1` rather than `^`: cmd.exe reads a caret as its escape character,
        // so `sha^ sha` would not be copy-pasteable there.
        lines.push(ReviewLine::Command(format!(
            "git -C \"{root}\" diff --binary {sha}~1 {sha}{restriction} \
             | git -C \"{root}\" apply -3"
        )));
        // A repository dirty at create already has local changes, which
        // cherry-pick refuses to overwrite; files untracked at create need
        // the plain (non-3-way) apply route.
        let dirty = sidecar
            .repos
            .iter()
            .find(|record| record.root == *root)
            .is_some_and(|record| record.dirty_at_create);
        if dirty {
            // An unborn repository has no cherry-pick line to warn about,
            // so the note only names the route that is actually printed.
            let cherry_pick = if report.unborn {
                String::new()
            } else {
                " Commit or stash them before `git cherry-pick`, which refuses to \
                 overwrite local changes."
                    .to_owned()
            };
            lines.push(ReviewLine::Note(format!(
                "note: {root} had uncommitted changes at create.{cherry_pick} For files \
                 that were untracked at create and are still uncommitted, apply without \
                 `-3`:"
            )));
            lines.push(ReviewLine::Command(format!(
                "git -C \"{root}\" diff --binary {sha}~1 {sha}{restriction} \
                 | git -C \"{root}\" apply"
            )));
        }
        reviews.push(ReviewCommand {
            root: root.clone(),
            lines,
        });
    }
    reviews
}

/// The JSON report path of `image`, for a caller that wants one.
pub fn report_path(image: &Path) -> PathBuf {
    report::path_for(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::PosixMetadata;
    use crate::ext4::format::{BLOCK_SIZE, EXT4_FEATURE_INCOMPAT_RECOVER, EXT4_ROOT_INO};
    use crate::ext4::{Ext4ImageBuilder, test_support::fresh_builder};
    use crate::host::git::{Repo, git_available};
    use crate::tracked::{
        MappingKind,
        commit::{BaseOptions, write_base_refs},
    };
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
    };

    /// Runs one git command in `directory`; true on success.
    fn git(directory: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(args)
            .output()
            .expect("git runs")
            .status
            .success()
    }

    /// Initializes a repository with one commit, or `None` when git is
    /// missing (unless `EXT4KIT_REQUIRE_GIT` demands it).
    fn init_repo(directory: &Path) -> Option<Repo> {
        if !git_available() {
            if std::env::var_os("EXT4KIT_REQUIRE_GIT").is_some() {
                panic!("EXT4KIT_REQUIRE_GIT is set but git was not found");
            }
            return None;
        }
        fs::create_dir_all(directory).unwrap();
        for args in [
            &["init", "--quiet"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "T"],
            &["config", "commit.gpgsign", "false"],
            &["config", "core.autocrlf", "false"],
        ] {
            assert!(git(directory, args), "{args:?}");
        }
        fs::write(directory.join("keep.txt"), "k\n").unwrap();
        assert!(git(directory, &["add", "-A"]));
        assert!(git(directory, &["commit", "--quiet", "-m", "init"]));
        Some(Repo::at(directory))
    }

    /// Writes a 16 MiB image at `directory/out.img` holding `files`, whose
    /// keys are slash-separated paths from the image root.
    fn image_with(directory: &Path, files: &[(&str, &[u8])]) -> PathBuf {
        let mut builder = fresh_builder().unwrap();
        let meta = PosixMetadata::default();
        let mut dirs: Vec<(String, u32)> = Vec::new();
        for (path, data) in files {
            let mut parts: Vec<&str> = path.split('/').collect();
            let name = parts.pop().expect("a file has a name");
            let mut parent = EXT4_ROOT_INO;
            let mut prefix = String::new();
            for part in parts {
                prefix = if prefix.is_empty() {
                    part.to_owned()
                } else {
                    format!("{prefix}/{part}")
                };
                parent = match dirs.iter().find(|(known, _)| known == &prefix) {
                    Some((_, ino)) => *ino,
                    None => {
                        let ino = builder.mkdir(parent, part, None).unwrap();
                        dirs.push((prefix.clone(), ino));
                        ino
                    }
                };
            }
            builder.add_file(parent, name, data, &meta).unwrap();
        }
        let image = directory.join("out.img");
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();
        image
    }

    fn mapping(root: &str, image: &str) -> Mapping {
        Mapping {
            host: root.to_owned(),
            image: image.to_owned(),
            kind: MappingKind::Dir,
            repo: Some(root.to_owned()),
            repo_relative: String::new(),
        }
    }

    /// Writes the base refs for `mappings` and the sidecar that records
    /// them, the state create leaves behind.
    fn track(image: &Path, mappings: &[Mapping], label: &str) -> Sidecar {
        let options = BaseOptions {
            label: label.to_owned(),
            include_ignored: false,
            max_blob_bytes: 1 << 20,
            max_total_bytes: 1 << 20,
            unix_time: 0,
        };
        let outcome = write_base_refs(image, mappings, &options).expect("the base is written");
        let records: Vec<RepoRecord> = outcome
            .repos
            .iter()
            .map(|base| RepoRecord {
                root: base.root.clone(),
                base_commit: base.base_commit.clone(),
                dirty_at_create: false,
            })
            .collect();
        let (reader, _state) = ImageReader::open(image).unwrap();
        let sidecar = Sidecar {
            tool: "ext4kit test".to_owned(),
            created_unix: 0,
            image_uuid: sidecar::uuid_hex(&reader.fs_uuid()),
            label: label.to_owned(),
            include_ignored: false,
            mappings: mappings.to_vec(),
            repos: records,
        };
        sidecar.write(image).unwrap();
        sidecar
    }

    fn options() -> SnapshotOptions {
        SnapshotOptions {
            max_blob_bytes: Some(1 << 20),
            max_total_bytes: Some(1 << 20),
            unix_time: Some(1_700_000_000),
            allow_unstable: false,
            ignore_uuid: false,
            crash_recovery_ok: false,
            before_publish: None,
            events: None,
            report_path: None,
            after_build: None,
        }
    }

    fn head(repo: &Repo, label: &str) -> Option<String> {
        repo.rev_parse_optional(&format!("refs/ext4kit/{label}/head"))
            .unwrap()
    }

    fn pending(repo: &Repo, label: &str) -> Vec<String> {
        repo.refs_with_prefix(&format!("refs/ext4kit/{label}/pending/"))
            .unwrap()
    }

    /// The body of `sha`'s commit.
    fn commit_message(repo: &Repo, sha: &str) -> String {
        String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&repo.root)
                .args(["log", "-1", "--format=%B", sha])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
    }

    /// Replaces a file in place, keeping the image's UUID and superblock.
    fn change_file(image: &Path, directory: &str, name: &str, data: &[u8]) {
        let mut builder = Ext4ImageBuilder::open(image).unwrap();
        let dir = builder
            .resolve_directory(directory)
            .unwrap()
            .expect("the directory was written");
        let ino = builder
            .lookup_dir_entry(dir, name)
            .unwrap()
            .expect("the file was written");
        builder
            .replace_file_contents(ino, data, data.len() as u64)
            .unwrap();
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();
    }

    #[test]
    fn a_missing_sidecar_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let image = image_with(directory.path(), &[("a.txt", b"a\n")]);
        let error = snapshot(&image, &options()).unwrap_err().to_string();
        assert!(error.contains("no tracked folders recorded"), "{error}");
    }

    #[test]
    fn a_uuid_mismatch_is_refused_before_anything_is_written() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        let mappings = [mapping(&root, "/src")];
        let mut sidecar = track(&image, &mappings, "out");
        // Another image's UUID: a copied sidecar or a wrapper mix-up.
        sidecar.image_uuid = "0".repeat(32);
        sidecar.write(&image).unwrap();

        let error = snapshot(&image, &options()).unwrap_err();
        assert!(matches!(error, Error::UuidMismatch(_)), "{error}");
        assert!(error.to_string().contains("does not match"), "{error}");
        assert_eq!(head(&repo, "out"), None, "no object is written");
        assert!(pending(&repo, "out").is_empty());
    }

    #[test]
    fn ignore_uuid_publishes_and_records_the_mismatch() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        let mappings = [mapping(&root, "/src")];
        let mut sidecar = track(&image, &mappings, "out");
        let expected = sidecar.image_uuid.clone();
        sidecar.image_uuid = "0".repeat(32);
        sidecar.write(&image).unwrap();
        change_file(&image, "/src", "a.txt", b"a2\n");

        let mut options = options();
        options.ignore_uuid = true;
        let outcome = snapshot(&image, &options).expect("the override publishes");
        let mismatch = outcome.uuid_mismatch.expect("the mismatch is recorded");
        assert_eq!(mismatch.expected, "0".repeat(32));
        assert_eq!(mismatch.found, expected);
        assert!(
            outcome
                .notes
                .iter()
                .any(|note| note.contains("does not match") && note.contains("anyway")),
            "{:?}",
            outcome.notes
        );

        // The override is part of the commit history, not only the report.
        let RepoOutcome::Published(sha) = &outcome.repos[0].outcome else {
            panic!("expected a published snapshot, got {:?}", outcome.repos[0]);
        };
        let message = commit_message(&repo, sha);
        assert!(
            message.contains("does not match the tracking sidecar"),
            "{message}"
        );
    }

    #[test]
    fn an_untracked_mapping_is_a_note() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        let mut mappings = vec![mapping(&root, "/src")];
        mappings.push(Mapping {
            host: normalize_host_path(&directory.path().join("plain")),
            image: "/b.txt".to_owned(),
            kind: MappingKind::Dir,
            repo: None,
            repo_relative: String::new(),
        });
        track(&image, &mappings, "out");
        change_file(&image, "/src", "a.txt", b"a2\n");

        let outcome = snapshot(&image, &options()).unwrap();
        assert_eq!(outcome.repos.len(), 1, "only the tracked repo runs");
        assert_eq!(head(&repo, "out"), Some(published(&outcome.repos[0])));
        assert!(
            outcome
                .notes
                .iter()
                .any(|note| note.contains("not tracked") && note.contains(&mappings[1].host)),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn a_deleted_repository_root_is_a_failed_repo() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        track(&image, &[mapping(&root, "/src")], "out");
        change_file(&image, "/src", "a.txt", b"a2\n");
        // The user deleted the checkout since create.
        fs::remove_dir_all(&repo.root).unwrap();

        let outcome = snapshot(&image, &options()).unwrap();
        assert_eq!(outcome.repos.len(), 1);
        let RepoOutcome::Failed(RepoFailure::Repository(reason)) = &outcome.repos[0].outcome else {
            panic!("expected a failed repo, got {:?}", outcome.repos[0].outcome);
        };
        assert!(reason.contains("no longer exists"), "{reason}");
        assert!(!outcome.is_complete(), "a failed repository fails the run");
    }

    #[test]
    fn one_failed_repository_does_not_undo_the_other() {
        let directory = tempfile::tempdir().unwrap();
        let Some(one) = init_repo(&directory.path().join("one")) else {
            return;
        };
        let Some(two) = init_repo(&directory.path().join("two")) else {
            return;
        };
        let image = image_with(
            directory.path(),
            &[("one/a.txt", b"a\n"), ("two/a.txt", b"b\n")],
        );
        let one_root = normalize_host_path(&one.root);
        let two_root = normalize_host_path(&two.root);
        let mappings = [mapping(&one_root, "/one"), mapping(&two_root, "/two")];
        let mut sidecar = track(&image, &mappings, "out");

        // The second repository loses the object its base names: its
        // snapshot fails, the first one's must not be undone.
        two.delete_refs(&["refs/ext4kit/out/base".to_owned()])
            .unwrap();
        sidecar.repos[1].base_commit = "0".repeat(40);
        sidecar.write(&image).unwrap();
        change_file(&image, "/one", "a.txt", b"a2\n");

        let outcome = snapshot(&image, &options()).unwrap();
        assert_eq!(outcome.repos.len(), 2);
        let first = published(&outcome.repos[0]);
        assert_eq!(head(&one, "out"), Some(first.clone()));
        let RepoOutcome::Failed(RepoFailure::Repository(reason)) = &outcome.repos[1].outcome else {
            panic!("expected a failed repo, got {:?}", outcome.repos[1].outcome);
        };
        assert!(reason.contains("no longer exists"), "{reason}");
        assert_eq!(head(&two, "out"), None);
        assert!(pending(&one, "out").is_empty());
        assert!(pending(&two, "out").is_empty());
        assert!(!outcome.is_complete());
        assert_eq!(outcome.repos[1].root, two_root);

        // A re-run rebuilds the same tree for the first repository.
        let again = snapshot(&image, &options()).unwrap();
        assert_eq!(again.repos[0].outcome, RepoOutcome::NoChanges);
        assert_eq!(head(&one, "out"), Some(first));
    }

    #[test]
    fn a_concurrent_head_move_is_aggregated_by_failure() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        let sidecar = track(&image, &[mapping(&root, "/src")], "out");
        change_file(&image, "/src", "a.txt", b"a2\n");
        let first = published(&snapshot(&image, &options()).unwrap().repos[0]);

        // Another run moves `head` back to the base while this one builds.
        change_file(&image, "/src", "a.txt", b"a3\n");
        let base = sidecar.repos[0].base_commit.clone();
        let moved_to = base.clone();
        let moved = repo.clone();
        let mut options = options();
        options.after_build = Some(std::sync::Arc::new(move || {
            let status = Command::new("git")
                .arg("-C")
                .arg(&moved.root)
                .args(["update-ref", "refs/ext4kit/out/head", &moved_to])
                .status()
                .unwrap();
            assert!(status.success());
        }));

        let outcome = snapshot(&image, &options).unwrap();
        assert_eq!(outcome.repos[0].outcome, RepoOutcome::Concurrent);
        assert_eq!(head(&repo, "out"), Some(base));
        assert_ne!(head(&repo, "out"), Some(first), "the mover's value wins");
        // A concurrent run wrote nothing but still did not finish its job.
        assert!(outcome.has_concurrent());
        assert!(outcome.is_retryable(), "a fresh run may win the race");
        assert!(!outcome.is_complete());
    }

    #[test]
    fn an_upfront_gate_refuses_without_walking() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        track(&image, &[mapping(&root, "/src")], "out");
        change_file(&image, "/src", "a.txt", b"a2\n");
        // The VM still has the image open: needs_recovery set.
        let mut bytes = fs::read(&image).unwrap();
        let offset = 1024 + 0x60; // s_feature_incompat
        let incompat = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        bytes[offset..offset + 4]
            .copy_from_slice(&(incompat | EXT4_FEATURE_INCOMPAT_RECOVER).to_le_bytes());
        fs::write(&image, bytes).unwrap();

        let error = snapshot(&image, &options()).unwrap_err();
        assert!(matches!(error, Error::Refused(Gate::FreezeLost)), "{error}");
        assert!(
            error.to_string().contains("refusing to snapshot"),
            "{error}"
        );
        assert_eq!(head(&repo, "out"), None);
        assert!(pending(&repo, "out").is_empty());

        // The override records the gate, publishes, and puts the gate in
        // the commit history: the up-front gate is known before the build.
        let mut options = options();
        options.allow_unstable = true;
        let outcome = snapshot(&image, &options).unwrap();
        assert_eq!(outcome.gates, vec![Gate::FreezeLost]);
        let sha = published(&outcome.repos[0]);
        assert_eq!(head(&repo, "out"), Some(sha.clone()));
        let message = commit_message(&repo, &sha);
        assert!(
            message.contains("published despite a failed gate")
                && message.contains("freeze was lost"),
            "{message}"
        );
    }

    #[test]
    fn a_nonempty_journal_is_a_typed_run_level_refusal() {
        use std::io::{Seek, SeekFrom, Write};

        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        track(&image, &[mapping(&root, "/src")], "out");

        // The default journal is one contiguous run in the inode's inline
        // extent; s_start (big-endian) at 0x1C marks a pending transaction.
        let (reader, _state) = ImageReader::open(&image).unwrap();
        let inum = reader.superblock()._s_journal_inum;
        let inode = reader.read_inode_fresh(inum).unwrap();
        let start_hi = u16::from_le_bytes(inode.i_block[18..20].try_into().unwrap());
        let start_lo = u32::from_le_bytes(inode.i_block[20..24].try_into().unwrap());
        let block = u64::from(start_lo) | (u64::from(start_hi) << 32);
        drop(reader);
        let mut file = fs::OpenOptions::new().write(true).open(&image).unwrap();
        file.seek(SeekFrom::Start(block * BLOCK_SIZE as u64 + 0x1C))
            .unwrap();
        file.write_all(&1u32.to_be_bytes()).unwrap();
        drop(file);

        let error = snapshot(&image, &options()).unwrap_err();
        assert!(
            matches!(error, Error::Refused(Gate::JournalNotEmpty)),
            "{error}"
        );
        assert!(!matches!(error, Error::Internal(_)), "{error}");
        assert_eq!(head(&repo, "out"), None, "no object is written");
    }

    #[test]
    fn replace_mounted_records_the_missing_freeze() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        track(&image, &[mapping(&root, "/src")], "out");
        change_file(&image, "/src", "a.txt", b"a2\n");
        // The crash marker: needs_recovery set with the journal empty.
        let mut bytes = fs::read(&image).unwrap();
        let offset = 1024 + 0x60; // s_feature_incompat
        let incompat = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        bytes[offset..offset + 4]
            .copy_from_slice(&(incompat | EXT4_FEATURE_INCOMPAT_RECOVER).to_le_bytes());
        fs::write(&image, bytes).unwrap();

        let mut options = options();
        options.crash_recovery_ok = true;
        let outcome = snapshot(&image, &options).expect("a crash with an empty journal publishes");
        assert!(
            outcome.gates.is_empty(),
            "no gate fires; the user asserted the crash"
        );
        assert!(
            outcome.crash_recovered,
            "the outcome records the missing freeze"
        );
        assert!(
            outcome
                .notes
                .iter()
                .any(|note| note.contains("not cleanly unmounted")),
            "{:?}",
            outcome.notes
        );

        // The assertion is part of the history, not only the transient
        // report: a wrapper or a reviewer can tell it from a frozen run.
        let sha = published(&outcome.repos[0]);
        let message = commit_message(&repo, &sha);
        assert!(message.contains("not cleanly unmounted"), "{message}");
        assert!(message.contains("freeze guarantee"), "{message}");
    }

    #[test]
    fn the_sidecar_is_never_written() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        track(&image, &[mapping(&root, "/src")], "out");
        change_file(&image, "/src", "a.txt", b"a2\n");
        let path = Sidecar::path_for(&image);
        let before = fs::read(&path).unwrap();

        snapshot(&image, &options()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_fault_after_one_repository_published_is_a_report_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let Some(one) = init_repo(&directory.path().join("one")) else {
            return;
        };
        let Some(two) = init_repo(&directory.path().join("two")) else {
            return;
        };
        let image = image_with(
            directory.path(),
            &[("one/a.txt", b"a\n"), ("two/a.txt", b"b\n")],
        );
        let one_root = normalize_host_path(&one.root);
        let two_root = normalize_host_path(&two.root);
        let mappings = [mapping(&one_root, "/one"), mapping(&two_root, "/two")];
        track(&image, &mappings, "out");
        change_file(&image, "/one", "a.txt", b"a2\n");
        change_file(&image, "/two", "a.txt", b"b2\n");

        // The first repository publishes; the second disappears before
        // its own turn. Once the repository loop has started, a failure is
        // a per-repository result, so the run must come back `Ok` with the
        // first commit still published.
        let two_path = two.root.clone();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let mut options = options();
        options.after_build = Some(std::sync::Arc::new(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                fs::remove_dir_all(&two_path).unwrap();
            }
        }));

        let report = snapshot(&image, &options).expect("a per-repository failure is not run-level");
        let RepoOutcome::Published(first) = &report.repos[0].outcome else {
            panic!(
                "expected the first repository to publish, got {:?}",
                report.repos[0]
            );
        };
        assert_eq!(head(&one, "out"), Some(first.clone()));
        let RepoOutcome::Failed(RepoFailure::Repository(reason)) = &report.repos[1].outcome else {
            panic!(
                "expected the second repository to fail, got {:?}",
                report.repos[1]
            );
        };
        assert!(reason.contains("no longer exists"), "{reason}");
        assert!(!report.is_complete());
        assert!(
            !report.is_retryable(),
            "a deleted checkout is not retryable"
        );
    }

    #[test]
    fn a_plan_reports_the_walk_and_writes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = init_repo(&directory.path().join("repo")) else {
            return;
        };
        let image = image_with(directory.path(), &[("src/a.txt", b"a\n")]);
        let root = normalize_host_path(&repo.root);
        track(&image, &[mapping(&root, "/src")], "out");
        change_file(&image, "/src", "a.txt", b"a2\n");
        let refs_before = repo.refs_with_prefix("refs/ext4kit/").unwrap();

        let plan = plan_snapshot(&image, &options()).expect("the plan succeeds");
        assert_eq!(plan.repos.len(), 1);
        let repo_plan = &plan.repos[0];
        assert!(repo_plan.failure.is_none(), "{:?}", repo_plan.failure);
        assert_eq!(repo_plan.refs.base, "refs/ext4kit/out/base");
        assert!(
            repo_plan.changes.streamed.contains(&"a.txt".to_owned()),
            "{:?}",
            repo_plan.changes
        );
        assert_eq!(head(&repo, "out"), None, "a plan publishes nothing");
        assert_eq!(
            repo.refs_with_prefix("refs/ext4kit/").unwrap(),
            refs_before,
            "a plan writes no ref"
        );
        assert!(
            !report::path_for(&image).exists(),
            "a plan writes no report"
        );
    }

    #[test]
    fn the_retry_rule_is_per_repository() {
        let report = |outcome| SnapshotReport {
            label: "out".to_owned(),
            repos: vec![RepoReport {
                root: "C:/src".to_owned(),
                refs: TrackedRefs::for_label("out"),
                outcome,
                notes: Vec::new(),
                phases: RepoPhases::default(),
                gates: Vec::new(),
                changed_paths: Vec::new(),
                changes: RepoChanges::default(),
                details: NoteSummary::default(),
                unborn: false,
            }],
            notes: Vec::new(),
            gates: Vec::new(),
            uuid_mismatch: None,
            crash_recovered: false,
            review: Vec::new(),
            report_warning: None,
            elapsed: Duration::ZERO,
        };
        for outcome in [
            RepoOutcome::Published("a".repeat(40)),
            RepoOutcome::NoChanges,
        ] {
            let report = report(outcome);
            assert!(report.is_complete());
            assert!(!report.is_retryable());
        }
        assert!(report(RepoOutcome::Concurrent).is_retryable());
        assert!(
            report(RepoOutcome::Failed(RepoFailure::Refused {
                gates: vec![Gate::FreezeLost],
                changed_paths: Vec::new(),
            }))
            .is_retryable()
        );
        assert!(
            !report(RepoOutcome::Failed(RepoFailure::Refused {
                gates: vec![Gate::JournalNotEmpty],
                changed_paths: Vec::new(),
            }))
            .is_retryable()
        );
    }

    #[test]
    fn a_missing_image_is_reported_the_same_way_by_both_entry_points() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("missing.img");
        let error = snapshot(&image, &options()).unwrap_err();
        assert!(matches!(error, Error::NotFound(_)), "{error}");
        let error = plan_snapshot(&image, &options()).unwrap_err();
        assert!(matches!(error, Error::NotFound(_)), "{error}");
    }

    #[test]
    fn options_and_reports_are_send_and_sync() {
        // A wrapper calls from its own supervisor threads, so every value
        // that crosses that boundary must be safe to move and share.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SnapshotOptions>();
        assert_send_sync::<SnapshotReport>();
        assert_send_sync::<SnapshotPlan>();
        assert_send_sync::<Error>();
    }

    #[test]
    fn default_options_are_the_safe_ones() {
        let options = SnapshotOptions::default();
        assert!(options.max_blob_bytes.is_none(), "the library default");
        assert!(options.max_total_bytes.is_none(), "the image bounds it");
        assert!(!options.allow_unstable);
        assert!(!options.ignore_uuid);
        assert!(!options.crash_recovery_ok);
        // The one documented exception: only a caller with no guest may
        // leave the freeze gate out.
        assert!(options.before_publish.is_none());
        assert!(options.report_path.is_none());
        assert!(options.after_build.is_none());
    }

    /// The SHA of a published report.
    fn published(report: &RepoReport) -> String {
        match &report.outcome {
            RepoOutcome::Published(sha) => sha.clone(),
            other => panic!("expected a published snapshot, got {other:?}"),
        }
    }
}
