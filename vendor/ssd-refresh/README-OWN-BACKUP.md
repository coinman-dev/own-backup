# ssd-refresh 1.2.1, the library, with local changes for Own Backup

Used by the "SSD refresh" part of Own Backup: it reads the files of a volume
straight from the disk, times every piece, finds data that reads slowly and
asks the file system to move those files to new clusters (NTFS:
`FSCTL_MOVE_FILE`; ext4: `EXT4_IOC_MOVE_EXT`), with a SHA-256 before and after.

Source: https://github.com/zenshay/ssd-refresh, tag `v1.2.1`, commit
`0a55cfa37aae5e123adb9b63a6eb509cb160ab14` (not published on crates.io).
License: MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).

Copied: `Cargo.toml`, the two license files and `src/` without the command
line (`src/main.rs`, `src/cli.rs`, `src/help.rs`, `src/bin/`). Not copied:
the rest of the repository (its window, scripts, tests on VHDX and ext4
images, documentation).

`OWN-BACKUP-PATCH.json` records the SHA-256 of each copied file in the
upstream commit and of each changed file before and after the change;
`OWN-BACKUP.patch` is the exact difference. `scripts/check-vendor.py` checks
that every unchanged file is the upstream file and that reversing the patch
gives back the upstream bytes. `scripts/vendor-ssd-refresh.py` writes both
files again from a clone of the upstream tag.

Changes (2026-12-25, 2026-12-26):

- `Cargo.toml`: the library only. No `[[bin]]`, so no `ctrlc` (only the
  command line used it); no `[workspace]` and build profiles; `sha2` 0.10
  instead of 0.11 (the same `Digest` API, no second sha2 family in
  `Cargo.lock`); `publish = false`.
- `src/sys/windows/smart.rs`: the NVMe health query is built as in the
  Windows documentation. Upstream sent 48 bytes with no room for the log, so
  Windows answered `ERROR_INVALID_FUNCTION` and the status of every NVMe
  drive stayed "Unknown" — a failing NVMe drive was not refused — and it read
  the answer 8 bytes early, where it would always find zeros ("Healthy").
  Checked on two Samsung 970 PRO drives: upstream "Unknown", now the real log
  (critical warning, temperature, spare, wear).
- `src/sys/windows/access.rs`: `refresh_warnings` no longer runs
  `vssadmin list shadows` and counts words in its output. Own Backup counts
  the shadow copies through VSS and shows them before a refresh.
- `src/control.rs`, `src/progress.rs`, `src/reader.rs`, `src/refresh/file.rs`:
  an optional observer of places on the volume, for the disk map of the
  window (`Control::set_disk_observer`, `DiskEvent`). A measured read reports
  where it starts and, at its end, every timed piece with its place and
  verdict; a move reports the places of the file before and after. Each
  progress display records its stage and the round of step 3 in `Control`
  (`Control::stage`, `Control::round`). Without an observer nothing is made
  or sent.
- `src/scan.rs`, `src/control.rs`, `src/reader.rs`, `src/common.rs`,
  `src/sys/windows/access.rs`, `src/sys/unix.rs`: the same observer is told the
  work of a scan, from which Own Backup estimates the time left: what a step
  is going to read (`ReadPlan`: small and large files, and the files whose
  attributes already tell that they are not measured — compressed, reparse
  points), each file taken up and finished (and whether it was another name of a
  file read already), each piece of data as it arrives,
  and the places of a file that is skipped. Upstream counts the size of a
  skipped file as read; with NTFS compression its speed and time left are far
  off. `ScanOptions::large_lead` lets the large files of step 2 start before
  the small ones, so that the speed of the disk without other reads is known.
  `ScanOptions::mixed_order` reads the files of step 2 in a mixed order instead
  of folder after folder: the time per file differs a hundred times between
  folders (measured on a system volume), and only a fair sample tells the time
  left. Zero and false are the upstream behaviour; what is read, and the
  verdicts, are the same with both.
- `src/reader.rs`, `src/scan.rs`: `ReadOptions::sample` — a measured read can
  take pieces of a file instead of all of it: one at the start of each
  continuous part, one at each `every` bytes, one at its end. Each piece is
  timed and judged alone, where upstream times a continuous part as one piece
  (200 slow MB in a part of 10 GB vanish in the average). `reader::places`
  gives the place on the disk that each piece stands for; `slow_bytes` of a
  sampled file counts all of that. A read with a hash, and every read without
  `sample`, is as upstream.
- `src/scan.rs`, `src/reader.rs`, `src/common.rs`,
  `src/sys/windows/relocation.rs`, `src/sys/unix.rs`: `ScanOptions::compressed`
  — files compressed by NTFS are measured too. A read of such a file times the
  unpacking, so its places on the disk are read from the volume instead
  (`open_volume_direct`, read-only, administrator rights), the file itself is
  not opened for reading. `Layout::of_volume` makes the row of places,
  `Layout::runs` joins neighbouring 64-KiB units across the small gaps NTFS
  leaves, so that each unit does not get its own extra time. Without access
  to the volume they are skipped, as upstream. `refresh` still does not move
  them.
- `src/sys/windows/relocation.rs`: `volume_usage` and `VolumeBitmap` — the
  volume bitmap that `Relocator` already reads, made public for the disk map
  (which clusters are in use before the scan reads anything).
- `src/csv.rs` (a test only): `resume_recovers_multiline_records_at_every_byte_boundary`
  retries for up to a second when the output lock is busy. On Linux the
  `flock` of the previous writer outlives its close while a parallel test
  spawns a process (the child holds the open file description until exec),
  and the test failed at random.
- `src/scan.rs`, `src/reader.rs`, `src/control.rs`: `ScanOptions::once` and
  `Sample::enough` — a file of which enough pieces are slow is decided and read
  no further; step 3 has one round without waits and reads only the slow
  pieces of the other files on the check list (`ReadOptions::only`). A stop
  keeps what is decided. On a slow SATA SSD (793 of 977 files) the rounds of
  upstream would have taken about three times as long as step 2 (1 h 35 min).
  With `Sample::every` equal to `Sample::piece` nothing is left out: such a file
  is decided as early, but read to its end.
- `src/refresh.rs`, `src/refresh/file.rs`, `src/reader.rs`, `src/control.rs`,
  `src/sys/linux.rs`, `src/sys/windows/relocation.rs`: the refresh on a disk
  where each file takes minutes. `RefreshOptions::once` — one whole read before
  the move, not two. A read with a hash and `ReadOptions::sample` times the same
  pieces as the scan, so both judge alike. `ReadOptions::interrupt` — a stop
  ends a read at once; a file cut short is `PARTIAL`, and the run that continues
  compares it with the SHA-256 of before that move (`MISMATCH` if nobody wrote
  it since). `RefreshOptions::compressed` — files compressed by NTFS are moved
  too; what is hashed is their packed data on the volume (`packed:` in the log,
  which `verify` does not know yet), because Windows reads such files through
  its cache. `DiskEvent::MovedPart`, `FileStarted` and `FileDone` tell how far a
  refresh is. All off by default.
- `src/sys/linux.rs`, `src/sys/unix.rs`, `src/refresh/file.rs`, `src/scan.rs`
  (2026-12-26, the refresh on Linux): files are opened folder by folder without
  following links, without waiting, and only regular files (`open_plain`) — a
  service that runs as root reads folders of every user, and one of them could
  put a link to a device or a FIFO in the place of a file. Whether a move may
  open the file for writing is asked before the long read
  (`FileOps::move_access`): a running program is `SKIP_BUSY`, an immutable file
  `SKIP_FLUSH`; upstream found out after the read and called it `MOVE_FAILED`.
  A file ext4 does not move (`EOPNOTSUPP`) is `SKIP_KIND`. The data is read
  ahead before `EXT4_IOC_MOVE_EXT`, which waits for each small piece it does not
  find in the cache. A file found twice through a bind mount is read once.
- `src/sys/linux.rs`, `src/sys/unix.rs`, `src/scan.rs`: `sys::SUBVOLUMES` — the
  program tells which folders of a btrfs belong to one volume (each subvolume
  has a device number of its own, and the walk stopped there) and where a
  file's data lies on the drive (FIEMAP gives addresses inside the volume, and
  of a packed file not its length). Packed files are then measured on the
  device (`open_volume_direct`). Own Backup moves the data itself
  (`crates/refresh/src/btrfs*.rs`); `refresh` here still refuses btrfs.
- `src/sys/linux.rs`, `src/sys/unix.rs` (2026-12-26, NTFS on Linux): the
  attributes that the driver `ntfs3` gives of a file (`ntfs_attributes`) — it
  does not tell the places of packed files, and warns in the kernel log for
  each one asked. Data inside the record of a file gets no place on the disk
  (`layout`; the driver gives 0). The lease of `has_other_writers` signals with SIGURG: the
  usual SIGIO ends the process when another program opens the file in that
  moment. Own Backup writes such files anew itself
  (`crates/refresh/src/in_place.rs`).
- `src/control.rs`, `src/scan.rs`, `src/refresh.rs` (2026-12-27): the observer is
  told the path and size of each file before it is taken up
  (`DiskEvent::File`), for the window to name it.
- `src/control.rs`, `src/sys/windows/relocation.rs`, `src/sys/linux.rs` (2026-12-27):
  the observer is told where the next piece of a file is moved from and to
  (`DiskEvent::Moving`), before the move; on Linux the place is that of the blocks set
  aside in the donor file.
- Tests for the observer in `src/control.rs`, `src/progress.rs`,
  `src/reader.rs` and `src/refresh/file_tests.rs`; the new fields in
  `src/gui_messages_tests.rs` and in a test of `src/verify.rs`.

Review notes (2026-12-25, `.ai/PLAN.md`, section 6в): the Windows code paths
were read in full; the upstream VHDX safety test passed on the owner's
machine except for one timing-dependent `verify` expectation. Own Backup's
service has `SeRestorePrivilege` enabled process-wide; refresh must run on a
thread without it, or the admission of files differs from what upstream
tested.

Update this copy by cloning a newer tag, copying the same files, applying
these changes again and running
`scripts/vendor-ssd-refresh.py <clone> <tag>`; then put the new version,
commit and list of changed files into `scripts/check-vendor.py` and run it
with `--ssd-refresh-clone <clone>`. Read the upstream changes before taking
them: this code moves the user's files.
