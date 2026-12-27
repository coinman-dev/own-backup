//! Linux: O_DIRECT reads, FIEMAP layouts, and ext4 moves with EXT4_IOC_MOVE_EXT (the API e4defrag uses).

use super::{MoveStats, RelocOptions};
use crate::common::{Extent, Layout, Meta, Priority, VolumeInfo};
use crate::control::Control;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};

const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
const EXT4_IOC_MOVE_EXT: libc::c_ulong = 0xC028_660F;

const FIEMAP_EXTENT_UNKNOWN: u32 = 0x2;
const FIEMAP_EXTENT_DELALLOC: u32 = 0x4;
const FIEMAP_EXTENT_ENCODED: u32 = 0x8;
const FIEMAP_EXTENT_DATA_ENCRYPTED: u32 = 0x80;
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x200;
const FIEMAP_EXTENT_DATA_TAIL: u32 = 0x400;
const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x800;
const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
const FIEMAP_EXTENT_LAST: u32 = 0x1;

#[repr(C)]
struct MoveExtent {
    reserved: u32,
    donor_fd: u32,
    orig_start: u64,
    donor_start: u64,
    len: u64,
    moved_len: u64,
}

/// Own Backup: open a regular file, and nothing else that has come to be at its path since the
/// folder was read. The service runs as root and the paths are in folders of every user: a
/// symbolic link put in place of a file or of a folder above it could lead to a device that acts
/// when it is opened (/dev/watchdog restarts the computer), and a FIFO would block forever.
/// No link is followed (the walk of the folders follows none either), no open waits.
///
/// Folder by folder, not with `openat2`: systemd answers ENOSYS to that in a service that has
/// `RestrictSUIDSGID`, as Own Backup's has.
pub fn open_plain(p: &Path, flags: libc::c_int) -> io::Result<File> {
    let at = |folder: libc::c_int, name: &std::ffi::OsStr, flags: libc::c_int| {
        let name = CString::new(name.as_bytes())?;
        // SAFETY: the name ends with NUL.
        let fd = unsafe {
            libc::openat(
                folder,
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns.
        Ok(unsafe { File::from_raw_fd(fd) })
    };
    let not_a_file = || io::Error::other("this is not a regular file now");
    let name = p.file_name().ok_or_else(not_a_file)?;
    let mut folder: Option<File> = None;
    for part in p.parent().into_iter().flat_map(Path::components) {
        let above = folder.as_ref().map_or(libc::AT_FDCWD, |f| f.as_raw_fd());
        folder = Some(at(above, part.as_os_str(), libc::O_PATH | libc::O_DIRECTORY)?);
    }
    let above = folder.as_ref().map_or(libc::AT_FDCWD, |f| f.as_raw_fd());
    let file = at(above, name, flags | libc::O_NONBLOCK | libc::O_NOCTTY)?;
    if !file.metadata()?.is_file() {
        return Err(not_a_file());
    }
    Ok(file)
}

/// Own Backup: whether a move may open the file for writing, asked before the read that a slow
/// file needs minutes for. Not a program that runs now (`ExecutableFileBusy`), not a file that
/// `chattr` made immutable.
pub fn move_access(p: &Path) -> io::Result<()> {
    open_plain(p, libc::O_RDWR).map(drop)
}

/// Returns the read handle and its effective cache mode.
pub fn open_direct(p: &Path) -> io::Result<super::ReadHandle> {
    let direct = match open_plain(p, libc::O_DIRECT | libc::O_NOATIME) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => open_plain(p, libc::O_DIRECT),
        result => result,
    };
    match direct {
        Ok(file) => Ok(super::ReadHandle {
            file,
            cached: false,
        }),
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(super::ReadHandle {
            file: open_plain(p, 0)?,
            cached: true,
        }),
        Err(e) => Err(e),
    }
}

/// Own Backup: which signal tells the holder of a lease that another program waits for it.
pub const F_SETSIG: libc::c_int = 10;

/// Uses a read lease to detect writers: F_SETLEASE(F_RDLCK) fails with EAGAIN while anyone has the
/// file open for writing. The lease is released at once.
pub fn has_other_writers(p: &Path) -> Option<bool> {
    let f = open_plain(p, 0).ok()?;
    // Own Backup: a program that opens the file for writing in this moment makes the kernel send
    // SIGIO to the holder of the lease, which ends a process that does not expect it. SIGURG is
    // ignored by default.
    unsafe { libc::fcntl(f.as_raw_fd(), F_SETSIG, libc::SIGURG) };
    let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) };
    if r == 0 {
        unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
        return Some(false);
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::EAGAIN) => Some(true),
        _ => None,
    }
}

/// Own Backup: a file system whose files FIEMAP does not place on the disk (btrfs, exFAT, FAT), or
/// that has a device number for each subvolume (btrfs). The program that knows it answers.
pub struct Subvolumes {
    /// More folders to walk, when the whole volume at `root` is scanned.
    pub roots: fn(root: &Path) -> Vec<PathBuf>,
    /// The walk goes on into this folder, though its device number is another.
    pub enter: fn(root: &Path, folder: &Path) -> bool,
    /// The places of a file; `None`: ask FIEMAP.
    pub layout: fn(&File, &Meta) -> Option<io::Result<Layout>>,
}

pub static SUBVOLUMES: std::sync::OnceLock<Subvolumes> = std::sync::OnceLock::new();

pub fn more_roots(root: &Path) -> Vec<PathBuf> {
    SUBVOLUMES.get().map_or_else(Vec::new, |s| (s.roots)(root))
}

pub fn enter(root: &Path, folder: &Path) -> bool {
    SUBVOLUMES.get().is_some_and(|s| (s.enter)(root, folder))
}

/// Own Backup: the device under a btrfs, for the packed data of its compressed files.
pub fn open_volume_direct(vol: &VolumeInfo) -> io::Result<super::ReadHandle> {
    if vol.fs != "btrfs" || SUBVOLUMES.get().is_none() {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(&vol.device)?;
    Ok(super::ReadHandle {
        file,
        cached: false,
    })
}

/// Own Backup: what NTFS says of a file (the driver ntfs3 gives its attributes as four bytes).
/// Other file systems have no such attribute.
pub fn ntfs_attributes(f: &File, m: &mut Meta) {
    let mut bytes = [0u8; 4];
    // SAFETY: the name ends with NUL, the length is that of the buffer.
    let got = unsafe {
        libc::fgetxattr(
            f.as_raw_fd(),
            c"system.ntfs_attrib".as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if got != 4 {
        return;
    }
    let has = |bit: u32| u32::from_le_bytes(bytes) & bit != 0;
    m.sparse = has(0x200);
    // A regular file with a reparse point: packed by Windows itself (WOF), or in a cloud.
    m.reparse = has(0x400);
    m.compressed = has(0x800);
    m.encrypted = has(0x4000);
}

pub fn layout(f: &File, m: &Meta, _block: u64) -> io::Result<Layout> {
    layout_with(f, m, FIEMAP_EXTENT_UNWRITTEN)
}

/// Own Backup: the places set aside for `[offset, offset + len)` of a donor file, nothing being
/// written there yet. For the disk map alone: none when they cannot be told.
fn donor_places(donor: &File, offset: u64, len: u64) -> Vec<(u64, u64)> {
    let layout = super::meta(donor).and_then(|m| layout_with(donor, &m, 0));
    let places = layout.iter().flat_map(|l| l.on_disk());
    places
        .filter_map(|e| {
            let from = e.logical.max(offset);
            let left = (e.logical + e.len).min(offset + len).checked_sub(from)?;
            Some((e.physical? + (from - e.logical), left))
        })
        .collect()
}

/// `placeless`: the flags of an extent, besides the usual, that leave it without a place.
fn layout_with(f: &File, m: &Meta, placeless: u32) -> io::Result<Layout> {
    // Own Backup: ntfs3 does not tell the places of these, and writes a warning to the kernel log
    // for each one that is asked.
    if m.compressed || m.reparse {
        return Ok(Layout {
            compressed: m.compressed,
            ..Default::default()
        });
    }
    if let Some(l) = SUBVOLUMES.get().and_then(|s| (s.layout)(f, m)) {
        return l;
    }
    let mut l = Layout {
        known: true,
        ..Default::default()
    };
    const N: usize = 256;
    let mut buf = vec![0u64; (32 + N * 56) / 8];
    let mut start = 0u64;
    loop {
        buf.iter_mut().for_each(|x| *x = 0);
        let b = buf.as_mut_ptr() as *mut u8;
        unsafe {
            *(b as *mut u64) = start;
            *(b.add(8) as *mut u64) = u64::MAX - start;
            *(b.add(24) as *mut u32) = N as u32; // fm_extent_count
        }
        if unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_FIEMAP as _, b) } != 0 {
            let e = io::Error::last_os_error();
            if matches!(
                e.raw_os_error(),
                Some(libc::EOPNOTSUPP) | Some(libc::ENOTTY)
            ) {
                return Ok(Layout {
                    known: false,
                    ..Default::default()
                });
            }
            return Err(e);
        }
        let mapped = unsafe { *(b.add(20) as *const u32) } as usize;
        if mapped == 0 {
            if m.size > 0 && l.extents.is_empty() && start == 0 {
                // no extents at all: the whole file is a hole
            }
            return Ok(l);
        }
        let mut last = false;
        for i in 0..mapped {
            let e = unsafe { b.add(32 + i * 56) };
            let (logical, physical, len, flags) = unsafe {
                (
                    *(e as *const u64),
                    *(e.add(8) as *const u64),
                    *(e.add(16) as *const u64),
                    *(e.add(40) as *const u32),
                )
            };
            if flags & (FIEMAP_EXTENT_DATA_INLINE | FIEMAP_EXTENT_DATA_TAIL) != 0 {
                l.inline = true;
            }
            if flags & FIEMAP_EXTENT_ENCODED != 0 {
                l.compressed = true;
            }
            if flags & FIEMAP_EXTENT_SHARED != 0 {
                l.shared = true;
            }
            if flags & FIEMAP_EXTENT_DATA_ENCRYPTED != 0 {
                l.encrypted = true;
            }
            // Own Backup: data inside the record of the file has no place of its own; ntfs3 gives 0.
            let no_phys = flags
                & (FIEMAP_EXTENT_UNKNOWN
                    | FIEMAP_EXTENT_DELALLOC
                    | placeless
                    | FIEMAP_EXTENT_DATA_INLINE)
                != 0;
            l.extents.push(Extent {
                logical,
                len,
                physical: (!no_phys).then_some(physical),
            });
            start = logical + len;
            last = flags & FIEMAP_EXTENT_LAST != 0;
        }
        if last || mapped < N {
            return Ok(l);
        }
    }
}

/// I/O priority of this thread (ioprio_set).
pub fn set_thread_io_priority(p: Priority) {
    let prio = match p {
        Priority::VeryLow => 3 << 13,      // IOPRIO_CLASS_IDLE
        Priority::Low => (2 << 13) | 7,    // best effort, lowest level
        Priority::Normal => (2 << 13) | 4, // best effort, default level
    };
    unsafe { libc::syscall(libc::SYS_ioprio_set, 1, 0, prio) };
}

pub struct ThreadIoPriorityGuard {
    previous: i64,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl ThreadIoPriorityGuard {
    pub fn new(priority: Priority) -> Self {
        let previous = unsafe { libc::syscall(libc::SYS_ioprio_get, 1, 0) } as i64;
        if previous >= 0 {
            set_thread_io_priority(priority);
        }
        Self {
            previous,
            _thread: std::marker::PhantomData,
        }
    }
}

impl Drop for ThreadIoPriorityGuard {
    fn drop(&mut self) {
        if self.previous >= 0 {
            unsafe {
                libc::syscall(libc::SYS_ioprio_set, 1, 0, self.previous as libc::c_int);
            }
        }
    }
}

fn fs_name(t: i64) -> String {
    match t {
        0xEF53 => "ext4".into(), // shared by ext2/3/4; only ext4 supports MOVE_EXT, which the move itself checks
        0x9123_683E => "btrfs".into(),
        0x5846_5342 => "xfs".into(),
        0x0102_1994 => "tmpfs".into(),
        0x6573_5546 => "fuse".into(),
        0x4d44 => "vfat".into(),
        0x2011_BAB0 => "exfat".into(),
        0x5346_544e => "ntfs".into(),
        0x7366_746e => "ntfs3".into(), // Own Backup
        x => format!("0x{x:x}"),
    }
}

pub fn volume(p: &Path) -> io::Result<VolumeInfo> {
    let abs = std::fs::canonicalize(p)?;
    let dev = std::fs::metadata(&abs)?.dev();
    // walk up until the parent is on another device: that is the mount point
    let mut root = if abs.is_dir() {
        abs.clone()
    } else {
        abs.parent().unwrap_or(&abs).to_path_buf()
    };
    while let Some(parent) = root.parent() {
        if std::fs::metadata(parent)?.dev() != dev {
            break;
        }
        root = parent.to_path_buf();
    }
    let c = CString::new(root.as_os_str().as_bytes()).unwrap();
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let bs = s.f_bsize as u64;
    Ok(VolumeInfo {
        is_system: root == Path::new("/"),
        device: mount_source(&root).unwrap_or_default(),
        root,
        fs: fs_name(s.f_type as i64),
        block: bs,
        total_bytes: s.f_blocks as u64 * bs,
        free_bytes: s.f_bavail as u64 * bs,
        id: dev,
        health: Default::default(),
    })
}

fn mount_source(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let r = root.to_string_lossy();
    text.lines().rev().find_map(|line| {
        let f: Vec<&str> = line.split(' ').collect();
        let sep = f.iter().position(|x| *x == "-")?;
        (f.get(4)? == &r)
            .then(|| f.get(sep + 2).map(|s| s.to_string()))
            .flatten()
    })
}

pub fn refresh_check(v: &VolumeInfo) -> Result<(), String> {
    if v.fs != "ext4" {
        return Err(format!(
            "On Linux, the tool supports only ext4 at this time. This volume is {}.",
            v.fs
        ));
    }
    if !super::is_elevated() {
        return Err(format!(
            "The tool needs root to move data blocks. {}",
            super::ELEVATION_HINT
        ));
    }
    Ok(())
}

pub fn refresh_warnings(_v: &VolumeInfo) -> Vec<String> {
    vec![]
}

pub fn retrim_hint(v: &VolumeInfo) -> String {
    format!(
        "tell the SSD that the old places are free: sudo fstrim -v {}",
        v.root.display()
    )
}

/// Moves a file's data into new blocks preallocated in a temporary donor file, using EXT4_IOC_MOVE_EXT.
/// The kernel locks the file's pages and inode, so the move is consistent with other programs'
/// reads and writes and files in use are safe (this is how e4defrag works).
pub struct Relocator {
    root: PathBuf,
    block: u64,
    opt: RelocOptions,
}

fn check_move_identity(checked: (u64, u64), reopened: (u64, u64)) -> io::Result<()> {
    if checked != reopened {
        return Err(io::Error::other(
            "file identity changed before move; no blocks were moved",
        ));
    }
    Ok(())
}

impl Relocator {
    pub fn new(vol: &VolumeInfo, opt: &RelocOptions) -> io::Result<Relocator> {
        Ok(Relocator {
            root: vol.root.clone(),
            block: vol.block,
            opt: opt.clone(),
        })
    }

    pub fn relocate(
        &mut self,
        path: &Path,
        file: &File,
        layout: &Layout,
        ctl: &Control,
        st: &mut MoveStats,
        _log: &dyn Fn(&str),
    ) -> io::Result<bool> {
        let bs = self.block;
        // MOVE_EXT requires the original to be open for reading and writing; nothing is written here
        let orig = open_plain(path, libc::O_RDWR)?;
        let checked = file.metadata()?;
        let reopened = orig.metadata()?;
        check_move_identity(
            (checked.dev(), checked.ino()),
            (reopened.dev(), reopened.ino()),
        )?;
        let size = reopened.len();
        let c = CString::new(self.root.as_os_str().as_bytes()).unwrap();
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_TMPFILE | libc::O_RDWR, 0o600) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let donor = unsafe { File::from_raw_fd(fd) };
        donor.set_len(size)?;
        let max = (self.opt.max_chunk / bs).max(1);
        let mut failures = 0u64;
        for e in layout.on_disk() {
            let mut start = e.logical / bs;
            let end = (e.logical + e.len).div_ceil(bs);
            while start < end {
                if ctl.stopped() {
                    return Ok(false);
                }
                ctl.wait_while_paused();
                if ctl.stopped() {
                    return Ok(false);
                }
                let len = (end - start).min(max);
                read_ahead(&orig, start * bs, len * bs);
                if unsafe {
                    libc::fallocate(
                        donor.as_raw_fd(),
                        0,
                        (start * bs) as libc::off_t,
                        (len * bs) as libc::off_t,
                    )
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if ctl.wants_disk_events() {
                    ctl.disk_event(&crate::control::DiskEvent::Moving {
                        from: (
                            e.physical.unwrap_or(0) + (start * bs).saturating_sub(e.logical),
                            len * bs,
                        ),
                        to: &donor_places(&donor, start * bs, len * bs),
                    });
                }
                let mut me = MoveExtent {
                    reserved: 0,
                    donor_fd: donor.as_raw_fd() as u32,
                    orig_start: start,
                    donor_start: start,
                    len,
                    moved_len: 0,
                };
                let result =
                    unsafe { libc::ioctl(orig.as_raw_fd(), EXT4_IOC_MOVE_EXT as _, &mut me) };
                let error = (result != 0).then(io::Error::last_os_error);
                if error.is_none() && me.moved_len > 0 {
                    st.moved_bytes += me.moved_len * bs;
                    ctl.disk_event(&crate::control::DiskEvent::MovedPart {
                        bytes: me.moved_len * bs,
                    });
                    st.moves += 1;
                }
                // Free old blocks and unused allocation, also after a partial move or retry.
                release_donor_range(&donor, start * bs, len * bs)?;
                if let Some(err) = error {
                    // Own Backup: ext4 does not move such a file (no extents, encrypted, data in
                    // the journal), so it moved nothing of it.
                    if err.raw_os_error() == Some(libc::EOPNOTSUPP) {
                        return Err(io::Error::new(io::ErrorKind::Unsupported, err));
                    }
                    // A swap file that was turned on since the check.
                    if err.raw_os_error() == Some(libc::ETXTBSY) {
                        return Err(err);
                    }
                    failures += 1;
                    st.failures += 1;
                    if failures > 10
                        || !matches!(
                            err.raw_os_error(),
                            Some(libc::EBUSY) | Some(libc::EAGAIN) | Some(libc::EINTR)
                        )
                    {
                        return Err(err);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    continue;
                }
                if me.moved_len == 0 {
                    break; // after the end (the file became smaller during the move)
                }
                start += me.moved_len;
            }
        }
        Ok(true)
    }
}

/// Own Backup: have the data read into the page cache in large requests, many at a time. MOVE_EXT
/// copies through the cache, and what is not there it reads in small pieces (older kernels page by
/// page), waiting for each: from the slow places this is for, that takes long.
fn read_ahead(file: &File, offset: u64, len: u64) {
    // One call reads no more than the read-ahead window, whatever it is asked for.
    const STEP: u64 = 128 << 10;
    let mut at = offset;
    while at < offset + len {
        let n = STEP.min(offset + len - at);
        // SAFETY: advice about a descriptor that is open; a refusal changes nothing.
        unsafe {
            libc::posix_fadvise(
                file.as_raw_fd(),
                at as libc::off_t,
                n as libc::off_t,
                libc::POSIX_FADV_WILLNEED,
            )
        };
        at += n;
    }
}

fn release_donor_range(donor: &File, offset: u64, len: u64) -> io::Result<()> {
    if unsafe {
        libc::fallocate(
            donor.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            offset as libc::off_t,
            len as libc::off_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// How refresh moves data on this platform (shown before a refresh starts).
pub const MOVE_METHOD: &str =
    "EXT4_IOC_MOVE_EXT, the ext4 online defragmentation API used by e4defrag";

pub fn list_volumes() -> Vec<VolumeInfo> {
    if let Ok(v) = volume(Path::new("/")) {
        vec![v]
    } else {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::check_move_identity;

    #[test]
    fn unsupported_direct_reads_report_cached_mode() {
        let handle = super::open_direct(std::path::Path::new("/proc/version")).unwrap();
        assert!(handle.cached);
    }

    #[test]
    fn only_a_regular_file_at_its_own_path_is_opened() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let dir = dir.join(format!("ssd-open-plain-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("real")).unwrap();
        let file = dir.join("real/file");
        std::fs::write(&file, b"data").unwrap();
        assert!(super::open_plain(&file, 0).is_ok());
        assert!(super::move_access(&file).is_ok());
        // Neither the file nor a folder above it may be a link now.
        symlink(&file, dir.join("link")).unwrap();
        symlink(dir.join("real"), dir.join("folder")).unwrap();
        for path in [dir.join("link"), dir.join("folder/file")] {
            let error = super::open_plain(&path, 0).unwrap_err();
            let code = error.raw_os_error().unwrap();
            assert!([libc::ELOOP, libc::ENOTDIR].contains(&code), "{path:?}: {error}");
            assert!(super::open_direct(&path).is_err());
            assert_eq!(super::has_other_writers(&path), None);
        }
        // A FIFO without a writer: refused at once, not waited for.
        let fifo = dir.join("fifo");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(super::open_plain(&fifo, 0).is_err());
        assert!(super::open_plain(&dir, 0).is_err(), "a folder");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_program_that_runs_is_busy() {
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        let error = super::move_access(&program).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ExecutableFileBusy);
    }

    #[test]
    fn donor_ranges_release_blocks_without_root() {
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::unix::fs::MetadataExt;
        let path = std::env::temp_dir().join(format!("ssd-donor-punch-{}", std::process::id()));
        let mut donor = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let chunk = 1 << 20;
        donor.set_len(4 * chunk).unwrap();
        for i in 0..4 {
            donor.seek(SeekFrom::Start(i * chunk)).unwrap();
            donor.write_all(&vec![7; chunk as usize]).unwrap();
            donor.sync_all().unwrap();
            assert!(donor.metadata().unwrap().blocks() > 0);
            super::release_donor_range(&donor, i * chunk, chunk).unwrap();
            assert_eq!(donor.metadata().unwrap().len(), 4 * chunk);
            assert_eq!(donor.metadata().unwrap().blocks(), 0);
        }
        donor.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        donor.read_to_end(&mut bytes).unwrap();
        assert!(bytes.iter().all(|&b| b == 0));
        drop(donor);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn move_identity_accepts_the_checked_file() {
        assert!(check_move_identity((12, 34), (12, 34)).is_ok());
    }

    #[test]
    fn move_identity_rejects_a_different_inode() {
        let error = check_move_identity((12, 34), (12, 35)).unwrap_err();
        assert!(error.to_string().contains("no blocks were moved"));
    }

    #[test]
    fn move_identity_rejects_a_different_device() {
        assert!(check_move_identity((12, 34), (13, 34)).is_err());
    }
}
