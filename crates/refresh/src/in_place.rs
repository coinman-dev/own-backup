//! The refresh on the file systems of Windows — NTFS (the kernel's driver
//! `ntfs3`), exFAT and FAT.
//!
//! Their drivers have no call that moves a file's data, as ext4 and btrfs do,
//! and none is needed: an SSD does not write over cells that hold data. What is
//! written to an address goes to fresh cells, whatever was there before. So
//! each piece of a slow file is read from the volume and written back to the
//! same place. No free space is needed, and an incremental copy finds nothing
//! new.
//!
//! It is written to the volume, not to the file. A write to the file would
//! change its times and the volume's own records, on a volume that a sleeping
//! Windows may believe to know. This way not one byte becomes another one.
//!
//! What was written must be what the file still holds, though programs go on
//! using the volume:
//! - The file is held by a read lease of the kernel. It is given only while
//!   nobody has the file open for writing, and who wants to write (or cut it
//!   short) waits until the lease is given back: after the piece in work.
//!   Reading goes on. A file that is open here keeps its places when deleted.
//! - Where the file system says that the file lies is compared with what the
//!   file reads, before the first write to each part of it.
//! - What was written stays in memory until the file was read again from the
//!   disk and is the same; if not, it is written once more.
//!
//! A slow file is read once at its slow speed, not twice as on ext4.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use own_backup_backup::fat_map::{build_fat_used_map, RawVolume};
use own_backup_backup::ntfs_map::ntfs_free_map;
use own_backup_backup::used_sectors::UsedSectorMap;
use ssd_refresh::common::{Extent, Kind, Layout, Meta};
use ssd_refresh::outcome::RunStatus;
use ssd_refresh::reader::ReadOptions;
use ssd_refresh::report::read_refresh;
use ssd_refresh::sys::{self, AlignedBuf};

use crate::btrfs_refresh::as_layout;
use crate::linux::Usage;
use crate::map::DiskMap;
use crate::refresh::{summary, RefreshSummary, Work, NEW_DATA_MBPS};
use crate::run_log::{name, waiting, Log, Row};
use crate::scan::Progress;

const NTFS3: i64 = 0x7366_746E;
const EXFAT: i64 = 0x2011_BAB0;
const FAT: i64 = 0x4D44;

/// A page of the kernel's cache. The drivers keep their own records of the
/// volume in it, so a page that is not the file's alone is not written: with
/// clusters smaller than this a few bytes at the edges stay as they are.
const PAGE: u64 = 4096;
/// Read, and written, at once: as in the check, and what another program may
/// have to wait for.
const PIECE: u64 = 4 << 20;
/// Written before it is read again and compared.
const BATCH: u64 = 64 << 20;
/// A drive that hangs for this long in one write: the kernel lets a waiting
/// program in after 45 seconds, whatever is under way here.
const LONGEST: Duration = Duration::from_secs(40);
/// How far a large file is goes to the log this often, for a run that is
/// killed.
const NOTE: Duration = Duration::from_secs(60);

fn statfs(file: &File) -> Option<libc::statfs> {
    // SAFETY: plain data, filled by the call.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor and a structure to fill.
    (unsafe { libc::fstatfs(file.as_raw_fd(), &mut s) } == 0).then_some(s)
}

/// Whether the volume at `root` is refreshed in place.
pub(crate) fn is_here(root: &Path) -> bool {
    let kind = File::open(root).ok().and_then(|f| statfs(&f)).map(|s| s.f_type);
    matches!(kind, Some(NTFS3 | EXFAT | FAT))
}

/// Where a file of an exFAT or a FAT lies. Their drivers know only the old
/// call that tells the place of one block, and not of one past 1 TiB: the file
/// is then timed as a whole, and left where it is. `None`: another file system.
pub(crate) fn layout(file: &File, m: &Meta) -> Option<io::Result<Layout>> {
    const FIBMAP: libc::c_ulong = 1;
    const FIGETBSZ: libc::c_ulong = 2;
    let s = statfs(file)?;
    if !matches!(s.f_type, EXFAT | FAT) {
        return None;
    }
    let mut block: libc::c_int = 0;
    // SAFETY: fills one number.
    let asked = unsafe { libc::ioctl(file.as_raw_fd(), FIGETBSZ as _, &mut block) };
    let (cluster, block) = (s.f_bsize as u64, block as u64);
    if asked != 0 || block == 0 || cluster < block {
        return Some(Ok(Layout::default()));
    }
    let mut extents: Vec<Extent> = Vec::new();
    for logical in (0..m.size).step_by(cluster as usize) {
        let Ok(mut place) = libc::c_int::try_from(logical / block) else {
            return Some(Ok(Layout::default()));
        };
        // SAFETY: one number, replaced by another.
        if unsafe { libc::ioctl(file.as_raw_fd(), FIBMAP as _, &mut place) } != 0 || place < 0 {
            return Some(Ok(Layout::default()));
        }
        let physical = (place > 0).then_some(place as u64 * block);
        let len = cluster.min(m.size - logical);
        match extents.last_mut() {
            Some(e) if e.physical.map(|p| p + e.len) == physical => e.len += len,
            _ => extents.push(Extent { logical, len, physical }),
        }
    }
    Some(Ok(Layout { extents, known: true, ..Default::default() }))
}

/// The number that Windows gave the volume when it was formatted. NTFS tells
/// it by `statvfs`; the drivers of these two give the device's number there,
/// which is another volume's after a restart.
pub(crate) fn serial(root: &Path) -> Option<io::Result<u64>> {
    let kind = statfs(&File::open(root).ok()?)?.f_type;
    let at = match kind {
        EXFAT => 0x64,
        FAT => 0x43,
        _ => return None,
    };
    Some(device_path(root).and_then(File::open).and_then(|f| {
        let mut boot = [0u8; 512];
        f.read_exact_at(&mut boot, 0)?;
        // FAT12 and FAT16 have the size of a FAT here, and a shorter record.
        let at = if kind == FAT && boot[0x16..0x18] != [0, 0] { 0x27 } else { at };
        let number = u32::from_le_bytes([boot[at], boot[at + 1], boot[at + 2], boot[at + 3]]);
        Ok((kind as u64) << 32 | u64::from(number))
    }))
}

fn device_path(root: &Path) -> io::Result<PathBuf> {
    let name = crate::linux::device_name(root).ok_or(io::ErrorKind::NotFound)?;
    Ok(Path::new("/dev").join(name))
}

struct Raw(File, u64);

impl RawVolume for Raw {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> own_backup_common::Result<()> {
        Ok(self.0.read_exact_at(buf, offset)?)
    }
    fn len(&self) -> u64 {
        self.1
    }
}

/// What is in use on such a volume, from its own records; `None`: another file
/// system. Read through the cache that its driver writes them to.
pub(crate) fn usage(root: &Path) -> Option<io::Result<Usage>> {
    if !is_here(root) {
        return None;
    }
    let read = || -> io::Result<Usage> {
        let folder = File::open(root)?;
        let ntfs = statfs(&folder).is_some_and(|s| s.f_type == NTFS3);
        // SAFETY: an open descriptor.
        unsafe { libc::syncfs(folder.as_raw_fd()) };
        let device = File::open(device_path(root)?)?;
        let total = size_of(&device)?;
        let mut raw = Raw(device, total);
        let wrong = |e: own_backup_common::OwnBackupError| io::Error::other(e.to_string());
        let used = if ntfs {
            let map = ntfs_free_map(&mut raw).map_err(wrong)?;
            runs(map.total_clusters, map.cluster_size, total, |c| !map.is_free(c))
        } else {
            const BLOCK: u32 = 64 << 10;
            let map = build_fat_used_map(&mut raw, BLOCK).map_err(wrong)?;
            runs(total.div_ceil(BLOCK.into()), BLOCK.into(), total, |b| map.is_block_used(b))
        };
        Ok(Usage { total, used })
    };
    Some(read())
}

/// The places in use, neighbours joined: start and length.
fn runs(count: u64, size: u64, total: u64, used: impl Fn(u64) -> bool) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for i in (0..count).filter(|i| used(*i)) {
        let len = size.min(total.saturating_sub(i * size));
        match out.last_mut() {
            Some((start, n)) if *start + *n == i * size => *n += len,
            _ => out.push((i * size, len)),
        }
    }
    out
}

fn size_of(device: &File) -> io::Result<u64> {
    const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
    let mut size = 0u64;
    // SAFETY: fills one number.
    match unsafe { libc::ioctl(device.as_raw_fd(), BLKGETSIZE64 as _, &mut size) } {
        0 => Ok(size),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The volume, past the cache.
struct Volume {
    device: File,
    size: u64,
}

impl Volume {
    /// `PermissionDenied`: it may not be written to.
    fn open(root: &Path) -> io::Result<Volume> {
        let denied = |why: String| io::Error::new(io::ErrorKind::PermissionDenied, why);
        let path = device_path(root)?;
        // SAFETY: plain data, filled by the call.
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: an open descriptor and a structure to fill.
        if unsafe { libc::fstatvfs(File::open(root)?.as_raw_fd(), &mut s) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if s.f_flag & libc::ST_RDONLY != 0 {
            return Err(denied(format!("{} is mounted read-only", root.display())));
        }
        let device = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_DIRECT)
            .open(&path)
            // EBUSY: a kernel built so that nobody writes to what is mounted.
            .map_err(|e| match e.raw_os_error() {
                Some(libc::EBUSY | libc::EROFS | libc::EPERM | libc::EACCES) => denied(format!("{}: {e}", path.display())),
                _ => e,
            })?;
        if device.metadata()?.rdev() != std::fs::metadata(root)?.dev() {
            return Err(io::Error::other(format!("{} is not the volume at {}", path.display(), root.display())));
        }
        Ok(Volume { size: size_of(&device)?, device })
    }
}

/// Nobody has the file open for writing, and nobody will before this is
/// dropped — or half a minute after [`Lease::wanted`] became true, which the
/// kernel gives (`/proc/sys/fs/lease-break-time`, 45 seconds).
struct Lease<'a> {
    file: &'a File,
    since: std::cell::Cell<Option<Instant>>,
}

impl Lease<'_> {
    /// `None`: a program has it open for writing.
    fn take(file: &File) -> io::Result<Option<Lease<'_>>> {
        // The signal that comes when somebody waits. The usual one ends a
        // process that does not expect it; this one is ignored by default.
        // SAFETY: an open descriptor and numbers.
        let set = unsafe {
            libc::fcntl(file.as_raw_fd(), sys::F_SETSIG, libc::SIGURG) == 0
                && libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) == 0
        };
        if set {
            return Ok(Some(Lease { file, since: Default::default() }));
        }
        match io::Error::last_os_error() {
            e if e.raw_os_error() == Some(libc::EAGAIN) => Ok(None),
            e => Err(e),
        }
    }

    /// A program waits to open the file for writing.
    fn wanted(&self) -> bool {
        // SAFETY: an open descriptor.
        let now = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_GETLEASE) };
        if now != libc::F_RDLCK && self.since.get().is_none() {
            self.since.set(Some(Instant::now()));
        }
        self.since.get().is_some()
    }

    /// Nobody has written to the file yet.
    fn holds(&self) -> bool {
        !self.wanted() || self.since.get().is_some_and(|s| s.elapsed() < Duration::from_secs(20))
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        // SAFETY: an open descriptor.
        unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
    }
}

/// A part of a file in one place.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Piece {
    logical: u64,
    /// On the volume: whole pages, `whole` bytes, of which the first `len` are
    /// of the file; what is left of its last cluster goes with them.
    place: u64,
    whole: usize,
    len: u64,
    /// The first of an extent: what the file system said is checked with it.
    first: bool,
}

/// The pieces of a file of `size` bytes from `from` on, on a volume of
/// `volume` bytes with this `cluster`. `None`: it lies where the volume has
/// nothing.
fn pieces(l: &Layout, size: u64, from: u64, volume: u64, cluster: u64) -> Option<Vec<Piece>> {
    let mut out = Vec::new();
    for x in l.on_disk() {
        let (start, len) = (x.physical?, x.len.min(size.saturating_sub(x.logical)));
        let end = start.checked_add(len.next_multiple_of(cluster))?;
        if start % 512 != 0 || x.logical % 512 != 0 || end > volume {
            return None;
        }
        // Whole pages of it, up to the last that has something of the file.
        let last = (start + len).next_multiple_of(PAGE).min(end / PAGE * PAGE);
        let mut place = start.next_multiple_of(PAGE);
        let mut first = true;
        while place < last {
            let whole = PIECE.min(last - place);
            let logical = x.logical + (place - start);
            if logical >= from {
                let len = whole.min(x.logical + len - logical);
                out.push(Piece { logical, place, whole: whole as usize, len, first });
                first = false;
            }
            place += whole;
        }
    }
    Some(out)
}

/// How many of `pieces` are written before they are compared.
fn batch(pieces: &[Piece]) -> usize {
    let mut bytes = 0;
    let fits = pieces.iter().take_while(|p| {
        bytes += p.whole as u64;
        bytes <= BATCH
    });
    fits.count().max(1)
}

/// How fast a file was read, and whether a part of it was slow: judged as in
/// the check, by 4 MiB and more.
#[derive(Default)]
struct Speed {
    bytes: u64,
    secs: f64,
    part: (u64, f64),
    slow: bool,
}

impl Speed {
    fn add(&mut self, bytes: u64, secs: f64, o: &ReadOptions) {
        self.bytes += bytes;
        self.secs += secs;
        // Each request may take a moment longer.
        self.part = (self.part.0 + bytes, self.part.1 + secs - o.allowance_ms / 1000.0);
        if self.part.0 >= PIECE {
            self.close(o);
        }
    }
    fn close(&mut self, o: &ReadOptions) {
        let (bytes, secs) = std::mem::take(&mut self.part);
        self.slow |= secs > bytes as f64 / 1e6 / o.threshold_mbps;
    }
    fn mbps(&self) -> f64 {
        if self.secs > 0.0 { self.bytes as f64 / 1e6 / self.secs } else { 0.0 }
    }
}

/// A slow file of the check.
struct Slow {
    path: PathBuf,
    size: u64,
    mbps: f64,
    /// What lies before this was written already, when the file was in the
    /// state `key` ([`Meta::key`]).
    from: u64,
    key: Option<String>,
}

/// What became of a file.
#[derive(Debug)]
enum Outcome {
    Done,
    /// The person stopped it; [`Slow::from`] tells how far it is.
    Stopped,
    /// Another program writes to it, or wants to.
    Busy,
    Left(&'static str, String),
    Damaged(&'static str, String),
    /// The drive does not take what is written; nothing was lost.
    Refused(io::Error),
}

/// Seconds that a file takes: read slowly once, written, read again.
fn foretold(bytes: u64, mbps: f64) -> f64 {
    bytes as f64 / 1e6 * (1.0 / mbps.max(0.1) + 2.0 / NEW_DATA_MBPS)
}

/// What a refresh of `report` does here, for the warnings.
pub(crate) fn work(mut work: Work) -> Work {
    // Read slowly once, not twice; and written where it lies.
    if work.mbps > 0.0 {
        work.secs = foretold(work.bytes, work.mbps);
    }
    work.in_place = true;
    work
}

/// How far the run is, for the window.
struct Meter {
    start: Instant,
    /// Foretold seconds: of all, and of what is done.
    total: f64,
    done: f64,
    p: Progress,
    told: Instant,
    speed: (Instant, u64),
    tell: Arc<dyn Fn(Progress) + Send + Sync>,
}

impl Meter {
    fn add(&mut self, bytes: u64, mbps: f64) {
        self.p.bytes_done += bytes;
        self.done += foretold(bytes, mbps);
        self.speed.1 += bytes;
        let secs = self.speed.0.elapsed().as_secs_f64();
        if secs > 0.9 {
            self.p.mbps = self.speed.1 as f64 / 1e6 / secs;
            self.speed = (Instant::now(), 0);
        }
    }
    /// So much of a file will not be done.
    fn leave(&mut self, bytes: u64, mbps: f64) {
        self.p.total_bytes = self.p.total_bytes.saturating_sub(bytes);
        self.total -= foretold(bytes, mbps);
    }
    fn tell(&mut self, now: bool) {
        if !now && self.told.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.told = Instant::now();
        let elapsed = self.start.elapsed().as_secs_f64();
        // How much longer than foretold it takes.
        let pace = if elapsed > 10.0 && self.done > 0.0 { elapsed / self.done } else { 1.0 };
        self.p.percent = Some((100.0 * self.done / self.total.max(0.001)).clamp(self.p.percent.unwrap_or(0.0), 100.0));
        self.p.eta_secs = (elapsed > 3.0).then_some(((self.total - self.done).max(0.0) * pace).round() as u64);
        (self.tell)(self.p.clone());
    }
}

struct Job<'a> {
    volume: Volume,
    block: u64,
    buf: AlignedBuf,
    check: AlignedBuf,
    options: ReadOptions,
    stop: &'a (dyn Fn() -> bool + Sync),
    map: Option<Arc<Mutex<DiskMap>>>,
    meter: Meter,
    log: Log,
}

/// The first `len` bytes of `buf` from `at` on.
fn part(buf: &mut AlignedBuf, at: usize, len: usize) -> &mut [u8] {
    assert!(at + len <= buf.len());
    // SAFETY: inside the buffer, which is borrowed for as long.
    unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().add(at), len) }
}

/// Reads until `buf` is full or the file ends.
fn read_up_to(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match file.read_at(&mut buf[got..], at + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
        // The end of the file; the next request would not be aligned.
        if got % 512 != 0 {
            break;
        }
    }
    Ok(got)
}

impl Job<'_> {
    /// Write the file `f` anew where it lies.
    fn rewrite(&mut self, f: &mut Slow) -> io::Result<Outcome> {
        let file = match sys::open_meta(&f.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Left("SKIP_MISSING", e.to_string())),
            Err(e) => return Ok(Outcome::Left("SKIP_CHECK", e.to_string())),
        };
        let lease = match Lease::take(&file) {
            Ok(Some(lease)) => lease,
            Ok(None) => return Ok(Outcome::Busy),
            Err(e) => return Ok(Outcome::Left("SKIP_WRITERS_UNKNOWN", e.to_string())),
        };
        // What a program wrote before must be on the disk. From here on the
        // file stays as it is.
        match sys::flush_file(&file) {
            Err(e) if e.raw_os_error() == Some(libc::EIO) => return Ok(Outcome::Refused(e)),
            Err(e) => return Ok(Outcome::Left("SKIP_CHECK", e.to_string())),
            Ok(()) => {}
        }
        let looked = sys::meta(&file)
            .and_then(|m| Ok((m, sys::layout(&file, &m, self.block)?, sys::open_direct(&f.path)?)))
            .and_then(|(m, l, data)| Ok((m, l, sys::meta(&data)?.id, data)));
        let (meta, layout, id, data) = match looked {
            Ok(l) => l,
            Err(e) => return Ok(Outcome::Left("SKIP_CHECK", e.to_string())),
        };
        if meta.size != f.size || id != meta.id {
            return Ok(Outcome::Left("SKIP_CHANGED", "It is another file, or has another size now.".into()));
        }
        let kind = Kind::classify(&meta, &layout);
        if !movable(kind) || data.cached {
            return Ok(Outcome::Left("SKIP_KIND", kind.name().into()));
        }
        if f.key.replace(meta.key()).is_some_and(|k| k != meta.key()) {
            self.meter.p.total_bytes += f.from;
            self.meter.total += foretold(f.from, f.mbps);
            f.from = 0;
        }
        let Some(todo) = pieces(&layout, meta.size, f.from, self.volume.size, self.block) else {
            return Ok(Outcome::Left("SKIP_CHECK", "The file system gives places that the volume does not have.".into()));
        };
        let (mut before, mut after) = (Speed::default(), Speed::default());
        let mut noted = Instant::now();
        let mut rest = &todo[..];
        while !rest.is_empty() {
            let now = &rest[..batch(rest)];
            let (written, end) = self.write(&data, &lease, now, &mut before, f);
            if let Some(end) = self.compare(&data, &lease, &now[..written], &mut after) {
                return Ok(end);
            }
            let cut = matches!(end, Some(Outcome::Stopped | Outcome::Busy));
            if let Some(end) = end.filter(|_| !cut) {
                return Ok(end);
            }
            rest = &rest[written..];
            f.from = rest.first().map_or(meta.size, |p| p.logical);
            let over = rest.is_empty();
            if !over && (cut || noted.elapsed() > NOTE) {
                noted = Instant::now();
                self.log.write(Row {
                    path: &name(&f.path),
                    size: f.size,
                    status: "PARTIAL",
                    before_mbps: before.mbps(),
                    after_mbps: after.mbps(),
                    detail: &format!("at {}", f.from),
                    meta_key: meta.key(),
                    ..Default::default()
                })?;
            }
            if cut {
                return Ok(if lease.wanted() { Outcome::Busy } else { Outcome::Stopped });
            }
        }
        before.close(&self.options);
        after.close(&self.options);
        self.log.write(Row {
            path: &name(&f.path),
            size: f.size,
            status: "OK",
            before_mbps: before.mbps(),
            after_mbps: after.mbps(),
            after_slow: after.slow,
            moved_bytes: todo.iter().map(|p| p.len).sum(),
            moves: todo.len(),
            extents: layout.on_disk().count(),
            meta_key: meta.key(),
            ..Default::default()
        })?;
        Ok(Outcome::Done)
    }

    /// Read each piece from the volume and write it back at once. Returns how
    /// many were, and why not all; the drive may still have them in its cache.
    fn write(&mut self, data: &File, lease: &Lease<'_>, pieces: &[Piece], before: &mut Speed, f: &Slow) -> (usize, Option<Outcome>) {
        let mut at = 0;
        for (i, p) in pieces.iter().enumerate() {
            if lease.wanted() {
                return (i, Some(Outcome::Busy));
            }
            if (self.stop)() {
                return (i, Some(Outcome::Stopped));
            }
            if let Some(map) = &self.map {
                map.lock().unwrap().working_on(Some((p.place, p.len)));
            }
            let bytes = part(&mut self.buf, at, p.whole);
            let start = Instant::now();
            // Nothing is written of a piece that cannot be read.
            if let Err(e) = self.volume.device.read_exact_at(bytes, p.place) {
                return (i, Some(Outcome::Left("MOVE_FAILED", format!("Not read, at {}: {e}", p.logical))));
            }
            before.add(p.len, start.elapsed().as_secs_f64(), &self.options);
            if p.first {
                let len = p.len.min(64 << 10) as usize;
                let seen = part(&mut self.check, 0, len.next_multiple_of(4096));
                if !read_up_to(data, seen, p.logical).is_ok_and(|n| n >= len && seen[..len] == bytes[..len]) {
                    return (i, Some(elsewhere(p)));
                }
            }
            // Asked again after the read, which can take long. Who comes
            // now waits for the write.
            if lease.wanted() {
                return (i, Some(Outcome::Busy));
            }
            if let Some(map) = &self.map {
                let mut map = map.lock().unwrap();
                map.working_on(None);
                map.writing_to(Some((p.place, p.len)));
            }
            let start = Instant::now();
            let put = put(&self.volume, lease, bytes, p.place);
            if let Some(map) = &self.map {
                map.lock().unwrap().writing_to(None);
            }
            if start.elapsed() > LONGEST && lease.wanted() {
                let why = format!("The drive took {} s to write, and another program may have written at {} meanwhile.", start.elapsed().as_secs(), p.logical);
                return (i, Some(Outcome::Damaged("VERIFY_FAILED", why)));
            }
            if let Err(e) = put {
                let there = part(&mut self.check, 0, bytes.len());
                return match self.volume.device.read_exact_at(there, p.place) {
                    Ok(()) if there == bytes => (i, Some(Outcome::Refused(e))),
                    _ => (i, Some(Outcome::Damaged("VERIFY_FAILED", format!("Not written, at {}: {e}", p.logical)))),
                };
            }
            at += p.whole;
            self.meter.add(p.len, f.mbps);
            self.meter.tell(false);
        }
        (pieces.len(), None)
    }

    /// Read the pieces again, through the file, and compare them with what was
    /// written; what is not the same is written once more.
    fn compare(&mut self, data: &File, lease: &Lease<'_>, pieces: &[Piece], after: &mut Speed) -> Option<Outcome> {
        if pieces.is_empty() {
            return None;
        }
        let flushed = self.volume.device.sync_data();
        let mut at = 0;
        let mut slow = Vec::new();
        for p in pieces {
            let len = p.len as usize;
            let mut found = Ok(false);
            for tries in 0..3 {
                if tries > 0 && lease.holds() {
                    let bytes = part(&mut self.buf, at, p.whole);
                    if let Err(e) = put(&self.volume, lease, bytes, p.place).and_then(|()| self.volume.device.sync_data()) {
                        found = Err(e);
                        continue;
                    }
                }
                let bytes = part(&mut self.buf, at, len);
                let seen = part(&mut self.check, 0, p.whole);
                let start = Instant::now();
                found = read_up_to(data, seen, p.logical).map(|n| n >= len && seen[..len] == *bytes);
                if matches!(found, Ok(true)) {
                    let mut one = Speed::default();
                    one.add(p.len, start.elapsed().as_secs_f64(), &self.options);
                    one.close(&self.options);
                    if one.slow && p.len >= PIECE {
                        slow.push((p.place, p.len));
                    }
                    after.add(p.len, one.secs, &self.options);
                    break;
                }
                // The place holds what was written, so nothing was harmed: the
                // file system reads the file from elsewhere.
                let there = self.volume.device.read_exact_at(part(&mut self.check, 0, p.whole), p.place);
                if found.is_ok() && there.is_ok() && *part(&mut self.check, 0, p.whole) == *part(&mut self.buf, at, p.whole) {
                    return Some(elsewhere(p));
                }
                tracing::warn!(at = p.logical, place = p.place, tries, found = ?found, "SSD refresh: not the same when read again");
            }
            match found {
                Ok(true) => {}
                Ok(false) if !lease.holds() => return Some(Outcome::Left("SKIP_CHANGED", "Another program wrote to it.".into())),
                Ok(false) => return Some(Outcome::Damaged("MISMATCH", format!("Not what was written, at {}.", p.logical))),
                Err(e) => return Some(Outcome::Damaged("VERIFY_FAILED", format!("Not read again at {}: {e}", p.logical))),
            }
            at += p.whole;
        }
        if let Some(map) = &self.map {
            let places: Vec<(u64, u64)> = pieces.iter().map(|p| (p.place, p.len)).collect();
            let mut map = map.lock().unwrap();
            map.places_changed(&places, &[]);
            map.places_changed(&[], &places);
            map.still_slow(&as_layout(&slow));
        }
        // All of it is there, but the drive does not promise to keep it.
        flushed.err().map(Outcome::Refused)
    }
}

fn elsewhere(p: &Piece) -> Outcome {
    Outcome::Left("SKIP_CHECK", format!("The file does not read what lies where the file system places it, at {}.", p.logical))
}

/// Written to the volume. A drive that refuses once may not do so again; but
/// who waits for the file must not have been let in meanwhile.
fn put(volume: &Volume, lease: &Lease<'_>, bytes: &[u8], place: u64) -> io::Result<()> {
    let mut last = Ok(());
    for tries in 0..3 {
        if tries > 0 {
            std::thread::sleep(Duration::from_millis(200));
            if !lease.holds() {
                break;
            }
        }
        last = volume.device.write_all_at(bytes, place);
        if last.is_ok() {
            break;
        }
    }
    last
}

/// Of files packed by NTFS its driver does not tell the places, and what lies
/// there could not be compared with what the file reads.
fn movable(kind: Kind) -> bool {
    matches!(kind, Kind::Normal | Kind::Sparse)
}

/// How far the files are that a stop cut short, and the state each had.
fn reached(log: &Path) -> io::Result<HashMap<String, (u64, String)>> {
    if !log.exists() {
        return Ok(HashMap::new());
    }
    let rows = read_refresh(log)?.into_iter().filter(|r| r["status"] == "PARTIAL");
    Ok(rows
        .filter_map(|mut r| {
            let at = r["detail"].strip_prefix("at ")?.parse().ok()?;
            Some((r.remove("path")?, (at, r.remove("meta_key")?)))
        })
        .collect())
}

/// As [`crate::refresh::run`], on the volume at `root`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    root: &Path,
    report: &Path,
    log: &Path,
    resume: bool,
    force: bool,
    stop: &(dyn Fn() -> bool + Sync),
    map: Option<Arc<Mutex<DiskMap>>>,
    on_progress: Arc<dyn Fn(Progress) + Send + Sync>,
) -> io::Result<RefreshSummary> {
    let volume = Volume::open(root)?;
    let mut from = if resume { reached(log)? } else { HashMap::new() };
    let found = waiting(report, log, force, movable)?;
    // The slowest first: a stop then leaves the least.
    let mut files: Vec<Slow> = found
        .into_iter()
        .map(|(path, size, mbps)| {
            let (from, key) = from.remove(&name(&path)).map_or((0, None), |(at, key)| (at.min(size), Some(key)));
            Slow { path, size, mbps, from, key }
        })
        .collect();
    files.sort_by(|a, b| a.mbps.total_cmp(&b.mbps));
    let left = |f: &Slow| f.size - f.from;
    let total_bytes = files.iter().map(left).sum();
    tracing::info!(files = files.len(), mib = total_bytes >> 20, "SSD refresh: the slow files are written anew in their places");
    let now = Instant::now();
    let mut job = Job {
        volume,
        block: sys::volume(root)?.block,
        buf: AlignedBuf::new(BATCH as usize),
        check: AlignedBuf::new(PIECE as usize),
        options: ReadOptions::default(),
        stop,
        map,
        meter: Meter {
            start: now,
            total: files.iter().map(|f| foretold(left(f), f.mbps)).sum(),
            done: 0.0,
            p: Progress {
                stage: "refresh".into(),
                step: "rewrite".into(),
                total_files: files.len() as u64,
                total_bytes,
                ..Default::default()
            },
            told: now,
            speed: (now, 0),
            tell: on_progress,
        },
        log: Log::open(log, resume)?,
    };
    let status = job.all(files);
    if let Some(map) = &job.map {
        let mut map = map.lock().unwrap();
        map.working_on(None);
        map.finish();
    }
    job.meter.tell(true);
    summary(report, log, status?)
}

impl Job<'_> {
    fn all(&mut self, mut files: Vec<Slow>) -> io::Result<RunStatus> {
        // Often a program needs a file for a moment only: it is asked again
        // after the others.
        for last in [false, true] {
            let mut again = Vec::new();
            for mut f in files {
                if (self.stop)() {
                    return Ok(RunStatus::Stopped);
                }
                (self.meter.p.file, self.meter.p.file_size) = (name(&f.path), f.size);
                self.meter.tell(false);
                let outcome = self.rewrite(&mut f)?;
                let (status, why) = match &outcome {
                    Outcome::Done => {
                        self.meter.p.files_done += 1;
                        self.meter.p.moved += 1;
                        continue;
                    }
                    Outcome::Stopped => return Ok(RunStatus::Stopped),
                    Outcome::Busy if !last => {
                        again.push(f);
                        continue;
                    }
                    Outcome::Busy => ("SKIP_BUSY", "Another program has it open for writing.".into()),
                    Outcome::Left(status, why) | Outcome::Damaged(status, why) => (*status, why.clone()),
                    Outcome::Refused(e) => ("MOVE_FAILED", e.to_string()),
                };
                self.log.write(Row { path: &name(&f.path), size: f.size, status, before_mbps: f.mbps, detail: &why, ..Default::default() })?;
                self.meter.p.files_done += 1;
                match outcome {
                    Outcome::Damaged(..) => {
                        self.meter.p.failed += 1;
                        return Ok(RunStatus::DataMismatch);
                    }
                    Outcome::Refused(e) => return Err(e),
                    _ if status == "MOVE_FAILED" => self.meter.p.failed += 1,
                    _ => self.meter.p.kept += 1,
                }
                self.meter.leave(f.size - f.from, f.mbps);
            }
            files = again;
        }
        Ok(RunStatus::Completed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::{kept_files, recall, run as refresh};
    use crate::scan::{self, Settings};
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    const M: u64 = 1 << 20;

    fn lies(extents: &[(u64, u64, Option<u64>)]) -> Layout {
        let extents = extents.iter().map(|&(logical, len, physical)| Extent { logical, len, physical }).collect();
        Layout { extents, known: true, ..Default::default() }
    }

    #[test]
    fn a_file_is_cut_into_pieces_where_it_lies() {
        // Two places with a hole between them, the second past the file's end.
        let l = lies(&[(0, 9 * M, Some(100 * M)), (9 * M, M, None), (10 * M, 2 * M, Some(50 * M))]);
        let size = 10 * M + 700;
        let p = pieces(&l, size, 0, 1000 * M, 4096).unwrap();
        let seen: Vec<_> = p.iter().map(|p| (p.logical / M, p.place / M, p.len, p.whole as u64, p.first)).collect();
        assert_eq!(seen, [(0, 100, 4 * M, 4 * M, true), (4, 104, 4 * M, 4 * M, false), (8, 108, M, M, false), (10, 50, 700, 4096, true)]);
        // Goes on where a stop left; what the file system says is checked again.
        let p = pieces(&l, size, 4 * M, 1000 * M, 4096).unwrap();
        assert_eq!((p.len(), p[0].logical, p[0].first), (3, 4 * M, true));
        assert_eq!(pieces(&l, size, size, 1000 * M, 4096), Some(vec![]));
        assert_eq!(pieces(&l, size, 0, 105 * M, 4096), None, "past the end of the volume");
        assert_eq!(pieces(&lies(&[(0, 100, Some(7))]), 100, 0, M, 4096), None, "not on a sector");
    }

    /// What shares a page of the cache with something else is not written.
    #[test]
    fn only_pages_of_the_file_alone_are_written() {
        let cut = |start: u64, len: u64, cluster| -> Vec<_> {
            let p = pieces(&lies(&[(0, len, Some(start))]), len, 0, 1000 * M, cluster).unwrap();
            p.iter().map(|p| (p.logical, p.place, p.len, p.whole)).collect()
        };
        assert_eq!(cut(8192, 5000, 4096), [(0, 8192, 5000, 8192)]);
        // Clusters of 512 bytes: the last page has the cluster of another file.
        assert_eq!(cut(8192, 5000, 512), [(0, 8192, 4096, 4096)]);
        assert_eq!(cut(8192, 8000, 512), [(0, 8192, 8000, 8192)]);
        // The clusters do not begin on a page, as on some FAT32.
        assert_eq!(cut(8704, 20_000, 32768), [(3584, 12288, 16416, 20480)]);
        assert_eq!(cut(8704, 3000, 512), []);
        assert_eq!(cut(8704, 5 * M, 32768)[1], (3584 + 4 * M, 12288 + 4 * M, M - 4096, (M - 4096) as usize), "neither edge");
    }

    #[test]
    fn a_batch_fits_into_the_memory_for_it() {
        let piece = |len: u64| Piece { logical: 0, place: 0, len, whole: len.next_multiple_of(PAGE) as usize, first: false };
        assert_eq!(batch(&vec![piece(PIECE); 40]), 16);
        assert_eq!(batch(&[piece(10)]), 1);
        // Small ones take a page each.
        assert_eq!(batch(&vec![piece(10); 20_000]), (BATCH / PAGE) as usize);
    }

    #[test]
    fn a_slow_part_makes_a_file_slow() {
        let o = ReadOptions::default();
        let mut s = Speed::default();
        (0..5).for_each(|_| s.add(PIECE, 0.01, &o));
        assert!(!s.slow);
        s.add(PIECE, 0.4, &o);
        s.add(PIECE, 0.01, &o);
        assert!(s.slow);
        // A small file, and one whose request had to wait for a moment.
        let mut s = Speed::default();
        s.add(20_000, 0.002, &o);
        s.close(&o);
        assert!(!s.slow);
        s.add(20_000, 0.02, &o);
        s.close(&o);
        assert!(s.slow);
    }

    #[test]
    fn neighbours_in_use_are_one_place() {
        let used = [true, true, false, true, false, false, true];
        assert_eq!(runs(7, 10, 65, |i| used[i as usize]), [(0, 20), (30, 10), (60, 5)]);
    }

    #[test]
    fn the_time_is_that_of_one_slow_read() {
        let w = work(Work { files: 1, bytes: 400_000_000, mbps: 20.0, secs: 41.0, write_bytes: 400_000_000, in_place: false });
        assert!(w.in_place && (w.secs - 22.0).abs() < 0.01, "{w:?}");
    }

    #[test]
    fn a_run_goes_on_where_its_log_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.csv");
        assert!(reached(&path).unwrap().is_empty());
        let mut log = Log::open(&path, false).unwrap();
        let mut note = |path, status, detail, key: &str| {
            log.write(Row { path, size: 9, status, detail, meta_key: key.into(), ..Default::default() }).unwrap()
        };
        note("/a", "PARTIAL", "at 4", "k1");
        note("/a", "PARTIAL", "at 8", "k2");
        note("/b", "PARTIAL", "at 4", "k1");
        note("/b", "OK", "", "k1");
        let found = reached(&path).unwrap();
        assert_eq!(found, HashMap::from([("/a".to_string(), (8, "k2".to_string()))]));
    }

    fn tool(args: &[&str]) -> String {
        let out = std::process::Command::new(args[0]).args(&args[1..]).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    struct Noise(u64);
    impl Noise {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 24
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n.div_ceil(4)).flat_map(|_| (self.next() as u32).to_le_bytes()).take(n).collect()
        }
    }

    type Model = BTreeMap<PathBuf, Vec<u8>>;

    /// Files of every kind in `data`: what each holds.
    fn fill(data: &Path, noise: &mut Noise) -> Model {
        std::fs::create_dir(data).unwrap();
        let mut all = Model::new();
        let mut put = |name: &str, bytes: Vec<u8>| {
            let mut f = File::create(data.join(name)).unwrap();
            f.write_all(&bytes).unwrap();
            f.sync_all().unwrap();
            all.insert(data.join(name), bytes);
        };
        put("large.bin", noise.bytes((90 << 20) + 777));
        (0..25).for_each(|i| put(&format!("middle{i}.bin"), noise.bytes((3 << 20) + i * 100_003)));
        (0..150).for_each(|i| put(&format!("small{i}.bin"), noise.bytes(5000 + i * 701)));
        put("tiny.txt", noise.bytes(200)); // on NTFS inside its record
        put("empty.txt", Vec::new());
        // Two that grow in turn: neither lies in one piece.
        let names = ["odd.bin", "even.bin"];
        let mut two = names.map(|n| File::create(data.join(n)).unwrap());
        let mut held = [Vec::new(), Vec::new()];
        for _ in 0..100 {
            for (f, held) in two.iter_mut().zip(&mut held) {
                let bytes = noise.bytes(100_000);
                f.write_all(&bytes).unwrap();
                f.sync_all().unwrap();
                held.extend(bytes);
            }
        }
        for (name, held) in names.iter().zip(held) {
            all.insert(data.join(name), held);
        }
        // With a hole, or zeros where the file system has none; and longer than
        // what was ever written to it.
        let f = File::create(data.join("hole.bin")).unwrap();
        let bytes = noise.bytes(1 << 20);
        f.write_all_at(&bytes, 0).unwrap();
        f.write_all_at(&bytes, 9 << 20).unwrap();
        f.set_len((20 << 20) + 5).unwrap();
        f.sync_all().unwrap();
        let mut held = vec![0; (20 << 20) + 5];
        held[..1 << 20].copy_from_slice(&bytes);
        held[9 << 20..10 << 20].copy_from_slice(&bytes);
        all.insert(data.join("hole.bin"), held);
        all
    }

    fn same(model: &Model) {
        tool(&["sync"]);
        std::fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
        for (path, bytes) in model {
            let now = std::fs::read(path).unwrap();
            if now != *bytes {
                let at = now.iter().zip(bytes).position(|(a, b)| a != b);
                panic!("{} is not what it was: {} and {} bytes, first at {at:?}", path.display(), now.len(), bytes.len());
            }
        }
    }

    fn times(model: &Model) -> Vec<(i64, i64, i64, i64)> {
        let of = |p: &PathBuf| std::fs::metadata(p).unwrap();
        model.keys().map(of).map(|m| (m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())).collect()
    }

    /// Bytes written to the device so far.
    fn written(root: &Path) -> u64 {
        let stat = std::fs::read_to_string(format!("/sys/class/block/{}/stat", crate::linux::device_name(root).unwrap())).unwrap();
        stat.split_whitespace().nth(6).unwrap().parse::<u64>().unwrap() * 512
    }

    fn whole_device(root: &Path) -> u64 {
        use std::hash::Hasher;
        tool(&["sync"]);
        let device = File::options().read(true).custom_flags(libc::O_DIRECT).open(device_path(root).unwrap()).unwrap();
        let mut buf = AlignedBuf::new(PIECE as usize);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for at in (0..size_of(&device).unwrap()).step_by(PIECE as usize) {
            let n = PIECE.min(size_of(&device).unwrap() - at) as usize;
            device.read_exact_at(part(&mut buf, 0, n), at).unwrap();
            h.write(part(&mut buf, 0, n));
        }
        h.finish()
    }

    /// An empty NTFS, exFAT or FAT32 of 2 GiB or more mounted at
    /// `OB_SSD_PLACE`, as root. Everything is written anew, and not one byte of
    /// the volume is another one; stopped in the middle, it goes on. Then with
    /// a program that writes to the files all the while: what it wrote is there.
    #[test]
    #[ignore = "native: writes to a volume, needs root and an empty NTFS, exFAT or FAT32"]
    fn files_are_written_anew_and_stay_what_they_were() {
        let Ok(root) = std::env::var("OB_SSD_PLACE") else { return };
        let (root, work_dir) = (PathBuf::from(root), tempfile::tempdir().unwrap());
        let mut noise = Noise(11);
        let mut model = fill(&root.join("data"), &mut noise);
        let report = work_dir.path().join("scan.csv");
        let map = Arc::new(Mutex::new(scan::volume_map(&root).unwrap()));
        let found = scan::run(&root, &report, &Settings::default(), &|| false, Some(map.clone()), Arc::new(|_| {})).unwrap();
        println!("SCAN {found:?}");
        // The tiny file inside its record is not shown as a packed one.
        assert_eq!(map.lock().unwrap().snapshot().totals.skipped, 0);
        assert_eq!((found.error_files, found.total_files), (0, model.len()));
        println!("SERIAL {:x?}", crate::linux::serial(&root).unwrap());
        let u = crate::linux::usage(&root).unwrap();
        let used: u64 = u.used.iter().map(|x| x.1).sum();
        let bytes: u64 = model.values().map(|b| b.len() as u64).sum();
        println!("USED {} MiB, files {} MiB, of {} MiB", used >> 20, bytes >> 20, u.total >> 20);
        assert!(used >= bytes - (20 << 20) && used < bytes + bytes / 4 + (80 << 20), "{used} for {bytes}");

        let map = Arc::new(Mutex::new(scan::volume_map(&root).unwrap()));
        let (disk, stamps, wrote) = (whole_device(&root), times(&model), written(&root));
        // Stopped in the middle of the largest file, which comes at some time.
        let log = work_dir.path().join("log.csv");
        let done = Arc::new(AtomicU64::new(0));
        let seen = done.clone();
        let tell = Arc::new(move |p: Progress| seen.store(p.bytes_done, Ordering::SeqCst));
        let mut parts = 0;
        let s = loop {
            done.store(0, Ordering::SeqCst);
            let stop = || parts < 4 && done.load(Ordering::SeqCst) > 30 << 20;
            let s = refresh(&root, &report, &log, parts > 0, true, &stop, Some(map.clone()), tell.clone()).unwrap();
            println!("PART {parts} {s:?}");
            parts += 1;
            if s.done_files >= found.measured_files {
                break s;
            }
            assert!(parts < 6);
        };
        assert!(parts > 2, "it was stopped and went on");
        assert!(s.damaged.is_empty() && s.kept.is_empty(), "{s:?} {:?}", kept_files(&log));
        let wrote = written(&root) - wrote;
        println!("WROTE {} MiB", wrote >> 20);
        // The part of a file that a stop cut is not written twice.
        assert!(wrote > bytes - (25 << 20) && wrote < bytes + (8 << 20), "{wrote} for {bytes}");
        assert_eq!(whole_device(&root), disk, "not one byte of the volume is another one");
        assert_eq!(times(&model), stamps);
        same(&model);
        let t = map.lock().unwrap().snapshot().totals;
        println!("MAP {t:?}");
        assert!((t.moved + t.still_slow).abs_diff(s.moved_bytes) < 22 << 20);
        assert!((t.used + t.moved + t.still_slow).abs_diff(used) < 2 << 20, "nothing is lost or counted twice");
        let again = recall(&root, &report, Some(&log), Duration::from_secs(60)).unwrap().snapshot().totals;
        println!("RECALLED {again:?}");
        assert!(again.moved.abs_diff(t.moved) < 24 << 20);

        // Busy: open for writing all the time. Read meanwhile: not in the way.
        let held = File::options().write(true).open(root.join("data/middle3.bin")).unwrap();
        let read = File::open(root.join("data/middle4.bin")).unwrap();
        let names: Vec<PathBuf> = model.keys().filter(|p| !p.ends_with("middle3.bin")).cloned().collect();
        let model_now = Mutex::new(&mut model);
        let over = AtomicBool::new(false);
        let (writes, runs) = std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let (mut noise, mut writes) = (Noise(5), 0);
                while !over.load(Ordering::SeqCst) {
                    // The large one more often: it is in work the longest.
                    let i = noise.next() as usize % (names.len() + 60);
                    let path = names.get(i).cloned().unwrap_or(root.join("data/large.bin"));
                    let mut model = model_now.lock().unwrap();
                    let held = model.get_mut(&path).unwrap();
                    if held.len() < 9000 {
                        continue;
                    }
                    let (n, bytes) = (1 + noise.next() as usize % 3, noise.bytes(4096 + noise.0 as usize % 4000));
                    let f = File::options().write(true).open(&path).unwrap();
                    for _ in 0..n {
                        let at = noise.next() as usize % (held.len() - bytes.len());
                        f.write_all_at(&bytes, at as u64).unwrap();
                        held[at..at + bytes.len()].copy_from_slice(&bytes);
                    }
                    if n == 1 {
                        f.sync_all().unwrap();
                    }
                    writes += 1;
                    drop((f, model));
                    std::thread::sleep(Duration::from_millis(noise.next() % 12));
                }
                writes
            });
            let start = Instant::now();
            let mut runs = 0;
            let (mut busy, mut moved) = (0, 0);
            while start.elapsed() < Duration::from_secs(30) {
                let log = work_dir.path().join(format!("log{runs}.csv"));
                let s = refresh(&root, &report, &log, false, true, &|| false, None, Arc::new(|_| {})).unwrap();
                assert!(s.damaged.is_empty() && s.status == "completed", "{s:?}");
                let kept = kept_files(&log).unwrap();
                assert!(kept.iter().all(|k| k.reason == "busy"), "{kept:?}");
                assert!(kept.iter().any(|k| k.path.ends_with("middle3.bin")));
                (busy, moved) = (busy + kept.len(), moved + s.moved_files);
                runs += 1;
            }
            over.store(true, Ordering::SeqCst);
            println!("BESIDE A WRITER {runs} runs, moved {moved}, busy {busy}");
            (writer.join().unwrap(), runs)
        });
        println!("WRITES {writes} in {runs} runs");
        assert!(writes > 300);
        drop((held, read));
        same(&model);
        println!("PLACE-OK");
    }

    /// What a run does not come to by itself: a write that fails, and a file
    /// system that places a file where it does not lie.
    fn one_at_a_time(root: &Path, work_dir: &Path) {
        let path = root.join("data/middle5.bin");
        let size = std::fs::metadata(&path).unwrap().len();
        let mut volume = Volume::open(root).unwrap();
        volume.device = File::options().read(true).custom_flags(libc::O_DIRECT).open(device_path(root).unwrap()).unwrap();
        let mut job = Job {
            volume,
            block: 4096,
            buf: AlignedBuf::new(BATCH as usize),
            check: AlignedBuf::new(PIECE as usize),
            options: ReadOptions::default(),
            stop: &|| false,
            map: None,
            meter: Meter {
                start: Instant::now(),
                total: 1.0,
                done: 0.0,
                p: Progress::default(),
                told: Instant::now(),
                speed: (Instant::now(), 0),
                tell: Arc::new(|_| {}),
            },
            log: Log::open(&work_dir.join("one.csv"), false).unwrap(),
        };
        let mut f = Slow { path: path.clone(), size, mbps: 10.0, from: 0, key: None };
        let end = job.rewrite(&mut f).unwrap();
        println!("NOT WRITTEN {end:?}");
        assert!(matches!(end, Outcome::Refused(_)));
        job.volume = Volume::open(root).unwrap();
        let (file, data) = (sys::open_meta(&path).unwrap(), sys::open_direct(&path).unwrap());
        let layout = sys::layout(&file, &sys::meta(&file).unwrap(), 4096).unwrap();
        let mut todo = pieces(&layout, size, 0, job.volume.size, 4096).unwrap();
        todo[0].place += 1 << 20;
        let before = written(root);
        let lease = Lease::take(&file).unwrap().unwrap();
        let (n, end) = job.write(&data, &lease, &todo, &mut Speed::default(), &f);
        println!("ELSEWHERE {n} {end:?}");
        assert!(n == 0 && matches!(end, Some(Outcome::Left("SKIP_CHECK", _))) && written(root) == before);
    }

    /// A drive that refuses what is written, and one that writes something
    /// else. `OB_SSD_FLAKY`: a `linear` device of device-mapper, with an NTFS,
    /// an exFAT or a FAT32 mounted at `OB_SSD_PLACE`.
    #[test]
    #[ignore = "native: writes to a volume, needs root and a device-mapper device"]
    fn a_drive_that_fails_is_noticed() {
        let (Ok(root), Ok(name)) = (std::env::var("OB_SSD_PLACE"), std::env::var("OB_SSD_FLAKY")) else { return };
        let (root, work_dir) = (PathBuf::from(root), tempfile::tempdir().unwrap());
        let mut noise = Noise(3);
        let mut model = fill(&root.join("data"), &mut noise);
        let report = work_dir.path().join("scan.csv");
        scan::run(&root, &report, &Settings::default(), &|| false, None, Arc::new(|_| {})).unwrap();
        let table = tool(&["dmsetup", "table", &name]);
        let words: Vec<&str> = table.split_whitespace().collect();
        assert_eq!(words[2], "linear", "{table}");
        let load = |table: &str| {
            tool(&["dmsetup", "suspend", "--nolockfs", &name]);
            tool(&["dmsetup", "reload", &name, "--table", table]);
            tool(&["dmsetup", "resume", &name]);
        };
        let flaky = |how: &str| load(&format!("{} {} flakey {} {} 0 100 {how}", words[0], words[1], words[3], words[4]));
        let go = |log: &str| refresh(&root, &report, &work_dir.path().join(log), false, true, &|| false, None, Arc::new(|_| {}));
        tool(&["sync"]);
        flaky("1 error_writes");
        let refused = go("refused.csv");
        load(table.trim());
        println!("REFUSED {refused:?}");
        let kept = kept_files(&work_dir.path().join("refused.csv")).unwrap();
        assert!(refused.is_err() && kept.len() == 1 && kept[0].reason == "failed", "it ends with the first: {kept:?}");
        same(&model);
        one_at_a_time(&root, work_dir.path());
        same(&model);
        // Byte 5000 of whatever is written becomes 255.
        flaky("5 corrupt_bio_byte 5000 w 255 0");
        let s = go("other.csv").unwrap();
        load(table.trim());
        println!("SOMETHING ELSE {s:?}"); // three times, then it gives up
        assert_eq!((s.status.as_str(), s.damaged.len()), ("mismatch", 1), "it ends with the first");
        assert!(model.remove(Path::new(&s.damaged[0])).is_some());
        same(&model);
        println!("FLAKY-OK");
    }
}
