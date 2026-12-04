//! The create flow behind [`create`]: parse the host additions, size the
//! image, import an optional OCI or engine base, import the host trees,
//! write the file, and finally record folder tracking.
//!
//! The function returns everything a wrapper needs to keep going — the
//! filesystem UUID, the refs of each tracked repository and any warning —
//! instead of leaving it in the printed report or the sidecar.

use super::{Events, Phase, TrackedRefs, Warning};
use crate::{
    ext4::Ext4ImageBuilder,
    ext4::format::EXT4_ROOT_INO,
    host::HostTree,
    oci::{
        image_size_mib,
        local::{Engine, LocalImage},
        remote::RemoteImage,
    },
    tracked::{
        create::{
            FinishedTracking, TrackedSource, TrackingFlags, TrackingPrepared, finish_tracking,
            prepare_tracking, retire_old_tracking,
        },
        events::Reporter,
        sidecar,
    },
};
use anyhow::{Result, anyhow, bail};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

impl From<crate::ext4::BuilderWarning> for Warning {
    fn from(warning: crate::ext4::BuilderWarning) -> Self {
        match warning {
            crate::ext4::BuilderWarning::SparseFallback { path, reason } => {
                Self::SparseFallback { path, reason }
            }
            crate::ext4::BuilderWarning::UnsupportedXattr { name } => {
                Self::UnsupportedXattr { name }
            }
        }
    }
}

/// A host file or directory copied into the image, and the destination
/// directory inside the image its basename lands in
/// (`HostPath::new("C:/src", "/work")` imports to `/work/src`).
///
/// [`HostPath::parse`] reads the CLI's `--add` syntax; the destination of
/// a bare host path is the image root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPath {
    source: PathBuf,
    target: String,
}

impl HostPath {
    /// A host source and the destination directory it is placed in.
    ///
    /// The target is validated and normalized by [`create`]; use
    /// [`HostPath::parse`] to validate at construction time. On Windows,
    /// `/` after a `\\?\` prefix is rewritten to `\`, because a verbatim
    /// path reaches Win32 without separator normalization (the same
    /// rewrite [`HostPath::parse`] applies).
    pub fn new(source: impl Into<PathBuf>, target: impl Into<String>) -> Self {
        Self {
            source: normalize_verbatim_path(source.into()),
            target: target.into(),
        }
    }

    /// Parses `host-path` or `host-path:/absolute/image/path` into one
    /// addition. A bare host path targets the image root; a `C:/` Windows
    /// drive prefix is not treated as a destination separator.
    pub fn parse(spec: &str) -> Result<Self> {
        let destination_separator = spec
            .rfind(":/")
            .filter(|&index| !is_windows_drive_separator(spec, index));
        match destination_separator {
            Some(separator) => {
                let source = &spec[..separator];
                let target = normalize_destination(&spec[separator + 1..])?;
                if source.is_empty() {
                    bail!("add source cannot be empty");
                }
                let source = PathBuf::from(normalize_verbatim_source(source));
                validate_add_source(&source)?;
                Ok(Self { source, target })
            }
            None => {
                let source = PathBuf::from(normalize_verbatim_source(spec));
                validate_add_source(&source)?;
                Ok(Self {
                    source,
                    target: "/".to_owned(),
                })
            }
        }
    }

    /// The host file or directory.
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// The destination directory inside the image the source's basename
    /// lands in.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Imports this source into an open image the way `create --add` does:
    /// a directory is merged into an existing image directory, anything
    /// else replaces the entry. `tree` is a pre-scanned [`HostTree`] of the
    /// source; without it the source is walked during the import.
    pub fn import_into(
        &self,
        builder: &mut Ext4ImageBuilder,
        tree: Option<&HostTree>,
    ) -> Result<()> {
        let addition = Addition::from_host_path(self)?;
        import_addition(builder, &addition, tree)
    }
}

/// The base image a create starts from.
///
/// Every payload is the bare image reference or name, without the
/// transport prefix: [`BaseImage::parse`] accepts `docker://`,
/// `docker-daemon:` and `containers-storage:`, and stores what follows.
/// A value built directly is used as given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseImage {
    /// An image name resolved locally first, then from the registry.
    Auto(String),
    /// A registry reference, without the `docker://` prefix.
    Registry(String),
    /// A Docker engine image name, without the `docker-daemon:` prefix.
    Docker(String),
    /// A Podman engine image name, without the `containers-storage:` prefix.
    Podman(String),
}

impl BaseImage {
    /// Parses the CLI's `--from` syntax into a transport and a bare
    /// reference. An empty name is invalid, whatever the transport.
    pub fn parse(spec: &str) -> Result<Self> {
        Ok(if let Some(name) = spec.strip_prefix("docker-daemon:") {
            Self::Docker(non_empty(name, spec)?.to_owned())
        } else if let Some(name) = spec.strip_prefix("containers-storage:") {
            Self::Podman(non_empty(name, spec)?.to_owned())
        } else if let Some(reference) = spec.strip_prefix("docker://") {
            // `RemoteImage::resolve` takes a bare reference, so a second
            // prefix would otherwise be parsed as part of the reference.
            if reference.is_empty() || reference.starts_with("docker://") {
                bail!("invalid image reference {spec:?}");
            }
            Self::Registry(reference.to_owned())
        } else if spec.starts_with("oci:") {
            // In containers tooling `oci:` names a local OCI layout directory.
            bail!("OCI layout directories are not supported; use docker://REFERENCE")
        } else {
            Self::Auto(non_empty(spec, spec)?.to_owned())
        })
    }
}

/// Rejects an empty image name before a lookup can fail later, with the
/// spec the user wrote.
fn non_empty<'a>(name: &'a str, spec: &str) -> Result<&'a str> {
    if name.is_empty() {
        bail!("invalid image reference {spec:?}");
    }
    Ok(name)
}

/// The create-time switches.
///
/// `false` and `None` are always the safe choice: a derived [`Default`]
/// creates a journaled image at the measured size, without tracking and
/// without replacing a live image.
#[derive(Default)]
pub struct CreateOptions {
    /// Host files and directories to import.
    pub host_paths: Vec<HostPath>,
    /// An OCI image or local engine image to import first.
    pub base: Option<BaseImage>,
    /// The image size in MiB; `None` measures the host trees and the base
    /// image estimate.
    pub size_mib: Option<u64>,
    /// The numeric owner for everything imported from `host_paths`, as in
    /// a Dockerfile `COPY --chown`.
    pub host_owner: Option<(u32, u32)>,
    /// The numeric owner of the filesystem root directory.
    pub root_owner: Option<(u32, u32)>,
    /// Leave the jbd2 journal out. `false` (the default) writes the same
    /// journal `mke2fs` does.
    pub no_journal: bool,
    /// Record folder tracking for `host_paths`, or `None` for a plain
    /// image.
    pub tracking: Option<TrackingOptions>,
    /// How to treat an existing image at the output path.
    pub replace: ReplacePolicy,
    /// Progress and warnings as the run happens, or `None` to only collect
    /// them in [`CreateReport::warnings`].
    pub events: Option<Arc<dyn Events>>,
}

/// Folder tracking at create time.
#[derive(Clone, Debug, Default)]
pub struct TrackingOptions {
    /// The label of the tracking refs; `None` derives it from the image
    /// file name.
    pub label: Option<String>,
    /// Include gitignored paths in the baseline and every snapshot.
    pub include_ignored: bool,
    /// Keep the image when tracking fails after it was written, instead of
    /// failing the create.
    ///
    /// Off (the default), a failure in the base refs or the sidecar fails
    /// the create with an error: the base refs this run created are deleted
    /// first, then the image just written is removed. On, the create
    /// succeeds with [`Warning::TrackingUnavailable`] and
    /// [`CreateReport::tracking`] is `None`; the refs this run created are
    /// still deleted. The CLI sets it to keep its warn-and-continue
    /// behaviour.
    ///
    /// `Err` does not mean "nothing changed" when `output` held a tracked
    /// image: that image was retired first (a final snapshot, and its refs
    /// moved to `previous/<timestamp>/`) and its file overwritten, so after
    /// a failed tracking step neither image is on disk. Its work is in git
    /// under `previous/`. This affects replacing an existing image; a
    /// wrapper that creates each image fresh under a unique label, as
    /// sluice does, never sees it.
    pub allow_untracked: bool,
}

/// How a create treats the image already at the output path.
#[derive(Clone, Debug, Default)]
pub struct ReplacePolicy {
    /// Re-create over an old tracked image that is mounted or was not
    /// cleanly unmounted. The final snapshot then publishes without a
    /// freeze guarantee.
    pub replace_mounted: bool,
    /// Discard the old image's unsnapshotted changes instead of refusing
    /// to re-create when its final snapshot cannot publish.
    pub discard_unsnapshotted: bool,
}

/// What one create wrote.
#[derive(Debug)]
pub struct CreateReport {
    /// The image size in MiB, as built.
    pub size_mib: u64,
    /// The filesystem UUID (`s_uuid`).
    pub fs_uuid: [u8; 16],
    /// The tracking state, or `None` for an untracked image or a create
    /// that continued after tracking failed.
    pub tracking: Option<TrackingReport>,
    /// What retiring the old image's tracking did, when there was any.
    pub retired: Option<RetiredReport>,
    /// Everything that went wrong without failing the create.
    pub warnings: Vec<Warning>,
}

impl CreateReport {
    /// The filesystem UUID as 32 lower-case hex digits, the compact form
    /// the guest compares against.
    pub fn fs_uuid_hex(&self) -> String {
        sidecar::uuid_hex(&self.fs_uuid)
    }
}

/// The tracking state a tracked create recorded.
#[derive(Clone, Debug)]
pub struct TrackingReport {
    /// The label every ref of this image lives under.
    pub label: String,
    /// The sidecar beside the image.
    pub sidecar_path: PathBuf,
    /// One entry per tracked repository, in mapping order.
    pub repos: Vec<RepoBase>,
    /// Human-readable notes the baseline recorded: incompatible names,
    /// nested repositories, paths carried forward from HEAD.
    pub notes: Vec<String>,
    /// How long writing the base refs and the sidecar took.
    pub elapsed: Duration,
}

/// One repository's baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoBase {
    /// The repository root, normalized like the mapping host paths.
    pub root: String,
    /// The refs of this image's chain in that repository.
    pub refs: TrackedRefs,
    /// The base commit create wrote.
    pub base_commit: String,
    /// The working tree was dirty at create.
    pub dirty_at_create: bool,
}

/// What retiring an existing tracked image did.
#[derive(Debug)]
pub struct RetiredReport {
    /// The old image's tracking label.
    pub label: String,
    /// The final snapshot of the old image, when one ran. It may have
    /// failed in some repositories; the caller can inspect its outcomes.
    ///
    /// This is the tracked layer's outcome today; the snapshot facade
    /// moves it under `api` in a later step, and this field becomes that
    /// report then.
    pub snapshot: Option<crate::tracked::snapshot::SnapshotOutcome>,
    /// The old refs moved under `previous/<timestamp>/`, as
    /// `(reference, sha)`.
    pub previous: Vec<(String, String)>,
}

/// Creates the ext4 image at `output` from `options`.
///
/// The image is written before tracking runs, so the returned report
/// describes a complete filesystem even when the tracking state is
/// missing. Errors so far are `anyhow` values; a typed error enum replaces
/// them in a later step.
///
/// **Blocking.** The call is synchronous and does the whole import on the
/// calling thread. With `options.base` set it also creates and drives an
/// internal Tokio runtime, so it must not be called from inside another
/// runtime's async context: an async caller should run it on a blocking
/// worker (`spawn_blocking`) or a plain thread.
pub fn create(output: &Path, options: &CreateOptions) -> Result<CreateReport> {
    let mut reporter = Reporter::new(options.events.clone());
    // The size check runs before the host paths are touched: a requested
    // size the builder would reject is answered without inspecting a
    // source, as the CLI always did.
    let requested_size = options
        .size_mib
        .map(|mib| {
            usize::try_from(mib)
                .map_err(|_| anyhow!("image size {mib} MiB does not fit this platform"))
        })
        .transpose()?;
    if requested_size.is_some_and(|size| size < 16) {
        bail!("an image must be at least 16 MiB");
    }
    let additions: Vec<Addition> = options
        .host_paths
        .iter()
        .map(Addition::from_host_path)
        .collect::<Result<_, _>>()?;
    let destination_directories = destination_directories(&additions);
    reject_target_collisions(&additions, &destination_directories)?;

    let tracking = options.tracking.as_ref();
    let tracking_flags = TrackingFlags {
        track: tracking.is_some(),
        label: tracking.and_then(|tracking| tracking.label.clone()),
        include_ignored: tracking.is_some_and(|tracking| tracking.include_ignored),
        replace_mounted: options.replace.replace_mounted,
        discard_unsnapshotted: options.replace.discard_unsnapshotted,
    };
    // The tracking checks (overlap, discovery, dirty, label) all run
    // before Ext4ImageBuilder::new_file truncates the output, so a refusal
    // leaves the old image, sidecar and refs exactly as they were.
    let sources: Vec<TrackedSource> = additions
        .iter()
        .map(|addition| TrackedSource {
            source: addition.source.clone(),
            target: addition.target(),
            is_dir: addition.is_dir,
        })
        .collect();
    let (prepared, old_tracking) =
        prepare_tracking(&sources, output, &tracking_flags, &mut reporter)?;
    // The runtime only drives engine and registry I/O; image import itself
    // runs on this thread and blocks on it.
    let base = match &options.base {
        Some(base) => {
            let runtime = tokio::runtime::Runtime::new()?;
            let source = runtime.block_on(resolve_image(base))?;
            Some((runtime, source))
        }
        None => None,
    };
    let base_size = base
        .as_ref()
        .map(|(_, source)| source.size_mib())
        .transpose()?;
    // Retiring the old tracking state runs after the network work — a
    // registry failure must leave the old image tracked, refs and sidecar
    // untouched — but before the host scan: the scan snapshots the tree
    // the import later reads from, and retiring between them would delete
    // refs the import still expects. Retirement takes the old image's
    // final snapshot, then moves its refs to previous/. Everything after
    // this point until `new_file` is local.
    let retired = if old_tracking.is_some() {
        Some(retire_old_tracking(
            output,
            old_tracking.as_ref(),
            &tracking_flags,
            &mut reporter,
        )?)
    } else {
        None
    };
    let (image_size_mb, host_trees) = match requested_size {
        Some(size) => {
            if let Some(estimate) = base_size.filter(|&estimate| estimate > size) {
                reporter.warn(Warning::SizeBelowEstimate {
                    requested_mib: size as u64,
                    estimate_mib: estimate as u64,
                });
            }
            (size, None)
        }
        None => {
            reporter.phase(Phase::Scanning);
            let trees: Vec<HostTree> = additions
                .iter()
                .map(|addition| HostTree::scan(&addition.source))
                .collect::<Result<_, _>>()?;
            let host_size = Ext4ImageBuilder::recommended_image_size_mib_for_trees(
                &trees,
                destination_directories.len(),
            )?;
            let size = output_image_size_mib(host_size, base_size, !additions.is_empty())?;
            (size, Some(trees))
        }
    };
    let mut builder = if options.no_journal {
        Ext4ImageBuilder::new_file_without_journal(image_size_mb, output)?
    } else {
        Ext4ImageBuilder::new_file(image_size_mb, output)?
    };
    // Creating a file-backed image can fall back to a dense file; report
    // that now, not after the whole import.
    flush_builder_warnings(&mut builder, &mut reporter);

    builder.create_root_dir()?;
    builder.create_lost_and_found()?;
    builder.reserve_inodes();
    builder.set_host_owner(options.host_owner);

    if let Some((runtime, source)) = &base {
        reporter.phase(Phase::Pulling);
        match source {
            ImageSource::Local(image) => image.import(&mut builder, runtime.handle())?,
            ImageSource::Remote(image) => image.import(&mut builder, runtime.handle())?,
        }
        // Skipped xattrs surface while the layers are applied.
        flush_builder_warnings(&mut builder, &mut reporter);
    }

    // Import a directory before anything that needs it as a destination.  This
    // lets `--add b:/a` provide `/a/b` for a later `--add c:/a/b`.
    let mut import_order: Vec<_> = (0..additions.len()).collect();
    import_order.sort_by_key(|&index| additions[index].target().matches('/').count());
    let total = additions.len() as u64;
    for (done, index) in import_order.into_iter().enumerate() {
        reporter.phase(Phase::Importing {
            done: done as u64,
            total,
        });
        let tree = host_trees.as_ref().map(|trees| &trees[index]);
        import_addition(&mut builder, &additions[index], tree)?;
    }
    if total > 0 {
        reporter.phase(Phase::Importing { done: total, total });
    }

    // Applied last so a root entry in a --from layer cannot override it.
    if let Some((uid, gid)) = options.root_owner {
        builder.set_inode_owner(EXT4_ROOT_INO, uid, gid)?;
    }

    // Covers anything the host import ever reports; taking an empty list is
    // free.
    flush_builder_warnings(&mut builder, &mut reporter);

    let fs_uuid = builder.superblock.s_uuid;
    builder.write_to_file(
        output
            .to_str()
            .ok_or_else(|| anyhow!("output path is not valid UTF-8: {}", output.display()))?,
    )?;

    // A file-backed builder holds the file mapping, which keeps the image
    // from being removed on Windows; release it before tracking can fail.
    drop(builder);

    let tracking = match prepared {
        Some(prepared) => {
            reporter.phase(Phase::Publishing);
            finish_or_warn(
                output,
                fs_uuid,
                &prepared,
                image_size_mb,
                tracking,
                &mut reporter,
            )?
        }
        None => None,
    };
    Ok(CreateReport {
        size_mib: image_size_mb as u64,
        fs_uuid,
        tracking,
        retired: retired.map(|retired| RetiredReport {
            label: retired.label,
            snapshot: retired.snapshot,
            previous: retired.previous,
        }),
        warnings: reporter.into_warnings(),
    })
}

/// Moves the builder's buffered warnings into the reporter, so a live
/// listener sees them at the stage they happened rather than all at the
/// end.
fn flush_builder_warnings(builder: &mut Ext4ImageBuilder, reporter: &mut Reporter) {
    for warning in builder.take_warnings() {
        reporter.warn(warning.into());
    }
}

/// Writes the base refs and the sidecar, and decides what a failure means.
///
/// With `allow_untracked` the created image is kept and reported as a
/// warning; without it the image is removed and the failure is an error.
fn finish_or_warn(
    output: &Path,
    fs_uuid: [u8; 16],
    prepared: &TrackingPrepared,
    image_size_mib: usize,
    tracking: Option<&TrackingOptions>,
    reporter: &mut Reporter,
) -> Result<Option<TrackingReport>> {
    match finish_tracking(output, fs_uuid, prepared, image_size_mib, reporter) {
        Ok(finished) => Ok(Some(tracking_report(finished))),
        Err(error) => {
            if tracking.is_some_and(|tracking| tracking.allow_untracked) {
                reporter.warn(Warning::TrackingUnavailable {
                    image: output.to_path_buf(),
                    reason: format!("{error:#}"),
                });
                return Ok(None);
            }
            // The base refs were rolled back by finish_tracking; removing
            // the image is the last step, so an `Err` leaves nothing but
            // the refs that cleanup could not delete.
            let mut message = format!("tracking failed after the image was written: {error:#}");
            match fs::remove_file(output) {
                Ok(()) => {
                    message.push_str(&format!("; the image {} was removed", output.display()));
                }
                Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => {}
                Err(remove_error) => message.push_str(&format!(
                    "; the image {} could not be removed: {remove_error}",
                    output.display()
                )),
            }
            Err(anyhow!(message))
        }
    }
}

/// Turns the tracking layer's result into the API's.
fn tracking_report(finished: FinishedTracking) -> TrackingReport {
    let refs = TrackedRefs::for_label(&finished.label);
    TrackingReport {
        label: finished.label,
        sidecar_path: finished.sidecar_path,
        repos: finished
            .repos
            .into_iter()
            .map(|repo| RepoBase {
                root: repo.root,
                refs: refs.clone(),
                base_commit: repo.base_commit,
                dirty_at_create: repo.dirty_at_create,
            })
            .collect(),
        notes: finished.notes,
        elapsed: finished.elapsed,
    }
}

/// One host addition, validated and resolved.
struct Addition {
    source: PathBuf,
    /// The source basename, which becomes the image entry name.
    name: String,
    /// The destination directory, normalized to an absolute image path.
    destination: String,
    is_dir: bool,
}

impl Addition {
    fn from_host_path(host_path: &HostPath) -> Result<Self> {
        // `HostPath::parse` and `HostPath::new` already rewrite a verbatim
        // source; doing it here too keeps a struct built any other way
        // (and the `PathBuf` a caller stored) usable.
        let source = normalize_verbatim_path(host_path.source.clone());
        validate_add_source(&source)?;
        let destination = normalize_destination(&host_path.target)?;
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .expect("additions validate their source name while parsing")
            .to_owned();
        let is_dir = fs::symlink_metadata(&source)
            .map_err(|error| anyhow!("cannot inspect add source {}: {error}", source.display()))?
            .file_type()
            .is_dir();
        Ok(Self {
            source,
            name,
            destination,
            is_dir,
        })
    }

    /// The absolute image path the addition lands at.
    fn target(&self) -> String {
        if self.destination == "/" {
            format!("/{}", self.name)
        } else {
            format!("{}/{}", self.destination, self.name)
        }
    }
}

/// Imports one addition: a host directory is merged into an existing image
/// directory of the same name, anything else replaces the existing entry.
/// A pre-scanned `tree` is imported without walking the host again.
fn import_addition(
    builder: &mut Ext4ImageBuilder,
    addition: &Addition,
    tree: Option<&HostTree>,
) -> Result<()> {
    let destination_parent = builder.ensure_host_destination(&addition.destination)?;
    match builder.lookup_dir_entry(destination_parent, &addition.name)? {
        Some(inode) if addition.is_dir && builder.is_directory(inode) => {
            builder.overlay_host_directory(inode, &addition.source)?;
        }
        _ => {
            builder.remove_dir_entry(destination_parent, &addition.name)?;
            match tree {
                Some(tree) => builder.import_host_tree(destination_parent, tree)?,
                None => builder.import_host_path_streaming(destination_parent, &addition.source)?,
            };
        }
    }
    Ok(())
}

/// Rewrites `/` to `\` after a `\\?\` prefix. Verbatim paths reach the
/// filesystem without Win32 normalization, where `/` is an ordinary
/// filename byte, so `\\?\C:/dir` cannot be opened even though the same
/// slashes are fine in `C:/dir` and get normalized in `//?/C:/dir`.
fn normalize_verbatim_source(source: &str) -> String {
    match source.strip_prefix(r"\\?\") {
        Some(rest) if rest.contains('/') => format!(r"\\?\{}", rest.replace('/', "\\")),
        _ => source.to_owned(),
    }
}

/// The [`PathBuf`] form of [`normalize_verbatim_source`], for sources a
/// caller built with [`HostPath::new`] instead of parsing.
///
/// The rewrite works on UTF-16 code units, so a verbatim path carrying a
/// name that is not valid Unicode keeps its bytes. On other platforms a
/// leading `\\?\` is an ordinary name and is left alone.
#[cfg(windows)]
fn normalize_verbatim_path(source: PathBuf) -> PathBuf {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    const PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let mut wide: Vec<u16> = source.as_os_str().encode_wide().collect();
    if wide.len() <= PREFIX.len()
        || !wide.starts_with(&PREFIX)
        || !wide[PREFIX.len()..].contains(&(b'/' as u16))
    {
        return source;
    }
    for unit in &mut wide[PREFIX.len()..] {
        if *unit == b'/' as u16 {
            *unit = b'\\' as u16;
        }
    }
    PathBuf::from(OsString::from_wide(&wide))
}

#[cfg(not(windows))]
fn normalize_verbatim_path(source: PathBuf) -> PathBuf {
    source
}

/// Rejects filesystem roots, which have no name to place in the image.
fn validate_add_source(source: &Path) -> Result<()> {
    match source.file_name().and_then(|name| name.to_str()) {
        Some(_) => Ok(()),
        None if source.parent().is_none() => bail!(
            "add source is a filesystem root and cannot be imported as a named image entry: {}",
            source.display()
        ),
        None => bail!(
            "add source has no valid UTF-8 file name: {}",
            source.display()
        ),
    }
}

/// Returns whether `index` is the `:/` portion of a Windows `C:/` prefix.
fn is_windows_drive_separator(value: &str, index: usize) -> bool {
    let Some(&drive) = value.as_bytes().get(index.saturating_sub(1)) else {
        return false;
    };
    if !drive.is_ascii_alphabetic() {
        return false;
    }
    let prefix = &value[..index - 1];
    prefix.is_empty() || prefix.ends_with("\\\\?\\") || prefix.ends_with("//?/")
}

/// Canonicalizes a destination to an absolute slash-separated image path.
fn normalize_destination(destination: &str) -> Result<String> {
    if !destination.starts_with('/') {
        bail!("destination must be an absolute image path: {destination}");
    }
    let components: Vec<_> = destination
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    if components
        .iter()
        .any(|component| *component == "." || *component == "..")
    {
        bail!("destination cannot contain '.' or '..': {destination}");
    }
    Ok(if components.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", components.join("/"))
    })
}

/// Returns every distinct directory that must be created for `additions`.
fn destination_directories(additions: &[Addition]) -> HashSet<String> {
    additions
        .iter()
        .flat_map(|addition| {
            let mut path = String::new();
            addition
                .destination
                .split('/')
                .filter(|component| !component.is_empty())
                .map(move |component| {
                    path.push('/');
                    path.push_str(component);
                    path.clone()
                })
        })
        .collect()
}

/// Rejects additions whose basenames would map to the same image path.
fn reject_target_collisions(
    additions: &[Addition],
    destination_directories: &HashSet<String>,
) -> Result<()> {
    let mut targets = HashSet::new();
    for addition in additions {
        let target = addition.target();
        if !targets.insert(target.clone()) {
            bail!("multiple additions target {target}");
        }
        if destination_directories.contains(&target) && !addition.is_dir {
            bail!(
                "addition targets {target}, which is also needed as another addition's destination directory"
            );
        }
    }
    Ok(())
}

enum ImageSource {
    Local(LocalImage),
    Remote(Box<RemoteImage>),
}

impl ImageSource {
    fn size_mib(&self) -> Result<usize> {
        match self {
            Self::Local(image) => local_image_size_mib(image.size()),
            Self::Remote(image) => image.size_mib(),
        }
    }
}

/// Resolves explicit transports first; a plain name favors a locally present
/// image and otherwise uses the registry without ever pulling through an engine.
async fn resolve_image(base: &BaseImage) -> Result<ImageSource> {
    match base {
        BaseImage::Docker(name) => {
            let image = LocalImage::find(name, &[Engine::Docker], true)
                .await?
                .expect("strict lookup reports a missing image as an error");
            Ok(ImageSource::Local(image))
        }
        BaseImage::Podman(name) => {
            let image = LocalImage::find(name, &[Engine::Podman], true)
                .await?
                .expect("strict lookup reports a missing image as an error");
            Ok(ImageSource::Local(image))
        }
        BaseImage::Registry(reference) => Ok(ImageSource::Remote(Box::new(
            RemoteImage::resolve(reference).await?,
        ))),
        BaseImage::Auto(name) => {
            match LocalImage::find(name, &[Engine::Podman, Engine::Docker], false).await? {
                Some(local) => Ok(ImageSource::Local(local)),
                None => Ok(ImageSource::Remote(Box::new(
                    RemoteImage::resolve(name).await?,
                ))),
            }
        }
    }
}

fn local_image_size_mib(size: u64) -> Result<usize> {
    // Keep the computation integral: floor(size * 1.2) plus the buffer, then
    // round the resulting filesystem allocation up to a MiB.
    let payload = size
        .checked_mul(6)
        .ok_or_else(|| anyhow!("local image size calculation overflow"))?
        / 5;
    image_size_mib(payload, 1)
}

/// Combines the independent base-image and host-tree sizing estimates.
fn output_image_size_mib(
    host_size: usize,
    image_size: Option<usize>,
    has_host_additions: bool,
) -> Result<usize> {
    match (image_size, has_host_additions) {
        (Some(image_size), true) => host_size
            .checked_add(image_size)
            .ok_or_else(|| anyhow!("combined image size overflows usize")),
        (Some(image_size), false) => Ok(image_size),
        (None, _) => Ok(host_size),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::reader::ImageReader;
    use crate::host::git::{Repo, test_support::repo_fixture};
    use crate::tracked::sidecar::Sidecar;
    use std::{path::PathBuf, sync::Mutex};

    /// Keeps every callback so a test can assert what a wrapper would see.
    #[derive(Default)]
    struct RecordingEvents {
        warnings: Mutex<Vec<Warning>>,
        phases: Mutex<Vec<Phase>>,
    }

    impl Events for RecordingEvents {
        fn warning(&self, warning: &Warning) {
            self.warnings.lock().unwrap().push(warning.clone());
        }

        fn phase(&self, phase: Phase) {
            self.phases.lock().unwrap().push(phase);
        }
    }

    #[test]
    fn the_public_options_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CreateOptions>();
        assert_send_sync::<TrackingOptions>();
        assert_send_sync::<ReplacePolicy>();
        assert_send_sync::<HostPath>();
        assert_send_sync::<BaseImage>();
        assert_send_sync::<Warning>();
        assert_send_sync::<Phase>();
    }

    #[test]
    fn events_see_import_progress_and_warnings() {
        let Some((repository, _repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        // An uncommitted file makes the repository dirty at create, which
        // is one of the warnings the run emits.
        std::fs::write(repository.path().join("untracked.txt"), "x\n").unwrap();
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let events = Arc::new(RecordingEvents::default());
        let options = CreateOptions {
            host_paths: vec![HostPath::new(repository.path(), "/opt")],
            size_mib: Some(16),
            tracking: Some(TrackingOptions {
                allow_untracked: false,
                ..Default::default()
            }),
            events: Some(events.clone()),
            ..Default::default()
        };

        let report = create(&output, &options).unwrap();
        let phases = events.phases.lock().unwrap().clone();
        assert!(
            phases.contains(&Phase::Importing { done: 0, total: 1 }),
            "{phases:?}"
        );
        assert!(
            phases.contains(&Phase::Importing { done: 1, total: 1 }),
            "{phases:?}"
        );
        assert!(phases.contains(&Phase::Publishing), "{phases:?}");
        let warnings = events.warnings.lock().unwrap().clone();
        assert!(
            warnings
                .iter()
                .any(|warning| matches!(warning, Warning::DirtyAtCreate { .. })),
            "{warnings:?}"
        );
        // The report keeps exactly what the callbacks observed.
        assert_eq!(report.warnings, warnings);
    }

    fn options_for(source: &Path, target: &str, allow_untracked: bool) -> CreateOptions {
        CreateOptions {
            host_paths: vec![HostPath::new(source, target)],
            size_mib: Some(16),
            tracking: Some(TrackingOptions {
                allow_untracked,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn default_options_write_a_journaled_image() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("out.img");
        let report = create(&output, &CreateOptions::default()).unwrap();
        assert_eq!(report.size_mib, 16);
        assert!(report.tracking.is_none());
        assert!(report.retired.is_none());
        assert!(report.warnings.is_empty());
        let (_, state) = ImageReader::open(&output).unwrap();
        assert!(
            state.has_journal,
            "a derived Default must produce the safe, journaled image"
        );
    }

    #[test]
    fn a_tracked_create_reports_the_uuid_and_refs() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        let report = create(&output, &options_for(repository.path(), "/opt", false)).unwrap();

        let fs_uuid_hex = report.fs_uuid_hex();
        let tracking = report.tracking.expect("the create is tracked");
        assert_eq!(tracking.label, "out");
        assert_eq!(tracking.sidecar_path, Sidecar::path_for(&output));
        assert_eq!(tracking.repos.len(), 1);
        let base = &tracking.repos[0];
        assert_eq!(base.refs.base, "refs/ext4kit/out/base");
        assert_eq!(base.refs.head, "refs/ext4kit/out/head");
        assert_eq!(base.refs.chain, "refs/ext4kit/out/");
        assert_eq!(
            repo.rev_parse_optional(&base.refs.base).unwrap(),
            Some(base.base_commit.clone())
        );
        assert_eq!(fs_uuid_hex, Sidecar::load(&output).unwrap().image_uuid);
    }

    /// Makes the base ref an unwritable path: a non-empty directory where
    /// the loose ref file has to go. Git removes an empty directory but
    /// cannot replace one holding an entry, and `for-each-ref` still
    /// succeeds, so the label pre-check passes and the write itself fails.
    fn block_the_base_ref(repo: &Repo) {
        let base = repo.root.join(".git/refs/ext4kit/out/base");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("keep"), "").unwrap();
    }

    #[test]
    fn a_failed_ref_write_removes_the_image_by_default() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        block_the_base_ref(&repo);
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");

        let result = create(&output, &options_for(repository.path(), "/opt", false));
        assert!(result.is_err(), "a failed ref write must fail the create");
        assert!(!output.exists(), "the image just written is removed");
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None
        );
    }

    #[test]
    fn a_failed_ref_write_is_a_warning_when_untracked_is_allowed() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        block_the_base_ref(&repo);
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");

        let report = create(&output, &options_for(repository.path(), "/opt", true))
            .expect("allow_untracked keeps the image");
        assert!(output.exists());
        assert!(report.tracking.is_none());
        assert!(matches!(
            report.warnings.as_slice(),
            [Warning::TrackingUnavailable { image, .. }] if image == &output
        ));
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None
        );
    }

    /// Makes `Sidecar::write` fail after the base refs exist: the atomic
    /// write stages `<sidecar>.tmp` and renames it into place, so a
    /// directory at that staging path fails the write. A directory at the
    /// final sidecar path would fail earlier, in `prepare_tracking`.
    fn block_the_sidecar(output: &Path) {
        let mut blocker = output.as_os_str().to_os_string();
        blocker.push(".ext4kit-tracked.tmp");
        fs::create_dir_all(PathBuf::from(blocker)).unwrap();
    }

    #[test]
    fn a_failed_sidecar_write_removes_the_image_and_its_refs() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        block_the_sidecar(&output);

        let result = create(&output, &options_for(repository.path(), "/opt", false));
        assert!(result.is_err(), "a failed sidecar write fails the create");
        assert!(!output.exists(), "the image just written is removed");
        assert!(!Sidecar::path_for(&output).exists());
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None,
            "the base ref is removed by SHA"
        );
    }

    #[test]
    fn a_failed_sidecar_write_is_a_warning_when_untracked_is_allowed() {
        let Some((repository, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let output_directory = tempfile::tempdir().unwrap();
        let output = output_directory.path().join("out.img");
        block_the_sidecar(&output);

        let report = create(&output, &options_for(repository.path(), "/opt", true))
            .expect("allow_untracked keeps the image");
        assert!(output.exists());
        assert!(!Sidecar::path_for(&output).exists());
        assert!(report.tracking.is_none());
        assert!(matches!(
            report.warnings.as_slice(),
            [Warning::TrackingUnavailable { image, .. }] if image == &output
        ));
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/base").unwrap(),
            None
        );
    }

    #[test]
    fn add_destination_preserves_windows_drive_prefix() {
        let host_path = HostPath::parse(r"C:\\work\\hosts:/etc").unwrap();
        assert_eq!(host_path.source(), Path::new(r"C:\\work\\hosts"));
        assert_eq!(host_path.target(), "/etc");
    }

    #[cfg(windows)]
    #[test]
    fn add_without_destination_preserves_forward_slash_drive_path() {
        let host_path = HostPath::parse("C:/work/hosts").unwrap();
        assert_eq!(host_path.source(), Path::new("C:/work/hosts"));
        assert_eq!(host_path.target(), "/");
    }

    #[test]
    fn extended_windows_drive_path_is_not_a_destination_separator() {
        let host_path = HostPath::parse(r"\\?\C:/work/hosts").unwrap();
        assert_eq!(host_path.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(host_path.target(), "/");
        let host_path = HostPath::parse(r"\\?\C:/work/hosts:/etc").unwrap();
        assert_eq!(host_path.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(host_path.target(), "/etc");
        let host_path = HostPath::parse(r"\\?\C:\work\hosts").unwrap();
        assert_eq!(host_path.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(host_path.target(), "/");
    }

    #[cfg(windows)]
    #[test]
    fn new_normalizes_a_verbatim_source_like_parse() {
        // A `Path` built by an embedder bypasses the CLI string parser; it
        // must reach Win32 in the same form, or opening it fails.
        let built = HostPath::new(r"\\?\C:/work/hosts", "/etc");
        let parsed = HostPath::parse(r"\\?\C:/work/hosts:/etc").unwrap();
        assert_eq!(built.source(), Path::new(r"\\?\C:\work\hosts"));
        assert_eq!(built, parsed);
    }

    #[cfg(not(windows))]
    #[test]
    fn new_leaves_a_verbatim_shaped_source_alone_off_windows() {
        // On Unix a leading `\\?\` is an ordinary file name.
        let built = HostPath::new(r"\\?\C:/work/hosts", "/etc");
        assert_eq!(built.source(), Path::new(r"\\?\C:/work/hosts"));
    }

    #[test]
    fn a_size_below_the_minimum_is_reported_before_the_source_is_inspected() {
        let directory = tempfile::tempdir().unwrap();
        let options = CreateOptions {
            host_paths: vec![HostPath::new(directory.path().join("missing"), "/opt")],
            size_mib: Some(8),
            ..Default::default()
        };
        let output = directory.path().join("out.img");
        let error = create(&output, &options).unwrap_err().to_string();
        assert!(error.contains("at least 16 MiB"), "{error}");
        assert!(!error.contains("cannot inspect"), "{error}");
        assert!(!output.exists());
    }

    #[test]
    fn root_add_source_has_a_specific_error() {
        let error = HostPath::parse("/").unwrap_err();
        assert!(error.to_string().contains("filesystem root"));
    }

    #[test]
    fn directory_target_can_supply_another_destination_path() {
        let base = tempfile::tempdir().unwrap();
        let directory = base.path().join("b");
        fs::create_dir_all(&directory).unwrap();
        let file = base.path().join("c");
        fs::write(&file, "c\n").unwrap();
        let additions = [
            Addition::from_host_path(&HostPath::new(&directory, "/a")).unwrap(),
            Addition::from_host_path(&HostPath::new(&file, "/a/b")).unwrap(),
        ];
        let directories = destination_directories(&additions);
        assert!(directories.contains("/a/b"));
        assert!(reject_target_collisions(&additions, &directories).is_ok());
    }

    #[test]
    fn routes_explicit_transports() {
        assert_eq!(
            BaseImage::parse("docker://example/image").unwrap(),
            BaseImage::Registry("example/image".to_owned())
        );
        assert_eq!(
            BaseImage::parse("docker-daemon:alpine:latest").unwrap(),
            BaseImage::Docker("alpine:latest".to_owned())
        );
        assert_eq!(
            BaseImage::parse("containers-storage:alpine").unwrap(),
            BaseImage::Podman("alpine".to_owned())
        );
        assert_eq!(
            BaseImage::parse("alpine:latest").unwrap(),
            BaseImage::Auto("alpine:latest".to_owned())
        );
        assert!(BaseImage::parse("oci:/tmp/layout").is_err());
        // No transport may carry an empty name, and a registry reference
        // must not repeat its prefix: `RemoteImage::resolve` takes the
        // bare reference, so the second one would become part of it.
        for empty in [
            "",
            "docker://",
            "docker-daemon:",
            "containers-storage:",
            "docker://docker://example/image",
        ] {
            assert!(BaseImage::parse(empty).is_err(), "{empty:?}");
        }
    }

    #[test]
    fn remote_resolution_requires_a_bare_reference() {
        // The enum stores a bare reference; a directly built
        // `BaseImage::Registry` carrying the prefix must fail at the
        // reference parser instead of resolving something else.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(RemoteImage::resolve("docker://example/image"));
        assert!(result.is_err());
    }

    #[test]
    fn local_size_adds_twenty_percent_and_a_512_mib_buffer() {
        assert_eq!(local_image_size_mib(100 * 1024 * 1024).unwrap(), 632);
    }

    #[test]
    fn sizing_combines_from_image_and_host_additions_without_explicit_size() {
        assert_eq!(output_image_size_mib(128, Some(640), true).unwrap(), 768);
    }

    #[test]
    fn sizing_uses_only_the_from_image_when_there_are_no_host_additions() {
        assert_eq!(output_image_size_mib(128, Some(640), false).unwrap(), 640);
    }

    #[test]
    fn sizing_uses_the_host_tree_estimate_without_a_from_image() {
        assert_eq!(output_image_size_mib(128, None, true).unwrap(), 128);
    }
}
