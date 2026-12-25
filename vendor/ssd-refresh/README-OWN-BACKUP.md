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

Changes (2026-12-25):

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
- `src/sys/windows/relocation.rs`: `volume_usage` and `VolumeBitmap` — the
  volume bitmap that `Relocator` already reads, made public for the disk map
  (which clusters are in use before the scan reads anything).
- `src/csv.rs` (a test only): `resume_recovers_multiline_records_at_every_byte_boundary`
  retries for up to a second when the output lock is busy. On Linux the
  `flock` of the previous writer outlives its close while a parallel test
  spawns a process (the child holds the open file description until exec),
  and the test failed at random.
- Tests for the observer in `src/control.rs`, `src/progress.rs`,
  `src/reader.rs` and `src/refresh/file_tests.rs`.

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
