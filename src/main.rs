use clap::{Args, Parser, Subcommand};
use ext4kit::{
    api::{
        self, BaseImage, CreateOptions, CreateReport, Error, Events, Gate, HostPath, Phase,
        ReplacePolicy, TrackingOptions, Warning,
    },
    ext4::Ext4ImageBuilder,
    host::HostTree,
    tracked::{
        names,
        sidecar::Sidecar,
        snapshot::{
            self, PlannedChanges, RepoChanges, RepoFailure, RepoOutcome, RepoReport,
            SnapshotOptions,
        },
        unix_now,
    },
    vfs::edit::{EntryAttributes, PathTest},
};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

#[derive(Debug, Parser)]
#[command(name = "ext4kit", about = "Create and edit ext4 images without Linux")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create an ext4 image containing the included file or directory.
    Create {
        /// Host file or directory, optionally followed by :/image/destination.
        /// Example: C:\\work\\hosts:/etc
        #[arg(
            long,
            value_name = "SOURCE[:/DESTINATION]",
            required_unless_present = "from"
        )]
        add: Vec<String>,

        /// Container image from a local engine when available, otherwise an OCI registry.
        #[arg(long, value_name = "IMAGE")]
        from: Option<String>,

        /// Destination ext4 image file.
        #[arg(value_name = "OUTPUT.IMG")]
        output: PathBuf,

        /// Output image size in MiB. Skips the source-tree sizing pass and
        /// overrides the base-image estimate.
        #[arg(long, value_name = "MIB")]
        size: Option<usize>,

        /// Numeric owner for everything imported with --add and for the
        /// destination directories created for it, as in a Dockerfile
        /// `COPY --chown`. A missing GID defaults to the UID. Entries from
        /// --from keep their image ownership.
        /// Example: --chown 1000:1000
        #[arg(long, value_name = "UID[:GID]", value_parser = parse_owner, requires = "add")]
        chown: Option<(u32, u32)>,

        /// Numeric owner of the filesystem root directory, like
        /// `mke2fs -E root_owner`, so a user can write at the top of the
        /// mounted disk. A missing GID defaults to the UID.
        /// Example: --root-owner 1000:1000
        #[arg(long, value_name = "UID[:GID]", value_parser = parse_owner)]
        root_owner: Option<(u32, u32)>,

        /// Record folder tracking for the --add sources: a sidecar beside
        /// the image and a baseline commit in each source's repository,
        /// so an agent's work inside a VM can be reviewed with git.
        /// Without it, create only writes the image.
        #[arg(long)]
        track: bool,

        /// Label of the tracked-folder refs (default: the image file
        /// name). Pass one when several images share a basename.
        #[arg(long, value_name = "LABEL", requires = "track")]
        label: Option<String>,

        /// Include gitignored paths in the tracked baseline and in every
        /// snapshot of this image. Fixed per label at create.
        #[arg(long, requires = "track")]
        include_ignored: bool,

        /// Re-create over an old tracked image that is mounted or was not
        /// cleanly unmounted. The final snapshot then publishes without a
        /// freeze guarantee, so pass this only for a VM that crashed, was
        /// killed, or will never resume.
        #[arg(long)]
        replace_mounted: bool,

        /// Discard agent changes in the old tracked image that were never
        /// snapshotted, instead of refusing to re-create over it when the
        /// final snapshot cannot publish. A snapshot that can publish is
        /// still taken.
        #[arg(long)]
        discard_unsnapshotted: bool,

        /// Print tracking phase timings.
        #[arg(long)]
        verbose: bool,
    },

    /// Append the image's current state to the label's snapshot chain, so an
    /// agent's work inside a VM can be reviewed and applied with git. The
    /// image must have been created with --track; freeze the guest
    /// filesystem with fsfreeze for the duration of the run.
    Snapshot {
        /// Image created by ext4kit with --track.
        #[arg(value_name = "IMAGE.IMG")]
        image: PathBuf,

        /// Publish even when the guest freeze was lost or an inode changed
        /// while it was being read. What fired is recorded in the report and
        /// in the commit message.
        #[arg(long)]
        allow_unstable: bool,

        /// Publish even when the image UUID does not match the tracking
        /// sidecar, which a copied sidecar or a wrapper mix-up produces.
        #[arg(long)]
        ignore_uuid: bool,

        /// Largest file included in a snapshot, in MiB.
        #[arg(
            long,
            value_name = "MIB",
            default_value_t = snapshot::DEFAULT_MAX_BLOB_BYTES / (1024 * 1024)
        )]
        max_blob_size: u64,

        /// Total bytes one snapshot may stream, in MiB (default: the image
        /// size).
        #[arg(long, value_name = "MIB")]
        max_total_size: Option<u64>,

        /// Print per-repository phase timings.
        #[arg(long)]
        verbose: bool,

        /// Print the commit a snapshot would build and write nothing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Change an image created by ext4kit in place, one operation per call.
    /// Image paths are absolute; parent directories resolve through symlinks
    /// inside the image. A failed operation exits non-zero and leaves the
    /// image consistent.
    Edit {
        /// Image created by ext4kit.
        #[arg(value_name = "IMAGE.IMG")]
        image: PathBuf,

        #[command(subcommand)]
        action: EditAction,
    },
}

#[derive(Debug, Subcommand)]
enum EditAction {
    /// Remove a file or symlink, or a directory tree with -r. A final
    /// symlink is removed itself, never its target.
    Rm {
        /// Remove directories and their contents.
        #[arg(short = 'r', short_alias = 'R', long)]
        recursive: bool,
        /// Succeed when the path does not exist.
        #[arg(short, long)]
        force: bool,
        #[arg(value_name = "PATH")]
        path: String,
    },
    /// Create a directory (mode 0755 and root ownership unless given).
    Mkdir {
        /// Create missing parents; an existing directory is left unchanged.
        #[arg(short, long)]
        parents: bool,
        /// Octal permissions of the new directory.
        #[arg(short, long, value_parser = parse_mode)]
        mode: Option<u16>,
        /// Numeric owner of the new directory. A missing GID defaults to the UID.
        #[arg(long, value_name = "UID[:GID]", value_parser = parse_owner)]
        owner: Option<(u32, u32)>,
        #[arg(value_name = "PATH")]
        path: String,
    },
    /// Set octal permission bits, following symlinks.
    Chmod {
        #[arg(value_parser = parse_mode)]
        mode: u16,
        #[arg(value_name = "PATH")]
        path: String,
    },
    /// Set the numeric owner. Follows a final symlink unless -R is given;
    /// -R follows no symlinks at all, like `chown -R -P`.
    Chown {
        /// Change the whole tree below PATH.
        #[arg(short = 'R', long)]
        recursive: bool,
        /// A missing GID defaults to the UID.
        #[arg(value_name = "UID[:GID]", value_parser = parse_owner)]
        owner: (u32, u32),
        #[arg(value_name = "PATH")]
        path: String,
    },
    /// Import a host file or directory like `create --add`: a directory is
    /// merged into an existing one, anything else is replaced.
    Add {
        /// Numeric owner for the imported entries and the destination
        /// directories created for them. A missing GID defaults to the UID.
        #[arg(long, value_name = "UID[:GID]", value_parser = parse_owner)]
        chown: Option<(u32, u32)>,
        #[arg(value_name = "SOURCE[:/DESTINATION]")]
        source: String,
    },
    /// Write a host file (or stdin with -) to an image file. An existing
    /// file keeps its inode, links, timestamps and xattrs, and its mode and
    /// owner unless given; a new file is 0644 root:root unless given.
    Write {
        /// Octal permissions to set.
        #[arg(short, long, value_parser = parse_mode)]
        mode: Option<u16>,
        /// Numeric owner to set. A missing GID defaults to the UID.
        #[arg(long, value_name = "UID[:GID]", value_parser = parse_owner)]
        owner: Option<(u32, u32)>,
        /// Host file, or - for stdin.
        #[arg(value_name = "HOST_FILE")]
        source: PathBuf,
        #[arg(value_name = "PATH")]
        path: String,
    },
    /// Print an image file to stdout, following symlinks. Opens the image
    /// read-only.
    Cat {
        #[arg(value_name = "PATH")]
        path: String,
    },
    /// Exit 0 when the predicate holds and 1 when it does not, like
    /// test(1); 2 means the check itself failed. Opens the image read-only.
    Test {
        #[command(flatten)]
        predicate: TestPredicate,
        #[arg(value_name = "PATH")]
        path: String,
    },
    /// Create a hard link, or a symlink with -s, at LINK.
    Ln {
        /// Create a symlink; TARGET is stored as given and need not exist.
        #[arg(short, long)]
        symbolic: bool,
        #[arg(value_name = "TARGET")]
        target: String,
        #[arg(value_name = "LINK")]
        link: String,
    },
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct TestPredicate {
    /// PATH exists, following symlinks.
    #[arg(short = 'e')]
    exists: bool,
    /// PATH is a regular file, following symlinks.
    #[arg(short = 'f')]
    file: bool,
    /// PATH is a directory, following symlinks.
    #[arg(short = 'd')]
    directory: bool,
    /// PATH has an execute bit, following symlinks.
    #[arg(short = 'x')]
    executable: bool,
    /// PATH itself is a symlink.
    #[arg(short = 'L')]
    symlink: bool,
}

impl TestPredicate {
    fn path_test(&self) -> PathTest {
        match self {
            Self { exists: true, .. } => PathTest::Exists,
            Self { file: true, .. } => PathTest::File,
            Self {
                directory: true, ..
            } => PathTest::Directory,
            Self {
                executable: true, ..
            } => PathTest::Executable,
            _ => PathTest::Symlink,
        }
    }
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Create {
            add,
            from,
            output,
            size,
            chown,
            root_owner,
            track,
            label,
            include_ignored,
            replace_mounted,
            discard_unsnapshotted,
            verbose,
        } => run_create(CreateArgs {
            add,
            from,
            output,
            size,
            chown,
            root_owner,
            tracking: track.then_some(TrackingOptions {
                label,
                include_ignored,
                allow_untracked: true,
            }),
            replace: ReplacePolicy {
                replace_mounted,
                discard_unsnapshotted,
            },
            verbose,
        })
        .map(|()| ExitCode::SUCCESS),
        Command::Snapshot {
            image,
            allow_unstable,
            ignore_uuid,
            max_blob_size,
            max_total_size,
            verbose,
            dry_run,
        } => run_snapshot(
            &image,
            allow_unstable,
            ignore_uuid,
            max_blob_size,
            max_total_size,
            verbose,
            dry_run,
        ),
        Command::Edit { image, action } => run_edit(&image, action),
    };
    result.unwrap_or_else(|error| {
        eprintln!("Error: {error:?}");
        ExitCode::FAILURE
    })
}

/// The parsed `create` flags, before they become a [`CreateOptions`].
struct CreateArgs {
    add: Vec<String>,
    from: Option<String>,
    output: PathBuf,
    size: Option<usize>,
    chown: Option<(u32, u32)>,
    root_owner: Option<(u32, u32)>,
    tracking: Option<TrackingOptions>,
    replace: ReplacePolicy,
    /// Print phase timings and per-repository details.
    verbose: bool,
}

fn run_create(args: CreateArgs) -> anyhow::Result<()> {
    let events = Arc::new(CliEvents {
        verbose: args.verbose,
    });
    let options = CreateOptions {
        host_paths: args
            .add
            .iter()
            .map(|add| HostPath::parse(add))
            .collect::<Result<_, Error>>()?,
        base: args.from.as_deref().map(BaseImage::parse).transpose()?,
        size_mib: args.size.map(|size| size as u64),
        host_owner: args.chown,
        root_owner: args.root_owner,
        no_journal: false,
        tracking: args.tracking,
        replace: args.replace,
        events: Some(events),
    };
    println!(
        "Creating ext4 filesystem image from {} addition(s) at {}...",
        args.add.len(),
        args.output.display()
    );
    let report = api::create(&args.output, &options)
        .map_err(|error| anyhow::anyhow!(describe_create_error(&error)))?;
    println!(
        "Ext4 image successfully generated at: {}",
        args.output.display()
    );
    render_create_report(&report, args.verbose);
    Ok(())
}

/// Renders a create failure: the library's neutral text plus the flags
/// only this verb accepts. Flag advice lives here, next to the flags, so
/// the library's messages stay usable by any wrapper.
fn describe_create_error(error: &Error) -> String {
    match error {
        Error::Refused(gate) => {
            let flags = match gate {
                Gate::FreezeLost => "; if the VM is known to be dead, pass --replace-mounted",
                Gate::JournalNotEmpty => {
                    ", or run e2fsck -f and pass --replace-mounted once the image is \
                     repaired; pass --discard-unsnapshotted to discard the unsnapshotted \
                     changes"
                }
                Gate::BeforePublish | Gate::Unstable => "",
            };
            format!(
                "refusing to re-create over the old image: {gate}; {}{flags}",
                gate.remedy()
            )
        }
        Error::GitUnavailable => format!(
            "{}; a final snapshot cannot be taken, so put git on PATH, or pass \
             --discard-unsnapshotted to discard the unsnapshotted changes",
            error.chain()
        ),
        Error::TrackingRefused(_) => format!(
            "{} (the create flags that override a refusal are --label, --replace-mounted \
             and --discard-unsnapshotted)",
            error.chain()
        ),
        Error::TrackingFailed {
            leftover_refs,
            image_removed,
            ..
        } => {
            let mut text = error.chain();
            if !leftover_refs.is_empty() {
                let refs = leftover_refs
                    .iter()
                    .map(|leftover| {
                        format!(
                            "{} ({} at {})",
                            leftover.repo.display(),
                            leftover.name,
                            leftover.sha
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                text.push_str(&format!(
                    "; the base refs this run created could not all be removed: {refs}"
                ));
            }
            if *image_removed {
                text.push_str("; the image just written was removed");
            }
            text
        }
        _ => error.chain(),
    }
}

/// Renders a run-level snapshot failure: the library's neutral text plus
/// the flags only the `snapshot` verb accepts.
fn describe_snapshot_error(error: &Error) -> String {
    match error {
        Error::Refused(gate) => format!(
            "{}; {}; pass --allow-unstable to publish anyway",
            error.chain(),
            gate.remedy()
        ),
        Error::UuidMismatch(_) => format!(
            "{}; pass --ignore-uuid to snapshot it anyway",
            error.chain()
        ),
        _ => error.chain(),
    }
}

/// Renders one repository's failure: the neutral reason, each gate's
/// remedy, and the override only the `snapshot` verb accepts.
fn describe_repo_failure(failure: &RepoFailure) -> String {
    let mut text = failure.to_string();
    let remedies = failure.remedies();
    if !remedies.is_empty() {
        text.push_str("; ");
        text.push_str(&remedies.join("; "));
    }
    if matches!(failure, RepoFailure::Refused { .. }) {
        text.push_str("; pass --allow-unstable to publish anyway");
    }
    text
}

/// The CLI's view of a create: warnings are rendered as they arrive and
/// phases drive the progress lines, which keeps the library itself silent.
struct CliEvents {
    verbose: bool,
}

impl Events for CliEvents {
    fn warning(&self, warning: &Warning) {
        print_warning(warning);
    }

    fn phase(&self, phase: Phase) {
        match phase {
            Phase::Scanning => {
                if self.verbose {
                    eprintln!("scanning the host trees...");
                }
            }
            Phase::Pulling => println!("Importing base image..."),
            Phase::Importing { done, total } => {
                if self.verbose {
                    eprintln!("importing addition {done}/{total}...");
                }
            }
            Phase::Streaming => {
                if self.verbose {
                    eprintln!("streaming the image into the snapshot...");
                }
            }
            Phase::Publishing => {
                if self.verbose {
                    eprintln!("writing the tracking baseline...");
                }
            }
        }
    }
}

/// Renders the parts of a create report the library returns instead of
/// printing: the retired image's final snapshot, the moved refs and the
/// tracking baseline.
fn render_create_report(report: &CreateReport, verbose: bool) {
    if let Some(retired) = &report.retired {
        if let Some(outcome) = &retired.snapshot {
            for repo in &outcome.repos {
                match &repo.outcome {
                    RepoOutcome::Published(sha) => {
                        println!("final snapshot: {sha} in {}", repo.root);
                    }
                    RepoOutcome::NoChanges => {
                        println!("final snapshot: no changes in {}", repo.root);
                    }
                    _ => {}
                }
            }
            for note in &outcome.notes {
                eprintln!("note: {note}");
            }
            for repo in &outcome.repos {
                for note in &repo.notes {
                    eprintln!("note: {}: {note}", repo.root);
                }
            }
            if verbose {
                for repo in &outcome.repos {
                    eprintln!(
                        "{}: scan {:.1}s, stream {:.1}s, publish {:.1}s",
                        repo.root,
                        repo.phases.scan.as_secs_f32(),
                        repo.phases.stream.as_secs_f32(),
                        repo.phases.publish.as_secs_f32()
                    );
                }
                eprintln!(
                    "final snapshot finished in {:.1}s",
                    outcome.elapsed.as_secs_f32()
                );
            }
        }
        for (reference, sha) in &retired.previous {
            println!(
                "previous snapshots of {} kept at {reference} ({sha})",
                retired.label
            );
        }
    }
    if let Some(tracking) = &report.tracking {
        for note in &tracking.notes {
            eprintln!("note: {note}");
        }
        for base in &tracking.repos {
            println!(
                "tracking baseline: {} -> {} in {}",
                base.refs.base, base.base_commit, base.root
            );
        }
        if verbose {
            eprintln!(
                "tracking baseline written in {:.1}s",
                tracking.elapsed.as_secs_f32()
            );
        }
    }
}

/// Renders one library warning; the text and the flag advice live here,
/// next to the flags they describe, not in the library.
fn render_warning(warning: &Warning) -> String {
    match warning {
        Warning::TrackingUnavailable { image, reason } => format!(
            "warning: folder tracking is unavailable for {}: {reason}",
            image.display()
        ),
        Warning::StaleReportNotRemoved { path, reason } => format!(
            "warning: cannot remove the stale snapshot report {}: {reason}",
            path.display()
        ),
        Warning::SizeBelowEstimate {
            requested_mib,
            estimate_mib,
        } => format!(
            "warning: --size {requested_mib} is below the base image estimate of {estimate_mib} MiB"
        ),
        Warning::PartialRefCleanup { repo, reason } => {
            format!("warning: cannot remove the base refs in {repo}: {reason}")
        }
        Warning::ImageNotRemoved { image, reason } => format!(
            "warning: tracking failed and {} could not be removed: {reason}",
            image.display()
        ),
        Warning::ForeignSidecar {
            image,
            recorded,
            found,
        } => format!(
            "warning: the sidecar of {} records image {recorded} but the image is \
             {found}; its refs are left alone",
            image.display()
        ),
        Warning::GitNotOnPath { image } => format!(
            "warning: git is not on PATH; folder tracking is disabled for {}",
            image.display()
        ),
        Warning::OverlappingTargets { image } => format!(
            "warning: overlapping --add targets: folder tracking disabled for {}",
            image.display()
        ),
        Warning::OverlappingHostPaths { image } => format!(
            "warning: overlapping --add host paths in one repository: folder tracking \
             disabled for {}",
            image.display()
        ),
        Warning::MappingNotInRepository { source } => format!(
            "note: {} is not inside a git repository; this mapping is not tracked",
            source.display()
        ),
        Warning::MappingOutsideRepository { source, repository } => format!(
            "note: cannot place {} under its repository {}; this mapping is not tracked",
            source.display(),
            repository.display()
        ),
        Warning::DirtyAtCreate { repo } => format!(
            "warning: uncommitted changes in {repo} are part of the baseline. \
             Commit or stash them before applying a snapshot: cherry-pick \
             refuses to overwrite local changes, and agent edits to files that \
             are untracked now need `git apply`. Commit first for the smoothest \
             review."
        ),
        Warning::ArtifactDirectoryNotIgnored { directory, .. } => format!(
            "note: {directory}/ is neither ignored nor tracked; it will appear \
             in every snapshot diff — consider adding it to .gitignore"
        ),
        Warning::FinalSnapshotWithoutFreeze { image } => format!(
            "warning: --replace-mounted: the final snapshot of {} ran without \
             a freeze guarantee; use it only for a VM that crashed, was \
             killed, or will never resume",
            image.display()
        ),
        Warning::FinalSnapshotFailed { image, reason } => format!(
            "warning: the final snapshot of {} did not publish in every repository: {reason}",
            image.display()
        ),
        Warning::FinalSnapshotNotTaken { image, reason } => format!(
            "warning: could not take a final snapshot of {}: {reason}",
            image.display()
        ),
        Warning::DiscardingUnsnapshotted { image } => format!(
            "note: unsnapshotted changes in {} are being discarded",
            image.display()
        ),
        Warning::RepositoryMissing { root, label } => format!(
            "note: the repository {root} of {label} no longer exists; its previous \
             refs cannot be moved"
        ),
        Warning::RefsLeftInPlace { image, label } => format!(
            "warning: git is not on PATH; the previous tracking refs of {} were \
             left in place under refs/ext4kit/{label}/",
            image.display()
        ),
        Warning::SparseFallback { path, reason } => format!(
            "warning: could not mark {} sparse ({reason}); creating it dense is slower",
            path.display()
        ),
        Warning::UnsupportedXattr { name } => {
            format!("warning: skipping unsupported xattr {name:?}")
        }
    }
}

fn print_warning(warning: &Warning) {
    eprintln!("{}", render_warning(warning));
}

/// Runs `ext4kit snapshot`: appends the image's state to the label's chain
/// and prints each repository's result, the notes and the git commands that
/// review and apply the published commits.
///
/// A repository that failed or lost the race for `head` is reported and
/// makes the exit code non-zero, but never undoes a repository that did
/// publish: publication is not atomic across repositories.
fn run_snapshot(
    image: &Path,
    allow_unstable: bool,
    ignore_uuid: bool,
    max_blob_size_mib: u64,
    max_total_size_mib: Option<u64>,
    verbose: bool,
    dry_run: bool,
) -> anyhow::Result<ExitCode> {
    const MIB: u64 = 1024 * 1024;
    // The image bounds what one run may stream, so a sparse or crafted file
    // cannot turn a snapshot into an unbounded copy.
    let image_bytes = fs::metadata(image)
        .map_err(|error| anyhow::anyhow!("cannot read {}: {error}", image.display()))?
        .len();
    // The sidecar is read before the run, not after: the label names the refs
    // the footer prints, and a footer that cannot be printed must not fail a
    // snapshot that already published.
    let sidecar = Sidecar::load(image)?;
    let options = SnapshotOptions {
        max_blob_bytes: max_blob_size_mib.saturating_mul(MIB),
        max_total_bytes: max_total_size_mib
            .map(|mib| mib.saturating_mul(MIB))
            .unwrap_or(image_bytes),
        unix_time: unix_now(),
        allow_unstable,
        ignore_uuid,
        // Only a re-create of a crashed VM takes a final snapshot of a
        // needs_recovery image; the standalone verb never asserts that.
        crash_recovery_ok: false,
        before_publish: None,
        after_build: None,
        dry_run,
    };
    let outcome = snapshot::snapshot(image, &options)
        .map_err(|error| anyhow::anyhow!(describe_snapshot_error(&error)))?;
    // The JSON report is for the wrapper, not the person reading the
    // terminal: a run that published has already done its work, so a
    // report that cannot be written is a warning, never a failed snapshot.
    // A dry run writes neither the report nor anything else: it is a pure
    // read, so it must not clobber the previous run's report.
    let report_path = snapshot::report::path_for(image);
    if !dry_run && let Err(error) = snapshot::report::write(image, &sidecar, &outcome) {
        eprintln!("warning: cannot write {}: {error:#}", report_path.display());
    }

    let mut published: Vec<(&RepoReport, &str)> = Vec::new();
    for report in &outcome.repos {
        match &report.outcome {
            RepoOutcome::Published(sha) => {
                println!("published {sha} in {}", report.root);
                print_changes(&report.changes, &report_path);
                published.push((report, sha.as_str()));
            }
            RepoOutcome::NoChanges => println!("no changes in {}", report.root),
            RepoOutcome::Planned(changes) => {
                print_planned(&report.root, changes, options.max_blob_bytes)
            }
            RepoOutcome::Concurrent => eprintln!(
                "concurrent: {} (head moved while the snapshot was built; nothing was published)",
                report.root
            ),
            RepoOutcome::Failed(failure) => {
                eprintln!(
                    "failed: {}: {}",
                    report.root,
                    describe_repo_failure(failure)
                );
            }
        }
    }
    // An allow-unstable run records the up-front gates here and in every
    // commit message; the per-repository notes already carry the late ones.
    let gate_verb = if dry_run {
        "would proceed"
    } else {
        "published"
    };
    for gate in &outcome.gates {
        eprintln!(
            "warning: {gate_verb} despite a failed gate: {gate}; {}",
            gate.remedy()
        );
    }
    for note in &outcome.notes {
        eprintln!("note: {note}");
    }
    for report in &outcome.repos {
        for note in &report.notes {
            eprintln!("note: {}: {note}", report.root);
        }
    }
    if verbose {
        for report in &outcome.repos {
            eprintln!(
                "{}: scan {:.1}s, stream {:.1}s, publish {:.1}s",
                report.root,
                report.phases.scan.as_secs_f32(),
                report.phases.stream.as_secs_f32(),
                report.phases.publish.as_secs_f32()
            );
        }
        eprintln!(
            "{} finished in {:.1}s",
            if dry_run { "dry run" } else { "snapshot" },
            outcome.elapsed.as_secs_f32()
        );
    }
    if !published.is_empty() {
        print_snapshot_footer(&sidecar, &published);
    }

    match outcome.failure() {
        Some(error) => Err(error),
        None => Ok(ExitCode::SUCCESS),
    }
}

/// Prints the paths a published snapshot added, modified and deleted.
/// A directory contributing many paths is one line with its count, the
/// way `git status` folds an untracked tree; the JSON report and the
/// commit keep every path. Paths come from an image an agent controls, so
/// each line passes through `escape_display`: a control byte must never
/// reach the terminal as an escape sequence.
fn print_changes(changes: &RepoChanges, report_path: &Path) {
    for (verb, paths) in [
        ("added", &changes.added),
        ("modified", &changes.modified),
        ("deleted", &changes.deleted),
    ] {
        let lines = collapsed_lines(paths);
        for line in lines.iter().take(CHANGE_LINES) {
            println!("  {verb} {}", names::escape_display(line));
        }
        if lines.len() > CHANGE_LINES {
            println!(
                "  ... {} more {verb} path(s); see {}",
                lines.len() - CHANGE_LINES,
                report_path.display()
            );
        }
    }
}

/// How many change lines the text report prints before pointing at the
/// JSON for the rest.
const CHANGE_LINES: usize = 50;

/// A path list with every directory holding at least [`COLLAPSE_MIN`]
/// paths collapsed into `dir/ — N files`. Display only.
fn collapsed_lines(paths: &[String]) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for path in paths {
        let mut end = path.len();
        while let Some(position) = path[..end].rfind('/') {
            *counts.entry(&path[..position]).or_default() += 1;
            end = position;
        }
    }
    let mut candidates: Vec<&str> = counts
        .iter()
        .filter(|(_, count)| **count >= COLLAPSE_MIN)
        .map(|(directory, _)| *directory)
        .collect();
    // The shallowest directory covers its descendants, so a nested one
    // is never named separately.
    candidates.sort_by_key(|directory| (directory.matches('/').count(), *directory));
    let mut collapsed: HashSet<&str> = HashSet::new();
    for directory in candidates {
        // Ancestors were inserted first (the sort is by depth), so a
        // prefix lookup answers "is a collapsed ancestor above me?" in
        // O(depth) instead of scanning every collapsed directory.
        if collapsed_ancestor(&collapsed, directory).is_none() {
            collapsed.insert(directory);
        }
    }

    let mut lines = Vec::new();
    let mut emitted: HashSet<&str> = HashSet::new();
    for path in paths {
        match collapsed_ancestor(&collapsed, path) {
            Some(directory) => {
                if emitted.insert(directory) {
                    lines.push(format!(
                        "{directory}/ — {} files",
                        counts.get(directory).copied().unwrap_or_default()
                    ));
                }
            }
            None => lines.push(path.clone()),
        }
    }
    lines
}

/// How many paths a directory needs before the text report collapses it.
const COLLAPSE_MIN: usize = 10;

/// The collapsed directory strictly above `path`, if any. Git paths are
/// `/`-separated, so walking the separators finds an ancestor in O(depth)
/// hash lookups; collapsed entries are disjoint (no one is inside
/// another), so at most one can match.
fn collapsed_ancestor<'a>(collapsed: &HashSet<&'a str>, path: &str) -> Option<&'a str> {
    let mut end = path.len();
    while let Some(position) = path[..end].rfind('/') {
        if let Some(directory) = collapsed.get(&path[..position]) {
            return Some(*directory);
        }
        end = position;
    }
    None
}

/// Prints one repository's dry-run plan: what the commit would stream into
/// it, leave out and keep. Paths are capped the way the notes are, so a
/// huge tree stays readable; the counts cover every path.
fn print_planned(root: &str, changes: &PlannedChanges, max_blob_bytes: u64) {
    let streamed = if changes.streamed.is_empty() {
        String::new()
    } else {
        format!(" ({})", summarize_paths(&changes.streamed))
    };
    println!(
        "dry run: would build a commit in {root}: {} path(s) streamed{streamed}",
        changes.streamed.len()
    );
    if !changes.over_limit.is_empty() {
        println!(
            "  {} path(s) over the {max_blob_bytes}-byte blob limit, left out ({})",
            changes.over_limit.len(),
            summarize_paths(&changes.over_limit)
        );
    }
    if !changes.carried_forward.is_empty() {
        println!(
            "  {} path(s) kept from HEAD ({})",
            changes.carried_forward.len(),
            summarize_paths(&changes.carried_forward)
        );
    }
    if !changes.cleared.is_empty() {
        println!("  clears {}", summarize_paths(&changes.cleared));
    }
}

/// Comma-separates paths for a dry-run line, capped with an ellipsis.
/// Each path is escaped for the terminal: the image, not the user, chose
/// these names.
fn summarize_paths(paths: &[String]) -> String {
    const CAP: usize = 20;
    let mut shown: Vec<String> = paths
        .iter()
        .take(CAP)
        .map(|path| names::escape_display(path))
        .collect();
    if paths.len() > CAP {
        shown.push("...".to_owned());
    }
    shown.join(", ")
}

/// Prints a footer note on stderr after flushing stdout, so a caller that
/// merges the streams or captures them through a pipe sees each note next
/// to the command it refers to instead of above the whole footer.
fn footer_note(text: &str) {
    let _ = io::stdout().flush();
    eprintln!("{text}");
}

/// Prints the git commands that review and apply the published snapshots.
///
/// Every command names its repository with `-C`, so the lines run from any
/// directory and from either shell. The refs live only in the clone, which
/// is why cleanup is a note rather than a command.
fn print_snapshot_footer(sidecar: &Sidecar, published: &[(&RepoReport, &str)]) {
    let label = &sidecar.label;
    for (report, sha) in published {
        let root = &report.root;
        // Restrict `apply` to the mapped subtrees, so reviewing an image never
        // rewrites paths outside what --add imported. (`cherry-pick` above is
        // bounded the same way: the commit carries every unmapped HEAD path
        // forward unchanged, so its diff touches only mapped paths.) A
        // repository-root mapping covers the whole tree, so any such mapping —
        // root alone or mixed with subtrees — leaves the diff unrestricted;
        // restricting it to the subtree mappings would silently drop the
        // root-mapped changes.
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
        println!("  git -C \"{root}\" show --stat {sha}");
        println!("  git -C \"{root}\" diff refs/ext4kit/{label}/base refs/ext4kit/{label}/head");
        // `cherry-pick` needs a HEAD. A repository that was unborn at
        // create has none, so the diff/apply route below is the only way
        // to turn its snapshot into the working tree.
        if !report.unborn {
            println!("  git -C \"{root}\" cherry-pick {sha}");
        } else {
            footer_note(&format!(
                "note: {root} had no commits at create, so there is no HEAD to cherry-pick \
                 onto; use the diff/apply command below"
            ));
        }
        // `--binary` carries the blobs of binary files: without it `git diff`
        // writes "Binary files differ" and the piped `git apply -3` cannot
        // reconstruct them, so an image holding any binary asset would not
        // apply.
        // `~1` rather than `^`: cmd.exe reads a caret as its escape character,
        // so `sha^ sha` would not be copy-pasteable there.
        println!(
            "  git -C \"{root}\" diff --binary {sha}~1 {sha}{restriction} \
             | git -C \"{root}\" apply -3"
        );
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
            footer_note(&format!(
                "note: {root} had uncommitted changes at create.{cherry_pick} For files \
                 that were untracked at create and are still uncommitted, apply without \
                 `-3`:"
            ));
            println!(
                "  git -C \"{root}\" diff --binary {sha}~1 {sha}{restriction} \
                 | git -C \"{root}\" apply"
            );
        }
    }
    println!(
        "Cleanup: the per-run scratch refs under refs/ext4kit/{label}/pending/ are already \
         removed; refs/ext4kit/ is local to this clone, so git neither fetches nor pushes it."
    );
}

/// Runs one `edit` action on `image`.  `cat` and `test` open the image
/// read-only.  Every other action saves the image afterwards, also when it
/// failed: builder operations validate before they commit, so the state in
/// memory is consistent even when a multi-step action such as `add` or
/// `mkdir -p` stops partway, and the data and directory blocks it already
/// wrote to the file need their matching bitmaps and inode tables.
fn run_edit(image: &Path, action: EditAction) -> anyhow::Result<ExitCode> {
    match action {
        EditAction::Cat { path } => {
            let builder = Ext4ImageBuilder::open_read_only(image)?;
            let mut stdout = io::BufWriter::new(io::stdout().lock());
            builder.cat_path(&path, &mut stdout)?;
            stdout.flush()?;
            Ok(ExitCode::SUCCESS)
        }
        EditAction::Test { predicate, path } => {
            let result = Ext4ImageBuilder::open_read_only(image)
                .map_err(anyhow::Error::from)
                .and_then(|builder| builder.test_path(&path, predicate.path_test()));
            Ok(match result {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(1),
                Err(error) => {
                    eprintln!("Error: {error:?}");
                    ExitCode::from(2)
                }
            })
        }
        action => {
            let image_path = image.to_str().ok_or_else(|| {
                anyhow::anyhow!("image path is not valid UTF-8: {}", image.display())
            })?;
            let mut builder = Ext4ImageBuilder::open(image)?;
            let result = apply_edit(&mut builder, action);
            let saved = builder.write_to_file(image_path);
            result?;
            saved?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Applies a mutating `edit` action to an opened image.
fn apply_edit(builder: &mut Ext4ImageBuilder, action: EditAction) -> anyhow::Result<()> {
    match action {
        EditAction::Rm {
            recursive,
            force,
            path,
        } => {
            if !builder.remove_path(&path, recursive)? && !force {
                anyhow::bail!("cannot remove {path}: no such file or directory");
            }
        }
        EditAction::Mkdir {
            parents,
            mode,
            owner,
            path,
        } => {
            builder.make_directory(&path, parents, EntryAttributes { mode, owner })?;
        }
        EditAction::Chmod { mode, path } => builder.chmod_path(&path, mode)?,
        EditAction::Chown {
            recursive,
            owner: (uid, gid),
            path,
        } => {
            builder.chown_path(&path, uid, gid, recursive)?;
        }
        EditAction::Add { chown, source } => {
            let host_path = HostPath::parse(&source)?;
            let tree = HostTree::scan(host_path.source())?;
            builder.ensure_room_for_host_tree(&tree)?;
            builder.set_host_owner(chown);
            host_path.import_into(builder, Some(&tree))?;
        }
        EditAction::Write {
            mode,
            owner,
            source,
            path,
        } => {
            let attributes = EntryAttributes { mode, owner };
            if source.as_os_str() == "-" {
                // The size must be known before the first block is written.
                let mut data = Vec::new();
                io::stdin().lock().read_to_end(&mut data)?;
                builder.write_path(&path, &data[..], data.len() as u64, attributes)?;
            } else {
                let file = fs::File::open(&source).map_err(|error| {
                    anyhow::anyhow!("cannot open {}: {error}", source.display())
                })?;
                let size = file.metadata()?.len();
                builder.write_path(&path, file, size, attributes)?;
            }
        }
        EditAction::Ln {
            symbolic,
            target,
            link,
        } => {
            if symbolic {
                builder.symlink_path(&target, &link, EntryAttributes::default())?;
            } else {
                builder.hard_link_path(&target, &link)?;
            }
        }
        EditAction::Cat { .. } | EditAction::Test { .. } => {
            unreachable!("run_edit handles the read-only actions")
        }
    }
    Ok(())
}

/// Parses a `--chown` or `--root-owner` `UID[:GID]`. Only numeric IDs are accepted: the host has no
/// account database for the guest, and names in a --from image's /etc/passwd
/// need not match the users of the VM the image is attached to.
fn parse_owner(value: &str) -> Result<(u32, u32), String> {
    let parse_id = |id: &str, kind: &str| {
        id.parse::<u32>()
            .map_err(|_| format!("{kind} must be a number from 0 to 4294967295, got {id:?}"))
    };
    let (uid, gid) = match value.split_once(':') {
        Some((uid, gid)) => (parse_id(uid, "UID")?, parse_id(gid, "GID")?),
        None => {
            let uid = parse_id(value, "UID")?;
            (uid, uid)
        }
    };
    Ok((uid, gid))
}

/// Parses octal permission bits such as `755` or `0644`, up to `7777`.
fn parse_mode(value: &str) -> Result<u16, String> {
    u16::from_str_radix(value, 8)
        .ok()
        .filter(|&mode| mode <= 0o7777)
        .ok_or_else(|| format!("mode must be octal from 0 to 7777, got {value:?}"))
}

#[cfg(test)]
mod tests {
    use super::{
        COLLAPSE_MIN, Cli, Command, EditAction, PathTest, collapsed_lines, describe_repo_failure,
        parse_mode, parse_owner, render_warning, summarize_paths,
    };
    use clap::{CommandFactory, Parser};
    use ext4kit::api::{Error, Gate, RepoFailure, UuidMismatch, Warning};
    use std::path::PathBuf;

    /// Every long flag the CLI accepts, nested subcommands included, so a
    /// new flag is covered without editing the fixture.
    fn cli_long_flags() -> Vec<String> {
        fn collect(command: &clap::Command, flags: &mut Vec<String>) {
            for argument in command.get_arguments() {
                if let Some(long) = argument.get_long() {
                    flags.push(format!("--{long}"));
                }
            }
            for subcommand in command.get_subcommands() {
                collect(subcommand, flags);
            }
        }
        let mut flags = Vec::new();
        collect(&Cli::command(), &mut flags);
        flags
    }

    fn assert_names_no_flag(text: &str) {
        for flag in cli_long_flags() {
            assert!(!text.contains(&flag), "{text:?} names the CLI flag {flag}");
        }
    }

    /// One fixture per [`Warning`] variant, so the flag-hygiene and rendering
    /// tests cover every case the library can emit.
    fn warning_fixtures() -> Vec<Warning> {
        vec![
            Warning::TrackingUnavailable {
                image: PathBuf::from("out.img"),
                reason: "the base ref is in use".to_owned(),
            },
            Warning::StaleReportNotRemoved {
                path: PathBuf::from("out.img"),
                reason: "the file is busy".to_owned(),
            },
            Warning::SizeBelowEstimate {
                requested_mib: 16,
                estimate_mib: 64,
            },
            Warning::PartialRefCleanup {
                repo: "C:/src".to_owned(),
                reason: "the ref moved".to_owned(),
            },
            Warning::ImageNotRemoved {
                image: PathBuf::from("out.img"),
                reason: "the file is busy".to_owned(),
            },
            Warning::ForeignSidecar {
                image: PathBuf::from("out.img"),
                recorded: "aa".to_owned(),
                found: "bb".to_owned(),
            },
            Warning::GitNotOnPath {
                image: PathBuf::from("out.img"),
            },
            Warning::OverlappingTargets {
                image: PathBuf::from("out.img"),
            },
            Warning::OverlappingHostPaths {
                image: PathBuf::from("out.img"),
            },
            Warning::MappingNotInRepository {
                source: PathBuf::from("C:/plain"),
            },
            Warning::MappingOutsideRepository {
                source: PathBuf::from("C:/plain"),
                repository: PathBuf::from("C:/src"),
            },
            Warning::DirtyAtCreate {
                repo: "C:/src".to_owned(),
            },
            Warning::ArtifactDirectoryNotIgnored {
                repo: "C:/src".to_owned(),
                directory: "node_modules".to_owned(),
            },
            Warning::FinalSnapshotWithoutFreeze {
                image: PathBuf::from("out.img"),
            },
            Warning::FinalSnapshotFailed {
                image: PathBuf::from("out.img"),
                reason: "the repository is gone".to_owned(),
            },
            Warning::FinalSnapshotNotTaken {
                image: PathBuf::from("out.img"),
                reason: "the repository is gone".to_owned(),
            },
            Warning::DiscardingUnsnapshotted {
                image: PathBuf::from("out.img"),
            },
            Warning::RepositoryMissing {
                root: "C:/src".to_owned(),
                label: "out".to_owned(),
            },
            Warning::RefsLeftInPlace {
                image: PathBuf::from("out.img"),
                label: "out".to_owned(),
            },
            Warning::SparseFallback {
                path: PathBuf::from("out.img"),
                reason: "the filesystem refused".to_owned(),
            },
            Warning::UnsupportedXattr {
                name: "user.bad".to_owned(),
            },
        ]
    }

    #[test]
    fn library_messages_name_no_cli_flag() {
        for gate in [
            Gate::FreezeLost,
            Gate::JournalNotEmpty,
            Gate::BeforePublish,
            Gate::Unstable,
        ] {
            assert_names_no_flag(&gate.to_string());
            assert_names_no_flag(gate.remedy());
        }

        let errors = [
            Error::InvalidInput("malformed input".to_owned()),
            Error::NotFound("the file is missing".to_owned()),
            Error::NoSpace,
            Error::Io {
                context: "cannot open the image".to_owned(),
                source: std::io::Error::other("denied"),
            },
            Error::UnsupportedImage("unsupported layout".to_owned()),
            Error::InconsistentImage("counters disagree".to_owned()),
            Error::Refused(Gate::JournalNotEmpty),
            Error::UuidMismatch(UuidMismatch {
                expected: "aa".to_owned(),
                found: "bb".to_owned(),
            }),
            Error::TrackingRefused("the label is in use".to_owned()),
            Error::TrackingFailed {
                leftover_refs: Vec::new(),
                image_removed: true,
                source: anyhow::anyhow!("the sidecar could not be written"),
            },
            Error::GitUnavailable,
            Error::Oci(anyhow::anyhow!("the pull failed")),
            Error::Internal(anyhow::anyhow!("an internal failure")),
        ];
        for error in &errors {
            assert_names_no_flag(&error.chain());
        }

        let warnings = warning_fixtures();
        for warning in &warnings {
            // A Warning carries no display text of its own: the library
            // hands the CLI data, and the CLI renders it below. Checking
            // the fields covers the values the library produces (paths,
            // reasons) without treating the CLI's own flag advice as a
            // violation.
            assert_names_no_flag(&format!("{warning:?}"));
        }
    }

    #[test]
    fn cli_warning_rendering_covers_every_variant() {
        // The CLI renderer is the one place a warning legitimately names a
        // flag. Pin exactly which variants do, so a new one cannot leak an
        // unintended flag and every variant is exercised.
        fn expected_flags(warning: &Warning) -> &'static [&'static str] {
            match warning {
                Warning::SizeBelowEstimate { .. } => &["--size"],
                Warning::FinalSnapshotWithoutFreeze { .. } => &["--replace-mounted"],
                Warning::OverlappingTargets { .. } | Warning::OverlappingHostPaths { .. } => {
                    &["--add"]
                }
                _ => &[],
            }
        }
        let flags = cli_long_flags();
        for warning in warning_fixtures() {
            let rendered = render_warning(&warning);
            assert!(!rendered.is_empty(), "{warning:?}");
            let expected = expected_flags(&warning);
            for flag in &flags {
                assert_eq!(
                    rendered.contains(flag.as_str()),
                    expected.contains(&flag.as_str()),
                    "{warning:?} rendered {rendered:?} for {flag}"
                );
            }
        }
    }

    #[test]
    fn a_refused_repo_failure_keeps_its_remedy_and_flag() {
        let failure = RepoFailure::Refused {
            gates: vec![Gate::Unstable],
            changed_paths: vec!["/src/a.txt".to_owned()],
        };
        let text = describe_repo_failure(&failure);
        assert!(
            text.contains("paths changed while they were being read"),
            "{text}"
        );
        assert!(text.contains(Gate::Unstable.remedy()), "{text}");
        assert!(text.contains("--allow-unstable"), "{text}");
        assert!(
            !describe_repo_failure(&RepoFailure::Git("git failed".to_owned()))
                .contains("--allow-unstable")
        );
    }

    #[test]
    fn planned_paths_are_escaped_for_the_terminal() {
        // The image chooses these names; an ANSI escape must not reach a
        // terminal as an escape sequence.
        let escaped = summarize_paths(&["a\x1b[31mred\x1b[0m".to_owned()]);
        assert!(!escaped.contains('\u{1b}'), "{escaped}");
        assert!(escaped.contains("\\x1b"), "{escaped}");
    }

    #[test]
    fn change_lists_collapse_only_large_directories() {
        let paths = |count: usize, prefix: &str| -> Vec<String> {
            (0..count)
                .map(|index| format!("{prefix}/f{index}.txt"))
                .collect()
        };
        // At the threshold a directory is one line with its count.
        assert_eq!(
            collapsed_lines(&paths(COLLAPSE_MIN, "node_modules")),
            vec![format!("node_modules/ — {COLLAPSE_MIN} files")]
        );
        // Below it every path stays individual, as does a root-level file.
        let mut input = paths(COLLAPSE_MIN - 1, "src");
        let mut expected = input.clone();
        input.push("README.md".to_owned());
        expected.push("README.md".to_owned());
        assert_eq!(collapsed_lines(&input), expected);
        // The shallowest directory covers its descendants.
        assert_eq!(
            collapsed_lines(&paths(COLLAPSE_MIN, "src/gen")),
            vec![format!("src/ — {COLLAPSE_MIN} files")]
        );
    }

    #[test]
    fn accepts_explicit_image_size() {
        let cli = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--add",
            "source",
            "--size",
            "3200",
            "output.img",
        ])
        .unwrap();
        let Command::Create { size, .. } = cli.command else {
            panic!("expected create")
        };
        assert_eq!(size, Some(3200));
    }

    #[test]
    fn owner_accepts_numeric_uid_and_optional_gid() {
        assert_eq!(parse_owner("1000:1001"), Ok((1000, 1001)));
        assert_eq!(parse_owner("1000"), Ok((1000, 1000)));
        assert_eq!(parse_owner("0:4294967295"), Ok((0, u32::MAX)));
        assert!(parse_owner("test").is_err());
        assert!(parse_owner("1000:").is_err());
        assert!(parse_owner(":1000").is_err());
        assert!(parse_owner("-1").is_err());
        assert!(parse_owner("4294967296").is_err());
    }

    #[test]
    fn chown_requires_host_additions() {
        let error = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--from",
            "alpine:latest",
            "--chown",
            "1000",
            "output.img",
        ])
        .unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );

        let cli = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--add",
            "source",
            "--chown",
            "1000:1000",
            "output.img",
        ])
        .unwrap();
        let Command::Create { chown, .. } = cli.command else {
            panic!("expected create")
        };
        assert_eq!(chown, Some((1000, 1000)));
    }

    #[test]
    fn root_owner_is_accepted_without_host_additions() {
        let cli = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--from",
            "alpine:latest",
            "--root-owner",
            "1000",
            "output.img",
        ])
        .unwrap();
        let Command::Create { root_owner, .. } = cli.command else {
            panic!("expected create")
        };
        assert_eq!(root_owner, Some((1000, 1000)));
    }

    #[test]
    fn tracking_switches_are_opt_in() {
        let cli = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--track",
            "--label",
            "x",
            "--include-ignored",
            "--verbose",
            "--add",
            "source",
            "output.img",
        ])
        .unwrap();
        let Command::Create {
            track,
            label,
            include_ignored,
            verbose,
            ..
        } = cli.command
        else {
            panic!("expected create")
        };
        assert!(track);
        assert_eq!(label.as_deref(), Some("x"));
        assert!(include_ignored);
        assert!(verbose);

        // --label and --include-ignored configure the baseline, so they
        // are usage errors without --track.
        for flags in [&["--label", "x"][..], &["--include-ignored"][..]] {
            let mut full = vec!["ext4kit", "create", "--add", "source"];
            full.extend_from_slice(flags);
            full.push("output.img");
            assert!(Cli::try_parse_from(full).is_err(), "{flags:?}");
        }

        // The old-image overrides protect an existing image, not the new
        // baseline, so they work without --track.
        for flag in ["--replace-mounted", "--discard-unsnapshotted"] {
            Cli::try_parse_from(["ext4kit", "create", "--add", "source", flag, "output.img"])
                .expect("the override parses without --track");
        }
    }

    #[test]
    fn snapshot_switches_and_defaults_parse() {
        let cli = Cli::try_parse_from([
            "ext4kit",
            "snapshot",
            "--allow-unstable",
            "--ignore-uuid",
            "--max-blob-size",
            "7",
            "--max-total-size",
            "9",
            "--verbose",
            "--dry-run",
            "out.img",
        ])
        .unwrap();
        let Command::Snapshot {
            image,
            allow_unstable,
            ignore_uuid,
            max_blob_size,
            max_total_size,
            verbose,
            dry_run,
        } = cli.command
        else {
            panic!("expected snapshot")
        };
        assert_eq!(image, PathBuf::from("out.img"));
        assert!(allow_unstable);
        assert!(ignore_uuid);
        assert_eq!(max_blob_size, 7);
        assert_eq!(max_total_size, Some(9));
        assert!(verbose);
        assert!(dry_run);

        // The defaults are the create-time limits: 100 MiB per blob, and a
        // total budget the dispatch takes from the image file's size.
        let cli = Cli::try_parse_from(["ext4kit", "snapshot", "out.img"]).unwrap();
        let Command::Snapshot {
            allow_unstable,
            ignore_uuid,
            max_blob_size,
            max_total_size,
            verbose,
            dry_run,
            ..
        } = cli.command
        else {
            panic!("expected snapshot")
        };
        assert!(!allow_unstable);
        assert!(!ignore_uuid);
        assert_eq!(max_blob_size, 100);
        assert_eq!(max_total_size, None);
        assert!(!verbose);
        assert!(!dry_run);
    }

    #[test]
    fn accepts_oci_image_without_host_additions() {
        let cli = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--from",
            "docker.io/library/alpine:latest",
            "--size",
            "64",
            "output.img",
        ])
        .unwrap();
        let Command::Create { from, add, .. } = cli.command else {
            panic!("expected create")
        };
        assert_eq!(from.as_deref(), Some("docker.io/library/alpine:latest"));
        assert!(add.is_empty());
    }

    #[test]
    fn accepts_local_transport_without_host_additions() {
        let cli = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--from",
            "docker-daemon:alpine:latest",
            "--size",
            "64",
            "output.img",
        ])
        .unwrap();
        let Command::Create { from, add, .. } = cli.command else {
            panic!("expected create")
        };
        assert_eq!(from.as_deref(), Some("docker-daemon:alpine:latest"));
        assert!(add.is_empty());
    }

    #[test]
    fn accepts_from_and_add_without_an_explicit_size() {
        let cli = Cli::try_parse_from([
            "ext4kit",
            "create",
            "--from",
            "docker://example/image",
            "--add",
            "host:/opt",
            "output.img",
        ])
        .unwrap();
        let Command::Create {
            from, add, size, ..
        } = cli.command
        else {
            panic!("expected create")
        };
        assert_eq!(from.as_deref(), Some("docker://example/image"));
        assert_eq!(add, vec![String::from("host:/opt")]);
        assert_eq!(size, None);
    }

    #[test]
    fn parses_octal_modes() {
        assert_eq!(parse_mode("755"), Ok(0o755));
        assert_eq!(parse_mode("0644"), Ok(0o644));
        assert_eq!(parse_mode("4755"), Ok(0o4755));
        for bad in ["", "8", "10000", "rwx", "-1"] {
            assert!(parse_mode(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_edit_actions() {
        let cli =
            Cli::try_parse_from(["ext4kit", "edit", "img", "chown", "-R", "1000", "/sandbox"])
                .unwrap();
        let Command::Edit {
            action: EditAction::Chown {
                recursive, owner, ..
            },
            ..
        } = cli.command
        else {
            panic!("expected edit chown");
        };
        assert!(recursive);
        assert_eq!(owner, (1000, 1000));

        let cli = Cli::try_parse_from(["ext4kit", "edit", "img", "test", "-x", "/bin/sh"]).unwrap();
        let Command::Edit {
            action: EditAction::Test { predicate, .. },
            ..
        } = cli.command
        else {
            panic!("expected edit test");
        };
        assert_eq!(predicate.path_test(), PathTest::Executable);
    }

    #[test]
    fn edit_test_needs_exactly_one_predicate() {
        for args in [&["/bin/sh"][..], &["-e", "-x", "/bin/sh"]] {
            let mut full = vec!["ext4kit", "edit", "img", "test"];
            full.extend_from_slice(args);
            assert!(Cli::try_parse_from(full).is_err(), "{args:?}");
        }
    }
}
