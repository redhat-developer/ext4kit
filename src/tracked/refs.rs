//! The tracked-ref layout, formatted in one place.
//!
//! Every ref ext4kit writes lives under [`DEFAULT_NAMESPACE`], one *chain*
//! per label:
//!
//! ```text
//! refs/ext4kit/<label>/base
//! refs/ext4kit/<label>/head
//! refs/ext4kit/<label>/pending/<pid>-<random>      (scratch, one run)
//! refs/ext4kit/<label>/previous/<unix-ts>/base|head (retired chain)
//! ```
//!
//! No other module builds these names by hand: [`TrackedRefs`] hands the
//! full names to a wrapper, and the helpers here are what the tracked
//! layer uses internally. Keeping the layout in one module is what lets a
//! later step make the namespace configurable without hunting for string
//! literals.

use crate::host::git::Repo;
use anyhow::Result;

/// The ref prefix shared by every tracked image.
pub const DEFAULT_NAMESPACE: &str = "refs/ext4kit";

/// The two ref names a chain carries and retirement moves.
const CHAIN_NAMES: [&str; 2] = ["base", "head"];

/// The full ref names of one repository's snapshot chain.
///
/// Every report that names a repository carries one, so a wrapper never
/// formats a ref name. The *namespace* is the prefix shared by every
/// label (`refs/ext4kit`); a *chain* is one label's refs under it
/// (`<namespace>/<label>/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedRefs {
    /// The base commit create wrote: `refs/ext4kit/<label>/base`.
    pub base: String,
    /// The tip of the snapshot chain: `refs/ext4kit/<label>/head`.
    pub head: String,
    /// The whole chain, with its trailing slash, for listing or deleting
    /// `previous/` and `pending/` with it: `refs/ext4kit/<label>/`.
    pub chain: String,
}

impl TrackedRefs {
    /// The ref names of `label` under the default namespace.
    pub fn for_label(label: &str) -> Self {
        Self {
            base: base_ref(label),
            head: head_ref(label),
            chain: chain_ref(label),
        }
    }

    /// The namespace of the per-run scratch refs, a full prefix ending in
    /// `/`: `refs/ext4kit/<label>/pending/`.
    pub fn pending_prefix(&self) -> String {
        // `chain` already ends in `/`, so appending cannot double it.
        format!("{}pending/", self.chain)
    }

    /// One retired generation's ref prefix, a full prefix ending in `/`.
    pub fn previous_prefix(&self, timestamp: u64) -> String {
        format!("{}previous/{timestamp}/", self.chain)
    }
}

/// The namespace as a full ref prefix ending in `/`, for listing every
/// chain of every label.
pub(crate) fn namespace_prefix() -> String {
    format!("{DEFAULT_NAMESPACE}/")
}

/// The base ref of `label`.
pub(crate) fn base_ref(label: &str) -> String {
    format!("{DEFAULT_NAMESPACE}/{label}/base")
}

/// The head ref of `label`.
pub(crate) fn head_ref(label: &str) -> String {
    format!("{DEFAULT_NAMESPACE}/{label}/head")
}

/// The chain prefix of `label`, ending in `/`.
pub(crate) fn chain_ref(label: &str) -> String {
    format!("{DEFAULT_NAMESPACE}/{label}/")
}

/// Whether any `base` or `head` ref of `label` exists, compared
/// case-insensitively: the loose-ref backend inherits NTFS and APFS case
/// insensitivity, so `Out` and `out` collide even though labels are
/// lower-cased when written.
pub(crate) fn label_in_use(repo: &Repo, label: &str) -> Result<bool> {
    let wanted = [base_ref(label), head_ref(label)];
    Ok(repo
        .refs_with_prefix(&namespace_prefix())?
        .iter()
        .any(|name| {
            wanted
                .iter()
                .any(|wanted| name.eq_ignore_ascii_case(wanted))
        }))
}

/// Moves `label`'s `base` and `head` refs to
/// `refs/ext4kit/<label>/previous/<timestamp>/` in one transaction and
/// returns the moved `(ref, sha)` pairs. These refs have no reflog
/// (nothing outside heads, remotes and notes does), so the move is the
/// only recovery path for unapplied agent work — two re-creates within
/// one second therefore land in distinct generations: the first free
/// timestamp at or after the given one is used, and the refs are
/// `create`d so a race that slips through fails loudly instead of
/// overwriting a generation.
pub(crate) fn move_to_previous(
    repo: &Repo,
    label: &str,
    timestamp: u64,
) -> Result<Vec<(String, String)>> {
    let refs = TrackedRefs::for_label(label);
    let mut timestamp = timestamp;
    while CHAIN_NAMES.iter().any(|name| {
        repo.rev_parse_optional(&format!("{}{name}", refs.previous_prefix(timestamp)))
            .is_ok_and(|sha| sha.is_some())
    }) {
        timestamp += 1;
    }
    let mut moved = Vec::new();
    let mut commands = String::new();
    for name in CHAIN_NAMES {
        let from = format!("{}{name}", refs.chain);
        let Some(sha) = repo.rev_parse_optional(&from)? else {
            continue;
        };
        let to = format!("{}{name}", refs.previous_prefix(timestamp));
        commands.push_str(&format!("create {to} {sha}\n"));
        commands.push_str(&format!("delete {from}\n"));
        moved.push((to, sha));
    }
    if commands.is_empty() {
        return Ok(moved);
    }
    repo.update_ref_stdin(&commands)?;
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::git::FastImport;
    use crate::host::git::test_support::repo_fixture;

    fn commit(repo: &Repo, reference: &str, parent: &str, name: &str) {
        let mut fast_import = FastImport::spawn(&repo.root).unwrap();
        fast_import
            .begin_commit(reference, Some(parent), name, 1)
            .unwrap();
        fast_import.finish().unwrap();
    }

    #[test]
    fn a_chain_names_base_head_and_its_prefixes() {
        let refs = TrackedRefs::for_label("out");
        assert_eq!(refs.base, "refs/ext4kit/out/base");
        assert_eq!(refs.head, "refs/ext4kit/out/head");
        assert_eq!(refs.chain, "refs/ext4kit/out/");
        assert_eq!(refs.pending_prefix(), "refs/ext4kit/out/pending/");
        assert_eq!(
            refs.previous_prefix(1_700_000_000),
            "refs/ext4kit/out/previous/1700000000/"
        );
    }

    #[test]
    fn labels_are_checked_case_insensitively_and_refs_move_to_previous() {
        let Some((_directory, repo)) = repo_fixture(&[("a.txt", "a\n")]) else {
            return;
        };
        let parent = repo.head_commit().unwrap().unwrap();
        commit(&repo, "refs/ext4kit/out/base", &parent, "base");
        assert!(label_in_use(&repo, "out").unwrap());
        assert!(label_in_use(&repo, "OUT").unwrap());
        assert!(!label_in_use(&repo, "other").unwrap());

        let moved = move_to_previous(&repo, "out", 1_700_000_000).unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].0, "refs/ext4kit/out/previous/1700000000/base");
        assert!(!label_in_use(&repo, "out").unwrap());
        assert_eq!(
            repo.rev_parse_optional("refs/ext4kit/out/previous/1700000000/base")
                .unwrap()
                .as_deref(),
            Some(moved[0].1.as_str())
        );

        // A second generation inside the same second must not overwrite
        // the first: it lands in the next timestamp instead.
        commit(&repo, "refs/ext4kit/out/base", &parent, "again");
        let again = move_to_previous(&repo, "out", 1_700_000_000).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].0, "refs/ext4kit/out/previous/1700000001/base");
        assert!(
            repo.rev_parse_optional("refs/ext4kit/out/previous/1700000000/base")
                .unwrap()
                .is_some(),
            "the first generation survives"
        );
    }
}
