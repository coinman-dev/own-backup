//! What Linux is asked about a volume beside what the ssd-refresh library
//! asks: which places of it are in use, an identity that survives a restart,
//! and what its drives say about their health. On Windows the library does
//! all of it.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use own_backup_common::linux_block::{base_disks, split_dev, SYS_CLASS_BLOCK};
use ssd_refresh::SmartStatus;

use crate::scan::Health;

/// The places of a volume that are in use: its size in bytes, and each
/// place's start and length.
pub(crate) struct Usage {
    pub total: u64,
    pub used: Vec<(u64, u64)>,
}

/// One record of `FS_IOC_GETFSMAP`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct FsMap {
    device: u32,
    flags: u32,
    physical: u64,
    owner: u64,
    offset: u64,
    length: u64,
    reserved: [u64; 3],
}

const RECORDS: usize = 1024;

#[repr(C)]
struct FsMapHead {
    iflags: u32,
    oflags: u32,
    count: u32,
    entries: u32,
    reserved: [u64; 6],
    keys: [FsMap; 2],
    records: [FsMap; RECORDS],
}

/// `_IOWR('X', 59, struct fsmap_head)`, the head without its records.
const FS_IOC_GETFSMAP: u32 = 0xC0C0_583B;
const FMR_OF_SPECIAL_OWNER: u32 = 0x10;
const FMR_OF_LAST: u32 = 0x20;
const FMR_OWN_FREE: u64 = 1;

/// What is in use on the volume at `root`: ext4 keeps no bitmap to read, but
/// answers for its whole device with a list of what each place is.
pub(crate) fn usage(root: &Path) -> io::Result<Usage> {
    if let Some(usage) = crate::in_place::usage(root) {
        return usage;
    }
    let folder = File::open(root)?;
    if crate::btrfs::is_btrfs(&folder) {
        let (_, total) = crate::btrfs::device(root).ok_or(io::ErrorKind::Unsupported)?;
        let used = crate::btrfs::used_places(&folder, &crate::btrfs::chunks(&folder)?)?;
        return Ok(Usage { total, used });
    }
    let (major, minor) = split_dev(folder.metadata()?.dev());
    // The kernel's encoding of the number in 32 bits.
    let device = (minor & 0xFF) | (major << 8) | ((minor & !0xFF) << 12);
    let mut head: Box<FsMapHead> = Box::new(FsMapHead {
        iflags: 0,
        oflags: 0,
        count: RECORDS as u32,
        entries: 0,
        reserved: [0; 6],
        keys: [
            FsMap::default(),
            FsMap {
                device: u32::MAX,
                flags: u32::MAX,
                physical: u64::MAX,
                owner: u64::MAX,
                offset: u64::MAX,
                length: 0,
                reserved: [0; 3],
            },
        ],
        records: [FsMap::default(); RECORDS],
    });
    let mut records = Vec::new();
    loop {
        // SAFETY: the head tells how many records there is room for.
        if unsafe { libc::ioctl(folder.as_raw_fd(), FS_IOC_GETFSMAP as _, &mut *head) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let got = &head.records[..(head.entries as usize).min(RECORDS)];
        let Some(last) = got.last().copied() else { break };
        // The journal may be on a device of its own.
        records.extend(got.iter().filter(|r| r.device == device));
        if last.flags & FMR_OF_LAST != 0 || last == head.keys[0] {
            break;
        }
        head.keys[0] = last;
    }
    let size = Path::new("/sys/dev/block").join(format!("{major}:{minor}/size"));
    let sectors = std::fs::read_to_string(size).ok().and_then(|s| s.trim().parse::<u64>().ok());
    Ok(usage_of(&records, sectors.unwrap_or(0) * 512))
}

/// The list names every free place, but not everything that is in use (a
/// group of blocks that nothing was ever freed in can be missing), so what is
/// not free up to its end is in use.
fn usage_of(records: &[FsMap], device_bytes: u64) -> Usage {
    let mut used: Vec<(u64, u64)> = Vec::new();
    let mut at = 0;
    for r in records {
        let end = r.physical.saturating_add(r.length);
        let free = r.flags & FMR_OF_SPECIAL_OWNER != 0 && r.owner == FMR_OWN_FREE;
        let taken = if free { r.physical } else { end };
        if taken > at {
            match used.last_mut() {
                Some((start, len)) if *start + *len == at => *len += taken - at,
                _ => used.push((at, taken - at)),
            }
        }
        at = at.max(end);
    }
    Usage { total: device_bytes.max(at), used }
}

/// The identity of the file system at `root`: ext4 makes it from its UUID,
/// NTFS has a number of its own.
/// Its device number, which the library goes by, belongs to another volume
/// after a restart.
pub(crate) fn serial(root: &Path) -> io::Result<u64> {
    if let Some(serial) = crate::in_place::serial(root) {
        return serial;
    }
    let path = std::ffi::CString::new(root.as_os_str().as_bytes())?;
    // SAFETY: plain data, filled by the call.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path ends with NUL.
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(s.f_fsid as u64)
}

/// The kernel's name of the device mounted at `root` (`nvme0n1p2`, `dm-0`).
pub fn device_name(root: &Path) -> Option<String> {
    let (major, minor) = split_dev(std::fs::metadata(root).ok()?.dev());
    if major == 0 {
        return crate::btrfs::device_name(root);
    }
    let link = std::fs::read_link(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

/// What the drives under the volume at `root` say about their health: that of
/// the one that fails, if one does. "Healthy" is said only when each says so.
pub(crate) fn health(root: &Path) -> Health {
    let sys = Path::new(SYS_CLASS_BLOCK);
    let disks = device_name(root).map(|n| base_disks(sys, &n)).unwrap_or_default();
    let mut worst: Option<Health> = None;
    for disk in &disks {
        let model = std::fs::read_to_string(sys.join(disk).join("device/model")).ok();
        let model = model.map(|m| m.split_whitespace().collect::<Vec<_>>().join(" "));
        let now = Health::of(&drive_status(disk), model.as_deref());
        let rank = |h: &Health| ["healthy", "unknown", "failing"].iter().position(|s| *s == h.status);
        if worst.as_ref().is_none_or(|w| rank(&now) > rank(w)) {
            worst = Some(now);
        }
    }
    worst.unwrap_or_else(|| Health::of(&SmartStatus::Unknown("no drive was found".into()), None))
}

fn drive_status(disk: &str) -> SmartStatus {
    let asked = File::open(Path::new("/dev").join(disk)).and_then(|f| {
        if disk.starts_with("nvme") {
            nvme_warning(&f).map(nvme_status)
        } else {
            ata_answer(&f).map(|sense| ata_status(&sense))
        }
    });
    asked.unwrap_or_else(|e| SmartStatus::Unknown(format!("{disk}: {e}")))
}

/// Byte 0 of the NVMe health log: `critical warning`.
fn nvme_warning(drive: &File) -> io::Result<u8> {
    #[repr(C)]
    #[derive(Default)]
    struct Command {
        opcode: u8,
        flags: u8,
        reserved: u16,
        nsid: u32,
        cdw2: u32,
        cdw3: u32,
        metadata: u64,
        addr: u64,
        metadata_len: u32,
        data_len: u32,
        cdw10: u32,
        cdw11_15: [u32; 5],
        timeout_ms: u32,
        result: u32,
    }
    const NVME_IOCTL_ADMIN_CMD: u32 = 0xC048_4E41;
    let mut log = [0u8; 512];
    let mut command = Command {
        opcode: 0x02, // Get Log Page
        nsid: u32::MAX,
        addr: log.as_mut_ptr() as u64,
        data_len: log.len() as u32,
        cdw10: ((log.len() as u32 / 4 - 1) << 16) | 0x02, // SMART / Health Information
        timeout_ms: 5000,
        ..Default::default()
    };
    // SAFETY: the command points at `log`, which lives past the call.
    match unsafe { libc::ioctl(drive.as_raw_fd(), NVME_IOCTL_ADMIN_CMD as _, &mut command) } {
        0 => Ok(log[0]),
        n if n < 0 => Err(io::Error::last_os_error()),
        status => Err(io::Error::other(format!("NVMe status {status:#x}"))),
    }
}

/// As on Windows: any critical warning is a drive that fails.
fn nvme_status(warning: u8) -> SmartStatus {
    match warning {
        0 => SmartStatus::Healthy,
        w => SmartStatus::Failing(format!("NVMe critical warning: 0x{w:02x}")),
    }
}

/// The answer of a SATA drive to `SMART RETURN STATUS`, a command without
/// data: the registers, in the sense data of the SCSI layer.
fn ata_answer(drive: &File) -> io::Result<[u8; 32]> {
    #[repr(C)]
    struct SgIo {
        interface_id: libc::c_int,
        direction: libc::c_int,
        cmd_len: u8,
        sense_max: u8,
        iovec_count: u16,
        data_len: u32,
        data: *mut u8,
        cmd: *const u8,
        sense: *mut u8,
        timeout_ms: u32,
        flags: u32,
        pack_id: libc::c_int,
        user: *mut u8,
        status: u8,
        masked_status: u8,
        msg_status: u8,
        sense_len: u8,
        host_status: u16,
        driver_status: u16,
        resid: libc::c_int,
        duration: u32,
        info: u32,
    }
    const SG_IO: u32 = 0x2285;
    const SG_DXFER_NONE: libc::c_int = -1;
    // ATA PASS-THROUGH (16), no data, the registers wanted back.
    let mut cdb = [0u8; 16];
    (cdb[0], cdb[1], cdb[2]) = (0x85, 3 << 1, 0x20);
    (cdb[4], cdb[10], cdb[12], cdb[14]) = (0xDA, 0x4F, 0xC2, 0xB0);
    let mut sense = [0u8; 32];
    // SAFETY: plain data; null pointers where nothing is given.
    let mut io: SgIo = unsafe { std::mem::zeroed() };
    io.interface_id = 'S' as libc::c_int;
    io.direction = SG_DXFER_NONE;
    (io.cmd_len, io.cmd) = (cdb.len() as u8, cdb.as_ptr());
    (io.sense_max, io.sense) = (sense.len() as u8, sense.as_mut_ptr());
    io.timeout_ms = 5000;
    // SAFETY: the command and the sense buffer live past the call.
    if unsafe { libc::ioctl(drive.as_raw_fd(), SG_IO as _, &mut io) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if io.host_status != 0 {
        return Err(io::Error::other(format!("host status {:#x}", io.host_status)));
    }
    Ok(sense)
}

fn ata_status(sense: &[u8; 32]) -> SmartStatus {
    let registers = match sense[0] & 0x7F {
        // Descriptors: that of the ATA registers comes first.
        0x72 if sense[8] == 0x09 => (sense[8 + 9], sense[8 + 11]),
        0x70 => (sense[10], sense[11]),
        _ => (0, 0),
    };
    match registers {
        (0x4F, 0xC2) => SmartStatus::Healthy,
        (0xF4, 0x2C) => SmartStatus::Failing("SMART: the drive says that it will fail".into()),
        _ => SmartStatus::Unknown("the drive did not answer SMART RETURN STATUS".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structures_are_those_of_the_kernel() {
        assert_eq!(std::mem::size_of::<FsMap>(), 64);
        assert_eq!(std::mem::size_of::<FsMapHead>(), 192 + 64 * RECORDS);
        assert_eq!(std::mem::offset_of!(FsMapHead, records), 192);
    }

    #[test]
    fn what_is_not_free_is_in_use() {
        let record = |physical: u64, length, free| FsMap {
            physical,
            length,
            flags: if free { FMR_OF_SPECIAL_OWNER } else { 0 },
            owner: if free { FMR_OWN_FREE } else { 0 },
            ..Default::default()
        };
        // 0-10 metadata, 10-30 free, 30-50 not named at all, 50-60 free,
        // 60-70 and 70-80 files; the device goes on to 100.
        let records = [
            record(0, 10, false),
            record(10, 20, true),
            record(50, 10, true),
            record(60, 10, false),
            record(70, 10, false),
        ];
        let u = usage_of(&records, 100);
        assert_eq!((u.total, u.used), (100, vec![(0, 10), (30, 20), (60, 20)]));
        let special = FsMap { flags: FMR_OF_SPECIAL_OWNER, owner: 7, ..record(0, 5, false) };
        assert_eq!(usage_of(&[special], 5).used, [(0, 5)], "a special owner that is not free space");
        assert!(usage_of(&[], 8).used.is_empty());
    }

    #[test]
    fn a_drive_that_fails_is_told_from_one_that_is_well() {
        assert_eq!(nvme_status(0), SmartStatus::Healthy);
        assert!(matches!(nvme_status(4), SmartStatus::Failing(w) if w.contains("0x04")));
        let mut sense = [0u8; 32];
        (sense[0], sense[8], sense[9]) = (0x72, 0x09, 0x0C);
        assert!(matches!(ata_status(&sense), SmartStatus::Unknown(_)));
        (sense[17], sense[19]) = (0x4F, 0xC2);
        assert_eq!(ata_status(&sense), SmartStatus::Healthy);
        (sense[17], sense[19]) = (0xF4, 0x2C);
        assert!(matches!(ata_status(&sense), SmartStatus::Failing(_)));
        let mut fixed = [0u8; 32];
        (fixed[0], fixed[10], fixed[11]) = (0xF0, 0x4F, 0xC2);
        assert_eq!(ata_status(&fixed), SmartStatus::Healthy);
        assert!(matches!(ata_status(&[0; 32]), SmartStatus::Unknown(_)));
    }

    /// The volume at `OB_SSD_PROBE_ROOT`: prints what is asked here.
    #[test]
    #[ignore = "native: reads a volume of this machine; its drive's health needs root"]
    fn native_volume() {
        let root = std::env::var("OB_SSD_PROBE_ROOT").unwrap_or_else(|_| "/".into());
        let root = Path::new(&root);
        println!("SERIAL {:x?}", serial(root));
        println!("HEALTH {:?}", health(root));
        let u = usage(root).unwrap();
        let used: u64 = u.used.iter().map(|x| x.1).sum();
        println!("USAGE {} of {} MiB in {} places", used >> 20, u.total >> 20, u.used.len());
        assert!(used > 0 && used <= u.total);
    }

    /// Real moves in `OB_SSD_MOVE_DIR`, an empty folder of an ext4 volume, as
    /// root: plain, small, fragmented and sparse files, one with two names,
    /// one that is read-only, one with a folder mounted over again; and those
    /// that must stay: open for writing, a program that runs, protected by
    /// `chattr`. Everything is moved that may be, every byte and every time is
    /// what it was; stopped in the middle, it goes on.
    #[test]
    #[ignore = "native: moves files, needs root and an empty folder on ext4"]
    fn files_are_moved_and_keep_their_data() {
        use crate::refresh::{kept_files, prepare, recall, run};
        use crate::scan::{self, Progress, Settings};
        use ssd_refresh::sys;
        use std::collections::BTreeMap;
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        let Ok(dir) = std::env::var("OB_SSD_MOVE_DIR") else { return };
        let dir = PathBuf::from(dir);
        let data = dir.join("data");
        std::fs::create_dir(&data).unwrap();
        let mut state = 7u64;
        let mut noise = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    (state >> 56) as u8
                })
                .collect()
        };
        let put = |name: &str, bytes: &[u8]| {
            let mut f = File::create(data.join(name)).unwrap();
            f.write_all(bytes).unwrap();
            f.sync_all().unwrap();
        };
        put("large.bin", &noise(100 << 20));
        (0..200).for_each(|i| put(&format!("small{i}.bin"), &noise(5000 + i * 700)));
        // Two files that grow in turn: neither lies in one piece.
        {
            let mut two = ["odd.bin", "even.bin"].map(|n| File::create(data.join(n)).unwrap());
            for _ in 0..200 {
                for f in &mut two {
                    f.write_all(&noise(100_000)).unwrap();
                    f.sync_all().unwrap();
                }
            }
        }
        {
            let mut f = File::create(data.join("sparse.bin")).unwrap();
            f.write_all(&noise(3 << 20)).unwrap();
            f.seek(SeekFrom::Start(50 << 20)).unwrap();
            f.write_all(&noise(3 << 20)).unwrap();
            f.set_len(70 << 20).unwrap();
            f.sync_all().unwrap();
        }
        for name in ["read-only.bin", "held.bin", "immutable.bin", "append.bin", "names.bin"] {
            put(name, &noise(2 << 20));
        }
        std::fs::set_permissions(data.join("read-only.bin"), PermissionsExt::from_mode(0o400)).unwrap();
        std::fs::hard_link(data.join("names.bin"), data.join("names2.bin")).unwrap();
        std::os::unix::fs::symlink(data.join("large.bin"), data.join("link.bin")).unwrap();
        let tool = |args: &[&std::ffi::OsStr]| {
            let out = std::process::Command::new(args[0]).args(&args[1..]).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        tool(&["chattr".as_ref(), "+i".as_ref(), data.join("immutable.bin").as_ref()]);
        tool(&["chattr".as_ref(), "+a".as_ref(), data.join("append.bin").as_ref()]);
        let sleep = data.join("sleep");
        std::fs::write(&sleep, std::fs::read(std::fs::canonicalize("/usr/bin/sleep").unwrap()).unwrap()).unwrap();
        std::fs::set_permissions(&sleep, PermissionsExt::from_mode(0o755)).unwrap();
        // The same files once more, at another place of the same volume.
        let twice = data.join("twice");
        std::fs::create_dir_all(&twice).unwrap();
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        std::fs::write(dir.join("inner/once.bin"), noise(1 << 20)).unwrap();
        std::fs::create_dir_all(data.join("inner")).unwrap();
        std::fs::write(data.join("inner/once.bin"), noise(1 << 20)).unwrap();
        tool(&["mount".as_ref(), "--bind".as_ref(), data.join("inner").as_ref(), twice.as_ref()]);
        tool(&["sync".as_ref()]);
        let mut running = std::process::Command::new(&sleep).arg("600").spawn().unwrap();

        let vol = sys::volume(&data).unwrap();
        // Path: its bytes from the disk, its times and its places.
        type Seen = BTreeMap<PathBuf, (Vec<u8>, (i64, i64, i64, i64), Vec<u64>)>;
        let look = || -> Seen {
            std::fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
            let mut dirs = vec![data.clone()];
            let mut all = Seen::new();
            while let Some(d) = dirs.pop() {
                for path in std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path()) {
                    let m = std::fs::symlink_metadata(&path).unwrap();
                    if m.is_dir() {
                        dirs.push(path);
                    } else if m.is_file() {
                        let f = sys::open_meta(&path).unwrap();
                        let places = sys::layout(&f, &sys::meta(&f).unwrap(), vol.block).unwrap();
                        let places = places.on_disk().filter_map(|e| e.physical).collect();
                        let times = (m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
                        all.insert(path.clone(), (std::fs::read(&path).unwrap(), times, places));
                    }
                }
            }
            all
        };
        let before = look();

        let report = dir.join("scan.csv");
        let found = scan::run(&data, &report, &Settings::default(), &|| false, None, Arc::new(|_| {})).unwrap();
        println!("SCAN {found:?}");
        assert_eq!((found.error_files, found.compressed_files), (0, 0));

        prepare();
        let log = dir.join("move.csv");
        let map = Arc::new(Mutex::new(scan::volume_map(&data).unwrap()));
        let used = map.lock().unwrap().snapshot().totals.used;
        let held = File::options().write(true).open(data.join("held.bin")).unwrap();
        // Stopped after a while, and continued: the large file is among the
        // first, so the stop comes in the middle of one.
        let moved = Arc::new(Mutex::new(0u64));
        let seen = moved.clone();
        let stop = move || *moved.lock().unwrap() > 40 << 20;
        let on_progress = Arc::new(move |p: Progress| *seen.lock().unwrap() = p.bytes_done);
        let first = run(&data, &report, &log, false, true, &stop, Some(map.clone()), on_progress).unwrap();
        println!("STOPPED {first:?}");
        let same = |now: &Seen| {
            assert!(before.keys().eq(now.keys()));
            for (path, (bytes, times, _)) in &before {
                assert!(*bytes == now[path].0, "other data in {}", path.display());
                assert_eq!(*times, now[path].1, "the times of {}", path.display());
            }
        };
        same(&look());
        let start = Instant::now();
        let s = run(&data, &report, &log, true, true, &|| false, Some(map.clone()), Arc::new(|_| {})).unwrap();
        println!("DONE in {:.1} s {s:?}", start.elapsed().as_secs_f64());
        let kept: Vec<_> = kept_files(&log).unwrap().into_iter().map(|k| (k.path, k.reason, k.detail)).collect();
        println!("KEPT {kept:?}");
        drop(held);
        let _ = (running.kill(), running.wait());
        let after = look();
        same(&after);
        let stayed: Vec<String> = before
            .iter()
            .filter(|(path, (_, _, places))| places.iter().any(|p| after[*path].2.contains(p)))
            .map(|(path, _)| path.strip_prefix(&data).unwrap().to_string_lossy().into_owned())
            .collect();
        println!("STAYED {stayed:?}");
        assert!(s.damaged.is_empty() && !s.kept.contains_key("failed"), "{s:?}");
        let why = |name: &str| {
            let of = kept.iter().find(|k| k.0.ends_with(name)).unwrap_or_else(|| panic!("{name} was moved"));
            of.1.clone()
        };
        assert_eq!((why("held.bin"), why("/sleep")), ("busy".into(), "busy".into()));
        assert_eq!((why("immutable.bin"), why("append.bin")), ("protected".into(), "protected".into()));
        for name in ["held.bin", "immutable.bin", "append.bin", "sleep"] {
            assert!(stayed.iter().any(|s| s == name), "{name}");
        }
        // Beside them the files with two names, which the library leaves, and
        // the rest of the large one, when it read fast after the stop.
        assert!(stayed.len() <= 7, "{stayed:?}");
        let t = map.lock().unwrap().snapshot().totals;
        println!("MAP used {used} -> {t:?}");
        assert!(t.moved > 80 << 20);
        assert!((t.used + t.moved + t.still_slow).abs_diff(used) < 4 << 20, "nothing is lost or counted twice");
        let again = recall(&data, &report, Some(&log), Duration::from_secs(60)).unwrap().snapshot().totals;
        println!("RECALLED {again:?}");
        assert!((again.used + again.ok + again.moved + again.still_slow).abs_diff(used) < 4 << 20);
        tool(&["umount".as_ref(), twice.as_ref()]);
        println!("MOVE-OK");
    }
}
