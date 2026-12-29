//! What btrfs is asked, by its own calls: where a file's data lies on the
//! drive, what is in use, which subvolumes there are; and the move itself.
//!
//! btrfs has addresses of its own: a file's data has one in the volume, and a
//! map of chunks (up to 1 GiB each) says where on the drive it is. FIEMAP
//! tells the former, and of a packed file not even its length. So the places
//! come from the trees (`BTRFS_IOC_TREE_SEARCH_V2`, needs root), and all that
//! leaves this module is a place on the drive.
//!
//! The move is a balance of one chunk (`BTRFS_IOC_BALANCE_V2` with a range):
//! btrfs copies all that lies in it to new places, reading through its
//! checksums, and gives every file and every snapshot the new place. A file
//! moved alone would part from its snapshots and be stored twice.
//!
//! Only a btrfs on one drive: of several nobody tells which one read slowly.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use own_backup_common::linux_block::{kernel_name, parse_mountinfo, split_dev};
use ssd_refresh::common::{Extent, Layout, Meta};
use ssd_refresh::sys;

const MAGIC: i64 = 0x9123_683E;

const TREE_SEARCH_V2: u32 = 0xC070_9411;
const FS_INFO: u32 = 0x8400_941F;
const DEV_INFO: u32 = 0xD000_941E;
const GET_SUBVOL_INFO: u32 = 0x81F8_943C;
const BALANCE_V2: u32 = 0xC400_9420;
const BALANCE_CTL: u32 = 0x4004_9421;

const EXTENT_TREE: u64 = 2;
const CHUNK_TREE: u64 = 3;
const FREE_SPACE_TREE: u64 = 10;
const BLOCK_GROUP_TREE: u64 = 11;

const EXTENT_DATA: u8 = 108;
const BLOCK_GROUP_ITEM: u8 = 192;
const FREE_SPACE_EXTENT: u8 = 199;
const FREE_SPACE_BITMAP: u8 = 200;
const CHUNK_ITEM: u8 = 228;

const DATA: u64 = 1;
const METADATA: u64 = 1 << 2;
/// All profiles that spread a chunk over drives.
const SEVERAL: u64 = (1 << 3) | (1 << 4) | (0b11111 << 6);
/// A new layout in which a chunk's address is not its place any more.
const REMAP: u64 = 1 << 12;

type Key = (u64, u8, u64);

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// A call that fills or reads `buf`. What it returns is not always an error
/// number.
fn call(file: &File, number: u32, buf: &mut [u8]) -> io::Result<i32> {
    // SAFETY: each caller gives a buffer of the size its call number states.
    match unsafe { libc::ioctl(file.as_raw_fd(), number as _, buf.as_mut_ptr()) } {
        n if n < 0 => Err(io::Error::last_os_error()),
        n => Ok(n),
    }
}

/// Every item of `tree` between two keys. Tree 0: the subvolume `file` is in.
fn search(file: &File, tree: u64, from: Key, to: Key, mut item: impl FnMut(Key, &[u8])) -> io::Result<()> {
    const HEAD: usize = 112;
    const ROOM: usize = 64 << 10;
    let mut buf = vec![0u8; HEAD + ROOM];
    let mut from = from;
    loop {
        buf[..HEAD].fill(0);
        let set = |buf: &mut [u8], at: usize, v: u64| buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, v) in [(0, tree), (8, from.0), (16, to.0), (24, from.2), (32, to.2), (48, u64::MAX), (104, ROOM as u64)] {
            set(&mut buf, at, v);
        }
        buf[56..60].copy_from_slice(&u32::from(from.1).to_le_bytes());
        buf[60..64].copy_from_slice(&u32::from(to.1).to_le_bytes());
        buf[64..68].copy_from_slice(&u32::MAX.to_le_bytes());
        call(file, TREE_SEARCH_V2, &mut buf)?;
        let found = u32_at(&buf, 64).unwrap_or(0);
        let mut at = HEAD;
        let mut last = None;
        for _ in 0..found {
            let head = (u64_at(&buf, at + 8), u64_at(&buf, at + 16), u32_at(&buf, at + 24), u32_at(&buf, at + 28));
            let (Some(object), Some(offset), Some(kind), Some(len)) = head else { break };
            let key = (object, kind as u8, offset);
            let Some(data) = buf.get(at + 32..at + 32 + len as usize) else { break };
            item(key, data);
            last = Some(key);
            at += 32 + len as usize;
        }
        // On from the next key there is.
        from = match last {
            None => return Ok(()),
            Some((o, k, u64::MAX)) if k == u8::MAX => (o + 1, 0, 0),
            Some((o, k, u64::MAX)) => (o, k + 1, 0),
            Some((o, k, n)) => (o, k, n + 1),
        };
        if from > to {
            return Ok(());
        }
    }
}

/// A part of the volume and where it is on the drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub at: u64,
    pub len: u64,
    kind: u64,
    /// Two for one that is kept twice.
    places: Vec<u64>,
}

impl Chunk {
    pub fn data(&self) -> bool {
        self.kind & DATA != 0
    }
    pub fn end(&self) -> u64 {
        self.at + self.len
    }
    fn parse(at: u64, item: &[u8]) -> Option<Chunk> {
        let stripes = usize::from(u16_at(item, 44)?);
        Some(Chunk {
            at,
            len: u64_at(item, 0)?,
            kind: u64_at(item, 24)?,
            places: (0..stripes).map(|i| u64_at(item, 48 + i * 32 + 8)).collect::<Option<_>>()?,
        })
    }
    /// The places on the drive of a part of the volume inside this chunk.
    fn on_drive(&self, at: u64, len: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.places.iter().map(move |p| (p + (at - self.at), len))
    }
}

/// The chunks in the order of their addresses.
pub(crate) fn chunks(file: &File) -> io::Result<Vec<Chunk>> {
    let mut all = Vec::new();
    search(file, CHUNK_TREE, (0, CHUNK_ITEM, 0), (u64::MAX, CHUNK_ITEM, u64::MAX), |key, item| {
        if key.1 == CHUNK_ITEM {
            all.extend(Chunk::parse(key.2, item));
        }
    })?;
    all.sort_by_key(|c| c.at);
    Ok(all)
}

pub(crate) fn chunk_of(chunks: &[Chunk], at: u64) -> Option<&Chunk> {
    let i = chunks.partition_point(|c| c.at <= at);
    chunks[..i].last().filter(|c| at < c.end())
}

/// Bytes in use in the chunk at `at`; 0 when it is gone.
pub(crate) fn used_of(file: &File, at: u64) -> io::Result<u64> {
    let mut used = None;
    for tree in [EXTENT_TREE, BLOCK_GROUP_TREE] {
        let found = search(file, tree, (at, BLOCK_GROUP_ITEM, 0), (at, BLOCK_GROUP_ITEM, u64::MAX), |_, item| {
            used = u64_at(item, 0);
        });
        match found {
            // A volume without the second tree.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => r?,
        }
        if used.is_some() {
            break;
        }
    }
    Ok(used.unwrap_or(0))
}

/// The part of a file that lies in one place of the volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    /// Where in the file.
    pub at: u64,
    pub len: u64,
    /// The extent it is in: its address, and its length there.
    pub extent: u64,
    pub extent_len: u64,
    offset: u64,
    packed: bool,
    encrypted: bool,
    /// Room that was taken and not written yet.
    empty: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pieces {
    /// The data of a small file is beside its name, not in a chunk of data.
    pub inline: bool,
    pub list: Vec<Piece>,
}

fn piece(at: u64, item: &[u8]) -> Option<Option<Piece>> {
    let kind = *item.get(20)?;
    if kind == 0 {
        return Some(None);
    }
    Some(Some(Piece {
        at,
        extent: u64_at(item, 21)?,
        extent_len: u64_at(item, 29)?,
        offset: u64_at(item, 37)?,
        len: u64_at(item, 45)?,
        packed: *item.get(16)? != 0,
        encrypted: *item.get(17)? != 0,
        empty: kind == 2,
    }))
}

pub(crate) fn pieces(file: &File) -> io::Result<Pieces> {
    let ino = file.metadata()?.ino();
    let mut out = Pieces::default();
    search(file, 0, (ino, EXTENT_DATA, 0), (ino, EXTENT_DATA, u64::MAX), |key, item| match piece(key.2, item) {
        Some(None) => out.inline = true,
        // An address of 0 is a hole.
        Some(Some(p)) if p.extent != 0 => out.list.push(p),
        _ => {}
    })?;
    Ok(out)
}

/// The places on the drive. `None`: a chunk that is not on the list (made
/// since).
fn layout_of(pieces: &Pieces, chunks: &[Chunk]) -> Option<Layout> {
    let mut l = Layout { known: true, inline: pieces.inline, ..Default::default() };
    let mut before = 0;
    for p in &pieces.list {
        l.compressed |= p.packed;
        l.encrypted |= p.encrypted;
        let chunk = chunk_of(chunks, p.extent)?;
        let place = chunk.places.first()? + (p.extent - chunk.at);
        // Of a packed extent all is read, however little of it is of this
        // file, and once.
        let (start, len) = match p.packed {
            true if p.extent == before => continue,
            true => (place, p.extent_len),
            false => (place + p.offset, p.len),
        };
        before = p.extent;
        let next = Extent { logical: p.at, len, physical: (!p.empty).then_some(start) };
        match l.extents.last_mut() {
            Some(last)
                if !p.packed
                    && !p.empty
                    && last.logical + last.len == p.at
                    && last.physical.map(|x| x + last.len) == next.physical =>
            {
                last.len += len
            }
            _ => l.extents.push(next),
        }
    }
    Some(l)
}

/// The chunks as they were a moment ago: a scan asks for each file.
fn recent_chunks(file: &File, dev: u64, again: bool) -> io::Result<Arc<Vec<Chunk>>> {
    type Known = HashMap<u64, (Instant, Arc<Vec<Chunk>>)>;
    static KNOWN: OnceLock<Mutex<Known>> = OnceLock::new();
    let known = KNOWN.get_or_init(Default::default);
    if let Some((at, chunks)) = known.lock().unwrap().get(&dev).filter(|_| !again) {
        if at.elapsed() < Duration::from_secs(1) {
            return Ok(chunks.clone());
        }
    }
    let chunks = Arc::new(chunks(file)?);
    known.lock().unwrap().insert(dev, (Instant::now(), chunks.clone()));
    Ok(chunks)
}

pub(crate) fn is_btrfs(file: &File) -> bool {
    // SAFETY: plain data, filled by the call.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor and a structure to fill.
    unsafe { libc::fstatfs(file.as_raw_fd(), &mut s) == 0 && s.f_type as i64 == MAGIC }
}

fn layout(file: &File, m: &Meta) -> Option<io::Result<Layout>> {
    // Only a file system without a device of its own; ext4 has one.
    if split_dev(m.id.0).0 != 0 || !is_btrfs(file) {
        return None;
    }
    let placed = (|| {
        let pieces = pieces(file)?;
        for again in [false, true] {
            if let Some(l) = layout_of(&pieces, &recent_chunks(file, m.id.0, again)?) {
                return Ok(l);
            }
        }
        Err(io::Error::other("the file is in a chunk that is not there"))
    })();
    match placed {
        // Without root FIEMAP has to do.
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => None,
        r => Some(r),
    }
}

/// A folder to ask about the volume it is in.
pub(crate) fn open(folder: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(folder)
}

struct FsInfo {
    fsid: [u8; 16],
    drives: u64,
    last_drive: u64,
    sector: u64,
}

fn info(file: &File) -> io::Result<FsInfo> {
    let mut b = [0u8; 1024];
    call(file, FS_INFO, &mut b)?;
    Ok(FsInfo {
        fsid: b[16..32].try_into().unwrap(),
        drives: u64_at(&b, 8).unwrap_or(0),
        last_drive: u64_at(&b, 0).unwrap_or(0),
        sector: u32_at(&b, 36).unwrap_or(4096).into(),
    })
}

/// The device of a btrfs on one drive, and its size. `None`: not a btrfs, or
/// one on several.
pub fn device(root: &Path) -> Option<(PathBuf, u64)> {
    let file = open(root).ok().filter(is_btrfs)?;
    let info = info(&file).ok().filter(|i| i.drives == 1)?;
    (1..=info.last_drive).find_map(|id| {
        let mut b = [0u8; 4096];
        b[..8].copy_from_slice(&id.to_le_bytes());
        call(&file, DEV_INFO, &mut b).ok()?;
        let path = b[3072..].split(|c| *c == 0).next()?;
        Some((PathBuf::from(OsStr::from_bytes(path)), u64_at(&b, 32)?))
    })
}

/// The kernel's name of that device.
pub fn device_name(root: &Path) -> Option<String> {
    kernel_name(&device(root)?.0)
}

/// Why nothing can be moved on the btrfs at `root`: it is on several drives,
/// or keeps data and metadata in one chunk. `None`: it can.
pub fn unsuitable(root: &Path) -> Option<&'static str> {
    if device(root).is_none() {
        return Some("several drives");
    }
    let chunks = open(root).and_then(|f| chunks(&f)).ok()?;
    let any = |test: &dyn Fn(u64) -> bool| chunks.iter().any(|c| test(c.kind));
    if any(&|k| k & (SEVERAL | REMAP) != 0) {
        return Some("chunks of an unknown kind");
    }
    any(&|k| k & DATA != 0 && k & METADATA != 0).then_some("mixed chunks")
}

/// A snapshot shares its data with the subvolume it was made of: read there,
/// not again.
fn is_snapshot(file: &File) -> bool {
    let mut b = [0u8; 504];
    call(file, GET_SUBVOL_INFO, &mut b).is_ok_and(|_| b[312..328] != [0; 16])
}

fn same_volume(a: &File, b: &File) -> bool {
    is_btrfs(b) && matches!((info(a), info(b)), (Ok(a), Ok(b)) if a.fsid == b.fsid)
}

/// The other places where subvolumes of the volume mounted at `root` are
/// mounted. The one that has them all in it comes last.
pub fn mounts(root: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut all = parse_mountinfo(&text);
    all.retain(|m| m.fstype == "btrfs");
    let Ok(here) = open(root).and_then(|f| if is_btrfs(&f) { Ok(f) } else { Err(io::ErrorKind::Other.into()) }) else {
        return Vec::new();
    };
    if !all.iter().any(|m| Path::new(&m.mount_point) == root) {
        return Vec::new();
    }
    all.retain(|m| Path::new(&m.mount_point) != root && open(Path::new(&m.mount_point)).is_ok_and(|f| same_volume(&here, &f)));
    all.sort_by_key(|m| (m.fs_root == "/", m.mount_point.clone()));
    all.dedup_by(|a, b| a.mount_point == b.mount_point);
    all.into_iter().map(|m| m.mount_point.into()).collect()
}

/// The library asks here about btrfs, and about exFAT and FAT, from now on.
pub(crate) fn install() {
    let _ = sys::SUBVOLUMES.set(sys::Subvolumes {
        roots: mounts,
        enter: |root, folder| {
            let anonymous = std::fs::symlink_metadata(folder).is_ok_and(|m| split_dev(m.dev()).0 == 0);
            anonymous
                && matches!((open(root), open(folder)), (Ok(a), Ok(b)) if same_volume(&a, &b) && !is_snapshot(&b))
        },
        layout: |file, m| layout(file, m).or_else(|| crate::in_place::layout(file, m)),
    });
}

/// What is in use of the drive: every place and its length, in order.
pub(crate) fn used_places(file: &File, chunks: &[Chunk]) -> io::Result<Vec<(u64, u64)>> {
    let sector = info(file)?.sector;
    let mut free: Vec<(u64, u64)> = Vec::new();
    let asked = search(file, FREE_SPACE_TREE, (0, 0, 0), (u64::MAX, u8::MAX, u64::MAX), |key, item| match key.1 {
        FREE_SPACE_EXTENT => free.push((key.0, key.2)),
        FREE_SPACE_BITMAP => free.extend(free_bits(key.0, key.2, sector, item)),
        _ => {}
    });
    match asked {
        // An old volume: how much of each chunk is known, not where.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            for c in chunks {
                let used = used_of(file, c.at)?;
                free.push((c.at + used, c.len.saturating_sub(used)));
            }
        }
        r => r?,
    }
    Ok(used_of_free(free, chunks))
}

/// The free places that a map of bits tells, neighbours joined.
fn free_bits(at: u64, len: u64, sector: u64, bits: &[u8]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for i in 0..(len / sector).min(bits.len() as u64 * 8) {
        if bits[(i / 8) as usize] >> (i % 8) & 1 == 0 {
            continue;
        }
        let start = at + i * sector;
        match out.last_mut() {
            Some((s, n)) if *s + *n == start => *n += sector,
            _ => out.push((start, sector)),
        }
    }
    out
}

fn used_of_free(mut free: Vec<(u64, u64)>, chunks: &[Chunk]) -> Vec<(u64, u64)> {
    free.sort_unstable();
    let mut used = Vec::new();
    let mut next = free.into_iter().peekable();
    for c in chunks {
        let mut at = c.at;
        while let Some((start, len)) = next.next_if(|f| f.0 < c.end()) {
            if start > at {
                used.extend(c.on_drive(at, start - at));
            }
            at = at.max(start + len);
        }
        if at < c.end() {
            used.extend(c.on_drive(at, c.end() - at));
        }
    }
    used.sort_unstable();
    used
}

/// The place of a chunk on the drive, for the map.
pub(crate) fn place_of(chunk: &Chunk) -> (u64, u64) {
    (chunk.places.first().copied().unwrap_or(0), chunk.len)
}

/// What came of [`move_chunk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Moved {
    Yes,
    /// A swap file that is in use lies in it.
    Busy,
    /// It was gone already: nothing lay in it any more.
    Gone,
    Stopped,
}

/// Move all that lies in the chunk at `at` to new places. Returns when it is
/// done; [`stop_move`] from another thread, or the end of the process, ends it
/// between two extents, and what was moved stays moved.
pub(crate) fn move_chunk(file: &File, at: u64) -> io::Result<Moved> {
    const ARGS_VRANGE: u64 = 1 << 4;
    let mut b = [0u8; 1024];
    let mut set = |at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    set(0, DATA);
    set(16 + 40, at);
    set(16 + 48, at + 1);
    set(16 + 64, ARGS_VRANGE);
    match call(file, BALANCE_V2, &mut b) {
        Ok(0) => {}
        // One such operation at a time: a balance, a device added or removed.
        Ok(_) => return Err(io::ErrorKind::ResourceBusy.into()),
        Err(e) => {
            return match e.raw_os_error() {
                Some(libc::ECANCELED | libc::EINTR) => Ok(Moved::Stopped),
                Some(libc::EINPROGRESS) => Err(io::ErrorKind::ResourceBusy.into()),
                Some(libc::ETXTBSY) => Ok(Moved::Busy),
                _ => Err(e),
            }
        }
    }
    if u64_at(&b, 424 + 16).unwrap_or(0) > 0 {
        return Ok(Moved::Yes);
    }
    Ok(match chunks(file)?.iter().any(|c| c.at == at) {
        true => Moved::Busy,
        false => Moved::Gone,
    })
}

/// End the move that runs now. An error when none does.
pub(crate) fn stop_move(file: &File) -> io::Result<()> {
    const CANCEL: libc::c_int = 2;
    // SAFETY: the number is passed by value.
    match unsafe { libc::ioctl(file.as_raw_fd(), BALANCE_CTL as _, CANCEL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A file without checksums (`chattr +C`: disk images, databases): btrfs
/// cannot tell whether its data is what it was.
pub(crate) fn without_checksums(file: &File) -> bool {
    const FS_IOC_GETFLAGS: u32 = 0x8008_6601;
    const NOCOW: libc::c_long = 0x0080_0000;
    let mut flags: libc::c_long = 0;
    // SAFETY: the call fills one number.
    unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS as _, &mut flags) == 0 && flags & NOCOW != 0 }
}

/// Everything written so far gets its place.
pub(crate) fn sync(file: &File) {
    // SAFETY: an open descriptor.
    unsafe { libc::syncfs(file.as_raw_fd()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUP: u64 = 1 << 5;

    fn chunk(at: u64, len: u64, kind: u64, places: &[u64]) -> Chunk {
        Chunk { at, len, kind, places: places.to_vec() }
    }

    #[test]
    fn a_chunk_is_read_from_its_item() {
        let mut item = vec![0u8; 48 + 2 * 32];
        item[..8].copy_from_slice(&1000u64.to_le_bytes());
        item[24..32].copy_from_slice(&(METADATA | DUP).to_le_bytes());
        item[44..46].copy_from_slice(&2u16.to_le_bytes());
        item[56..64].copy_from_slice(&70u64.to_le_bytes());
        item[88..96].copy_from_slice(&90u64.to_le_bytes());
        let c = Chunk::parse(500, &item).unwrap();
        assert_eq!(c, chunk(500, 1000, METADATA | DUP, &[70, 90]));
        assert_eq!(c.on_drive(510, 5).collect::<Vec<_>>(), [(80, 5), (100, 5)]);
        assert!(Chunk::parse(0, &item[..60]).is_none(), "a cut item");
        let all = [chunk(100, 50, DATA, &[0]), chunk(200, 50, DATA, &[50])];
        let of = |at| chunk_of(&all, at).map(|c| c.at);
        assert_eq!([of(99), of(100), of(149), of(150), of(249), of(250)], [None, Some(100), Some(100), None, Some(200), None]);
    }

    fn extent_item(kind: u8, packed: u8, extent: u64, extent_len: u64, offset: u64, len: u64) -> Vec<u8> {
        let mut b = vec![0u8; 21];
        (b[16], b[20]) = (packed, kind);
        [extent, extent_len, offset, len].iter().for_each(|v| b.extend(v.to_le_bytes()));
        b
    }

    #[test]
    fn a_file_is_placed_on_the_drive() {
        const M: u64 = 1 << 20;
        let chunks = [chunk(100 * M, 10 * M, DATA, &[5 * M]), chunk(200 * M, 10 * M, DATA, &[50 * M])];
        let make = |items: &[(u64, Vec<u8>)]| Pieces {
            inline: items.iter().any(|i| piece(i.0, &i.1) == Some(None)),
            list: items.iter().filter_map(|i| piece(i.0, &i.1).flatten()).collect(),
        };
        // Two extents side by side are one place; a part of an extent begins
        // inside it; room not written has no place.
        let plain = make(&[
            (0, extent_item(1, 0, 100 * M, M, 0, M)),
            (M, extent_item(1, 0, 101 * M, M, 0, M)),
            (2 * M, extent_item(1, 0, 200 * M, 4 * M, M, 2 * M)),
            (4 * M, extent_item(2, 0, 205 * M, M, 0, M)),
        ]);
        let l = layout_of(&plain, &chunks).unwrap();
        let places: Vec<_> = l.extents.iter().map(|e| (e.logical / M, e.len / M, e.physical.map(|p| p / M))).collect();
        assert_eq!(places, [(0, 2, Some(5)), (2, 2, Some(51)), (4, 1, None)]);
        assert!(l.known && !l.compressed && !l.inline);
        // A packed extent is read whole, and once.
        let packed = make(&[
            (0, extent_item(1, 3, 100 * M, 4096, 0, 8192)),
            (8192, extent_item(1, 3, 100 * M, 4096, 8192, 8192)),
            (16384, extent_item(1, 3, 100 * M + 4096, 8192, 0, 131072)),
        ]);
        let l = layout_of(&packed, &chunks).unwrap();
        assert!(l.compressed);
        assert_eq!(l.extents.iter().map(|e| (e.len, e.physical.unwrap() - 5 * M)).collect::<Vec<_>>(), [(4096, 0), (8192, 4096)]);
        assert!(layout_of(&make(&[(0, vec![0; 30])]), &chunks).unwrap().inline);
        assert_eq!(layout_of(&make(&[(0, extent_item(1, 0, 300 * M, M, 0, M))]), &chunks), None, "a chunk made since");
        assert_eq!(piece(0, &[1; 30]), None, "a cut item");
    }

    #[test]
    fn what_is_not_free_in_a_chunk_is_in_use() {
        let chunks = [chunk(100, 50, DATA, &[1000]), chunk(200, 50, METADATA | DUP, &[2000, 3000])];
        assert_eq!(free_bits(0, 48, 4, &[0b0000_0110, 0b1]), [(4, 8), (32, 4)]);
        let used = used_of_free(vec![(210, 40), (100, 10), (120, 5)], &chunks);
        assert_eq!(used, [(1010, 10), (1025, 25), (2000, 10), (3000, 10)]);
        assert!(used_of_free(vec![(100, 50), (200, 50)], &chunks).is_empty());
    }
}
