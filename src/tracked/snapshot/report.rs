//! The machine-readable snapshot report: `<image>.ext4kit-snapshot.json`.
//!
//! The printed summary is for the person watching the run; the JSON is
//! for a wrapper that records what each snapshot published, what it
//! changed and which paths the walk had to exclude, carry forward or warn
//! about. Paths in the JSON are raw repository paths, escaped only by the
//! JSON encoder: the text note's terminal escaping and per-path reasons
//! live in a separate `detail` field. It is written only after the run,
//! from the same outcome the text report renders, so the two can never
//! disagree, and a write failure is the caller's warning rather than a
//! failed snapshot.

use super::{
    Gate, PlannedChanges, RepoChanges, RepoFailure, RepoOutcome, RepoReport, SnapshotOutcome,
};

use crate::tracked::commit::{NoteCategory, NoteSummary};
use crate::tracked::sidecar::Sidecar;
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

/// The report path of `image`.
pub fn path_for(image: &Path) -> PathBuf {
    let mut name = image.as_os_str().to_os_string();
    name.push(".ext4kit-snapshot.json");
    PathBuf::from(name)
}

/// Writes the report for `outcome` atomically: a uniquely named temporary
/// file, flushed and synced, then renamed over the destination, like the
/// sidecar. The temporary name carries the PID and random bits so two
/// concurrent runs cannot truncate each other's payload, and it is removed
/// when the write fails. Only a real run writes the file: a dry run must
/// not touch the image's directory.
pub fn write(image: &Path, sidecar: &Sidecar, outcome: &SnapshotOutcome) -> Result<PathBuf> {
    let path = path_for(image);
    let temp = temp_path(&path)?;
    let written = (|| -> Result<()> {
        let mut file =
            fs::File::create(&temp).with_context(|| anyhow!("cannot create {}", temp.display()))?;
        // Stream the JSON through a buffer instead of materializing the
        // whole document as one more String in memory.
        {
            let mut writer = BufWriter::new(&mut file);
            serde_json::to_writer_pretty(&mut writer, &to_value(image, sidecar, outcome, false))?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written.and_then(|()| {
        fs::rename(&temp, &path).with_context(|| anyhow!("cannot rename {}", temp.display()))
    }) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(path)
}

/// A sibling temporary path unique to this process and call.
fn temp_path(path: &Path) -> Result<PathBuf> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow!("cannot name a temporary report file: {error}"))?;
    let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".tmp.{}-{suffix}", std::process::id()));
    Ok(PathBuf::from(name))
}

/// The report as a JSON value, so a library caller can embed it without
/// writing the file.
pub fn to_value(
    image: &Path,
    sidecar: &Sidecar,
    outcome: &SnapshotOutcome,
    dry_run: bool,
) -> Value {
    json!({
        "version": 1,
        "tool": format!("ext4kit {}", env!("CARGO_PKG_VERSION")),
        "image": image.display().to_string(),
        "label": sidecar.label,
        "image_uuid": sidecar.image_uuid,
        "dry_run": dry_run,
        "elapsed_seconds": outcome.elapsed.as_secs_f64(),
        "gates": gates(&outcome.gates),
        "uuid_mismatch": outcome.uuid_mismatch.as_ref().map(|mismatch| json!({
            "expected": mismatch.expected,
            "found": mismatch.found,
        })),
        "crash_recovered": outcome.crash_recovered,
        "notes": outcome.notes,
        "repos": outcome
            .repos
            .iter()
            .map(|report| repo(report, sidecar))
            .collect::<Vec<_>>(),
    })
}

/// One repository's report, with the sidecar facts a wrapper needs to
/// place the refs and the footer guidance.
fn repo(report: &RepoReport, sidecar: &Sidecar) -> Value {
    let label = &sidecar.label;
    let record = sidecar
        .repos
        .iter()
        .find(|record| record.root == report.root);
    let (outcome, commit, reason, plan) = match &report.outcome {
        RepoOutcome::Published(sha) => ("published", Some(sha.clone()), None, None),
        RepoOutcome::NoChanges => ("no_changes", None, None, None),
        RepoOutcome::Concurrent => ("concurrent", None, None, None),
        RepoOutcome::Failed(reason) => ("failed", None, Some(failure_text(reason)), None),
        RepoOutcome::Planned(changes) => ("planned", None, None, Some(planned(changes))),
    };
    let mut value = json!({
        "root": report.root,
        "outcome": outcome,
        "commit": commit,
        "reason": reason,
        "refs": {
            "base": format!("refs/ext4kit/{label}/base"),
            "head": format!("refs/ext4kit/{label}/head"),
        },
        "unborn": report.unborn,
        "dirty_at_create": record.is_some_and(|record| record.dirty_at_create),
        "notes": report.notes,
        "gates": gates(&report.gates),
        "changed_paths": report.changed_paths,
        "phases": {
            "scan_seconds": report.phases.scan.as_secs_f64(),
            "stream_seconds": report.phases.stream.as_secs_f64(),
            "publish_seconds": report.phases.publish.as_secs_f64(),
        },
        "changes": changes(&report.changes),
        "details": details(&report.details),
    });
    if let Some(plan) = plan {
        value["plan"] = plan;
    }
    value
}

/// The report's reason text for a failed repository: the fact plus the
/// guest-side remedy for every gate the refusal fired.
fn failure_text(failure: &RepoFailure) -> String {
    let mut text = failure.to_string();
    let remedies = failure.remedies();
    if !remedies.is_empty() {
        text.push_str("; ");
        text.push_str(&remedies.join("; "));
    }
    text
}

/// The plan a dry run reported, in walk order.
fn planned(changes: &PlannedChanges) -> Value {
    json!({
        "streamed": changes.streamed.len(),
        "streamed_paths": changes.streamed,
        "over_limit": changes.over_limit.len(),
        "over_limit_paths": changes.over_limit,
        "carried_forward": changes.carried_forward.len(),
        "carried_forward_paths": changes.carried_forward,
        "cleared": changes.cleared,
    })
}

/// The paths a built commit added, modified and deleted.
fn changes(changes: &RepoChanges) -> Value {
    json!({
        "included": changes.added.len() + changes.modified.len(),
        "added": changes.added.len(),
        "modified": changes.modified.len(),
        "deleted": changes.deleted.len(),
        "added_paths": changes.added,
        "modified_paths": changes.modified,
        "deleted_paths": changes.deleted,
    })
}

/// The note categories, the ignored count and the structural notes the
/// commit builder recorded.
fn details(details: &NoteSummary) -> Value {
    json!({
        "ignored": details.ignored,
        "categories": details.categories.iter().map(category).collect::<Vec<_>>(),
        "mapping_roots_replaced": details.replaced_roots,
        "mapping_roots_unreadable": details.unreadable_roots,
        "deleted_submodules": details.deleted_submodules,
    })
}

/// One note category, with up to the stored entries and the true count. A
/// wrapper that needs to know the list was capped compares `count` with
/// the length of `entries`.
///
/// Each entry holds the raw path plus the optional per-path `detail`
/// (the exclusion reason, the entry kind, or the path a case collision
/// collides with), so a caller never has to strip prose out of a path.
fn category(category: &NoteCategory) -> Value {
    json!({
        "kind": category.kind.slug(),
        "note": category.legend,
        "extra": category.extra,
        "count": category.total,
        "entries": category
            .entries
            .iter()
            .map(|entry| json!({
                "path": entry.path,
                "detail": entry.detail,
            }))
            .collect::<Vec<_>>(),
    })
}

/// The fired gates, with a stable slug and the human-readable remedy.
fn gates(gates: &[Gate]) -> Value {
    Value::Array(
        gates
            .iter()
            .map(|gate| {
                json!({
                    "gate": slug(*gate),
                    "message": gate.to_string(),
                    "remedy": gate.remedy(),
                })
            })
            .collect(),
    )
}

/// The stable slug a report names a gate by.
fn slug(gate: Gate) -> &'static str {
    match gate {
        Gate::FreezeLost => "freeze_lost",
        Gate::JournalNotEmpty => "journal_not_empty",
        Gate::BeforePublish => "before_publish",
        Gate::Unstable => "unstable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracked::commit::{NoteEntry, NoteKind};
    use crate::tracked::snapshot::RepoPhases;
    use serde_json::Value;
    use std::time::Duration;

    fn category(kind: NoteKind, legend: &str, paths: &[&str]) -> NoteCategory {
        NoteCategory {
            kind,
            legend: legend.to_owned(),
            extra: None,
            total: paths.len(),
            entries: paths
                .iter()
                .map(|path| NoteEntry {
                    path: (*path).to_owned(),
                    detail: None,
                })
                .collect(),
        }
    }

    #[test]
    fn a_report_names_every_outcome_and_its_details() {
        let details = NoteSummary {
            categories: vec![
                category(
                    NoteKind::Corrupted,
                    "corrupted names are excluded",
                    &["bad\u{fffd}", "worse"],
                ),
                NoteCategory {
                    kind: NoteKind::Incompatible,
                    legend: "names cannot exist on this host and are excluded".to_owned(),
                    extra: None,
                    total: 1,
                    entries: vec![NoteEntry {
                        path: "ctl\u{1b}name".to_owned(),
                        detail: Some("reserved Windows name".to_owned()),
                    }],
                },
            ],
            ignored: 3,
            replaced_roots: vec!["/gone".to_owned()],
            unreadable_roots: Vec::new(),
            deleted_submodules: vec!["vendor/lib".to_owned()],
        };
        let report = RepoReport {
            root: "C:/src".to_owned(),
            outcome: RepoOutcome::Published("a".repeat(40)),
            notes: vec!["a note".to_owned()],
            phases: RepoPhases::default(),
            gates: vec![Gate::Unstable],
            changed_paths: vec!["/src/a.txt".to_owned()],
            changes: RepoChanges {
                added: vec!["a.txt".to_owned()],
                modified: Vec::new(),
                deleted: vec!["old.txt".to_owned()],
            },
            details,
            unborn: false,
        };
        let outcome = SnapshotOutcome {
            repos: vec![report],
            notes: Vec::new(),
            gates: Vec::new(),
            uuid_mismatch: None,
            crash_recovered: false,
            elapsed: Duration::from_millis(1500),
        };
        let sidecar = Sidecar {
            tool: "ext4kit test".to_owned(),
            created_unix: 0,
            image_uuid: "00".to_owned(),
            label: "out".to_owned(),
            include_ignored: false,
            mappings: Vec::new(),
            repos: vec![crate::tracked::sidecar::RepoRecord {
                root: "C:/src".to_owned(),
                base_commit: "b".repeat(40),
                dirty_at_create: true,
            }],
        };
        let value = to_value(Path::new("C:/tmp/out.img"), &sidecar, &outcome, false);
        let repo = &value["repos"][0];
        assert_eq!(repo["outcome"], "published");
        assert_eq!(repo["commit"], "a".repeat(40));
        assert_eq!(repo["unborn"], false);
        assert_eq!(repo["dirty_at_create"], true);
        assert_eq!(repo["gates"][0]["gate"], "unstable");
        assert_eq!(repo["gates"][0]["remedy"], Gate::Unstable.remedy());
        assert_eq!(repo["changes"]["included"], 1);
        assert_eq!(repo["changes"]["deleted"], 1);
        assert_eq!(repo["changes"]["deleted_paths"][0], "old.txt");
        assert_eq!(repo["details"]["ignored"], 3);
        assert_eq!(repo["details"]["categories"][0]["kind"], "corrupted");
        assert_eq!(repo["details"]["categories"][0]["count"], 2);
        // The report carries raw paths (serde_json escapes the control
        // byte as JSON, never as a Rust-style \x1b) and the structured
        // detail beside them.
        assert_eq!(
            repo["details"]["categories"][0]["entries"][0]["path"],
            "bad\u{fffd}"
        );
        assert_eq!(
            repo["details"]["categories"][0]["entries"][1]["detail"],
            Value::Null
        );
        assert_eq!(
            repo["details"]["categories"][1]["entries"][0]["path"],
            "ctl\u{1b}name"
        );
        assert_eq!(
            repo["details"]["categories"][1]["entries"][0]["detail"],
            "reserved Windows name"
        );
        assert_eq!(
            repo["details"]["mapping_roots_replaced"][0],
            Value::String("/gone".to_owned())
        );
        assert_eq!(value["elapsed_seconds"], 1.5);
    }

    #[test]
    fn a_failed_repo_reason_carries_the_gate_remedies() {
        let failure = RepoFailure::Refused {
            gates: vec![Gate::Unstable],
            changed_paths: vec!["/src/a.txt".to_owned()],
        };
        let text = failure_text(&failure);
        assert!(
            text.contains("paths changed while they were being read"),
            "{text}"
        );
        assert!(text.contains(Gate::Unstable.remedy()), "{text}");
        assert!(text.contains("/src/a.txt"), "{text}");
    }

    #[test]
    fn temporary_report_names_are_unique_per_call() {
        let path = Path::new("out.img.ext4kit-snapshot.json");
        let first = temp_path(path).unwrap();
        let second = temp_path(path).unwrap();
        assert_ne!(first, second, "a concurrent run must not share a temp file");
        assert!(
            first
                .to_string_lossy()
                .contains(&std::process::id().to_string())
        );
        assert!(first.to_string_lossy().contains(".tmp."));
    }

    #[test]
    fn a_dry_run_report_carries_the_plan_not_a_change_list() {
        let report = RepoReport {
            root: "C:/src".to_owned(),
            outcome: RepoOutcome::Planned(PlannedChanges {
                streamed: vec!["a.txt".to_owned(), "b.txt".to_owned()],
                over_limit: vec!["huge.bin".to_owned()],
                carried_forward: Vec::new(),
                cleared: vec!["sub".to_owned()],
            }),
            notes: Vec::new(),
            phases: RepoPhases::default(),
            gates: Vec::new(),
            changed_paths: Vec::new(),
            changes: RepoChanges::default(),
            details: NoteSummary::default(),
            unborn: false,
        };
        let outcome = SnapshotOutcome {
            repos: vec![report],
            notes: Vec::new(),
            gates: Vec::new(),
            uuid_mismatch: None,
            crash_recovered: false,
            elapsed: Duration::ZERO,
        };
        let sidecar = Sidecar {
            tool: "ext4kit test".to_owned(),
            created_unix: 0,
            image_uuid: "00".to_owned(),
            label: "out".to_owned(),
            include_ignored: false,
            mappings: Vec::new(),
            repos: Vec::new(),
        };
        let value = to_value(Path::new("out.img"), &sidecar, &outcome, true);
        assert_eq!(value["dry_run"], true);
        let repo = &value["repos"][0];
        assert_eq!(repo["outcome"], "planned");
        assert_eq!(repo["changes"]["included"], 0);
        assert_eq!(repo["plan"]["streamed"], 2);
        assert_eq!(repo["plan"]["over_limit_paths"][0], "huge.bin");
        assert_eq!(repo["plan"]["cleared"][0], "sub");
    }
}
