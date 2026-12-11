//! Read-only inspection a wrapper uses without opening the image or the
//! sidecar itself.
//!
//! [`image_state`] answers the questions a supervisor asks before starting
//! a VM (mounted, journaled, journal empty, errors flagged, warnings).
//! [`tracking_info`] returns the sidecar's tracking facts with the ref
//! names already formatted, so a wrapper can show or store them verbatim.

use crate::error::Error;
use crate::ext4::reader::{ImageReader, ImageState};
use crate::tracked::{
    Mapping,
    refs::{DEFAULT_NAMESPACE, TrackedRefs},
    sidecar::Sidecar,
};
use std::path::{Path, PathBuf};

/// Reports the image's on-disk state without changing it.
pub fn image_state(image: &Path) -> Result<ImageState, Error> {
    Ok(ImageReader::open(image)?.1)
}

/// The tracking facts the sidecar beside `image` records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackingInfo {
    /// The label of the image's ref chain.
    pub label: String,
    /// Whether gitignored paths were part of the baseline.
    pub include_ignored: bool,
    /// The ref prefix shared by every label, without a trailing slash.
    pub ref_namespace: String,
    /// The filesystem UUID the sidecar records, lowercase hex.
    pub image_uuid: String,
    /// The sidecar file this information came from.
    pub sidecar_path: PathBuf,
    /// Every `--add` mapping; untracked ones carry `repo: None`.
    pub mappings: Vec<Mapping>,
    /// One entry per tracked repository, in mapping order.
    pub repos: Vec<TrackingRepo>,
}

/// One tracked repository's baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackingRepo {
    /// The repository root, normalized like the mapping host paths.
    pub root: String,
    /// The full ref names of this image's chain in that repository.
    pub refs: TrackedRefs,
    /// The base commit create wrote.
    pub base_commit: String,
    /// The working tree was dirty at create.
    pub dirty_at_create: bool,
}

/// Reads the tracking sidecar of `image`.
///
/// `Ok(None)` means the image carries no sidecar at all (an image created
/// without tracking, or by an older ext4kit); a malformed or newer sidecar
/// is still an error, because silently treating it as untracked would
/// discard real state.
pub fn tracking_info(image: &Path) -> Result<Option<TrackingInfo>, Error> {
    let sidecar = match Sidecar::load(image) {
        Ok(sidecar) => sidecar,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let refs = TrackedRefs::for_label(&sidecar.label);
    Ok(Some(TrackingInfo {
        label: sidecar.label,
        include_ignored: sidecar.include_ignored,
        ref_namespace: DEFAULT_NAMESPACE.to_owned(),
        image_uuid: sidecar.image_uuid,
        sidecar_path: Sidecar::path_for(image),
        mappings: sidecar.mappings,
        repos: sidecar
            .repos
            .into_iter()
            .map(|record| TrackingRepo {
                root: record.root,
                refs: refs.clone(),
                base_commit: record.base_commit,
                dirty_at_create: record.dirty_at_create,
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::test_support::fresh_builder;
    use crate::tracked::{MappingKind, sidecar::RepoRecord};

    fn image_with_sidecar(directory: &Path, label: &str) -> PathBuf {
        let image = directory.join("out.img");
        let mut builder = fresh_builder().unwrap();
        builder
            .write_to_file(image.to_str().expect("a UTF-8 temp path"))
            .unwrap();
        let (reader, _state) = ImageReader::open(&image).unwrap();
        Sidecar {
            tool: "ext4kit test".to_owned(),
            created_unix: 0,
            image_uuid: crate::tracked::sidecar::uuid_hex(&reader.fs_uuid()),
            label: label.to_owned(),
            include_ignored: true,
            mappings: vec![Mapping {
                host: "C:/src".to_owned(),
                image: "/src".to_owned(),
                kind: MappingKind::Dir,
                repo: Some("C:/src".to_owned()),
                repo_relative: String::new(),
            }],
            repos: vec![RepoRecord {
                root: "C:/src".to_owned(),
                base_commit: "a".repeat(40),
                dirty_at_create: true,
            }],
        }
        .write(&image)
        .unwrap();
        image
    }

    #[test]
    fn image_state_reports_the_superblock_state() {
        let directory = tempfile::tempdir().unwrap();
        let image = image_with_sidecar(directory.path(), "out");
        let state = image_state(&image).unwrap();
        assert!(state.has_journal);
        assert!(state.journal_empty);
        assert!(!state.mounted);
    }

    #[test]
    fn tracking_info_formats_the_refs() {
        let directory = tempfile::tempdir().unwrap();
        let image = image_with_sidecar(directory.path(), "out");
        let info = tracking_info(&image).unwrap().expect("the sidecar exists");
        assert_eq!(info.label, "out");
        assert_eq!(info.ref_namespace, "refs/ext4kit");
        assert_eq!(info.repos[0].refs.chain, "refs/ext4kit/out/");
        assert_eq!(info.repos[0].refs.base, "refs/ext4kit/out/base");
        assert_eq!(info.repos[0].base_commit, "a".repeat(40));
        assert!(info.repos[0].dirty_at_create);
        assert_eq!(info.mappings.len(), 1);
    }

    #[test]
    fn a_missing_sidecar_is_no_tracking() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("plain.img");
        fresh_builder()
            .unwrap()
            .write_to_file(image.to_str().unwrap())
            .unwrap();
        assert_eq!(tracking_info(&image).unwrap(), None);
    }
}
