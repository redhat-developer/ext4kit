//! End-to-end tests for folder tracking: the create-time sidecar, checks and
//! base refs, and the `snapshot` verb that appends the image's state to the
//! label's chain. Re-creating a tracked image takes a final snapshot first,
//! moves the old refs to `previous/` and only then truncates the image;
//! `--discard-unsnapshotted` overrides a snapshot that cannot publish.
//!
//! The tests follow the e2fsprogs skip pattern: skipped with a note when
//! git is absent, failing instead under `EXT4KIT_REQUIRE_GIT=1` in CI.

mod common;

use common::{Image, arg, ext4kit};
use ext4kit::ext4::Ext4ImageBuilder;
use ext4kit::ext4::format::{
    BLOCK_SIZE, EXT2_ERROR_FS, EXT4_EXTENTS_FL, EXT4_FEATURE_COMPAT_HAS_JOURNAL,
};
use ext4kit::ext4::reader::ImageReader;
use ext4kit::tracked::{normalize_host_path, snapshot as snapshot_lib};
use serde_json::Value;
use std::{
    fs,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::OnceLock,
};

/// Whether git is available, once per test binary.
fn git_ready() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| {
        let found = Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !found {
            if std::env::var_os("EXT4KIT_REQUIRE_GIT").is_some() {
                panic!("EXT4KIT_REQUIRE_GIT is set but git was not found");
            }
            eprintln!("note: git not found; skipping tracked-folder tests");
        }
        found
    })
}

fn git(repo: &Path, args: &[&str]) -> Output {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo).args(args);
    command.output().expect("git runs")
}

fn git_ok(repo: &Path, args: &[&str]) {
    let output = git(repo, args);
    assert!(
        output.status.success(),
        "git {:?} failed: {}\n{}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let output = git(repo, args);
    assert!(
        output.status.success(),
        "git {:?} failed: {}\n{}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout)
        .expect("git prints UTF-8")
        .trim()
        .to_owned()
}

/// A committed repository in a temp directory, plus room for images
/// beside it.
struct Fixture {
    directory: tempfile::TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn image(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }
}

fn fixture(files: &[(&str, &str)]) -> Fixture {
    let directory = tempfile::tempdir().expect("a fresh temp directory");
    let repo = directory.path().join("repo");
    init_repo_at(&repo, files, "init");
    Fixture { directory, repo }
}

/// A committed repository at `path`, with the same pinned host config as
/// [`fixture`]: second repositories (nested clones, submodule sources)
/// must be byte-deterministic too, not shaped by the host's global git
/// config.
fn init_repo_at(path: &Path, files: &[(&str, &str)], message: &str) {
    fs::create_dir_all(path).expect("the repo directory");
    for (name, content) in files {
        let file = path.join(name);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).expect("the parent directory");
        }
        fs::write(file, content).expect("the fixture file");
    }
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "t@example.com"][..],
        &["config", "user.name", "T"][..],
        &["config", "commit.gpgsign", "false"][..],
        &["config", "core.autocrlf", "false"][..],
    ] {
        git_ok(path, args);
    }
    git_ok(path, &["add", "-A"]);
    git_ok(path, &["commit", "--quiet", "-m", message]);
}

/// Runs `ext4kit create EXTRA... --add REPO:/opt IMAGE`.
fn create_tracked(repo: &Path, extra: &[&str], image: &Path) -> Output {
    let mut args: Vec<String> = vec!["create".to_owned(), "--track".to_owned()];
    args.extend(extra.iter().map(|flag| (*flag).to_owned()));
    args.push("--add".to_owned());
    args.push(format!("{}:/opt", arg(repo)));
    args.push(arg(image));
    ext4kit(&args.iter().map(String::as_str).collect::<Vec<_>>())
}

fn create_ok(repo: &Path, extra: &[&str], image: &Path) {
    let output = create_tracked(repo, extra, image);
    assert!(
        output.status.success(),
        "create failed: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Runs `ext4kit snapshot EXTRA... IMAGE`.
fn snapshot(image: &Path, extra: &[&str]) -> Output {
    let mut args: Vec<String> = vec!["snapshot".to_owned()];
    args.extend(extra.iter().map(|flag| (*flag).to_owned()));
    args.push(arg(image));
    ext4kit(&args.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Runs `ext4kit snapshot EXTRA... IMAGE`, panics on failure and returns
/// its stdout.
fn snapshot_ok(image: &Path, extra: &[&str]) -> String {
    let output = snapshot(image, extra);
    assert!(
        output.status.success(),
        "snapshot {extra:?} failed: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("snapshot prints UTF-8")
}

/// Runs `ext4kit edit IMAGE ARGS` and panics on failure.
fn edit_ok(image: &Path, args: &[&str]) {
    let image_arg = arg(image);
    let mut full = vec!["edit", image_arg.as_str()];
    full.extend_from_slice(args);
    let output = ext4kit(&full);
    assert!(
        output.status.success(),
        "edit {args:?} failed: {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Feeds `diff` to `git -C REPO apply -3` on stdin.
fn apply_diff(repo: &Path, diff: &[u8]) {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["apply", "-3"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git apply runs");
    child.stdin.take().unwrap().write_all(diff).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git apply -3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The refs under the label's `pending/` namespace, which a run must never
/// leave behind.
fn pending_refs(repo: &Path, label: &str) -> Vec<String> {
    git_stdout(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("refs/ext4kit/{label}/pending"),
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

/// The `refs/ext4kit/<label>/head` SHA, or `None` before the first publish.
fn head_sha(repo: &Path, label: &str) -> Option<String> {
    let reference = format!("refs/ext4kit/{label}/head");
    let output = git(repo, &["rev-parse", "--verify", "--quiet", &reference]);
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
}

/// Rewrites the sidecar in place, e.g. to simulate an object a `git gc`
/// took away while the ref did too.
fn rewrite_sidecar(image: &Path, mutate: impl FnOnce(&mut Value)) {
    let mut value = sidecar(image);
    mutate(&mut value);
    let text = serde_json::to_string_pretty(&value).expect("the sidecar serializes");
    fs::write(sidecar_path(image), text).expect("the sidecar is written");
}

/// Runs `ext4kit create --track --add REPO:/opt --add OTHER:/srv IMAGE`.
fn create_tracked_against(repo: &Path, other: &Path, image: &Path) -> Output {
    let first = format!("{}:/opt", arg(repo));
    let second = format!("{}:/srv", arg(other));
    ext4kit(&[
        "create",
        "--track",
        "--add",
        first.as_str(),
        "--add",
        second.as_str(),
        arg(image).as_str(),
    ])
}

/// The sidecar path of `image`.
fn sidecar_path(image: &Path) -> PathBuf {
    let mut name = image.as_os_str().to_os_string();
    name.push(".ext4kit-tracked");
    PathBuf::from(name)
}

/// The parsed sidecar of `image`, which must exist.
fn sidecar(image: &Path) -> Value {
    let text = fs::read_to_string(sidecar_path(image)).expect("the sidecar exists");
    serde_json::from_str(&text).expect("the sidecar is valid JSON")
}

fn sidecar_exists(image: &Path) -> bool {
    sidecar_path(image).exists()
}

/// The snapshot report path of `image`.
fn report_path(image: &Path) -> PathBuf {
    let mut name = image.as_os_str().to_os_string();
    name.push(".ext4kit-snapshot.json");
    PathBuf::from(name)
}

/// The parsed snapshot report of `image`, which must exist.
fn report(image: &Path) -> Value {
    let text = fs::read_to_string(report_path(image)).expect("the report exists");
    serde_json::from_str(&text).expect("the report is valid JSON")
}

/// The tracked subtree of a label's base commit, as `mode path sha` lines.
fn base_entries(repo: &Path, label: &str) -> Vec<String> {
    git_stdout(
        repo,
        &["ls-tree", "-r", &format!("refs/ext4kit/{label}/base")],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

fn base_sha(repo: &Path, label: &str) -> String {
    git_stdout(repo, &["rev-parse", &format!("refs/ext4kit/{label}/base")])
}

fn diff_names(repo: &Path, from: &str, to: &str) -> Vec<String> {
    git_stdout(repo, &["diff", "--name-status", from, to])
        .lines()
        .map(str::to_owned)
        .collect()
}

fn file_hash(path: &Path) -> u64 {
    use std::hash::{DefaultHasher, Hasher};
    let mut hasher = DefaultHasher::new();
    hasher.write(&fs::read(path).expect("the image file"));
    hasher.finish()
}

/// Sets `INCOMPAT_RECOVER` in the primary superblock: the state a journaled
/// image carries while a VM runs, and the crash marker a killed VM leaves
/// behind.
fn mark_mounted(image: &Path) {
    let mut bytes = fs::read(image).unwrap();
    let offset = 1024 + 0x60; // s_feature_incompat
    let incompat = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) | 0x4;
    bytes[offset..offset + 4].copy_from_slice(&incompat.to_le_bytes());
    fs::write(image, bytes).unwrap();
}

/// Points the jbd2 journal's `s_start` at block 1, making the log
/// non-empty: an unreplayed transaction, which only the kernel can replay.
fn mark_journal_nonempty(image: &Path) {
    let (reader, _) = ImageReader::open(image).expect("the image opens");
    let inum = reader.superblock()._s_journal_inum;
    let inode = reader.read_inode_fresh(inum).expect("the journal inode");
    assert_ne!(
        inode.i_flags & EXT4_EXTENTS_FL,
        0,
        "the journal uses extents"
    );
    // The default journal is one contiguous run, so its extent tree is the
    // header plus the extent inline in i_block.
    let depth = u16::from_le_bytes(inode.i_block[6..8].try_into().unwrap());
    assert_eq!(depth, 0, "the journal fits one extent");
    let logical = u32::from_le_bytes(inode.i_block[12..16].try_into().unwrap());
    assert_eq!(logical, 0);
    let start_hi = u16::from_le_bytes(inode.i_block[18..20].try_into().unwrap());
    let start_lo = u32::from_le_bytes(inode.i_block[20..24].try_into().unwrap());
    let block = u64::from(start_lo) | (u64::from(start_hi) << 32);
    drop(reader);

    let mut file = fs::OpenOptions::new().write(true).open(image).unwrap();
    file.seek(SeekFrom::Start(block * BLOCK_SIZE as u64 + 0x1C))
        .unwrap();
    // jbd2 fields are big-endian; 0x1C is s_start.
    file.write_all(&1u32.to_be_bytes()).unwrap();
}

/// The primary superblock starts after the 1 KiB boot block. ext4kit writes
/// no `metadata_csum`, so patching a field directly needs no checksum update.
const SUPERBLOCK: usize = 1024;
/// `s_free_blocks_count_lo` (immediately followed by `s_free_inodes_count`).
const S_FREE_BLOCKS_COUNT_LO: usize = 0x0C;
/// `s_state`.
const S_STATE: usize = 0x3A;
/// `s_feature_compat`.
const S_FEATURE_COMPAT: usize = 0x5C;

/// Sets `EXT2_ERROR_FS` in the primary superblock's state: the flag the
/// kernel leaves after it found an error. The reader warns about it; a
/// snapshot must still publish, because it only reads.
fn mark_errors_flagged(image: &Path) {
    let mut bytes = fs::read(image).unwrap();
    let offset = SUPERBLOCK + S_STATE;
    let state = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap()) | EXT2_ERROR_FS;
    bytes[offset..offset + 2].copy_from_slice(&state.to_le_bytes());
    fs::write(image, bytes).unwrap();
}

/// Clears `HAS_JOURNAL`, so the reader treats the image as journal-less and
/// the stability pass runs. The journal inode stays in place: the reader
/// only consults the feature bit.
fn make_journal_less(image: &Path) {
    let mut bytes = fs::read(image).unwrap();
    let offset = SUPERBLOCK + S_FEATURE_COMPAT;
    let compat = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
        & !EXT4_FEATURE_COMPAT_HAS_JOURNAL;
    bytes[offset..offset + 4].copy_from_slice(&compat.to_le_bytes());
    fs::write(image, bytes).unwrap();
}

/// Makes the superblock's free counters disagree with the bitmaps — the
/// drift e2fsck fixes. A snapshot reads only inodes and directories, so the
/// counters must not block it.
fn drift_free_counters(image: &Path) {
    let mut bytes = fs::read(image).unwrap();
    let offset = SUPERBLOCK + S_FREE_BLOCKS_COUNT_LO;
    bytes[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());
    bytes[offset + 4..offset + 8].copy_from_slice(&0u32.to_le_bytes());
    fs::write(image, bytes).unwrap();
}

/// The library's snapshot switches, with the limits create recorded in the
/// sidecar and no seam set. Tests adjust one field each.
fn snapshot_options() -> snapshot_lib::SnapshotOptions {
    snapshot_lib::SnapshotOptions {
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

/// Rewrites `/opt/repo/a.txt` into `data` through the builder, the way a
/// guest write between the walk and the gate would. The UUID, the directory
/// and every other inode stay as they were.
fn rewrite_image_file(image: &Path, data: &[u8]) {
    let mut builder = Ext4ImageBuilder::open(image).expect("the image opens for writing");
    let directory = builder
        .resolve_directory("/opt/repo")
        .unwrap()
        .expect("the mapping directory exists");
    let ino = builder
        .lookup_dir_entry(directory, "a.txt")
        .unwrap()
        .expect("a.txt exists");
    builder
        .replace_file_contents(ino, data, data.len() as u64)
        .unwrap();
    builder
        .write_to_file(image.to_str().expect("a UTF-8 temp path"))
        .unwrap();
}

#[test]
fn create_records_mappings_and_writes_a_matching_base() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n"), ("sub/b.txt", "b\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);

    let record = sidecar(&image);
    assert_eq!(record["label"], "out");
    assert_eq!(record["include_ignored"], false);
    assert_eq!(record["mappings"][0]["image"], "/opt/repo");
    assert_eq!(record["mappings"][0]["kind"], "dir");
    assert_eq!(record["mappings"][0]["repo"], arg(&fixture.repo));
    assert_eq!(
        record["repos"][0]["base_commit"],
        base_sha(&fixture.repo, "out")
    );
    assert_eq!(record["repos"][0]["dirty_at_create"], false);

    // The mapping covers the repository root, so the base's tree is the
    // imported content of a clean worktree: identical to HEAD.
    let base = base_sha(&fixture.repo, "out");
    assert_eq!(
        diff_names(&fixture.repo, "HEAD", &base),
        Vec::<String>::new()
    );
    let entries = base_entries(&fixture.repo, "out");
    assert_eq!(entries.len(), 2); // a.txt and sub/b.txt (no tree entries)
}

#[test]
fn file_additions_are_tracked_as_single_files() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("docs/notes.txt", "notes\n"), ("other.txt", "x\n")]);
    let image = fixture.image("out.img");
    // The destination is the parent directory, like every --add: the
    // file's basename lands inside it.
    let notes = format!("{}:/etc", arg(&fixture.repo.join("docs/notes.txt")));
    let output = ext4kit(&[
        "create",
        "--track",
        "--add",
        notes.as_str(),
        arg(&image).as_str(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let record = sidecar(&image);
    assert_eq!(record["mappings"][0]["kind"], "file");
    assert_eq!(record["mappings"][0]["image"], "/etc/notes.txt");
    assert_eq!(record["mappings"][0]["repo_relative"], "docs/notes.txt");
    // The file mapping replaces exactly its own path in the base.
    let base = base_sha(&fixture.repo, "out");
    assert_eq!(
        diff_names(&fixture.repo, "HEAD", &base),
        Vec::<String>::new()
    );
}

#[test]
fn the_base_captures_uncommitted_work_and_warns() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    fs::write(fixture.repo.join("a.txt"), "changed\n").unwrap();
    fs::write(fixture.repo.join("new.txt"), "new\n").unwrap();
    let image = fixture.image("out.img");
    let output = create_tracked(&fixture.repo, &[], &image);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("uncommitted changes"), "{stderr}");

    let record = sidecar(&image);
    assert_eq!(record["repos"][0]["dirty_at_create"], true);
    // The dirty tree is the baseline: both changes are in the base.
    let base = base_sha(&fixture.repo, "out");
    let mut changed = diff_names(&fixture.repo, "HEAD", &base);
    changed.sort();
    assert_eq!(
        changed,
        vec!["A\tnew.txt".to_owned(), "M\ta.txt".to_owned()]
    );
}

#[test]
fn overlapping_targets_disable_tracking_but_not_the_create() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("app/keep.txt", "k\n")]);
    let elsewhere = fixture.directory.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("x.txt"), "x\n").unwrap();

    // Image side: /opt/keep.txt's parent /opt and /opt/app nest through
    // the second mapping's target /opt/app/elsewhere.
    let image = fixture.image("nested.img");
    let first = format!("{}:/opt", arg(&fixture.repo.join("app")));
    let second = format!("{}:/opt/app", arg(&elsewhere));
    let output = ext4kit(&[
        "create",
        "--track",
        "--add",
        first.as_str(),
        "--add",
        second.as_str(),
        arg(&image).as_str(),
    ]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("overlapping"));
    // Tracking is disabled, not the create: the image is still written.
    assert!(image.exists());
    assert!(!sidecar_exists(&image));

    // Host side: one repository mapped twice at nested repo paths.
    let image = fixture.image("hostside.img");
    let output = create_tracked_against(&fixture.repo, &fixture.repo.join("app"), &image);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("overlapping"));
    assert!(image.exists());
    assert!(!sidecar_exists(&image));
}

#[test]
fn mappings_outside_repositories_are_reported_not_tracked() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let untracked = fixture.directory.path().join("plain");
    fs::create_dir_all(&untracked).unwrap();
    fs::write(untracked.join("x.txt"), "x\n").unwrap();
    let image = fixture.image("out.img");
    let output = create_tracked(&untracked, &[], &image);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("not inside a git repository"),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!sidecar_exists(&image));
}

#[test]
fn label_collisions_fail_before_anything_is_written() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let first = fixture.image("first.img");
    create_ok(&fixture.repo, &["--label", "out"], &first);
    let first_base = base_sha(&fixture.repo, "out");

    for label in ["out", "OUT"] {
        let second = fixture.image("second.img");
        let output = create_tracked(&fixture.repo, &["--label", label], &second);
        assert!(!output.status.success(), "{label}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("label out is in use"), "{label}: {stderr}");
        // The refusal happens before the output is created.
        assert!(!second.exists());
    }
    // The existing image and its refs are untouched.
    assert_eq!(base_sha(&fixture.repo, "out"), first_base);
    assert!(sidecar_exists(&first));
}

#[test]
fn re_creating_publishes_a_final_snapshot() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let old_base = base_sha(&fixture.repo, "out");

    // The agent's work inside the VM: the image changed after the base and
    // was never snapshotted.
    let host = fixture.directory.path().join("changed.txt");
    fs::write(&host, "changed\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/a.txt"]);

    // A standalone snapshot leaves a report beside the image; the
    // re-create must not leave it describing the destroyed image.
    snapshot_ok(&image, &[]);
    assert!(report_path(&image).exists());

    // Re-creating takes the final snapshot before moving the refs away, so
    // no override is needed.
    let output = create_tracked(&fixture.repo, &[], &image);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("final snapshot:"), "{stdout}");
    assert!(
        stdout.contains("previous snapshots of out kept at"),
        "{stdout}"
    );
    assert_ne!(base_sha(&fixture.repo, "out"), old_base);
    assert!(
        !report_path(&image).exists(),
        "the stale snapshot report is removed with the image"
    );
    // The unsnapshotted changes were not "discarded": they are in git now.
    assert!(
        !stdout.contains("being discarded")
            && !String::from_utf8_lossy(&output.stderr).contains("being discarded"),
        "{output:?}"
    );

    // The final commit survives under previous/ with the agent's bytes, and
    // the chain links it to the base.
    let previous = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    let previous_head = previous
        .lines()
        .find(|reference| reference.ends_with("/head"))
        .unwrap_or_else(|| panic!("no previous head in {previous}"))
        .to_owned();
    let previous_base = previous_head.replace("/head", "/base");
    assert!(previous.lines().any(|reference| reference == previous_base));
    assert_eq!(
        git_stdout(&fixture.repo, &["show", &format!("{previous_head}:a.txt")]),
        "changed"
    );
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", &format!("{previous_head}^")]),
        git_stdout(&fixture.repo, &["rev-parse", &previous_base])
    );

    // A second re-create keeps both generations: the first one held a base
    // and the final head; the unchanged second image adds only a base. The
    // move bumps its timestamp when a run lands in the same second, so the
    // two generations must be distinct even on a fast machine.
    create_ok(&fixture.repo, &[], &image);
    let previous = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    let mut generations: Vec<&str> = previous
        .lines()
        .filter_map(|reference| reference.strip_prefix("refs/ext4kit/out/previous/"))
        .filter_map(|rest| rest.split('/').next())
        .collect();
    generations.sort_unstable();
    generations.dedup();
    assert_eq!(
        generations.len(),
        2,
        "a same-second re-create moves to a fresh generation: {previous}"
    );
    assert_eq!(previous.lines().count(), 3, "{previous}");
}

#[test]
fn mounted_old_images_are_refused_until_replaced() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let old_base = base_sha(&fixture.repo, "out");

    // Simulate the kernel's mount state: INCOMPAT_RECOVER set in the
    // primary superblock (1024 + 0x60), the state a journaled image
    // carries while the VM runs unfrozen. The refusal must leave the
    // image byte-identical from here on.
    mark_mounted(&image);
    let image_hash = file_hash(&image);

    // Discarding alone does not get past the mounted refusal.
    let output = create_tracked(&fixture.repo, &["--discard-unsnapshotted"], &image);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("is mounted or the guest freeze was lost"),
        "{stderr}"
    );
    assert_eq!(file_hash(&image), image_hash);
    assert_eq!(base_sha(&fixture.repo, "out"), old_base);

    // --replace-mounted alone now proceeds: RECOVER with an empty journal
    // is the crash marker of a VM the user asserts is dead, so the final
    // snapshot publishes and the refs retire. The warning says the run
    // publishes without a freeze guarantee.
    let output = create_tracked(&fixture.repo, &["--replace-mounted"], &image);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--replace-mounted: the final snapshot"),
        "{stderr}"
    );
    // The no-freeze publish is recorded, not only warned about.
    assert!(stderr.contains("not cleanly unmounted"), "{stderr}");
    assert_ne!(base_sha(&fixture.repo, "out"), old_base);
    let previous = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    assert_eq!(previous.lines().count(), 1, "{previous}");

    // The image just written is cleanly unmounted, so the same flag on the
    // next re-create must not warn: a warning on every run would train the
    // user to ignore the one that matters.
    let output = create_tracked(&fixture.repo, &["--replace-mounted"], &image);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("--replace-mounted: the final snapshot"),
        "{stderr}"
    );
}

#[test]
fn a_crashed_image_with_a_dirty_journal_is_refused_until_discarded() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let old_base = base_sha(&fixture.repo, "out");

    // A crash left a transaction only the kernel can replay.
    mark_mounted(&image);
    mark_journal_nonempty(&image);
    let image_hash = file_hash(&image);

    // --replace-mounted says the VM is dead, but cannot make the journal
    // empty: the final snapshot refuses and nothing is retired.
    let output = create_tracked(&fixture.repo, &["--replace-mounted"], &image);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--discard-unsnapshotted"), "{stderr}");
    assert!(stderr.contains("journal is not empty"), "{stderr}");
    // The gate's own remedy travels inside the wrapper's message.
    assert!(stderr.contains("boot the image once"), "{stderr}");
    // create has no --allow-unstable: advice that names it would send the
    // user to a parse error.
    assert!(!stderr.contains("--allow-unstable"), "{stderr}");
    assert_eq!(file_hash(&image), image_hash);
    assert_eq!(base_sha(&fixture.repo, "out"), old_base);
    assert!(sidecar_exists(&image));
    let moved = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    assert_eq!(moved, "", "nothing may move on a refusal");

    // Both overrides together discard the unreplayable journal and
    // re-create.
    let output = create_tracked(
        &fixture.repo,
        &["--replace-mounted", "--discard-unsnapshotted"],
        &image,
    );
    assert!(output.status.success(), "{output:?}");
    assert_ne!(base_sha(&fixture.repo, "out"), old_base);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("being discarded"), "{stderr}");
    // The warning names the run-level refusal and never leaks a flag
    // create does not accept.
    assert!(
        stderr.contains("could not take a final snapshot"),
        "{stderr}"
    );
    assert!(!stderr.contains("--allow-unstable"), "{stderr}");
}

#[test]
fn artifact_directories_are_advised_but_baselined() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    fs::create_dir_all(fixture.repo.join("node_modules/pkg")).unwrap();
    fs::write(fixture.repo.join("node_modules/pkg/index.js"), "x\n").unwrap();
    let image = fixture.image("out.img");
    let output = create_tracked(&fixture.repo, &[], &image);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("node_modules/ is neither ignored nor tracked"),
        "{stderr}"
    );
    // Display only: the directory is imported and baselined like any
    // other content, because the repo's declared policy is the only one.
    let entries = base_entries(&fixture.repo, "out");
    assert!(
        entries
            .iter()
            .any(|entry| entry.ends_with("node_modules/pkg/index.js"))
    );
}

#[test]
fn a_foreign_ref_with_the_same_label_survives_a_re_create() {
    if !git_ready() {
        return;
    }
    // repoA is tracked by first.img under label "shared"; repoB holds a
    // "shared" base belonging to a different image. Re-creating first.img
    // while also tracking repoB must collide on the foreign ref — the
    // old-sidecar exemption covers only the repositories that sidecar
    // lists — and must leave every ref exactly where it was.
    let a = fixture(&[("a.txt", "a\n")]);
    let b = fixture(&[("b.txt", "b\n")]);
    let first = a.image("first.img");
    create_ok(&a.repo, &["--label", "shared"], &first);
    let other = b.image("other.img");
    create_ok(&b.repo, &["--label", "shared"], &other);
    let foreign_base = base_sha(&b.repo, "shared");
    let owned_base = base_sha(&a.repo, "shared");

    let first_add = format!("{}:/opt", arg(&a.repo));
    let second_add = format!("{}:/other", arg(&b.repo));
    let output = ext4kit(&[
        "create",
        "--track",
        "--label",
        "shared",
        "--discard-unsnapshotted",
        "--add",
        first_add.as_str(),
        "--add",
        second_add.as_str(),
        arg(&first).as_str(),
    ]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("label shared is in use"), "{stderr}");
    // Both refs are untouched: the refusal runs before anything moves.
    assert_eq!(base_sha(&b.repo, "shared"), foreign_base);
    assert_eq!(base_sha(&a.repo, "shared"), owned_base);
    let moved = git_stdout(
        &a.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/shared/previous",
        ],
    );
    assert_eq!(moved, "", "nothing may move before the refusal");
    assert!(sidecar_exists(&first));
}

/// Runs `ext4kit` with an empty `PATH`, so no git can be found: the
/// old-image gates must hold even in a git-less environment.
fn ext4kit_without_git(args: &[String]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ext4kit"))
        .args(args.iter().map(String::as_str))
        .env("PATH", "")
        .output()
        .expect("ext4kit runs without a PATH")
}

#[test]
fn a_missing_git_still_gates_the_old_image() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let old_base = base_sha(&fixture.repo, "out");

    // The kernel's mount state: INCOMPAT_RECOVER set in the primary
    // superblock. Without git on PATH the mounted refusal must still
    // fire, not be skipped on the way to truncating the image.
    mark_mounted(&image);
    let image_hash = file_hash(&image);

    let add = format!("{}:/opt", arg(&fixture.repo));
    let args: Vec<String> = vec![
        "create".to_owned(),
        "--track".to_owned(),
        "--discard-unsnapshotted".to_owned(),
        "--add".to_owned(),
        add,
        arg(&image),
    ];
    let output = ext4kit_without_git(&args);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The refusal fires before the missing-git warning is even printed:
    // the image gates do not depend on git being present.
    assert!(
        stderr.contains("is mounted or the guest freeze was lost"),
        "{stderr}"
    );
    assert_eq!(file_hash(&image), image_hash);
    assert_eq!(base_sha(&fixture.repo, "out"), old_base);
}

#[test]
fn retiring_without_git_leaves_the_refs_in_place() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let old_base = base_sha(&fixture.repo, "out");
    let image_hash = file_hash(&image);

    let add = format!("{}:/opt", arg(&fixture.repo));
    // A clean image still cannot take its final snapshot without git, so
    // the re-create refuses before truncating and changes nothing.
    let refused: Vec<String> = vec![
        "create".to_owned(),
        "--track".to_owned(),
        "--add".to_owned(),
        add.clone(),
        arg(&image),
    ];
    let output = ext4kit_without_git(&refused);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("a final snapshot cannot be taken"),
        "{stderr}"
    );
    assert!(
        stderr.contains("--discard-unsnapshotted"),
        "the escape is named: {stderr}"
    );
    assert_eq!(file_hash(&image), image_hash);
    assert!(sidecar_exists(&image));
    assert_eq!(base_sha(&fixture.repo, "out"), old_base);

    // --discard-unsnapshotted retires without a snapshot: the old refs
    // stay where they are, since no git can move them, and the new image
    // is untracked.
    let args: Vec<String> = vec![
        "create".to_owned(),
        "--track".to_owned(),
        "--discard-unsnapshotted".to_owned(),
        "--add".to_owned(),
        add,
        arg(&image),
    ];
    let output = ext4kit_without_git(&args);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the previous tracking refs"),
        "the leftover refs get a warning: {stderr}"
    );
    // The old sidecar is gone (it would describe a destroyed image), the
    // refs survive where they are, and the new image is untracked.
    assert!(!sidecar_exists(&image));
    assert_eq!(base_sha(&fixture.repo, "out"), old_base);
    let moved = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    assert_eq!(moved, "");
}

#[test]
fn a_from_failure_leaves_the_old_image_tracked() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let old_base = base_sha(&fixture.repo, "out");
    let image_hash = file_hash(&image);

    // The registry reference fails to parse after every tracking check
    // has passed but before anything retires the old state.
    let add = format!("{}:/opt", arg(&fixture.repo));
    let output = ext4kit(&[
        "create",
        "--track",
        "--discard-unsnapshotted",
        "--add",
        add.as_str(),
        "--from",
        "docker://!!!",
        arg(&image).as_str(),
    ]);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("invalid OCI image reference"),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Retirement never ran: the old image itself is untouched, still
    // tracked, and its refs have not moved.
    assert_eq!(file_hash(&image), image_hash);
    assert!(sidecar_exists(&image));
    assert_eq!(base_sha(&fixture.repo, "out"), old_base);
    let moved = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    assert_eq!(moved, "");
}

#[test]
fn re_creating_without_track_still_snapshots_and_retires() {
    if !git_ready() {
        return;
    }
    // The final snapshot and the retirement do not need --track: the old
    // image's work is appended to the chain, the refs retire, and the new
    // image stays untracked.
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let old_base = base_sha(&fixture.repo, "out");
    let host = fixture.directory.path().join("changed.txt");
    fs::write(&host, "changed\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/a.txt"]);

    let add = format!("{}:/opt", arg(&fixture.repo));
    let output = ext4kit(&["create", "--add", add.as_str(), arg(&image).as_str()]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("final snapshot:"),
        "{output:?}"
    );
    let previous = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    assert_eq!(
        previous.lines().count(),
        2,
        "the final base and head retired together"
    );
    let previous_base = previous
        .lines()
        .find(|reference| reference.ends_with("/base"))
        .expect("the old base was moved");
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", previous_base]),
        old_base
    );
    assert!(!sidecar_exists(&image), "the new image is untracked");
    assert_eq!(base_sha_optional(&fixture.repo, "out"), None);
}

/// `git rev-parse` of a ref, or `None` when it does not exist.
fn base_sha_optional(repo: &Path, label: &str) -> Option<String> {
    let output = git(repo, &["rev-parse", &format!("refs/ext4kit/{label}/base")]);
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
}

#[test]
fn a_foreign_sidecar_is_reported_and_owns_nothing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let first = fixture.image("first.img");
    create_ok(&fixture.repo, &["--label", "out"], &first);
    let owned_base = base_sha(&fixture.repo, "out");

    // An untracked second image, so no label of its own exists anywhere.
    let plain = fixture.directory.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("x.txt"), "x\n").unwrap();
    let second = fixture.image("second.img");
    let add = format!("{}:/opt", arg(&plain));
    ext4kit(&["create", "--add", add.as_str(), arg(&second).as_str()])
        .status
        .success()
        .then_some(())
        .expect("create succeeds");
    assert!(!sidecar_exists(&second));

    // The first image's sidecar lands at the second image's sidecar path:
    // a wrapper mix-up. Re-creating under the foreign label collides — a
    // foreign sidecar exempts nothing — and refuses before writing.
    fs::copy(sidecar_path(&first), sidecar_path(&second)).unwrap();
    let output = create_tracked(&fixture.repo, &["--label", "out"], &second);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("label out is in use"), "{stderr}");
    assert!(stderr.contains("its refs are left alone"), "{stderr}");
    assert_eq!(base_sha(&fixture.repo, "out"), owned_base);
    assert!(sidecar_exists(&second));

    // Under its own label the re-create needs no --discard-unsnapshotted
    // (the foreign sidecar's work is not this image's), removes the stale
    // sidecar without touching the first image's refs, and tracks afresh.
    let output = create_tracked(&fixture.repo, &[], &second);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("its refs are left alone"), "{stderr}");
    assert_eq!(base_sha(&fixture.repo, "out"), owned_base);
    let moved = git_stdout(
        &fixture.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/ext4kit/out/previous",
        ],
    );
    assert_eq!(moved, "", "a foreign sidecar's refs never move");
    assert_eq!(sidecar(&second)["label"], "second");
    assert!(!base_sha(&fixture.repo, "second").is_empty());
}

#[test]
fn ignored_files_follow_the_label_policy() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n"), (".gitignore", "ignored.log\n")]);
    fs::write(fixture.repo.join("ignored.log"), "secret\n").unwrap();

    let image = fixture.image("plain.img");
    create_ok(&fixture.repo, &[], &image);
    assert!(
        !base_entries(&fixture.repo, "plain")
            .iter()
            .any(|entry| entry.ends_with("ignored.log")),
        "ignored files are excluded from the base"
    );
    assert_eq!(sidecar(&image)["include_ignored"], false);

    let image = fixture.image("included.img");
    create_ok(&fixture.repo, &["--include-ignored"], &image);
    assert_eq!(sidecar(&image)["label"], "included");
    assert_eq!(sidecar(&image)["include_ignored"], true);
    assert!(
        base_entries(&fixture.repo, "included")
            .iter()
            .any(|entry| entry.ends_with("ignored.log")),
        "--include-ignored puts ignored paths in the base"
    );
}

#[test]
fn force_added_files_under_ignored_directories_survive() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n"), (".gitignore", "build/\n")]);
    fs::create_dir_all(fixture.repo.join("build")).unwrap();
    fs::write(fixture.repo.join("build/keep.txt"), "keep\n").unwrap();
    git_ok(&fixture.repo, &["add", "-f", "build/keep.txt"]);
    git_ok(&fixture.repo, &["commit", "--quiet", "-m", "force add"]);
    fs::write(fixture.repo.join("build/other.txt"), "other\n").unwrap();

    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let entries = base_entries(&fixture.repo, "out");
    // The tracked descendant keeps the ignored directory from being
    // pruned; the untracked file under it stays excluded.
    assert!(
        entries
            .iter()
            .any(|entry| entry.ends_with("build/keep.txt"))
    );
    assert!(
        !entries
            .iter()
            .any(|entry| entry.ends_with("build/other.txt"))
    );
    let base = base_sha(&fixture.repo, "out");
    assert_eq!(
        diff_names(&fixture.repo, "HEAD", &base),
        Vec::<String>::new()
    );
}

#[test]
fn nested_repositories_are_boundaries_in_the_base() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    // Nested clones, not submodules of the outer repository.
    init_repo_at(
        &fixture.repo.join("vendor/lib"),
        &[("secret.txt", "s\n")],
        "nested",
    );
    init_repo_at(
        &fixture.repo.join("vendor/other"),
        &[("note.txt", "n\n")],
        "other",
    );

    let image = fixture.image("out.img");
    let output = create_tracked(&fixture.repo, &[], &image);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Both boundaries collapse into one note naming the class and every
    // path, not one line per repository.
    let notes: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("nested repositories are skipped"))
        .collect();
    assert_eq!(notes.len(), 1, "{stderr}");
    for path in ["vendor/lib", "vendor/other"] {
        assert!(notes[0].contains(path), "{path}: {stderr}");
    }
    let entries = base_entries(&fixture.repo, "out");
    assert!(
        !entries.iter().any(|entry| entry.contains("vendor/")),
        "nested repository files must not enter the outer commit: {entries:?}"
    );
}

#[test]
fn submodule_pointers_survive_a_root_mapping() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    // A real submodule, added from a sibling repository.
    let sub_repo = fixture.directory.path().join("lib");
    init_repo_at(&sub_repo, &[("lib.txt", "l\n")], "lib");
    git_ok(
        &fixture.repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "../lib",
            "lib",
        ],
    );
    git_ok(&fixture.repo, &["commit", "--quiet", "-m", "submodule"]);
    let expected_gitlink = git_stdout(&fixture.repo, &["rev-parse", "HEAD:lib"]);

    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    // The root mapping uses deleteall, which clears gitlinks: the
    // pointer must be re-emitted unchanged.
    let entries = base_entries(&fixture.repo, "out");
    let gitlink = entries
        .iter()
        .find(|entry| entry.ends_with("\tlib"))
        .expect("the submodule entry");
    // `160000 commit <sha>\tlib`: the pointer is unchanged.
    assert!(gitlink.starts_with("160000"), "{gitlink}");
    let sha = gitlink.split_whitespace().nth(2).unwrap();
    assert_eq!(sha, expected_gitlink, "{gitlink}");
    assert!(entries.iter().any(|entry| entry.ends_with(".gitmodules")));
    // Nothing from inside the submodule leaked.
    assert!(!entries.iter().any(|entry| entry.ends_with("lib/lib.txt")));
}

#[test]
fn failing_clean_filters_carry_forward_instead_of_aborting() {
    if !git_ready() {
        return;
    }
    // A filter attribute whose clean command is missing or crashes must
    // not cost the run its tracking: the paths are carried forward and
    // the failure is one grouped note, like a missing git-lfs.
    let fixture = fixture(&[
        (".gitattributes", "*.dat filter=upper\n"),
        ("keep.txt", "keep\n"),
        ("data.dat", "clean me\n"),
        ("more.dat", "and me\n"),
        ("sub/deep.dat", "me too\n"),
    ]);
    git_ok(&fixture.repo, &["config", "filter.upper.clean", "false"]);
    git_ok(&fixture.repo, &["config", "filter.upper.required", "true"]);

    let image = fixture.image("out.img");
    let output = create_tracked(&fixture.repo, &[], &image);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Every git error names its path, so grouping must key on the driver:
    // three failures are one line, not three.
    let notes: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("failed their clean filter"))
        .collect();
    assert_eq!(notes.len(), 1, "{stderr}");
    assert!(
        notes[0].contains("3 paths failed their clean filter (filter=upper)"),
        "{stderr}"
    );
    for path in ["data.dat", "more.dat", "sub/deep.dat"] {
        assert!(notes[0].contains(path), "{path}: {stderr}");
    }
    // The base keeps the parent's data.dat (carried forward) and every
    // other path: identical to HEAD.
    let base = base_sha(&fixture.repo, "out");
    assert_eq!(
        diff_names(&fixture.repo, "HEAD", &base),
        Vec::<String>::new()
    );
}

#[test]
fn awkward_image_names_derive_a_label_instead_of_failing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);

    // A space in the image name is transformed, not rejected: the user
    // asked for an image, not a label.
    let image = fixture.image("My Repo.img");
    create_ok(&fixture.repo, &[], &image);
    assert_eq!(sidecar(&image)["label"], "my-repo");
    // The derived label's base ref resolves; rev-parse fails the test
    // here if it does not.
    base_sha(&fixture.repo, "my-repo");

    let image = fixture.image(".hidden.img");
    create_ok(&fixture.repo, &[], &image);
    assert_eq!(sidecar(&image)["label"], "hidden");

    // A device name with an extension derives a usable label: the dash
    // breaks the reserved part before the first dot.
    let image = fixture.image("con.tar.img");
    create_ok(&fixture.repo, &[], &image);
    assert_eq!(sidecar(&image)["label"], "con-.tar");
    base_sha(&fixture.repo, "con-.tar");

    // An explicitly chosen label is still validated, reserved device
    // names included.
    let output = create_tracked(&fixture.repo, &["--label", "con"], &fixture.image("x.img"));
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("not usable as a git ref component"),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn dash_leading_subtrees_still_report_dirty_state() {
    if !git_ready() {
        return;
    }
    // A repo-relative path starting with a dash: the dirty check must
    // treat it as a path, not an option, or the whole create fails.
    let fixture = fixture(&[("-dist/a.txt", "a\n")]);
    fs::write(fixture.repo.join("-dist/a.txt"), "changed\n").unwrap();
    let image = fixture.image("out.img");
    let add = format!("{}:/opt/d", arg(&fixture.repo.join("-dist")));
    let output = ext4kit(&[
        "create",
        "--track",
        "--add",
        add.as_str(),
        arg(&image).as_str(),
    ]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("uncommitted changes"), "{stderr}");
    assert_eq!(sidecar(&image)["repos"][0]["dirty_at_create"], true);
}

#[test]
fn tracking_is_opt_in() {
    if !git_ready() {
        return;
    }
    // A repo-sourced create without --track writes an image and nothing
    // else: no sidecar, no refs.
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    let add = format!("{}:/opt", arg(&fixture.repo));
    let output = ext4kit(&["create", "--add", add.as_str(), arg(&image).as_str()]);
    assert!(output.status.success(), "{output:?}");
    assert!(!sidecar_exists(&image));
    let refs = git_stdout(&fixture.repo, &["for-each-ref", "refs/ext4kit/"]);
    assert_eq!(refs, "");

    // --label and --include-ignored are tracking switches: without
    // --track they are usage errors.
    for flags in [&["--label", "x"][..], &["--include-ignored"][..]] {
        let mut args: Vec<String> = vec!["create".to_owned()];
        args.extend(flags.iter().map(|flag| (*flag).to_owned()));
        args.push("--add".to_owned());
        args.push(add.clone());
        args.push(arg(&image));
        let output = ext4kit(&args.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(!output.status.success(), "{flags:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--track"), "{flags:?}: {stderr}");
    }
}

#[test]
fn images_without_tracked_content_get_no_sidecar() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    let plain = fixture.directory.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("x.txt"), "x\n").unwrap();
    let add = format!("{}:/opt", arg(&plain));
    let output = ext4kit(&[
        "create",
        "--track",
        "--add",
        add.as_str(),
        arg(&image).as_str(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!sidecar_exists(&image));
}

/// Writes `content` as a blob in `repo` and returns its SHA.
fn hash_blob(repo: &Path, content: &[u8]) -> String {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("hash-object runs");
    child.stdin.take().unwrap().write_all(content).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Stages `raw` (any bytes) in `repo`'s index with `mode` and `sha`. Raw
/// bytes cannot cross a Windows command line, so the record goes through
/// `update-index --index-info` on stdin.
fn index_raw_path(repo: &Path, mode: &str, sha: &str, raw: &[u8]) {
    let mut record = format!("{mode} {sha}\t").into_bytes();
    record.extend_from_slice(raw);
    record.push(0);
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["update-index", "-z", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("update-index runs");
    child.stdin.take().unwrap().write_all(&record).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn host_incompatible_head_paths_are_kept_in_the_base() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    // A name with a non-UTF-8 byte is incompatible with every host
    // filesystem, so the file can exist only in git. The base's delete of
    // the unmapped path must not drop it silently.
    let blob = hash_blob(&fixture.repo, b"weird content\n");
    let weird: &[u8] = b"bad\xffname.txt";
    index_raw_path(&fixture.repo, "100644", &blob, weird);
    git_ok(&fixture.repo, &["commit", "--quiet", "-m", "weird"]);

    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    // The base keeps the path with its blob unchanged: identical to HEAD.
    let base = base_sha(&fixture.repo, "out");
    assert_eq!(
        diff_names(&fixture.repo, "HEAD", &base),
        Vec::<String>::new()
    );
    // The raw bytes are in the base tree, not a lossy U+FFFD name.
    let listed = git(&fixture.repo, &["ls-tree", "-r", "-z", &base]);
    assert!(
        listed
            .stdout
            .windows(weird.len())
            .any(|window| window == weird),
        "the raw path must survive: {:?}",
        listed.stdout
    );
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains(&blob),
        "the blob must be unchanged: {:?}",
        listed.stdout
    );
}

#[test]
fn host_incompatible_head_directories_are_kept_in_the_base() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    // The incompatible component is a directory: the probe that asks git
    // whether it can re-create the path must not reject it just because
    // an index never holds tree entries.
    let blob = hash_blob(&fixture.repo, b"inside\n");
    index_raw_path(&fixture.repo, "100644", &blob, b"bad\xffdir/one.txt");
    index_raw_path(&fixture.repo, "100644", &blob, b"bad\xffdir/sub/two.txt");
    git_ok(&fixture.repo, &["commit", "--quiet", "-m", "weird dir"]);

    let image = fixture.image("out.img");
    let output = create_tracked(&fixture.repo, &[], &image);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // A rejection note names the path it rejects, whatever its wording:
    // asserting the directory's (lossy) name appears nowhere checks the
    // contract without coupling the test to the note's phrasing.
    let dir = String::from_utf8_lossy(b"bad\xffdir");
    assert!(
        !printed.contains(dir.as_ref()),
        "the directory must not be reported as deleted: {printed}"
    );
    let base = base_sha(&fixture.repo, "out");
    assert_eq!(
        diff_names(&fixture.repo, "HEAD", &base),
        Vec::<String>::new()
    );
    let listed = git(
        &fixture.repo,
        &["ls-tree", "-r", "-z", "--name-only", &base],
    );
    for raw in [&b"bad\xffdir/one.txt"[..], b"bad\xffdir/sub/two.txt"] {
        assert!(
            listed.stdout.split(|&b| b == 0).any(|path| path == raw),
            "{raw:?} must survive: {:?}",
            listed.stdout
        );
    }
}

#[test]
fn host_incompatible_gitlinks_keep_their_raw_name() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    // A gitlink's target commit need not exist in the outer repository.
    let pointer = "1111111111111111111111111111111111111111";
    let raw: &[u8] = b"bad\xffsub";
    index_raw_path(&fixture.repo, "160000", pointer, raw);
    git_ok(
        &fixture.repo,
        &["commit", "--quiet", "-m", "weird submodule"],
    );

    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let base = base_sha(&fixture.repo, "out");
    assert_eq!(
        diff_names(&fixture.repo, "HEAD", &base),
        Vec::<String>::new()
    );
    let listed = git(&fixture.repo, &["ls-tree", "-r", "-z", &base]);
    let expected = [format!("160000 commit {pointer}\t").as_bytes(), raw].concat();
    assert!(
        listed
            .stdout
            .split(|&b| b == 0)
            .any(|line| line == expected),
        "the gitlink must keep its raw name: {:?}",
        listed.stdout
    );
}

#[test]
fn created_tracked_images_still_pass_e2fsck() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n"), ("sub/b.bin", "b\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    // The tracking steps must not change what e2fsck sees.
    Image::check(&image);
}

#[test]
fn snapshot_appends_an_edit_and_prints_runnable_commands() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let base = base_sha(&fixture.repo, "out");
    let initial_head = git_stdout(&fixture.repo, &["rev-parse", "HEAD"]);

    // The agent added a file inside the VM: the image changed, the host
    // checkout did not. One blob is binary, so the piped apply route has to
    // carry the binary patch data too, not only the text hunks.
    let host = fixture.directory.path().join("b.txt");
    fs::write(&host, "b\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/b.txt"]);
    let binary: &[u8] = &[0, 1, 2, 0xff, b'\n'];
    let binary_host = fixture.directory.path().join("bin.dat");
    fs::write(&binary_host, binary).unwrap();
    edit_ok(&image, &["write", &arg(&binary_host), "/opt/repo/bin.dat"]);

    let stdout = snapshot_ok(&image, &[]);
    let head = git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]);
    assert!(stdout.contains(&format!("published {head} in")), "{stdout}");

    // The first snapshot parents on the create-time base and holds the edit.
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", &format!("{head}^")]),
        base
    );
    assert_eq!(
        diff_names(&fixture.repo, &base, &head),
        vec!["A\tb.txt".to_owned(), "A\tbin.dat".to_owned()]
    );
    assert_eq!(
        git_stdout(&fixture.repo, &["show", &format!("{head}:b.txt")]),
        "b"
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());

    // The footer names this repository, the refs and this commit.
    let root = sidecar(&image)["repos"][0]["root"]
        .as_str()
        .expect("the sidecar records a root")
        .to_owned();
    for expected in [
        format!("git -C \"{root}\" show --stat {head}"),
        format!("git -C \"{root}\" diff refs/ext4kit/out/base refs/ext4kit/out/head"),
        format!("git -C \"{root}\" cherry-pick {head}"),
        format!("git -C \"{root}\" diff --binary {head}~1 {head} | git -C \"{root}\" apply -3"),
    ] {
        assert!(
            stdout.contains(&expected),
            "missing {expected:?} in:\n{stdout}"
        );
    }

    // Every printed command runs: the review commands are read-only, the
    // cherry-pick applies the snapshot onto the clean HEAD (whose tree is
    // the base) and the piped diff applies the same change without a commit.
    git_ok(&fixture.repo, &["show", "--stat", &head]);
    git_ok(
        &fixture.repo,
        &["diff", "refs/ext4kit/out/base", "refs/ext4kit/out/head"],
    );
    git_ok(&fixture.repo, &["cherry-pick", &head]);
    git_ok(&fixture.repo, &["reset", "--hard", "HEAD~1"]);
    let diff = git(
        &fixture.repo,
        &["diff", "--binary", &format!("{head}~1"), &head],
    );
    assert!(diff.status.success());
    apply_diff(&fixture.repo, &diff.stdout);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("b.txt")).unwrap(),
        "b\n"
    );
    assert_eq!(
        fs::read(fixture.repo.join("bin.dat")).unwrap(),
        binary,
        "the binary blob survives the piped apply route"
    );
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", "HEAD"]),
        initial_head,
        "applying the diff moves no ref"
    );
}

#[test]
fn a_subdirectory_mapping_restricts_the_footer_to_its_subtree() {
    if !git_ready() {
        return;
    }
    // Only repo/sub is imported, so the footer's diff must be restricted to
    // that git path; the repository's other paths are not in the image.
    let fixture = fixture(&[
        ("keep.txt", "k\n"),
        ("sub/a.txt", "a\n"),
        ("other/b.txt", "b\n"),
    ]);
    let image = fixture.image("out.img");
    let add = format!("{}:/opt", arg(&fixture.repo.join("sub")));
    let output = ext4kit(&[
        "create",
        "--track",
        "--add",
        add.as_str(),
        arg(&image).as_str(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let base = base_sha(&fixture.repo, "out");

    let host = fixture.directory.path().join("new.txt");
    fs::write(&host, "n\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/sub/new.txt"]);
    let stdout = snapshot_ok(&image, &[]);
    let head = git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]);
    assert_eq!(
        diff_names(&fixture.repo, &base, &head),
        vec!["A\tsub/new.txt".to_owned()]
    );

    // The restricted `apply` route is printed...
    let root = sidecar(&image)["repos"][0]["root"]
        .as_str()
        .expect("the sidecar records a root")
        .to_owned();
    let expected = format!(
        "git -C \"{root}\" diff --binary {head}~1 {head} -- \":(literal)sub\" | git -C \"{root}\" apply -3"
    );
    assert!(
        stdout.contains(&expected),
        "missing {expected:?} in:\n{stdout}"
    );

    // ...and it applies exactly the mapped change onto a clean checkout.
    let diff = git(
        &fixture.repo,
        &[
            "diff",
            "--binary",
            &format!("{head}~1"),
            &head,
            "--",
            ":(literal)sub",
        ],
    );
    assert!(diff.status.success());
    apply_diff(&fixture.repo, &diff.stdout);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("sub/new.txt")).unwrap(),
        "n\n"
    );
}

#[test]
fn a_second_snapshot_chains_and_an_unchanged_image_reports_no_changes() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let base = base_sha(&fixture.repo, "out");
    let host = fixture.directory.path().join("new.txt");

    fs::write(&host, "b\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/b.txt"]);
    snapshot_ok(&image, &[]);
    let first = git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]);

    fs::write(&host, "c\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/c.txt"]);
    snapshot_ok(&image, &[]);
    let second = git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]);
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", &format!("{second}^")]),
        first,
        "the second snapshot chains onto the first"
    );
    assert_eq!(
        git_stdout(
            &fixture.repo,
            &["rev-list", "--count", &format!("{base}..{second}")]
        ),
        "2"
    );
    let subjects = git_stdout(
        &fixture.repo,
        &["log", "--format=%s", &format!("{base}..{second}")],
    );
    assert_eq!(
        subjects.lines().collect::<Vec<_>>(),
        vec![
            "snapshot 2 of out.img (/opt/repo)",
            "snapshot 1 of out.img (/opt/repo)",
        ]
    );

    // Nothing changed since the second snapshot: no commit, no ref move and
    // no scratch ref left behind.
    let stdout = snapshot_ok(&image, &[]);
    assert!(stdout.contains("no changes in"), "{stdout}");
    assert!(!stdout.contains("published "), "{stdout}");
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]),
        second
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn snapshot_without_a_sidecar_is_refused_with_the_documented_message() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    // A plain create (no --track) writes the image and nothing else.
    let add = format!("{}:/opt", arg(&fixture.repo));
    let output = ext4kit(&["create", "--add", add.as_str(), arg(&image).as_str()]);
    assert!(output.status.success(), "{output:?}");
    assert!(!sidecar_exists(&image));

    let output = snapshot(&image, &[]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no tracked folders recorded"), "{stderr}");
    // The library's message names no CLI flag; the CLI's own advice is the
    // place for one.
    assert!(!stderr.contains("--add"), "{stderr}");
    assert_eq!(
        git_stdout(&fixture.repo, &["for-each-ref", "refs/ext4kit/"]),
        "",
        "a refused snapshot writes no refs"
    );
}

#[test]
fn a_dry_run_lists_the_planned_changes_and_writes_nothing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    // A real run writes the report; the dry runs below must leave it as it
    // is instead of clobbering it with a preview.
    snapshot_ok(&image, &[]);
    let report_before = fs::read(report_path(&image)).expect("the real run writes the report");

    // A dry run plans the walk, not a diff: the unchanged image still
    // lists its file, and no line claims a publication.
    let stdout = snapshot_ok(&image, &["--dry-run"]);
    assert!(
        stdout.contains("dry run: would build a commit in"),
        "{stdout}"
    );
    assert!(stdout.contains("a.txt"), "{stdout}");
    assert!(!stdout.contains("published "), "{stdout}");

    // The agent added a file inside the VM, so a real run would publish.
    let host = fixture.directory.path().join("b.txt");
    fs::write(&host, "b\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/b.txt"]);

    let refs_before = git_stdout(&fixture.repo, &["for-each-ref", "refs/ext4kit/"]);
    let objects_before = git_stdout(&fixture.repo, &["count-objects", "-v"]);
    let sidecar_before = fs::read(sidecar_path(&image)).unwrap();

    let stdout = snapshot_ok(&image, &["--dry-run"]);
    assert!(
        stdout.contains("dry run: would build a commit in"),
        "{stdout}"
    );
    assert!(
        stdout.contains("b.txt"),
        "the plan names the added file: {stdout}"
    );
    assert!(
        !stdout.contains("published "),
        "nothing published: {stdout}"
    );

    // The per-blob limit is part of the plan, like the real run's: with a
    // zero-byte limit nothing is streamed and the files are reported over
    // it, not silently previewed as written.
    let stdout = snapshot_ok(&image, &["--dry-run", "--max-blob-size", "0"]);
    assert!(stdout.contains("0 path(s) streamed"), "{stdout}");
    assert!(stdout.contains("over the 0-byte blob limit"), "{stdout}");
    assert!(stdout.contains("b.txt"), "{stdout}");

    // A dry run is a pure read: no ref, no object, no sidecar change.
    assert_eq!(
        git_stdout(&fixture.repo, &["for-each-ref", "refs/ext4kit/"]),
        refs_before
    );
    assert_eq!(
        git_stdout(&fixture.repo, &["count-objects", "-v"]),
        objects_before
    );
    assert_eq!(fs::read(sidecar_path(&image)).unwrap(), sidecar_before);
    assert_eq!(
        fs::read(report_path(&image)).unwrap(),
        report_before,
        "a dry run does not overwrite the previous report"
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn the_snapshot_report_matches_the_text_listing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let host = fixture.directory.path().join("b.txt");
    fs::write(&host, "b\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/b.txt"]);

    let stdout = snapshot_ok(&image, &[]);
    let head = git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]);
    let report = report(&image);

    assert_eq!(report["version"], 1);
    assert_eq!(report["label"], "out");
    assert_eq!(report["dry_run"], false);
    let repo = &report["repos"][0];
    assert_eq!(repo["outcome"], "published");
    assert_eq!(repo["commit"], head);
    assert_eq!(repo["refs"]["head"], "refs/ext4kit/out/head");
    assert_eq!(repo["refs"]["base"], "refs/ext4kit/out/base");
    assert_eq!(repo["changes"]["included"], 1);
    assert_eq!(repo["changes"]["added_paths"][0], "b.txt");
    assert_eq!(repo["changes"]["deleted"], 0);
    assert_eq!(repo["details"]["ignored"], 0);

    // The text report names the same change the JSON records.
    assert!(
        stdout.lines().any(|line| line.trim() == "added b.txt"),
        "{stdout}"
    );
}

#[test]
fn a_large_added_directory_is_one_line_but_every_path_is_reported() {
    if !git_ready() {
        return;
    }
    const FILES: usize = 200;
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);

    let modules = fixture.directory.path().join("node_modules");
    fs::create_dir_all(&modules).unwrap();
    for index in 0..FILES {
        fs::write(
            modules.join(format!("f{index:03}.txt")),
            format!("{index}\n"),
        )
        .unwrap();
    }
    edit_ok(&image, &["add", &format!("{}:/opt/repo", arg(&modules))]);

    let stdout = snapshot_ok(&image, &[]);
    assert!(
        stdout.contains("added node_modules/ — 200 files"),
        "the text report collapses the directory: {stdout}"
    );
    assert!(
        !stdout.contains("node_modules/f000.txt"),
        "the individual paths are not printed: {stdout}"
    );

    // The JSON keeps every added path...
    let report = report(&image);
    let added = report["repos"][0]["changes"]["added_paths"]
        .as_array()
        .expect("the report lists added paths");
    assert_eq!(
        added.len(),
        FILES,
        "not {:?}",
        report["repos"][0]["changes"]
    );
    assert!(
        added
            .iter()
            .any(|path| path.as_str() == Some("node_modules/f199.txt")),
        "{added:?}"
    );
    // ...and so does the commit.
    let head = git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]);
    let committed = git_stdout(&fixture.repo, &["ls-tree", "-r", "--name-only", &head]);
    assert_eq!(
        committed
            .lines()
            .filter(|path| path.starts_with("node_modules/"))
            .count(),
        FILES
    );
}

#[test]
fn an_unborn_repository_gets_the_apply_footer_instead_of_cherry_pick() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("keep.txt", "k\n")]);
    let repo = fixture.directory.path().join("unborn");
    fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "t@example.com"][..],
        &["config", "user.name", "T"][..],
        &["config", "commit.gpgsign", "false"][..],
        &["config", "core.autocrlf", "false"][..],
    ] {
        git_ok(&repo, args);
    }
    let image = fixture.image("out.img");
    let add = format!("{}:/opt", arg(&repo));
    let output = ext4kit(&[
        "create",
        "--track",
        "--add",
        add.as_str(),
        arg(&image).as_str(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let base = base_sha(&repo, "out");
    // The base commit has no parent: `cherry-pick` has no HEAD to apply on.
    assert!(
        !git(
            &repo,
            &["rev-parse", "--verify", "--quiet", &format!("{base}^")]
        )
        .status
        .success(),
        "an unborn repository's base has no parent"
    );

    let host = fixture.directory.path().join("a.txt");
    fs::write(&host, "a\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/unborn/a.txt"]);

    let output = snapshot(&image, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !stdout.contains("cherry-pick"),
        "an unborn repository has no HEAD to cherry-pick: {stdout}"
    );
    assert!(
        stdout.contains("apply -3"),
        "the diff/apply route is printed: {stdout}"
    );
    assert!(stderr.contains("no commits at create"), "{stderr}");

    // The printed route applies the snapshot onto the empty working tree.
    let head = git_stdout(&repo, &["rev-parse", "refs/ext4kit/out/head"]);
    assert_eq!(
        git_stdout(&repo, &["rev-parse", &format!("{head}^")]),
        base,
        "the first snapshot parents on the unborn repository's base"
    );
    assert!(pending_refs(&repo, "out").is_empty());
    let diff = git(&repo, &["diff", "--binary", &format!("{head}~1"), &head]);
    assert!(diff.status.success());
    apply_diff(&repo, &diff.stdout);
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "a\n");
}

#[test]
fn a_repository_dirty_at_create_gets_the_plain_apply_footer() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    // The baseline captures this uncommitted work, so cherry-pick would
    // refuse to run over it later.
    fs::write(fixture.repo.join("a.txt"), "changed\n").unwrap();
    fs::write(fixture.repo.join("new.txt"), "new\n").unwrap();
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);

    let host = fixture.directory.path().join("c.txt");
    fs::write(&host, "c\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/c.txt"]);

    let output = snapshot(&image, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("uncommitted changes at create"),
        "the footer warns about the dirty baseline: {stderr}"
    );
    assert!(stderr.contains("untracked at create"), "{stderr}");
    assert!(stderr.contains("apply without"), "{stderr}");

    let root = sidecar(&image)["repos"][0]["root"]
        .as_str()
        .expect("the sidecar records a root")
        .to_owned();
    let head = git_stdout(&fixture.repo, &["rev-parse", "refs/ext4kit/out/head"]);
    let plain =
        format!("  git -C \"{root}\" diff --binary {head}~1 {head} | git -C \"{root}\" apply");
    assert!(
        stdout
            .lines()
            .any(|line| line.trim_end() == plain.trim_end()),
        "the plain apply route is printed: {stdout}"
    );
    assert!(
        stdout.contains(&format!("git -C \"{root}\" cherry-pick {head}")),
        "cherry-pick is still offered for a committed apply: {stdout}"
    );

    // The plain route applies the change over the dirty working tree.
    let diff = git(
        &fixture.repo,
        &["diff", "--binary", &format!("{head}~1"), &head],
    );
    assert!(diff.status.success());
    let mut child = Command::new("git")
        .arg("-C")
        .arg(&fixture.repo)
        .arg("apply")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git apply runs");
    child.stdin.take().unwrap().write_all(&diff.stdout).unwrap();
    let applied = child.wait_with_output().unwrap();
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("c.txt")).unwrap(),
        "c\n"
    );
}

#[test]
fn a_crashed_run_leaves_only_a_scratch_ref_that_the_next_run_sweeps() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let base = base_sha(&fixture.repo, "out");

    // A run killed after fast-import wrote the commit into its scratch ref
    // but before the compare-and-swap: the ref exists, `head` does not.
    let scratch = "refs/ext4kit/out/pending/4242-0f0f0f0f0f0f0f0f";
    git_ok(&fixture.repo, &["update-ref", scratch, &base]);
    assert_eq!(head_sha(&fixture.repo, "out"), None);
    assert_eq!(pending_refs(&fixture.repo, "out"), vec![scratch.to_owned()]);

    let host = fixture.directory.path().join("b.txt");
    fs::write(&host, "b\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/b.txt"]);

    // The next run owns every pending ref of the label: it sweeps the
    // killed run's scratch ref and publishes its own commit.
    snapshot_ok(&image, &[]);
    let head = head_sha(&fixture.repo, "out").expect("the next run publishes");
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", &format!("{head}^")]),
        base
    );
    assert_eq!(
        git_stdout(&fixture.repo, &["show", &format!("{head}:b.txt")]),
        "b"
    );
    assert!(
        !head.is_empty() && head != base,
        "the swept ref must not become head: {head}"
    );
    assert!(
        pending_refs(&fixture.repo, "out").is_empty(),
        "the killed run's scratch ref is swept and this run's removed"
    );
}

#[test]
fn a_head_moved_before_the_cas_is_concurrent_and_publishes_nothing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let base = base_sha(&fixture.repo, "out");

    let host = fixture.directory.path().join("b.txt");
    fs::write(&host, "b\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/b.txt"]);

    // The wrapper's last-moment freeze check is also where another run of
    // the same label can win the race. The CLI has no seam to place the
    // mover between the build and the compare-and-swap, so the library is
    // driven directly, on the same image and sidecar create wrote.
    let repo = fixture.repo.clone();
    let moved_to = base.clone();
    let options = snapshot_lib::SnapshotOptions {
        max_blob_bytes: Some(1 << 20),
        max_total_bytes: Some(1 << 20),
        unix_time: Some(1_700_000_000),
        allow_unstable: false,
        ignore_uuid: false,
        crash_recovery_ok: false,
        before_publish: Some(std::sync::Arc::new(move || {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["update-ref", "refs/ext4kit/out/head", &moved_to])
                .status()
                .expect("git runs");
            assert!(status.success());
            true
        })),
        events: None,
        report_path: None,
        after_build: None,
    };
    let outcome =
        snapshot_lib::snapshot(&image, &options).expect("a race is reported, not an error");
    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(
        outcome.repos[0].outcome,
        snapshot_lib::RepoOutcome::Concurrent
    );
    assert!(outcome.has_concurrent(), "the race is reported");
    assert!(outcome.is_retryable(), "a fresh run may win the race");
    assert!(!outcome.is_complete());

    // The mover's value wins; this run wrote no ref of its own.
    assert_eq!(
        head_sha(&fixture.repo, "out"),
        Some(base),
        "the mover's value is untouched"
    );
    assert!(
        pending_refs(&fixture.repo, "out").is_empty(),
        "the losing run's scratch ref is removed"
    );
}

#[test]
fn a_failed_repository_keeps_the_other_published_and_its_rerun_is_no_changes() {
    if !git_ready() {
        return;
    }
    // Two repositories, one image: `create_tracked_against` maps the first
    // under /opt and the second under /srv, both into label "out".
    let first = fixture(&[("a.txt", "a\n")]);
    let second = fixture(&[("b.txt", "b\n")]);
    let image = first.image("out.img");
    let output = create_tracked_against(&first.repo, &second.repo, &image);
    assert!(output.status.success(), "{output:?}");
    let first_root = normalize_host_path(&first.repo);
    let second_root = normalize_host_path(&second.repo);
    let first_base = base_sha(&first.repo, "out");

    // Agent work in both mappings, so the first repository has something
    // to publish.
    let host = first.directory.path().join("new.txt");
    fs::write(&host, "new\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/new.txt"]);
    let other_host = first.directory.path().join("other.txt");
    fs::write(&other_host, "other\n").unwrap();
    edit_ok(&image, &["write", &arg(&other_host), "/srv/repo/other.txt"]);

    // The second repository lost the object its base names: its snapshot
    // fails before building, while the first one publishes.
    git_ok(&second.repo, &["update-ref", "-d", "refs/ext4kit/out/base"]);
    rewrite_sidecar(&image, |sidecar| {
        for record in sidecar["repos"].as_array_mut().expect("repos is an array") {
            if record["root"].as_str() == Some(second_root.as_str()) {
                record["base_commit"] = Value::String("0".repeat(40));
            }
        }
    });
    let sidecar_before = fs::read(sidecar_path(&image)).unwrap();
    let image_before = file_hash(&image);

    let output = snapshot(&image, &[]);
    assert!(!output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("published ") && stdout.contains(&first_root),
        "{stdout}"
    );
    assert!(
        stderr.contains(&second_root) && stderr.contains("no longer exists"),
        "{stderr}"
    );

    // Publication is per repository: the first head exists, the second
    // wrote nothing, and no run left a scratch ref behind.
    let first_head = head_sha(&first.repo, "out").expect("the first repository published");
    assert_eq!(
        git_stdout(&first.repo, &["rev-parse", &format!("{first_head}^")]),
        first_base
    );
    assert_eq!(head_sha(&second.repo, "out"), None);
    assert!(pending_refs(&first.repo, "out").is_empty());
    assert!(pending_refs(&second.repo, "out").is_empty());
    assert_eq!(fs::read(sidecar_path(&image)).unwrap(), sidecar_before);
    assert_eq!(file_hash(&image), image_before, "the image is only read");

    // A re-run finds the first repository unchanged and still reports the
    // second's failure, so the run stays non-zero but moves no ref.
    let output = snapshot(&image, &[]);
    assert!(!output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("no changes in {first_root}")),
        "{stdout}"
    );
    assert_eq!(head_sha(&first.repo, "out"), Some(first_head));
    assert_eq!(head_sha(&second.repo, "out"), None);
    assert!(pending_refs(&first.repo, "out").is_empty());
}

#[test]
fn a_sha256_repository_snapshots_end_to_end() {
    if !git_ready() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    // SHA-256 repositories need a git that knows the object format; older
    // releases skip the test rather than fail on their missing feature.
    if !git(&repo, &["init", "--quiet", "--object-format=sha256"])
        .status
        .success()
    {
        eprintln!("note: git cannot initialize a SHA-256 repository; skipping");
        return;
    }
    for args in [
        &["config", "user.email", "t@example.com"][..],
        &["config", "user.name", "T"][..],
        &["config", "commit.gpgsign", "false"][..],
        &["config", "core.autocrlf", "false"][..],
    ] {
        git_ok(&repo, args);
    }
    fs::write(repo.join("keep.txt"), "k\n").unwrap();
    git_ok(&repo, &["add", "-A"]);
    git_ok(&repo, &["commit", "--quiet", "-m", "init"]);

    let image = directory.path().join("out.img");
    create_ok(&repo, &[], &image);
    let base = base_sha(&repo, "out");
    assert_eq!(base.len(), 64, "a SHA-256 object id is 64 hex digits");

    let host = directory.path().join("a.txt");
    fs::write(&host, "a\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/a.txt"]);
    snapshot_ok(&image, &[]);

    let head = head_sha(&repo, "out").expect("the SHA-256 repository publishes");
    assert_eq!(head.len(), 64, "the published commit id is 64 hex digits");
    assert_eq!(git_stdout(&repo, &["rev-parse", &format!("{head}^")]), base);
    assert_eq!(git_stdout(&repo, &["show", &format!("{head}:a.txt")]), "a");
    assert!(pending_refs(&repo, "out").is_empty());
}

#[test]
fn a_root_mapping_round_trip_reproduces_the_image_state() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[
        ("a.txt", "a\n"),
        ("gone.txt", "gone\n"),
        ("sub/one.txt", "one\n"),
        ("sub/two.txt", "two\n"),
    ]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let base = base_sha(&fixture.repo, "out");

    // The agent's work: modify a file, add a binary and a nested directory,
    // delete a file and a file inside a kept directory. A root mapping
    // rewrites the whole tree, so deletions matter as much as additions.
    let host = fixture.directory.path().join("host.txt");
    fs::write(&host, "changed\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/a.txt"]);
    let binary: &[u8] = &[0, 1, 2, 0xff, b'\n'];
    fs::write(&host, binary).unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/added.dat"]);
    edit_ok(&image, &["mkdir", "-p", "/opt/repo/new/deep"]);
    fs::write(&host, "deep\n").unwrap();
    edit_ok(
        &image,
        &["write", &arg(&host), "/opt/repo/new/deep/file.txt"],
    );
    edit_ok(&image, &["rm", "/opt/repo/gone.txt"]);
    edit_ok(&image, &["rm", "/opt/repo/sub/two.txt"]);

    snapshot_ok(&image, &[]);
    let head = head_sha(&fixture.repo, "out").expect("the root mapping publishes");
    let mut changed = diff_names(&fixture.repo, &base, &head);
    changed.sort();
    assert_eq!(
        changed,
        vec![
            "A\tadded.dat".to_owned(),
            "A\tnew/deep/file.txt".to_owned(),
            "D\tgone.txt".to_owned(),
            "D\tsub/two.txt".to_owned(),
            "M\ta.txt".to_owned(),
        ]
    );

    // `cherry-pick` onto the clean HEAD (whose tree is the base) reproduces
    // exactly the snapshot's tree: modifications, binary additions,
    // deletions and the nested directory.
    git_ok(&fixture.repo, &["cherry-pick", &head]);
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", "HEAD^{tree}"]),
        git_stdout(&fixture.repo, &["rev-parse", &format!("{head}^{{tree}}")]),
        "the applied commit holds the image's tree"
    );
    assert_eq!(
        git_stdout(&fixture.repo, &["status", "--porcelain"]),
        "",
        "the working tree matches the applied commit"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("a.txt")).unwrap(),
        "changed\n"
    );
    assert_eq!(fs::read(fixture.repo.join("added.dat")).unwrap(), binary);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("new/deep/file.txt")).unwrap(),
        "deep\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("sub/one.txt")).unwrap(),
        "one\n"
    );
    assert!(!fixture.repo.join("gone.txt").exists());
    assert!(!fixture.repo.join("sub/two.txt").exists());
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn a_snapshot_after_git_gc_reuses_the_base_objects() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("keep.txt", "keep\n")]);
    let image = fixture.image("out.img");
    create_ok(&fixture.repo, &[], &image);
    let base = base_sha(&fixture.repo, "out");

    // Pack and prune everything the refs hold: the base stays reachable
    // only because create wrote a ref for it.
    git_ok(&fixture.repo, &["gc", "--prune=now", "--quiet"]);
    git_ok(&fixture.repo, &["fsck", "--no-dangling"]);
    assert_eq!(
        base_sha(&fixture.repo, "out"),
        base,
        "the base ref survives the gc"
    );

    let host = fixture.directory.path().join("added.txt");
    fs::write(&host, "added\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/added.txt"]);
    snapshot_ok(&image, &[]);
    let head = head_sha(&fixture.repo, "out").expect("a snapshot after the gc publishes");

    // An unchanged file keeps the base's blob: the pack is shared, not
    // duplicated per snapshot.
    assert_eq!(
        git_stdout(&fixture.repo, &["rev-parse", &format!("{base}:keep.txt")]),
        git_stdout(&fixture.repo, &["rev-parse", &format!("{head}:keep.txt")]),
        "the unchanged blob is deduplicated"
    );

    // The packed repository still compares trees: an unchanged image is
    // still no changes, and head does not move.
    let stdout = snapshot_ok(&image, &[]);
    assert!(stdout.contains("no changes in"), "{stdout}");
    assert_eq!(head_sha(&fixture.repo, "out"), Some(head));
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn a_failed_sidecar_write_removes_the_base_refs_in_every_repository() {
    if !git_ready() {
        return;
    }
    // Two repositories, so the cleanup has to address each one with its
    // own ref and SHA: one update-ref transaction naming the same ref
    // twice (or the other repository's SHA) fails as a whole.
    let first = fixture(&[("a.txt", "a\n")]);
    let second = fixture(&[("b.txt", "b\n")]);
    let image = first.image("out.img");
    // A directory where the sidecar's temporary file goes makes the
    // atomic write fail after both base refs exist.
    let mut blocker = image.as_os_str().to_os_string();
    blocker.push(".ext4kit-tracked.tmp");
    fs::create_dir_all(PathBuf::from(blocker)).unwrap();

    let output = create_tracked_against(&first.repo, &second.repo, &image);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("folder tracking is unavailable"),
        "{stderr}"
    );
    assert!(!sidecar_exists(&image));
    for repo in [&first.repo, &second.repo] {
        let refs = git_stdout(repo, &["for-each-ref", "refs/ext4kit/"]);
        assert!(refs.is_empty(), "{}: {refs}", repo.display());
    }
}

/// A created image with one agent edit, ready for a snapshot that has
/// something to publish.
fn tracked_image_with_an_edit(fixture: &Fixture, name: &str) -> PathBuf {
    let image = fixture.image(name);
    create_ok(&fixture.repo, &[], &image);
    let host = fixture.directory.path().join("b.txt");
    fs::write(&host, "b\n").unwrap();
    edit_ok(&image, &["write", &arg(&host), "/opt/repo/b.txt"]);
    image
}

#[test]
fn an_upfront_freeze_gate_publishes_nothing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    // The guest is running: the kernel holds needs_recovery set until a
    // freeze flushes the journal.
    mark_mounted(&image);
    let image_bytes = file_hash(&image);

    let output = snapshot(&image, &[]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("refusing to snapshot"), "{stderr}");
    assert!(stderr.contains("freeze was lost"), "{stderr}");
    assert!(stderr.contains("--allow-unstable"), "{stderr}");
    assert_eq!(head_sha(&fixture.repo, "out"), None, "no head is created");
    assert!(pending_refs(&fixture.repo, "out").is_empty());
    assert_eq!(file_hash(&image), image_bytes, "the refusal writes nothing");
    assert!(!report_path(&image).exists());

    // --allow-unstable evaluates the gate, publishes the state anyway and
    // records the override in the history, not only in the terminal.
    let output = snapshot(&image, &["--allow-unstable"]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("published despite a failed gate"),
        "{stderr}"
    );
    let head = head_sha(&fixture.repo, "out").expect("--allow-unstable publishes");
    assert_eq!(
        git_stdout(&fixture.repo, &["show", &format!("{head}:b.txt")]),
        "b"
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());
    let message = git_stdout(&fixture.repo, &["log", "-1", "--format=%B", &head]);
    assert!(
        message.contains("published despite a failed gate"),
        "{message}"
    );
    assert!(message.contains("freeze was lost"), "{message}");
}

#[test]
fn a_nonempty_journal_gate_publishes_nothing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    // An unreplayed transaction: only the kernel can replay it. The verb
    // refuses the image by default, before any walk; `--allow-unstable` is
    // the caller's explicit override and records the gate, so it is not the
    // behavior this test pins.
    mark_journal_nonempty(&image);
    let image_bytes = file_hash(&image);

    let output = snapshot(&image, &[]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("journal is not empty"), "{stderr}");
    assert_eq!(head_sha(&fixture.repo, "out"), None, "no head is created");
    assert!(pending_refs(&fixture.repo, "out").is_empty());
    assert_eq!(file_hash(&image), image_bytes, "the refusal writes nothing");
    assert!(!report_path(&image).exists());
}

#[test]
fn an_upfront_gate_runs_before_the_repository_checks() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    // A repository the run cannot find would fail its own check. The freeze
    // gate must fire first: the walk it guards reads the image, and a live
    // image must not be walked at all.
    fs::remove_dir_all(&fixture.repo).unwrap();
    mark_mounted(&image);

    let output = snapshot(&image, &[]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("freeze was lost"), "{stderr}");
    assert!(
        !stderr.contains("no longer exists"),
        "the repository checks must not run before the gate: {stderr}"
    );
}

#[test]
fn a_freeze_lost_after_the_build_is_caught_before_the_cas() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");

    // The image is frozen when the run opens it, so the up-front gate
    // passes; the guest then resumes between the build and the CAS. Only
    // the pre-publish re-read can see it, and the commit must be dropped.
    let path = image.clone();
    let mut options = snapshot_options();
    options.after_build = Some(std::sync::Arc::new(move || mark_mounted(&path)));
    let outcome = snapshot_lib::snapshot(&image, &options).expect("a gate is a result");
    assert_eq!(outcome.repos.len(), 1);
    let snapshot_lib::RepoOutcome::Failed(snapshot_lib::RepoFailure::Refused { gates, .. }) =
        &outcome.repos[0].outcome
    else {
        panic!("expected a refused publish, got {:?}", outcome.repos[0]);
    };
    assert_eq!(gates, &vec![snapshot_lib::Gate::FreezeLost]);
    assert_eq!(outcome.repos[0].gates, vec![snapshot_lib::Gate::FreezeLost]);
    assert_eq!(head_sha(&fixture.repo, "out"), None, "no head is created");
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn a_before_publish_refusal_publishes_nothing() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");

    // The wrapper's freeze lease is gone at the last moment.
    let mut options = snapshot_options();
    options.before_publish = Some(std::sync::Arc::new(|| false));
    let outcome = snapshot_lib::snapshot(&image, &options).expect("a gate is a result");
    let snapshot_lib::RepoOutcome::Failed(snapshot_lib::RepoFailure::Refused { gates, .. }) =
        &outcome.repos[0].outcome
    else {
        panic!("expected a refused publish, got {:?}", outcome.repos[0]);
    };
    assert_eq!(gates, &vec![snapshot_lib::Gate::BeforePublish]);
    assert_eq!(
        outcome.repos[0].gates,
        vec![snapshot_lib::Gate::BeforePublish]
    );
    assert_eq!(head_sha(&fixture.repo, "out"), None, "no head is created");
    assert!(pending_refs(&fixture.repo, "out").is_empty());

    // --allow-unstable turns the same refusal into a recorded publish.
    let mut options = snapshot_options();
    options.allow_unstable = true;
    options.before_publish = Some(std::sync::Arc::new(|| false));
    let outcome = snapshot_lib::snapshot(&image, &options).unwrap();
    let snapshot_lib::RepoOutcome::Published(sha) = &outcome.repos[0].outcome else {
        panic!("--allow-unstable must publish, got {:?}", outcome.repos[0]);
    };
    assert_eq!(head_sha(&fixture.repo, "out"), Some(sha.clone()));
    assert!(
        outcome.repos[0]
            .notes
            .iter()
            .any(|note| note.contains("published despite a failed gate")
                && note.contains("freeze lease")),
        "{:?}",
        outcome.repos[0].notes
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn a_journal_less_image_that_moved_is_unstable_until_allowed() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    // No journal means no ordering proof: the stability pass re-reads every
    // walked inode and compares (ctime, mtime, size, links).
    make_journal_less(&image);

    // The walk reads "a\n"; the guest writes a longer payload after the
    // build but before the gate.
    let first = b"changed while the snapshot read it\n";
    let path = image.clone();
    let mut options = snapshot_options();
    options.after_build = Some(std::sync::Arc::new(move || {
        rewrite_image_file(&path, first)
    }));
    let outcome = snapshot_lib::snapshot(&image, &options).expect("a gate is a result");
    let snapshot_lib::RepoOutcome::Failed(snapshot_lib::RepoFailure::Refused {
        gates,
        changed_paths,
    }) = &outcome.repos[0].outcome
    else {
        panic!("expected a refused publish, got {:?}", outcome.repos[0]);
    };
    assert_eq!(gates, &vec![snapshot_lib::Gate::Unstable]);
    assert_eq!(changed_paths, &vec!["/opt/repo/a.txt".to_owned()]);
    assert_eq!(outcome.repos[0].gates, vec![snapshot_lib::Gate::Unstable]);
    assert_eq!(
        outcome.repos[0].changed_paths,
        vec!["/opt/repo/a.txt".to_owned()]
    );
    assert_eq!(head_sha(&fixture.repo, "out"), None, "no head is created");
    assert!(pending_refs(&fixture.repo, "out").is_empty());

    // --allow-unstable publishes the state the walk actually read and
    // records the gate in the report.
    let second = b"changed again, even later\n";
    let path = image.clone();
    let mut options = snapshot_options();
    options.allow_unstable = true;
    options.after_build = Some(std::sync::Arc::new(move || {
        rewrite_image_file(&path, second)
    }));
    let outcome = snapshot_lib::snapshot(&image, &options).unwrap();
    let snapshot_lib::RepoOutcome::Published(sha) = &outcome.repos[0].outcome else {
        panic!("--allow-unstable must publish, got {:?}", outcome.repos[0]);
    };
    assert_eq!(head_sha(&fixture.repo, "out"), Some(sha.clone()));
    assert_eq!(
        outcome.repos[0].gates,
        vec![snapshot_lib::Gate::Unstable],
        "the gate is still reported"
    );
    assert!(
        outcome.repos[0]
            .notes
            .iter()
            .any(|note| note.contains("published despite a failed gate")),
        "{:?}",
        outcome.repos[0].notes
    );
    // The commit holds what the walk read, not the write that raced it.
    assert_eq!(
        git_stdout(&fixture.repo, &["show", &format!("{sha}:a.txt")]),
        String::from_utf8_lossy(first).trim_end()
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn an_errors_flagged_image_warns_but_publishes() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    // The kernel flagged an error on the filesystem; it is still readable,
    // and e2fsck is the remedy, not a refused snapshot.
    mark_errors_flagged(&image);

    let output = snapshot(&image, &[]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("filesystem has errors flagged"), "{stderr}");
    assert!(stderr.contains("e2fsck -f"), "{stderr}");
    // The warning is a run-level note, so it also reaches the machine
    // report a wrapper reads.
    let report = report(&image);
    assert!(
        report["notes"]
            .as_array()
            .is_some_and(|notes| notes.iter().any(|note| note
                .as_str()
                .is_some_and(|note| note.contains("filesystem has errors flagged")))),
        "{report}"
    );
    let head = head_sha(&fixture.repo, "out").expect("the snapshot publishes");
    assert_eq!(
        git_stdout(&fixture.repo, &["show", &format!("{head}:b.txt")]),
        "b"
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn drifted_free_counters_do_not_block_a_snapshot() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    // A snapshot reads inodes and directory blocks, never the bitmaps, so
    // counters e2fsck would fix cannot make it refuse a readable image.
    drift_free_counters(&image);

    let output = snapshot(&image, &[]);
    assert!(output.status.success(), "{output:?}");
    let head = head_sha(&fixture.repo, "out").expect("the snapshot publishes");
    assert_eq!(
        git_stdout(&fixture.repo, &["show", &format!("{head}:b.txt")]),
        "b"
    );
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}

#[test]
fn a_container_image_is_rejected_at_the_cli() {
    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    // A raw-block writer can plant a container header in the boot block
    // ext4kit zeroes. The CLI must name the container format instead of
    // looking for a superblock behind it.
    for (magic, name) in [(&b"QFI\xfb"[..], "qcow2"), (&b"vhdxfile"[..], "VHD/VHDX")] {
        let mut bytes = fs::read(&image).unwrap();
        // Clear the boot block first: a later, shorter magic must not keep
        // the tail of an earlier, longer one.
        bytes[..16].fill(0);
        bytes[..magic.len()].copy_from_slice(magic);
        fs::write(&image, &bytes).unwrap();

        let output = snapshot(&image, &[]);
        assert!(!output.status.success(), "{name}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(name), "{name}: {stderr}");
        assert_eq!(head_sha(&fixture.repo, "out"), None, "no head is created");
        assert!(pending_refs(&fixture.repo, "out").is_empty());
    }
}

/// On Windows a hypervisor that opens the image without read sharing makes
/// every read fail. The CLI must explain the sharing contract, not just
/// print a raw `Access is denied`.
#[cfg(windows)]
#[test]
fn an_image_without_read_sharing_is_reported() {
    use std::os::windows::fs::OpenOptionsExt;

    if !git_ready() {
        return;
    }
    let fixture = fixture(&[("a.txt", "a\n")]);
    let image = tracked_image_with_an_edit(&fixture, "out.img");
    let _held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&image)
        .expect("the image opens exclusively");

    let output = snapshot(&image, &[]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("FILE_SHARE_READ"), "{stderr}");
    assert_eq!(head_sha(&fixture.repo, "out"), None, "no head is created");
    assert!(pending_refs(&fixture.repo, "out").is_empty());
}
