//! The publication gates of a snapshot.
//!
//! Two kinds of evidence sit between the last image read and the
//! compare-and-swap that publishes `head`:
//!
//! * the superblock and journal state, re-read fresh — `needs_recovery`
//!   (called `mounted` by [`ImageState`]) and a non-empty journal. On a
//!   journaled image the kernel clears `needs_recovery` when `fsfreeze`
//!   flushes, and sets it again synchronously on unfreeze before any
//!   writer resumes, so these two bits tell whether the freeze still held
//!   for the whole run;
//! * on journal-less images, the stability fields of every inode the walk
//!   visited. There is no journal to prove the order of writes, so the
//!   walk re-reads `(ctime, mtime, size, links)` and refuses when one
//!   moved.
//!
//! A `--allow-unstable` run still evaluates every gate; it records what
//! fired and publishes anyway. The gates themselves never decide that;
//! they only report.

use crate::ext4::reader::{ImageReader, ImageState};
use crate::tracked::{
    Mapping,
    scan::{MappingScan, Stability},
};
use anyhow::{Result, anyhow};

/// Why a snapshot must not be published.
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

impl std::fmt::Display for Gate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FreezeLost => write!(
                formatter,
                "the image is mounted or the guest freeze was lost (needs_recovery is set); \
                 freeze the guest filesystem and retry, or run e2fsck -f once the VM is stopped"
            ),
            Self::JournalNotEmpty => write!(
                formatter,
                "the journal is not empty; quiesce the guest with fsfreeze (sync is not \
                 enough) or boot the image once so the kernel replays it"
            ),
            Self::BeforePublish => write!(
                formatter,
                "before_publish refused publication (the wrapper's freeze lease is gone)"
            ),
            Self::Unstable => write!(
                formatter,
                "paths changed while they were being read; quiesce the guest and retry"
            ),
        }
    }
}

/// What the gates found: the fired gates and, for [`Gate::Unstable`], the
/// image paths that moved.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GateReport {
    pub gates: Vec<Gate>,
    pub changed_paths: Vec<String>,
}

/// The gates implied by `state`, in the order they are reported.
///
/// `crash_recovery_ok` is the `--replace-mounted` case of a re-create: the
/// user has asserted the VM is dead, so `needs_recovery` set with an empty
/// journal is the crash marker rather than a lost freeze. A non-empty
/// journal still refuses, because only the kernel can replay it.
pub fn state_gates(state: &ImageState, crash_recovery_ok: bool) -> Vec<Gate> {
    if !state.journal_empty {
        return vec![Gate::JournalNotEmpty];
    }
    if state.mounted && !crash_recovery_ok {
        return vec![Gate::FreezeLost];
    }
    Vec::new()
}

/// The stability pass, for journal-less images only.
///
/// On a journaled image every metadata change reaches its home location
/// only after its transaction commits, and by then [`state_gates`] has
/// already seen a non-empty journal; the inode fields cannot move before
/// that check fires. Journal-less images have no such proof, so every
/// inode the walk recorded — entries and mapping roots — is re-read fresh
/// (`read_inode_fresh`, bypassing the reader's inode-block cache) and
/// compared. A path the walk already reported corrupt is skipped: it is
/// carried forward anyway, and re-reading it would add nothing. An inode
/// that was readable during the walk but is not any more aborts the check
/// naming its path: the image is no longer trustworthy enough to publish.
pub fn stability_gates(
    reader: &ImageReader,
    state: &ImageState,
    mappings: &[&Mapping],
    scans: &[MappingScan],
) -> Result<GateReport> {
    let mut report = GateReport::default();
    if state.has_journal {
        return Ok(report);
    }
    for (mapping, scan) in mappings.iter().zip(scans) {
        if let (Some(ino), Some(recorded)) = (scan.root_ino, scan.root_stability)
            && changed(reader, ino, recorded, &mapping.image)?
        {
            report.changed_paths.push(mapping.image.clone());
        }
        for entry in &scan.entries {
            if entry.corrupted.is_some() {
                continue;
            }
            let path = image_path(mapping, &entry.rel_path);
            if changed(reader, entry.ino, entry.stability, &path)? {
                report.changed_paths.push(path);
            }
        }
    }
    if !report.changed_paths.is_empty() {
        report.gates.push(Gate::Unstable);
    }
    Ok(report)
}

/// Whether `ino` no longer matches the fields the walk recorded.
fn changed(reader: &ImageReader, ino: u32, recorded: Stability, path: &str) -> Result<bool> {
    let inode = reader
        .read_inode_fresh(ino)
        .map_err(|error| anyhow!("cannot re-read {path} for the stability check: {error}"))?;
    Ok(Stability::of_inode(&inode) != recorded)
}

/// The image-side path of an entry, for the report.
fn image_path(mapping: &Mapping, rel_path: &str) -> String {
    if rel_path.is_empty() {
        mapping.image.clone()
    } else if mapping.image.ends_with('/') {
        format!("{}{rel_path}", mapping.image)
    } else {
        format!("{}/{}", mapping.image, rel_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::format::EXT4_ROOT_INO;
    use crate::ext4::{Ext4ImageBuilder, PosixMetadata};
    use crate::tracked::{MappingKind, scan};
    use std::path::Path;

    fn state(mounted: bool, journal_empty: bool) -> ImageState {
        ImageState {
            mounted,
            has_journal: true,
            journal_empty,
            errors_flagged: false,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn the_state_gates_follow_the_recover_and_journal_matrix() {
        assert!(state_gates(&state(false, true), false).is_empty());
        assert_eq!(
            state_gates(&state(true, true), false),
            vec![Gate::FreezeLost]
        );
        assert_eq!(
            state_gates(&state(true, false), false),
            vec![Gate::JournalNotEmpty]
        );
        assert_eq!(
            state_gates(&state(false, false), false),
            vec![Gate::JournalNotEmpty]
        );
        // A crash with an empty journal is publishable under
        // --replace-mounted; a non-empty journal never is.
        assert!(state_gates(&state(true, true), true).is_empty());
        assert_eq!(
            state_gates(&state(true, false), true),
            vec![Gate::JournalNotEmpty]
        );
    }

    /// A journal-less image with `files` under `/src`, written to
    /// `directory`.
    fn journal_less_image(directory: &Path, files: &[(&str, &[u8])]) -> std::path::PathBuf {
        let mut builder = Ext4ImageBuilder::new_without_journal(16);
        builder.create_root_dir().unwrap();
        builder.create_lost_and_found().unwrap();
        builder.reserve_inodes();
        let meta = PosixMetadata::default();
        let src = builder.mkdir(EXT4_ROOT_INO, "src", None).unwrap();
        for (name, data) in files {
            builder.add_file(src, name, data, &meta).unwrap();
        }
        let image = directory.join("gate.img");
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();
        image
    }

    fn mapping() -> Mapping {
        Mapping {
            host: "C:/src".to_owned(),
            image: "/src".to_owned(),
            kind: MappingKind::Dir,
            repo: None,
            repo_relative: String::new(),
        }
    }

    #[test]
    fn an_untouched_image_has_no_stability_gate() {
        let directory = tempfile::tempdir().unwrap();
        let image = journal_less_image(directory.path(), &[("a.txt", b"a\n")]);
        let (reader, state) = ImageReader::open(&image).unwrap();
        assert!(!state.has_journal);
        let mapping = mapping();
        let scans = [scan::scan_mapping(&reader, "/src", false)];
        let report = stability_gates(&reader, &state, &[&mapping], &scans).unwrap();
        assert_eq!(report, GateReport::default());
    }

    #[test]
    fn a_file_changed_after_the_walk_is_unstable() {
        let directory = tempfile::tempdir().unwrap();
        let image = journal_less_image(directory.path(), &[("a.txt", b"a\n")]);
        let (reader, _) = ImageReader::open(&image).unwrap();
        let mapping = mapping();
        let scans = [scan::scan_mapping(&reader, "/src", false)];
        let ino = scans[0]
            .entries
            .iter()
            .find(|entry| entry.rel_path == "a.txt")
            .expect("the file was walked")
            .ino;
        drop(reader);

        // Reopen in place and change the length: the inode number, and so
        // the record key, stays the same.
        let mut builder = Ext4ImageBuilder::open(&image).unwrap();
        builder
            .replace_file_contents(ino, &b"changed\n"[..], 8)
            .unwrap();
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();

        let (reader, state) = ImageReader::open(&image).unwrap();
        let report = stability_gates(&reader, &state, &[&mapping], &scans).unwrap();
        assert_eq!(report.gates, vec![Gate::Unstable]);
        assert_eq!(report.changed_paths, vec!["/src/a.txt".to_owned()]);
    }

    #[test]
    fn a_directory_changed_after_the_walk_is_unstable() {
        let directory = tempfile::tempdir().unwrap();
        let image = journal_less_image(directory.path(), &[("a.txt", b"a\n")]);
        let (reader, _) = ImageReader::open(&image).unwrap();
        let mapping = mapping();
        let scans = [scan::scan_mapping(&reader, "/src", false)];
        let root_ino = scans[0].root_ino.expect("the root resolved");
        drop(reader);

        // A subdirectory increments the root's link count.
        let mut builder = Ext4ImageBuilder::open(&image).unwrap();
        builder.mkdir(root_ino, "sub", None).unwrap();
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();

        let (reader, state) = ImageReader::open(&image).unwrap();
        let report = stability_gates(&reader, &state, &[&mapping], &scans).unwrap();
        assert_eq!(report.gates, vec![Gate::Unstable]);
        assert_eq!(report.changed_paths, vec!["/src".to_owned()]);
    }

    #[test]
    fn a_journaled_image_skips_the_stability_pass() {
        let directory = tempfile::tempdir().unwrap();
        let image = journal_less_image(directory.path(), &[("a.txt", b"a\n")]);
        let (reader, mut state) = ImageReader::open(&image).unwrap();
        let mapping = mapping();
        let scans = [scan::scan_mapping(&reader, "/src", false)];
        let ino = scans[0].entries[0].ino;
        drop(reader);

        let mut builder = Ext4ImageBuilder::open(&image).unwrap();
        builder
            .replace_file_contents(ino, &b"changed\n"[..], 8)
            .unwrap();
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();

        // The journal check already covers a journaled image.
        state.has_journal = true;
        let (reader, _) = ImageReader::open(&image).unwrap();
        let report = stability_gates(&reader, &state, &[&mapping], &scans).unwrap();
        assert_eq!(report, GateReport::default());
    }
}
