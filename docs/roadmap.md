# Roadmap and intended workflows

The end-to-end workflow ext4kit supports today:

1. Build a root filesystem from an OCI image (`create --from`), copy host
   directories into a fresh or existing image (`create --add`), or compose
   both in one call.
2. Edit the image without Linux, a loop mount or a VM: `ext4kit edit` runs
   coreutils-style actions in place.
3. Attach the image to a Linux VM, mount it as ext4, and run the
   application from the VM at native filesystem speed.
4. For work an agent does inside the VM, review it with git: `--track` at
   create records a baseline, `ext4kit snapshot` appends the image's state
   to `refs/ext4kit/<label>/head`, and `git cherry-pick` or
   `git diff ... | git apply -3` brings the changes back to the host
   checkout. Re-creating over an image takes a final snapshot first and
   retires the old refs to `previous/<timestamp>/`. See
   [Tracked folders and snapshots](tracked-folders.md).

The corresponding commands:

```text
ext4kit create --from ghcr.io/example/service:latest service.img
ext4kit create --add C:\work\my-app:/opt/app app-data.img
ext4kit create --track --add C:\work\repo:/opt tracked.img
ext4kit snapshot tracked.img
ext4kit edit app-data.img chown -R 1000:1000 /opt/app
```

The generated image is attached as a virtual disk and mounted by the guest:

```sh
mount -t ext4 /dev/vdb /mnt/app
```

The remaining work is on the harness side (attaching, booting and freezing
the VM around `snapshot`) and on formatting choices tuned for AI-agent
workloads. ext4kit itself creates the image and the git history.
