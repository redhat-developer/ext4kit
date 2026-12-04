# Architecture

`ext4kit` is organized in layers; each uses only the layers before it.

* `ext4/format/` holds the on-disk wire structures and constants, the
  directory hash, and xattr/ACL encoding. It is plain data with no builder
  state.
* `ext4/` is the filesystem engine. `Ext4ImageBuilder` owns image layout,
  loading, allocation, inode operations, directory records, extent trees and
  node creation. It works on inode numbers.
* `vfs/` gives name-based access: it resolves paths through directories and
  symlinks, confined to the image root like a chroot, and implements the
  coreutils-style operations behind `ext4kit edit`.
* `host/` imports host files, directories, and symlinks (`tree.rs` holds the pre-scanned `HostTree` arena used for sizing).
* `oci/` streams OCI image layers from a registry or a local container engine.
* `tracked/` turns image state into git commits. It reads the image only
  through `ext4::reader::ImageReader`, a read-only positional reader that
  tolerates the state of a running VM, validates every on-disk index and
  never replays a journal. `scan.rs` walks the sidecar's mappings,
  `commit.rs` turns a scan into a fast-import stream through `host::git`,
  `snapshot/` holds the publication gates, the per-repository
  compare-and-swap and the JSON report, and `create.rs` writes the baseline
  and retires old tracking.

CLI image creation uses a destination-file-backed mapping. Ext4 blocks are
written into that mapping as they are allocated, and regular-file payloads are
copied from readers directly into their extents. This avoids both an
image-sized heap buffer and a second full-image copy at finalization. The
in-memory builder remains available for small library uses and unit tests.

Host import has two passes. `dua-core` streams a bounded, parallel filesystem
walk into a deterministic flat arena containing paths, parent indices, link
targets, and compact platform-neutral metadata. The import pass walks that
arena sequentially; parents therefore exist before children and neither pass
uses recursion. This structure is also intended to accept OCI-layer entries
without changing the ext4-writing path.

When the caller supplies the image size, the sizing arena is unnecessary.
`dua-core`'s parent-first stream is imported directly while retaining only a
map from live directory IDs to ext4 inode numbers. The CLI selects this path
with `create --size MIB`.

`Ext4ImageBuilder::open` maps an existing image and loads its superblock,
group descriptors, bitmaps and inode tables back into the builder, so the
same operations can edit an image in place. Because `write_to_file` rewrites
all metadata from the builder's model, `open` accepts only images in
ext4kit's own format: the exact feature set it writes, 4 KiB blocks, 256-byte
inodes, no reserved GDT blocks, a clean state and counters that match the
bitmaps. Images made by `mke2fs` (journal, `flex_bg`, `64bit`, checksums) are
rejected rather than silently stripped of metadata.

## Snapshot publication

`ImageReader` reads inodes and directory blocks only: it never loads the
bitmaps, never writes and never memory-maps, so it can inspect an image a
VM has attached. Its inode cache serves the walk, while
`read_inode_fresh` bypasses it so a walked inode is read exactly once for
streaming; the extent reader validates every index and bounds the reads.
Because the image may be live, the snapshot driver checks the sidecar's
UUID and the image state before walking anything.

Each repository's commit is built into a per-run scratch ref under
`refs/ext4kit/<label>/pending/`, so a killed run leaves a ref the next run
sweeps instead of a half-published `head`. Immediately before the update
the driver re-reads the superblock and journal — and, on a journal-less
image, every inode the walk visited — and writes the commit only when the
gates pass. The update is one `git update-ref --stdin` compare-and-swap;
a loser reports the repository as concurrent and leaves the mover's value
in place. Publication is not atomic across repositories: a failure is
reported per repository without rolling back one that published. The
sidecar is only read here — `create` owns its lifecycle — and the JSON
report beside the image is derived data whose write failure never fails a
snapshot.

An agent harness will become a sibling component to `ext4` when concrete functionality exists.
