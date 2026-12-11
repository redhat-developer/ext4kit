//! Publishing one repository's snapshot.
//!
//! The commit is built into a per-run scratch ref
//! (`refs/ext4kit/<label>/pending/<pid>-<random>`), so a killed run can
//! never leave `head` half-updated: the scratch ref is swept at the next
//! start and deleted on every exit path. Only after the build, the
//! unchanged-tree check and every publication gate does one
//! `update-ref --stdin` move `head` with a compare-and-swap.
//!
//! Publication is per repository; the run-level driver groups the
//! mappings and collects one [`RepoReport`] per repository.
//!
//! Concurrent snapshot runs of the same label and repository are **not**
//! supported: the start-up sweep owns every `pending/` ref of the label,
//! so two live runs would delete each other's scratch refs. The
//! compare-and-swap still protects `head` against any external mover of
//! the ref, and [`RepoOutcome::Concurrent`] reports exactly that case.

use super::{
    RepoSettings, RunOptions,
    gate::{self, Gate},
};
use crate::ext4::reader::ImageReader;
use crate::host::git::Repo;
use crate::tracked::{
    Mapping,
    commit::{self, BaseOptions, Budget, BudgetExceeded, CommitRequest, NoteSummary},
    refs::TrackedRefs,
    scan::EntryKind,
    sidecar::RepoRecord,
};
use anyhow::{Context, Result, anyhow, bail};
use std::{
    fmt,
    path::Path,
    time::{Duration, Instant},
};

/// What happened to one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoOutcome {
    /// `head` moved to this commit.
    Published(String),
    /// The image held the same tree as the previous head, so nothing was
    /// written and no ref moved.
    NoChanges,
    /// Another run moved `head` while this one was building.
    Concurrent,
    /// The snapshot was refused or could not be built.
    Failed(RepoFailure),
}

/// Why one repository did not publish.
///
/// The late gates are typed here, built where they fire, so a wrapper
/// never recovers a refusal from display text. The free-text variants
/// name no CLI flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoFailure {
    /// A publication gate fired after the commit was built, including the
    /// wrapper's `before_publish` lease check. `changed_paths` is the
    /// stability pass's evidence for [`Gate::Unstable`].
    Refused {
        gates: Vec<Gate>,
        changed_paths: Vec<String>,
    },
    /// The run's byte budget was exhausted while streaming.
    BudgetExceeded(BudgetExceeded),
    /// The repository is stale, moved or missing, or the sidecar maps no
    /// paths into it.
    Repository(String),
    /// The scan, the stream or the fast-import build failed.
    Build(String),
    /// A git command failed.
    Git(String),
}

impl RepoFailure {
    /// A fresh freeze and run may succeed: a refusal where every gate is
    /// [`Gate::Unstable`], [`Gate::FreezeLost`] or
    /// [`Gate::BeforePublish`]. [`Gate::JournalNotEmpty`] needs the kernel
    /// to replay the journal first, and the other variants need the user
    /// to fix something.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Refused { gates, .. } => {
                !gates.is_empty()
                    && gates.iter().all(|gate| {
                        matches!(
                            gate,
                            Gate::Unstable | Gate::FreezeLost | Gate::BeforePublish
                        )
                    })
            }
            _ => false,
        }
    }

    /// The guest-side advice for every gate a refusal fired, deduplicated.
    ///
    /// The display states the fact only; a caller that shows the failure
    /// to a person adds these.
    pub fn remedies(&self) -> Vec<&'static str> {
        let Self::Refused { gates, .. } = self else {
            return Vec::new();
        };
        let mut remedies = Vec::new();
        for gate in gates {
            let remedy = gate.remedy();
            if !remedies.contains(&remedy) {
                remedies.push(remedy);
            }
        }
        remedies
    }
}

impl fmt::Display for RepoFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused {
                gates,
                changed_paths,
            } => {
                let gates = gates
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                formatter.write_str(&gates)?;
                if !changed_paths.is_empty() {
                    write!(
                        formatter,
                        " (changed: {})",
                        commit::summarize(changed_paths)
                    )?;
                }
                Ok(())
            }
            Self::BudgetExceeded(error) => write!(formatter, "{error}"),
            Self::Repository(reason) | Self::Build(reason) | Self::Git(reason) => {
                formatter.write_str(reason)
            }
        }
    }
}

/// Classifies a git command failure.
fn git_failure(error: anyhow::Error) -> RepoFailure {
    RepoFailure::Git(format!("{error:#}"))
}

/// Classifies a stale or unusable repository record: a sidecar base commit
/// that no longer resolves, or a base ref that cannot be restored.
fn repository_failure(error: anyhow::Error) -> RepoFailure {
    RepoFailure::Repository(format!("{error:#}"))
}

/// Classifies a build failure, keeping the budget error typed so a caller
/// can retry or raise the budget from the variant rather than the text.
fn build_failure(error: anyhow::Error) -> RepoFailure {
    match error.downcast::<BudgetExceeded>() {
        Ok(exceeded) => RepoFailure::BudgetExceeded(exceeded),
        Err(error) => RepoFailure::Build(format!("{error:#}")),
    }
}

/// What a dry run's commit plan holds. Paths are repo-relative, in walk
/// order. The plan is the walk, not a diff against the parent, so an
/// unchanged image still lists its files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlannedChanges {
    /// Paths the plan would stream into the commit.
    pub streamed: Vec<String>,
    /// Regular files over the per-blob limit, which a real run leaves out
    /// and keeps HEAD's version of where present.
    pub over_limit: Vec<String>,
    /// Paths whose parent-tree entry the commit would keep, because the
    /// image could not supply them.
    pub carried_forward: Vec<String>,
    /// Mapped subtrees the commit would clear; the repository root is
    /// implicit and never listed.
    pub cleared: Vec<String>,
}

/// Where one repository's snapshot spent its time, for `--verbose`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepoPhases {
    /// Walking the image and planning the commit.
    pub scan: Duration,
    /// Streaming blobs and writing the commit.
    pub stream: Duration,
    /// The unchanged-tree check, the gates and the compare-and-swap.
    pub publish: Duration,
}

/// What one repository's snapshot changed, between the parent commit and
/// the commit it built. Repo-relative paths in git's sorted order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoChanges {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

/// One repository's result, with the notes its build and gates produced
/// and where its time went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoReport {
    pub root: String,
    /// The full ref names of this image's chain in that repository.
    pub refs: TrackedRefs,
    pub outcome: RepoOutcome,
    pub notes: Vec<String>,
    pub phases: RepoPhases,
    /// The gates that fired for this repository. The up-front gates are
    /// known before the walk and live in [`SnapshotReport::gates`]; these
    /// are the ones that fired after the commit was built.
    pub gates: Vec<Gate>,
    /// Image paths the stability check found changed.
    pub changed_paths: Vec<String>,
    /// The paths the built commit adds, modifies and deletes. Empty for an
    /// unchanged tree.
    pub changes: RepoChanges,
    /// The structured categories behind `notes`, for the JSON report.
    pub details: NoteSummary,
    /// The label's base commit has no parent, so the repository had no
    /// commits at create and `cherry-pick` has no HEAD to apply onto.
    pub unborn: bool,
}

/// Deletes a scratch ref when it goes out of scope, so every error path
/// cleans up. The SHA is known once the commit exists; before that the
/// ref is deleted by name (it cannot have been created by anyone else).
struct ScratchRef<'a> {
    repo: &'a Repo,
    reference: String,
    sha: Option<String>,
}

impl<'a> ScratchRef<'a> {
    fn new(repo: &'a Repo, reference: String) -> Self {
        Self {
            repo,
            reference,
            sha: None,
        }
    }
}

impl Drop for ScratchRef<'_> {
    fn drop(&mut self) {
        // A cleanup failure must not fail a snapshot that already
        // published; a leftover scratch ref is swept by the next run.
        let _ = match &self.sha {
            Some(sha) => self
                .repo
                .delete_refs_exact(&[(self.reference.clone(), sha.clone())]),
            None => self.repo.delete_refs(std::slice::from_ref(&self.reference)),
        };
    }
}

/// Appends one repository's current image state to the label's chain and
/// returns what happened.
///
/// `record` names the repository and the base commit create wrote;
/// `mappings` are the sidecar mappings that live in this repository;
/// `settings` are the sidecar facts every commit of this image shares (the
/// chain, the create-time `include_ignored`, and any run note such as a
/// UUID mismatch). `budget` is the run's byte budget, shared across every
/// repository so a multi-repo run stays under one cap.
///
/// Errors are repository-level: a build or git failure, or an exhausted
/// byte budget. A refused gate is *not* an error; it is
/// [`RepoOutcome::Failed`] with [`RepoFailure::Refused`], so the caller can
/// still report the other repositories that did publish.
pub(crate) fn snapshot_repo(
    reader: &ImageReader,
    record: &RepoRecord,
    mappings: &[&Mapping],
    image: &Path,
    settings: &RepoSettings<'_>,
    options: &RunOptions,
    budget: &mut Budget,
) -> Result<RepoReport, RepoFailure> {
    let repo = Repo::at(record.root.as_str());
    let refs = settings.refs.clone();
    let mut notes = Vec::new();
    let root = record.root.clone();

    // A killed run can leave its scratch ref behind; the next run owns
    // every pending ref of the label.
    let stale = repo
        .refs_with_prefix(&refs.pending_prefix())
        .map_err(git_failure)?;
    repo.delete_refs(&stale).map_err(git_failure)?;

    let head = refs.head.clone();
    let base = refs.base.clone();
    let head_at_start = repo.rev_parse_optional(&head).map_err(git_failure)?;
    // The base is both the counter's start and the eol anchor, so it is
    // restored whenever the object survives, even when `head` exists:
    // a user may delete the ref while keeping the object.
    let base_sha = match repo.rev_parse_optional(&base).map_err(git_failure)? {
        Some(sha) => sha,
        None => restore_base(&repo, &base, record).map_err(repository_failure)?,
    };
    let parent = head_at_start.clone().unwrap_or_else(|| base_sha.clone());
    // `base^` is the fixed eol tree, and its absence is also how the
    // footer knows the repository had no commits at create.
    let eol_reference = repo
        .rev_parse_optional(&format!("{base_sha}^"))
        .map_err(git_failure)?;
    let unborn = eol_reference.is_none();
    let report = |outcome: RepoOutcome,
                  notes: Vec<String>,
                  phases: RepoPhases,
                  gates: Vec<Gate>,
                  changed_paths: Vec<String>,
                  changes: RepoChanges,
                  details: NoteSummary| RepoReport {
        root: root.clone(),
        refs: refs.clone(),
        outcome,
        notes,
        phases,
        gates,
        changed_paths,
        changes,
        details,
        unborn,
    };
    let base_options = BaseOptions {
        label: settings.label.to_owned(),
        include_ignored: settings.include_ignored,
        max_blob_bytes: options.max_blob_bytes,
        max_total_bytes: options.max_total_bytes,
        unix_time: options.unix_time,
    };

    let number = repo
        .rev_list_count(&format!("{base_sha}..{parent}"))
        .map_err(git_failure)?
        + 1;

    let reference = format!(
        "{}{}-{}",
        refs.pending_prefix(),
        std::process::id(),
        random_hex().map_err(|error| RepoFailure::Build(format!("{error:#}")))?
    );
    let mut scratch = ScratchRef::new(&repo, reference.clone());
    let mut message = format!(
        "snapshot {number} of {} ({})",
        image_name(image),
        commit::mapping_targets(mappings)
    );
    if let Some(note) = settings.message_note {
        message.push_str("\n\n");
        message.push_str(note);
    }
    let request = CommitRequest {
        parent: Some(parent.clone()),
        eol_reference,
        reference,
        message,
    };
    let artifact = commit::write_repo_commit(
        reader,
        &repo,
        mappings,
        &base_options,
        &request,
        budget,
        &mut notes,
    )
    .map_err(build_failure)?;
    let new = artifact.commit.clone();
    let details = artifact.notes;
    scratch.sha = Some(new.clone());
    let mut phases = RepoPhases {
        scan: artifact.scan,
        stream: artifact.stream,
        publish: Duration::ZERO,
    };

    if let Some(after_build) = &options.after_build {
        after_build();
    }
    let publish_started = Instant::now();

    // An unchanged tree leaves `head` and every ref untouched.
    if repo.tree_oid(&new).map_err(git_failure)? == repo.tree_oid(&parent).map_err(git_failure)? {
        phases.publish = publish_started.elapsed();
        return Ok(report(
            RepoOutcome::NoChanges,
            notes,
            phases,
            Vec::new(),
            Vec::new(),
            RepoChanges::default(),
            details,
        ));
    }
    // The report's change list is advisory: a corrupt or unreachable git
    // object must not cost the ref the run is about to publish. The
    // listing itself is plumbing (`diff-tree`), so no user diff
    // configuration can fail it.
    let changes = match repo.changes(&parent, &new) {
        Ok((added, modified, deleted)) => RepoChanges {
            added,
            modified,
            deleted,
        },
        Err(error) => {
            notes.push(format!(
                "the paths the commit changed could not be listed ({error:#})"
            ));
            RepoChanges::default()
        }
    };

    // The gates re-read the image now, after the last content read and
    // before the ref update. `--allow-unstable` still evaluates every
    // gate; it only decides what to do with a fired one.
    let state = reader
        .recheck_state()
        .map_err(|error| RepoFailure::Build(error.chain()))?;

    let mut fired = gate::state_gates(&state, options.crash_recovery_ok);
    if let Some(before_publish) = &options.before_publish
        && !before_publish.allow()
    {
        fired.push(Gate::BeforePublish);
    }
    let stability =
        gate::stability_gates(reader, &state, mappings, &artifact.scans).map_err(build_failure)?;
    fired.extend(stability.gates);
    let changed = stability.changed_paths;
    if !fired.is_empty() {
        if !options.allow_unstable {
            phases.publish = publish_started.elapsed();
            return Ok(report(
                RepoOutcome::Failed(RepoFailure::Refused {
                    gates: fired.clone(),
                    changed_paths: changed.clone(),
                }),
                notes,
                phases,
                fired,
                changed,
                changes,
                details,
            ));
        }
        for gate in &fired {
            notes.push(format!("published despite a failed gate: {gate}"));
        }
        if !changed.is_empty() {
            notes.push(format!(
                "paths changed while they were being read: {}",
                commit::summarize(&changed)
            ));
        }
    }

    // One compare-and-swap: `create` for a first snapshot, `update` with
    // the expected old value once `head` exists. A concurrent mover makes
    // the command fail, which is the concurrency signal, not an error.
    let command = match &head_at_start {
        Some(old) => format!("update {head} {new} {old}\n"),
        None => format!("create {head} {new}\n"),
    };
    match repo.update_ref_stdin(&command) {
        Ok(()) => {
            phases.publish = publish_started.elapsed();
            Ok(report(
                RepoOutcome::Published(new),
                notes,
                phases,
                fired,
                changed,
                changes,
                details,
            ))
        }
        Err(error) => {
            let current = repo
                .rev_parse_optional(&head)
                .with_context(|| {
                    format!(
                        "the update of {head} failed ({error:#}) and its current value \
                         could not be read"
                    )
                })
                .map_err(git_failure)?;
            if current != head_at_start {
                phases.publish = publish_started.elapsed();
                Ok(report(
                    RepoOutcome::Concurrent,
                    notes,
                    phases,
                    fired,
                    changed,
                    changes,
                    details,
                ))
            } else {
                Err(git_failure(
                    error.context(format!("cannot move {head} in {}", record.root)),
                ))
            }
        }
    }
}

/// What planning one repository produced.
pub(crate) struct RepoPlanData {
    pub changes: PlannedChanges,
    pub notes: Vec<String>,
    pub phases: RepoPhases,
    pub unborn: bool,
}

/// Plans one repository's commit without writing a ref, an object or the
/// sidecar. The read-only counterpart of [`snapshot_repo`], used by
/// [`super::plan_snapshot`].
pub(crate) fn plan_repo(
    reader: &ImageReader,
    record: &RepoRecord,
    mappings: &[&Mapping],
    settings: &RepoSettings<'_>,
    max_blob_bytes: u64,
) -> Result<RepoPlanData, RepoFailure> {
    let repo = Repo::at(record.root.as_str());
    let refs = &settings.refs;
    let head_at_start = repo.rev_parse_optional(&refs.head).map_err(git_failure)?;
    let base_sha = match repo.rev_parse_optional(&refs.base).map_err(git_failure)? {
        Some(sha) => sha,
        None => base_from_sidecar(&repo, record).map_err(repository_failure)?,
    };
    let parent = head_at_start.unwrap_or_else(|| base_sha.clone());
    let unborn = repo
        .rev_parse_optional(&format!("{base_sha}^"))
        .map_err(git_failure)?
        .is_none();
    let base_options = BaseOptions {
        label: settings.label.to_owned(),
        include_ignored: settings.include_ignored,
        max_blob_bytes,
        max_total_bytes: u64::MAX,
        unix_time: 0,
    };
    let plan = commit::plan_repo_commit(reader, &repo, mappings, &base_options, Some(&parent))
        .map_err(build_failure)?;
    let changes = planned_changes(mappings, &plan.planned, max_blob_bytes);
    let (notes, scan, _details) = plan.into_notes();
    Ok(RepoPlanData {
        changes,
        notes,
        phases: RepoPhases {
            scan,
            stream: Duration::ZERO,
            publish: Duration::ZERO,
        },
        unborn,
    })
}

/// Summarizes the plan a dry run would stream, in walk order. The per-blob
/// limit is part of the plan even though the per-run budget is not: a file
/// over it would be left out by the streaming half.
fn planned_changes(
    mappings: &[&Mapping],
    planned: &[commit::PlannedMapping],
    max_blob_bytes: u64,
) -> PlannedChanges {
    let mut changes = PlannedChanges::default();
    for (mapping, plan) in mappings.iter().zip(planned) {
        // A root mapping clears the whole tree; it is implicit, and
        // printing it on every run would say nothing.
        if plan.emit_delete
            && !mapping.repo_relative.is_empty()
            && !changes.cleared.contains(&mapping.repo_relative)
        {
            changes.cleared.push(mapping.repo_relative.clone());
        }
        for entry in &plan.included {
            if entry.kind == EntryKind::File && entry.size > max_blob_bytes {
                changes.over_limit.push(entry.repo_path.clone());
            } else {
                changes.streamed.push(entry.repo_path.clone());
            }
        }
        changes
            .carried_forward
            .extend(plan.carry_forward.iter().cloned());
    }
    changes
}

/// Resolves the sidecar's base commit, failing when the object itself is
/// gone. `rev-parse --verify` accepts a well-formed SHA without looking the
/// object up; peeling it to a commit forces the lookup, so a garbage
/// collected base is caught here instead of by `update-ref`.
fn base_from_sidecar(repo: &Repo, record: &RepoRecord) -> Result<String> {
    let sha = sidecar_base_sha(record)?;
    repo.rev_parse_optional(&format!("{sha}^{{commit}}"))?
        .ok_or_else(|| {
            anyhow!(
                "the base commit {sha} recorded for {} no longer exists; re-create the \
                 image with tracking to start a new chain",
                record.root
            )
        })
}

/// The sidecar's base commit, validated as a SHA before it reaches git.
fn sidecar_base_sha(record: &RepoRecord) -> Result<&str> {
    let sha = record.base_commit.trim();
    if sha.is_empty() {
        bail!(
            "the tracking sidecar records no base commit for {}",
            record.root
        );
    }
    // The sidecar is a file next to the image, not a field git validated;
    // a corrupted value starting with `-` must not reach git as an option.
    if !sha.chars().all(|character| character.is_ascii_hexdigit()) {
        bail!(
            "the tracking sidecar records an invalid base commit {sha:?} for {}",
            record.root
        );
    }
    Ok(sha)
}

/// Restores `refs/ext4kit/<label>/base` from the SHA the sidecar records,
/// failing when the object itself is gone.
fn restore_base(repo: &Repo, base: &str, record: &RepoRecord) -> Result<String> {
    let commit = base_from_sidecar(repo, record)?;
    if let Err(error) = repo.update_ref_stdin(&format!("create {base} {commit}\n")) {
        // Another run may have restored the same base between our read
        // and our create; that is success, not a failure.
        if repo.rev_parse_optional(base)?.as_deref() == Some(commit.as_str()) {
            return Ok(commit);
        }
        return Err(error.context(format!("cannot restore {base} in {}", record.root)));
    }
    Ok(commit)
}

/// The image's file name, for the commit message.
fn image_name(image: &Path) -> String {
    image
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| image.display().to_string())
}

/// Sixteen hex digits of randomness for the per-run scratch ref.
fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow!("cannot generate a scratch ref name: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::PosixMetadata;
    use crate::ext4::format::EXT4_ROOT_INO;
    use crate::host::git::git_available;
    use crate::host::git::test_support::repo_fixture;
    use crate::tracked::commit::{BaseOptions, write_base_refs};
    use crate::tracked::{MappingKind, normalize_host_path};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    /// Builds `files` under `/src` in an image called `name` inside
    /// `directory`.
    fn image_with(directory: &Path, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let mut builder = crate::ext4::test_support::fresh_builder().unwrap();
        let meta = PosixMetadata::default();
        let src = builder.mkdir(EXT4_ROOT_INO, "src", None).unwrap();
        for (file, data) in files {
            builder.add_file(src, file, data, &meta).unwrap();
        }
        let image = directory.join(name);
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();
        image
    }

    struct Fixture {
        directory: tempfile::TempDir,
        repo: Repo,
        mapping: Mapping,
        record: RepoRecord,
        image: PathBuf,
    }

    /// A repository with the given image content under `/src`, and the
    /// base commit create would have written.
    fn fixture(files: &[(&str, &[u8])]) -> Option<Fixture> {
        let (directory, repo) = repo_fixture(&[("keep.txt", "k\n")])?;
        let image = image_with(directory.path(), "out.img", files);
        let root = normalize_host_path(directory.path());
        let mapping = Mapping {
            host: root.clone(),
            image: "/src".to_owned(),
            kind: MappingKind::Dir,
            repo: Some(root.clone()),
            repo_relative: String::new(),
        };
        let base_options = BaseOptions {
            label: "out".to_owned(),
            include_ignored: false,
            max_blob_bytes: 1 << 20,
            max_total_bytes: 1 << 20,
            unix_time: 0,
        };
        let outcome = write_base_refs(&image, std::slice::from_ref(&mapping), &base_options)
            .expect("the base is written");
        let record = RepoRecord {
            root,
            base_commit: outcome.repos[0].base_commit.clone(),
            dirty_at_create: false,
        };
        Some(Fixture {
            directory,
            repo,
            mapping,
            record,
            image,
        })
    }

    fn options() -> RunOptions {
        RunOptions {
            max_blob_bytes: 1 << 20,
            max_total_bytes: 1 << 20,
            unix_time: 1_700_000_000,
            allow_unstable: false,
            crash_recovery_ok: false,
            before_publish: None,
            after_build: None,
        }
    }

    fn settings() -> RepoSettings<'static> {
        static REFS: std::sync::OnceLock<TrackedRefs> = std::sync::OnceLock::new();
        RepoSettings {
            label: "out",
            refs: REFS.get_or_init(|| TrackedRefs::for_label("out")),
            include_ignored: false,
            message_note: None,
        }
    }

    fn snapshot(fixture: &Fixture, options: &RunOptions) -> RepoReport {
        let (reader, _state) = ImageReader::open(&fixture.image).unwrap();
        let mut budget = Budget::new(options.max_total_bytes);
        snapshot_repo(
            &reader,
            &fixture.record,
            &[&fixture.mapping],
            &fixture.image,
            &settings(),
            options,
            &mut budget,
        )
        .expect("snapshot_repo succeeds")
    }

    fn published(report: RepoReport) -> String {
        match report.outcome {
            RepoOutcome::Published(sha) => sha,
            other => panic!("expected a published snapshot, got {other:?}"),
        }
    }

    /// Rewrites the fixture's image with new content, as an agent's work
    /// would change it after create.
    fn change_image(fixture: &Fixture, files: &[(&str, &[u8])]) {
        image_with(fixture.directory.path(), "out.img", files);
    }

    fn message(repo: &Repo, sha: &str) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .args(["log", "-1", "--format=%B", sha])
            .output()
            .expect("git runs");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn head(repo: &Repo) -> Option<String> {
        repo.rev_parse_optional("refs/ext4kit/out/head").unwrap()
    }

    #[test]
    fn the_first_snapshot_parents_on_the_base_and_the_next_chains() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        // The base already holds this tree, so the image must change for
        // the first snapshot to publish.
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        let first = published(snapshot(&fixture, &options()));
        assert_eq!(head(&fixture.repo), Some(first.clone()));
        assert_eq!(
            fixture.repo.rev_parse(&format!("{first}^")).unwrap(),
            fixture.record.base_commit
        );
        assert_eq!(
            message(&fixture.repo, &first),
            "snapshot 1 of out.img (/src)"
        );
        assert!(
            fixture
                .repo
                .refs_with_prefix("refs/ext4kit/out/pending/")
                .unwrap()
                .is_empty(),
            "the scratch ref is removed after publishing"
        );

        // A changed image chains onto the first snapshot.
        change_image(&fixture, &[("a.txt", b"a3\n")]);
        let second = published(snapshot(&fixture, &options()));
        assert_eq!(
            fixture.repo.rev_parse(&format!("{second}^")).unwrap(),
            first
        );
        assert_eq!(
            message(&fixture.repo, &second),
            "snapshot 2 of out.img (/src)"
        );
    }

    #[test]
    fn an_unchanged_image_publishes_nothing() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        let first = published(snapshot(&fixture, &options()));
        let report = snapshot(&fixture, &options());
        assert_eq!(report.outcome, RepoOutcome::NoChanges);
        assert_eq!(head(&fixture.repo), Some(first));
        assert!(
            fixture
                .repo
                .refs_with_prefix("refs/ext4kit/out/pending/")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_plan_writes_nothing() {
        let Some(fixture) = fixture_without_base() else {
            return;
        };
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        let refs_before = fixture.repo.refs_with_prefix("refs/ext4kit/").unwrap();
        let (reader, _state) = ImageReader::open(&fixture.image).unwrap();

        let plan = plan_repo(
            &reader,
            &fixture.record,
            &[&fixture.mapping],
            &settings(),
            1 << 20,
        )
        .expect("the plan succeeds");
        assert_eq!(plan.changes.streamed, vec!["a.txt".to_owned()]);
        assert!(plan.changes.over_limit.is_empty(), "{:?}", plan.changes);
        assert!(
            plan.changes.carried_forward.is_empty(),
            "{:?}",
            plan.changes
        );
        assert!(
            plan.changes.cleared.is_empty(),
            "a root mapping is implicit"
        );

        assert_eq!(
            fixture.repo.refs_with_prefix("refs/ext4kit/").unwrap(),
            refs_before,
            "a plan restores no base and leaves no scratch ref"
        );
        assert!(
            fixture
                .repo
                .rev_parse_optional("refs/ext4kit/out/base")
                .unwrap()
                .is_none(),
            "the missing base ref is not restored"
        );

        // The per-blob limit is decided from the plan's own sizes, exactly
        // as the streaming half decides it, so the preview never lists a
        // file a real run would leave out.
        let plan = plan_repo(
            &reader,
            &fixture.record,
            &[&fixture.mapping],
            &settings(),
            1,
        )
        .expect("the plan succeeds");
        assert!(plan.changes.streamed.is_empty(), "{:?}", plan.changes);
        assert_eq!(plan.changes.over_limit, vec!["a.txt".to_owned()]);
    }

    #[test]
    fn a_stale_scratch_ref_is_swept() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        // Plant what a run killed before its compare-and-swap leaves.
        let status = Command::new("git")
            .arg("-C")
            .arg(&fixture.repo.root)
            .args([
                "update-ref",
                "refs/ext4kit/out/pending/9999-deadbeefdeadbeef",
                "HEAD",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        published(snapshot(&fixture, &options()));
        assert!(
            fixture
                .repo
                .refs_with_prefix("refs/ext4kit/out/pending/")
                .unwrap()
                .is_empty(),
            "the next run sweeps the killed run's scratch ref"
        );
    }

    #[test]
    fn a_missing_base_is_restored_from_the_sidecar_sha() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        let first = published(snapshot(&fixture, &options()));
        // The user deleted the base ref while the object survives.
        fixture
            .repo
            .delete_refs(&["refs/ext4kit/out/base".to_owned()])
            .unwrap();
        assert!(
            fixture
                .repo
                .rev_parse_optional("refs/ext4kit/out/base")
                .unwrap()
                .is_none()
        );

        image_with(fixture.directory.path(), "out.img", &[("a.txt", b"a3\n")]);
        let second = published(snapshot(&fixture, &options()));
        assert_eq!(
            fixture.repo.rev_parse("refs/ext4kit/out/base").unwrap(),
            fixture.record.base_commit,
            "the base ref is restored to the create-time commit"
        );
        assert_eq!(
            fixture.repo.rev_parse(&format!("{second}^")).unwrap(),
            first
        );
    }

    /// Deletes the base ref and returns the fixture, so a snapshot must
    /// take the restore path.
    fn fixture_without_base() -> Option<Fixture> {
        let fixture = fixture(&[("a.txt", b"a\n")])?;
        fixture
            .repo
            .delete_refs(&["refs/ext4kit/out/base".to_owned()])
            .unwrap();
        Some(fixture)
    }

    fn snapshot_error(fixture: &Fixture, record: &RepoRecord) -> String {
        let (reader, _state) = ImageReader::open(&fixture.image).unwrap();
        let mut budget = Budget::new(1 << 20);
        let error = snapshot_repo(
            &reader,
            record,
            &[&fixture.mapping],
            &fixture.image,
            &settings(),
            &options(),
            &mut budget,
        )
        .expect_err("the snapshot must fail");
        format!("{error:#}")
    }

    #[test]
    fn a_base_object_that_is_gone_is_reported() {
        let Some(fixture) = fixture_without_base() else {
            return;
        };
        let mut record = fixture.record.clone();
        // A well-formed SHA that no object answers to: the sidecar's
        // commit was garbage-collected.
        record.base_commit = "0123456789abcdef0123456789abcdef01234567".to_owned();
        let error = snapshot_error(&fixture, &record);
        assert!(error.contains("no longer exists"), "{error}");
    }

    #[test]
    fn a_sidecar_without_a_base_commit_is_reported() {
        let Some(fixture) = fixture_without_base() else {
            return;
        };
        let mut record = fixture.record.clone();
        record.base_commit = String::new();
        let error = snapshot_error(&fixture, &record);
        assert!(error.contains("records no base commit"), "{error}");
    }

    #[test]
    fn a_non_hex_base_commit_never_reaches_git_as_an_option() {
        let Some(fixture) = fixture_without_base() else {
            return;
        };
        let mut record = fixture.record.clone();
        record.base_commit = "--all".to_owned();
        let error = snapshot_error(&fixture, &record);
        assert!(error.contains("invalid base commit"), "{error}");
    }

    #[test]
    fn repo_failure_retryability_is_table_tested() {
        let refused = |gates: Vec<Gate>| RepoFailure::Refused {
            gates,
            changed_paths: Vec::new(),
        };
        assert!(refused(vec![Gate::FreezeLost]).is_retryable());
        assert!(refused(vec![Gate::Unstable]).is_retryable());
        assert!(refused(vec![Gate::BeforePublish]).is_retryable());
        assert!(
            refused(vec![Gate::FreezeLost, Gate::Unstable, Gate::BeforePublish]).is_retryable()
        );
        assert!(!refused(vec![Gate::JournalNotEmpty]).is_retryable());
        assert!(!refused(vec![Gate::FreezeLost, Gate::JournalNotEmpty]).is_retryable());
        assert!(!RepoFailure::Repository(String::new()).is_retryable());
        assert!(!RepoFailure::Build(String::new()).is_retryable());
        assert!(!RepoFailure::Git(String::new()).is_retryable());
    }

    #[test]
    fn a_refusal_carries_its_gate_remedies() {
        let failure = RepoFailure::Refused {
            gates: vec![Gate::FreezeLost, Gate::Unstable, Gate::FreezeLost],
            changed_paths: Vec::new(),
        };
        assert_eq!(
            failure.remedies(),
            vec![Gate::FreezeLost.remedy(), Gate::Unstable.remedy()]
        );
        assert!(RepoFailure::Repository(String::new()).remedies().is_empty());
    }

    #[test]
    fn an_exhausted_budget_is_a_typed_repo_failure() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        let (reader, _state) = ImageReader::open(&fixture.image).unwrap();
        let mut budget = Budget::new(1);
        let failure = snapshot_repo(
            &reader,
            &fixture.record,
            &[&fixture.mapping],
            &fixture.image,
            &settings(),
            &options(),
            &mut budget,
        )
        .expect_err("one byte cannot cover the tree");
        assert!(
            matches!(failure, RepoFailure::BudgetExceeded(_)),
            "{failure:?}"
        );
        assert!(!failure.is_retryable());
    }

    #[test]
    fn a_before_publish_refusal_publishes_nothing() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        let mut options = options();
        options.before_publish = Some(Arc::new(|| false));
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        let report = snapshot(&fixture, &options);
        let RepoOutcome::Failed(failure) = report.outcome else {
            panic!("expected a refusal, got {:?}", report.outcome);
        };
        assert_eq!(
            failure,
            RepoFailure::Refused {
                gates: vec![Gate::BeforePublish],
                changed_paths: Vec::new(),
            }
        );
        assert_eq!(head(&fixture.repo), None, "no head is created");
        assert!(
            fixture
                .repo
                .refs_with_prefix("refs/ext4kit/out/pending/")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn allow_unstable_publishes_and_records_the_gate() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        let mut options = options();
        options.allow_unstable = true;
        options.before_publish = Some(Arc::new(|| false));
        let report = snapshot(&fixture, &options);
        let RepoOutcome::Published(sha) = report.outcome else {
            panic!("--allow-unstable must publish, got {:?}", report.outcome);
        };
        assert_eq!(head(&fixture.repo), Some(sha));
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("published despite a failed gate")
                    && note.contains("freeze lease")),
            "{:?}",
            report.notes
        );
        assert!(
            fixture
                .repo
                .refs_with_prefix("refs/ext4kit/out/pending/")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_head_moved_between_build_and_cas_is_concurrent() {
        let Some(fixture) = fixture(&[("a.txt", b"a\n")]) else {
            return;
        };
        change_image(&fixture, &[("a.txt", b"a2\n")]);
        let first = published(snapshot(&fixture, &options()));
        change_image(&fixture, &[("a.txt", b"moved\n")]);

        // Another run moves head back to the base while this one builds.
        let repo = fixture.repo.clone();
        let base = fixture.record.base_commit.clone();
        let moved_to = base.clone();
        let mut options = options();
        options.after_build = Some(Arc::new(move || {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo.root)
                .args(["update-ref", "refs/ext4kit/out/head", &moved_to])
                .status()
                .expect("git runs");
            assert!(status.success());
        }));
        let report = snapshot(&fixture, &options);
        assert_eq!(report.outcome, RepoOutcome::Concurrent);
        assert_eq!(head(&fixture.repo), Some(base), "the mover's value wins");
        assert_ne!(head(&fixture.repo), Some(first));
        assert!(
            fixture
                .repo
                .refs_with_prefix("refs/ext4kit/out/pending/")
                .unwrap()
                .is_empty()
        );
    }

    /// An initialized repository with no commit yet, to model an unborn
    /// HEAD at create time.
    fn unborn_repo(directory: &Path) -> Option<Repo> {
        if !git_available() {
            if std::env::var_os("EXT4KIT_REQUIRE_GIT").is_some() {
                panic!("EXT4KIT_REQUIRE_GIT is set but git was not found");
            }
            return None;
        }
        let repo = Repo::at(directory.to_owned());
        let succeeds = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(directory)
                .args(args)
                .output()
                .expect("git runs")
                .status
                .success()
        };
        assert!(succeeds(&["init", "--quiet"]));
        assert!(succeeds(&["config", "user.email", "t@example.com"]));
        assert!(succeeds(&["config", "user.name", "T"]));
        assert!(succeeds(&["config", "commit.gpgsign", "false"]));
        Some(repo)
    }

    #[test]
    fn an_unborn_repository_publishes_without_an_eol_reference() {
        let directory = tempfile::tempdir().unwrap();
        let Some(repo) = unborn_repo(directory.path()) else {
            return;
        };
        let image = image_with(directory.path(), "out.img", &[("a.txt", b"a\n")]);
        let root = normalize_host_path(directory.path());
        let mapping = Mapping {
            host: root.clone(),
            image: "/src".to_owned(),
            kind: MappingKind::Dir,
            repo: Some(root.clone()),
            repo_relative: String::new(),
        };
        let base_options = BaseOptions {
            label: "out".to_owned(),
            include_ignored: false,
            max_blob_bytes: 1 << 20,
            max_total_bytes: 1 << 20,
            unix_time: 0,
        };
        let outcome = write_base_refs(&image, std::slice::from_ref(&mapping), &base_options)
            .expect("the base of an unborn repository is written");
        let record = RepoRecord {
            root,
            base_commit: outcome.repos[0].base_commit.clone(),
            dirty_at_create: false,
        };
        // The base commit has no parent: `base^` does not resolve.
        assert!(
            repo.rev_parse_optional(&format!("{}^", record.base_commit))
                .unwrap()
                .is_none()
        );
        // Change the image so there is something to publish.
        image_with(directory.path(), "out.img", &[("a.txt", b"a2\n")]);

        let (reader, _state) = ImageReader::open(&image).unwrap();
        let mut budget = Budget::new(1 << 20);
        let report = snapshot_repo(
            &reader,
            &record,
            &[&mapping],
            &image,
            &settings(),
            &options(),
            &mut budget,
        )
        .expect("snapshot_repo succeeds");
        let published = published(report);
        assert_eq!(
            repo.rev_parse(&format!("{published}^")).unwrap(),
            record.base_commit
        );
    }

    #[test]
    fn a_sha256_repository_publishes() {
        let directory = tempfile::tempdir().unwrap();
        if !git_available() {
            if std::env::var_os("EXT4KIT_REQUIRE_GIT").is_some() {
                panic!("EXT4KIT_REQUIRE_GIT is set but git was not found");
            }
            return;
        }
        let succeeds = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(directory.path())
                .args(args)
                .output()
                .expect("git runs")
                .status
                .success()
        };
        assert!(succeeds(&["init", "--quiet", "--object-format=sha256"]));
        assert!(succeeds(&["config", "user.email", "t@example.com"]));
        assert!(succeeds(&["config", "user.name", "T"]));
        assert!(succeeds(&["config", "commit.gpgsign", "false"]));
        std::fs::write(directory.path().join("keep.txt"), "k\n").unwrap();
        assert!(succeeds(&["add", "-A"]));
        assert!(succeeds(&["commit", "--quiet", "-m", "init"]));

        let image = image_with(directory.path(), "out.img", &[("a.txt", b"a\n")]);
        let root = normalize_host_path(directory.path());
        let mapping = Mapping {
            host: root.clone(),
            image: "/src".to_owned(),
            kind: MappingKind::Dir,
            repo: Some(root.clone()),
            repo_relative: String::new(),
        };
        let base_options = BaseOptions {
            label: "out".to_owned(),
            include_ignored: false,
            max_blob_bytes: 1 << 20,
            max_total_bytes: 1 << 20,
            unix_time: 0,
        };
        let outcome = write_base_refs(&image, std::slice::from_ref(&mapping), &base_options)
            .expect("the base is written in a SHA-256 repository");
        let record = RepoRecord {
            root,
            base_commit: outcome.repos[0].base_commit.clone(),
            dirty_at_create: false,
        };

        // Change the image so there is something to publish.
        image_with(directory.path(), "out.img", &[("a.txt", b"a2\n")]);

        let (reader, _state) = ImageReader::open(&image).unwrap();
        let mut budget = Budget::new(1 << 20);
        let report = snapshot_repo(
            &reader,
            &record,
            &[&mapping],
            &image,
            &settings(),
            &options(),
            &mut budget,
        )
        .expect("snapshot_repo succeeds in a SHA-256 repository");
        let published = published(report);
        assert_eq!(published.len(), 64, "a SHA-256 object id is 64 hex digits");
    }
}
