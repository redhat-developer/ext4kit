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
//! [`snapshot`] is the run-level driver. It reads the tracking sidecar,
//! checks the image UUID and the freeze state before walking anything,
//! groups the sidecar's mappings by repository and snapshots each
//! repository independently. A repository that fails is reported without
//! rolling back the repositories that already published, because
//! publication is not atomic across repositories. The sidecar is never
//! written here; create owns its lifecycle.

pub mod gate;
pub mod publish;
pub mod report;

use crate::ext4::reader::ImageReader;
use crate::host::git::discover_repo;
use crate::tracked::{
    Mapping,
    commit::{Budget, NoteSummary},
    normalize_host_path, same_repository,
    sidecar::{self, RepoRecord, Sidecar},
};
use anyhow::{Result, anyhow, bail};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub use gate::{Gate, GateReport, stability_gates, state_gates};
pub use publish::{
    PlannedChanges, RepoChanges, RepoOutcome, RepoPhases, RepoReport, snapshot_repo,
};

/// The largest file one snapshot includes by default. The `snapshot` verb
/// and the final snapshot `create` takes before re-creating share it, so
/// the two defaults cannot drift apart.
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 100 * 1024 * 1024;

/// The durable record of a `--replace-mounted` publish. A crash with an
/// empty journal is publishable on the user's assertion that the VM is
/// dead, but that is not proof the read was torn-free, so the history
/// says so instead of looking like a frozen snapshot.
const CRASH_RECOVERY_NOTE: &str = "the image was not cleanly unmounted; published \
     with --replace-mounted on the assertion that the VM is dead, without a \
     freeze guarantee";

/// The flag advice a run-level refusal appends. `create` shares the driver
/// but not these flags, so it strips the advice through
/// [`create_refusal_reason`]; keeping the text here means rewording the
/// bail cannot silently leak a flag create does not accept.
const ALLOW_UNSTABLE_ADVICE: &str = "; pass --allow-unstable to publish anyway";
const IGNORE_UUID_ADVICE: &str = "; pass --ignore-uuid to snapshot it anyway";

/// A refusal's text for a caller that is not the `snapshot` verb, with the
/// advice for flags only that verb accepts removed. `create` takes the
/// same driver without `--allow-unstable` or `--ignore-uuid`, so naming
/// them would send its user to a parse error.
pub fn create_refusal_reason(error: &anyhow::Error) -> String {
    format!("{error:#}")
        .replace(ALLOW_UNSTABLE_ADVICE, "")
        .replace(IGNORE_UUID_ADVICE, "")
}

/// The run-level switches of a snapshot.
///
/// The label, `include_ignored` and the mappings come from the sidecar, so
/// a snapshot tracks exactly the set create did; these are the switches a
/// caller chooses per run. `before_publish` lets the wrapper re-check its
/// own freeze lease at the last moment, and `after_build` is the test seam
/// between the commit build and the compare-and-swap.
pub struct SnapshotOptions {
    /// Per-blob limit; a larger file is reported and left out.
    pub max_blob_bytes: u64,
    /// Per-run budget across every blob.
    pub max_total_bytes: u64,
    pub unix_time: u64,
    /// Publish even when a gate fired, recording what fired in the report.
    pub allow_unstable: bool,
    /// Publish even when the image UUID does not match the sidecar, which
    /// a copied sidecar or a wrapper mix-up produces.
    pub ignore_uuid: bool,
    /// A crash-recovered image (`--replace-mounted`): `needs_recovery` set
    /// with an empty journal is the crash marker, not a lost freeze.
    pub crash_recovery_ok: bool,
    /// Checked immediately before the compare-and-swap; returning `false`
    /// refuses publication with [`Gate::BeforePublish`].
    pub before_publish: Option<Box<dyn Fn() -> bool>>,
    /// Test seam: runs after the commit build and before the gates.
    pub after_build: Option<Box<dyn Fn()>>,
    /// Plan every repository and print the commit it would build, without
    /// writing a ref or an object.
    pub dry_run: bool,
}

/// The sidecar facts every repository of one image shares.
///
/// A single image has one label and one create-time `include_ignored`
/// decision, so they are resolved once by [`snapshot`] and handed to each
/// repository's build rather than repeated in [`SnapshotOptions`].
pub struct RepoSettings<'a> {
    /// The label of the image's ref namespace (`refs/ext4kit/<label>/…`).
    pub label: &'a str,
    /// Whether files git ignores join the commit, as recorded at create.
    pub include_ignored: bool,
    /// Lines appended to every commit message: the warnings that apply to
    /// the whole run, such as an `--ignore-uuid` mismatch or the up-front
    /// gates an `--allow-unstable` run published despite.
    pub message_note: Option<&'a str>,
}

/// The image UUID and the sidecar's disagree.
///
/// A match is the normal case: the sidecar is the file that ties an image
/// to its refs. A mismatch — a copied sidecar, a wrapper mix-up — is
/// refused unless the user takes responsibility with `--ignore-uuid`, and
/// then it is recorded here and in every commit message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UuidMismatch {
    /// The UUID the sidecar records, lowercase hex.
    pub expected: String,
    /// The UUID the image's superblock holds, lowercase hex.
    pub found: String,
}

/// What one run did, across every repository the sidecar records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotOutcome {
    /// One report per repository, in sidecar order.
    pub repos: Vec<RepoReport>,
    /// Run-level notes: untracked mappings, the UUID override, repositories
    /// the sidecar does not map.
    pub notes: Vec<String>,
    /// The run-level gates that fired before the walk. With
    /// `allow_unstable` they are recorded here and in every commit
    /// message, and the run proceeds; without it the run fails before
    /// this outcome exists.
    pub gates: Vec<Gate>,
    /// Set when the run published despite a UUID mismatch.
    pub uuid_mismatch: Option<UuidMismatch>,
    /// Set when a `--replace-mounted` run published a crash image without
    /// a freeze: `needs_recovery` set with an empty journal. The same fact
    /// is in the notes and every commit message; this field lets a caller
    /// react (the `snapshot` verb never sets it) without matching text.
    pub crash_recovered: bool,
    /// Wall-clock time of the whole run.
    pub elapsed: Duration,
}

impl SnapshotOutcome {
    /// One aggregated error naming every repository that failed or whose
    /// `head` moved while its commit was being built, or `None` when every
    /// repository published, had no changes or was only planned by a dry
    /// run.
    ///
    /// Publication is per repository, so a caller reports the successes
    /// and this error together instead of stopping at the first failure.
    /// It covers both outcomes a caller must exit non-zero for; a
    /// [`RepoOutcome::Concurrent`] run wrote nothing but did not finish
    /// what it was asked to do.
    pub fn failure(&self) -> Option<anyhow::Error> {
        let problems: Vec<String> = self
            .repos
            .iter()
            .filter_map(|report| match &report.outcome {
                RepoOutcome::Failed(reason) => Some(format!("{}: {reason}", report.root)),
                RepoOutcome::Concurrent => Some(format!(
                    "{}: head moved while the snapshot was being built",
                    report.root
                )),
                RepoOutcome::Published(_) | RepoOutcome::NoChanges | RepoOutcome::Planned(_) => {
                    None
                }
            })
            .collect();
        if problems.is_empty() {
            return None;
        }
        Some(anyhow!(
            "{} of {} repositories did not snapshot: {}",
            problems.len(),
            self.repos.len(),
            problems.join("; ")
        ))
    }
}

/// Appends the image's current state to the label's chain in every
/// repository the sidecar records.
///
/// The image UUID is checked before anything is written, and the freeze
/// gate runs before any walk. Each repository is then snapshotted
/// independently: its failure is a [`RepoOutcome::Failed`] in the outcome,
/// never a rollback of the repositories that published. A run-level
/// refusal — a missing sidecar, a UUID mismatch without `--ignore-uuid`,
/// a fired gate without `--allow-unstable`, an unreadable image — is an
/// error and writes nothing.
///
/// With `options.dry_run`, every repository is planned and reported as
/// [`RepoOutcome::Planned`] without writing a ref, an object or the
/// sidecar.
pub fn snapshot(image: &Path, options: &SnapshotOptions) -> Result<SnapshotOutcome> {
    let started = Instant::now();
    let sidecar = Sidecar::load(image)?;
    let (reader, state) = ImageReader::open(image)?;

    // The sidecar ties the refs to one filesystem. A mismatch is either a
    // copied sidecar or a wrapper pointing at the wrong image, so no
    // object is written until the user accepts it with --ignore-uuid.
    let found = sidecar::uuid_hex(&reader.fs_uuid());
    let uuid_mismatch = (found != sidecar.image_uuid).then(|| UuidMismatch {
        expected: sidecar.image_uuid.clone(),
        found,
    });
    if let Some(mismatch) = &uuid_mismatch
        && !options.ignore_uuid
    {
        bail!(
            "the image UUID {} does not match the tracking sidecar's {}{IGNORE_UUID_ADVICE}",
            mismatch.found,
            mismatch.expected
        );
    }

    // The reader's state warnings are facts about the image the user must
    // see, but they never refuse a snapshot: the snapshot only reads, and a
    // filesystem the kernel flagged still holds readable state. The one
    // today is `EXT2_ERROR_FS`, which asks for e2fsck once the VM stops.
    let mut notes = state.warnings.clone();
    if let Some(mismatch) = &uuid_mismatch {
        notes.push(format!(
            "the image UUID {} does not match the sidecar's {}; \
             publishing because of --ignore-uuid",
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
    // image is not read at all unless the user asks to publish anyway.
    let gates = state_gates(&state, options.crash_recovery_ok);
    if !gates.is_empty() && !options.allow_unstable {
        bail!(
            "refusing to snapshot {}: {}{ALLOW_UNSTABLE_ADVICE}",
            image.display(),
            gate_text(&gates)
        );
    }

    let message_note = {
        // Every commit of the run carries the notes that apply to all of
        // them: the UUID override, the up-front gates an --allow-unstable
        // run publishes despite, and a --replace-mounted publish, which
        // records that no freeze proved the read. Per-repository gates
        // fire after fast-import has finished the commit, so they can
        // only be reported, never committed.
        let mut message_notes = Vec::new();
        if let Some(mismatch) = &uuid_mismatch {
            message_notes.push(format!(
                "the image UUID {} does not match the tracking sidecar's {}; \
                 published with --ignore-uuid",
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

    let mut repos = Vec::new();
    // One budget for the whole run, so a multi-repository snapshot stays
    // under a single cap.
    let mut budget = Budget::new(options.max_total_bytes);
    for record in &sidecar.repos {
        let mappings: Vec<&Mapping> = sidecar
            .mappings
            .iter()
            .filter(|mapping| mapping.repo.as_deref() == Some(record.root.as_str()))
            .collect();
        if mappings.is_empty() {
            repos.push(failed(
                record,
                "the tracking sidecar maps no paths into this repository",
            ));
            continue;
        }
        // The root may have moved or vanished since create; snapshotting
        // through a stale root would write into the wrong repository.
        if let Err(error) = check_repository(record) {
            repos.push(failed(record, &format!("{error:#}")));
            continue;
        }
        let settings = RepoSettings {
            label: &sidecar.label,
            include_ignored: sidecar.include_ignored,
            message_note: message_note.as_deref(),
        };
        // Publication is not atomic across repositories: report this
        // repository's failure and let the rest of the run continue.
        match snapshot_repo(
            &reader,
            record,
            &mappings,
            image,
            &settings,
            options,
            &mut budget,
        ) {
            Ok(report) => repos.push(report),
            Err(error) => repos.push(failed(record, &format!("{error:#}"))),
        }
    }

    Ok(SnapshotOutcome {
        repos,
        notes,
        gates,
        uuid_mismatch,
        crash_recovered,
        elapsed: started.elapsed(),
    })
}

/// Reports a repository as failed before its build could start.
fn failed(record: &RepoRecord, reason: &str) -> RepoReport {
    RepoReport {
        root: record.root.clone(),
        outcome: RepoOutcome::Failed(reason.to_owned()),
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
             with --track to start a new chain",
            record.root,
            normalize_host_path(&found.root)
        ),
        None => bail!(
            "{} is no longer a git repository; re-create the image with --track to start \
             a new chain",
            record.root
        ),
    }
}

/// Joins the gate remedies for a run-level refusal.
fn gate_text(gates: &[Gate]) -> String {
    gates
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::PosixMetadata;
    use crate::ext4::format::{EXT4_FEATURE_INCOMPAT_RECOVER, EXT4_ROOT_INO};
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
            eprintln!("note: git not found; skipping git-backed unit tests");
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
            max_blob_bytes: 1 << 20,
            max_total_bytes: 1 << 20,
            unix_time: 1_700_000_000,
            allow_unstable: false,
            ignore_uuid: false,
            crash_recovery_ok: false,
            before_publish: None,
            after_build: None,
            dry_run: false,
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

        let error = snapshot(&image, &options()).unwrap_err().to_string();
        assert!(error.contains("does not match"), "{error}");
        assert!(error.contains("--ignore-uuid"), "{error}");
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
        let outcome = snapshot(&image, &options).expect("--ignore-uuid publishes");
        let mismatch = outcome.uuid_mismatch.expect("the mismatch is recorded");
        assert_eq!(mismatch.expected, "0".repeat(32));
        assert_eq!(mismatch.found, expected);
        assert!(
            outcome
                .notes
                .iter()
                .any(|note| note.contains("does not match") && note.contains("--ignore-uuid")),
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
        let RepoOutcome::Failed(reason) = &outcome.repos[0].outcome else {
            panic!("expected a failed repo, got {:?}", outcome.repos[0].outcome);
        };
        assert!(reason.contains("no longer exists"), "{reason}");
        let failure = outcome.failure().expect("the failure is aggregated");
        assert!(failure.to_string().contains(&root), "{failure}");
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
        let RepoOutcome::Failed(reason) = &outcome.repos[1].outcome else {
            panic!("expected a failed repo, got {:?}", outcome.repos[1].outcome);
        };
        assert!(reason.contains("no longer exists"), "{reason}");
        assert_eq!(head(&two, "out"), None);
        assert!(pending(&one, "out").is_empty());
        assert!(pending(&two, "out").is_empty());
        let failure = outcome.failure().unwrap().to_string();
        assert!(failure.contains(&two_root), "{failure}");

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
        options.after_build = Some(Box::new(move || {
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
        // A concurrent run wrote nothing but still did not finish its job,
        // so the aggregated error covers it, not only `Failed`.
        let failure = outcome
            .failure()
            .expect("a concurrent repo is not a success")
            .to_string();
        assert!(failure.contains(&root), "{failure}");
        assert!(failure.contains("head moved"), "{failure}");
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

        let error = snapshot(&image, &options()).unwrap_err().to_string();
        assert!(error.contains("refusing to snapshot"), "{error}");
        assert!(error.contains("--allow-unstable"), "{error}");
        assert_eq!(head(&repo, "out"), None);
        assert!(pending(&repo, "out").is_empty());

        // --allow-unstable records the gate, publishes, and puts the gate
        // in the commit history: the up-front gate is known before the
        // build.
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
        assert!(message.contains("--replace-mounted"), "{message}");
        assert!(message.contains("freeze guarantee"), "{message}");
    }

    #[test]
    fn create_refusals_drop_flags_the_verb_does_not_take() {
        let gate = anyhow::anyhow!(
            "refusing to snapshot out.img: the journal is not empty{}",
            ALLOW_UNSTABLE_ADVICE
        );
        let reason = create_refusal_reason(&gate);
        assert!(reason.contains("journal is not empty"), "{reason}");
        assert!(!reason.contains("--allow-unstable"), "{reason}");

        let uuid = anyhow::anyhow!(
            "the image UUID a does not match the tracking sidecar's b{}",
            IGNORE_UUID_ADVICE
        );
        let reason = create_refusal_reason(&uuid);
        assert!(reason.contains("does not match"), "{reason}");
        assert!(!reason.contains("--ignore-uuid"), "{reason}");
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

    /// The SHA of a published report.
    fn published(report: &RepoReport) -> String {
        match &report.outcome {
            RepoOutcome::Published(sha) => sha.clone(),
            other => panic!("expected a published snapshot, got {other:?}"),
        }
    }
}
