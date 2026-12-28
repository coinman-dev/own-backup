//! The refresh on NTFS on Windows: files are written anew where they lie.
//!
//! An SSD does not write over cells that hold data: what is written to an
//! address goes to fresh cells, whatever was there before. So each piece of a
//! slow file is read and written back to the same place. It is read slowly
//! once; a move ([`crate::refresh::moved`]) has it read twice, by us for the
//! hash and by NTFS for the move.
//!
//! Windows does not let anybody write to a mounted volume past its file
//! system, as is done on Linux ([`crate::in_place`]), so the pieces are
//! written through the file. What must hold while that goes on:
//! - Nobody else writes to the file. It is opened so that writers are not let
//!   in; NTFS refuses that while the file is open for writing, and also while
//!   a program has it mapped into its memory for writing, though all its
//!   handles are closed. Nothing says so in the documentation, so it is tried
//!   out first ([`guarded`]); where it does not hold, files are moved.
//! - Nobody is refused the file because of us. With a read-handle oplock who
//!   wants it (to write, to read without letting others write, to rename or
//!   delete it) waits until we let go, and we are told: after the piece in work.
//! - What was written stays in memory until it was read again from the disk and
//!   is the same; if not, it is written once more.
//! - The times and attributes of the file stay as they were.
//!
//! What cannot be written in this way is left to the move: compressed and
//! encrypted files, those a program holds, running programs among them, and
//! those the service may not write to.

use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ssd_refresh::common::{Kind, Layout, Meta};
use ssd_refresh::outcome::RunStatus;
use ssd_refresh::reader::ReadOptions;
use ssd_refresh::report::read_refresh;
use ssd_refresh::sys::{self, AlignedBuf};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_DISK_FULL, ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    ERROR_USER_MAPPED_FILE, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileBasicInfo, GetDiskFreeSpaceW, ReadFile, SetFileInformationByHandle, WriteFile, CREATE_NEW,
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO, FILE_CREATION_DISPOSITION, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
    FILE_FLAG_WRITE_THROUGH, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    FSCTL_REQUEST_OPLOCK, OPLOCK_LEVEL_CACHE_HANDLE, OPLOCK_LEVEL_CACHE_READ, REQUEST_OPLOCK_CURRENT_VERSION,
    REQUEST_OPLOCK_INPUT_BUFFER, REQUEST_OPLOCK_INPUT_FLAG_REQUEST, REQUEST_OPLOCK_OUTPUT_BUFFER,
};
use windows::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_WRITE, PAGE_READWRITE};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};

use crate::map::DiskMap;
use crate::refresh::{summary, RefreshSummary, Work};
use crate::rewrite::{
    all, batch, foretold, foretold_moved, part, reached, show_written, Meter, Outcome, Piece, Rewrite, Slow, Speed, BATCH,
    NOTE, PIECE,
};
use crate::run_log::{name, waiting, Log, Row};
use crate::scan::Progress;

/// Pieces are written for this long before they are compared: who waits for the
/// file waits for that too, and a slow drive may be slow once more.
const LONGEST: Duration = Duration::from_secs(2);

/// A path as it is, however long and whatever its end.
fn wide(path: &Path) -> Vec<u16> {
    let given = path.as_os_str();
    let plain = !given.to_string_lossy().starts_with(r"\\");
    let start = if plain { r"\\?\" } else { "" };
    start.encode_utf16().chain(given.encode_wide()).chain([0]).collect()
}

fn open(path: &Path, access: u32, share: FILE_SHARE_MODE, how: FILE_CREATION_DISPOSITION, flags: FILE_FLAGS_AND_ATTRIBUTES) -> io::Result<File> {
    let path = wide(path);
    // SAFETY: a path that ends in a zero.
    let h = unsafe { CreateFileW(PCWSTR(path.as_ptr()), access, share, None, how, flags, HANDLE::default()) }.map_err(of)?;
    // SAFETY: just opened, and nobody else's.
    Ok(unsafe { File::from_raw_handle(h.0) })
}

fn of(e: windows::core::Error) -> io::Error {
    // HRESULT_FROM_WIN32 keeps the number in the low half.
    io::Error::from_raw_os_error(e.code().0 & 0xFFFF)
}

fn is(e: &io::Error, one_of: &[windows::Win32::Foundation::WIN32_ERROR]) -> bool {
    e.raw_os_error().is_some_and(|c| one_of.iter().any(|o| o.0 == c as u32))
}

/// Another program has the file; it may let it go.
fn in_use(e: &io::Error) -> bool {
    is(e, &[ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_USER_MAPPED_FILE])
}

fn handle(f: &File) -> HANDLE {
    HANDLE(f.as_raw_handle())
}

const WRITES: u32 = GENERIC_READ.0 | GENERIC_WRITE.0;

/// The file for us alone to write to; others may read it.
fn open_alone(path: &Path) -> io::Result<File> {
    let flags = FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED;
    open(path, WRITES, FILE_SHARE_READ, OPEN_EXISTING, flags)
}

/// Whether this Windows refuses [`open_alone`] while a program has the file
/// mapped for writing and no handle to it: tried with a file of our own. One
/// that let us in would let what that program writes be lost.
fn guarded() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        let answer = try_guard();
        match &answer {
            Ok(true) => {}
            other => tracing::warn!(?other, "SSD refresh: a file mapped for writing is not kept from us; files are moved, not written in place"),
        }
        answer.unwrap_or(false)
    })
}

fn try_guard() -> io::Result<bool> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = std::env::temp_dir().join(format!("own-backup-{}-{nanos}.tmp", std::process::id()));
    let shared = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    // Goes when the last handle does, also when we are killed.
    let _file = open(&path, 0x0001_0000, shared, CREATE_NEW, FILE_FLAG_DELETE_ON_CLOSE)?;
    let writer = open(&path, WRITES, shared, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    writer.set_len(4096)?;
    let try_open = || open(&path, WRITES, FILE_SHARE_READ | FILE_SHARE_DELETE, OPEN_EXISTING, FILE_FLAG_OVERLAPPED);
    // SAFETY: a mapping of our own file, closed below.
    let view = unsafe {
        let section = CreateFileMappingW(handle(&writer), None, PAGE_READWRITE, 0, 0, PCWSTR::null()).map_err(of)?;
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 0);
        let _ = CloseHandle(section);
        view
    };
    if view.Value.is_null() {
        return Err(io::Error::last_os_error());
    }
    drop(writer);
    let mapped = try_open();
    // SAFETY: the view of above.
    unsafe { UnmapViewOfFile(view) }.map_err(of)?;
    // Refused while it was mapped, and for no other reason.
    Ok(mapped.is_err_and(|e| in_use(&e)) && try_open().is_ok())
}

/// An event and what the system keeps of a request while it runs.
struct Request(Box<OVERLAPPED>);

impl Request {
    fn new(at: u64) -> io::Result<Request> {
        let mut o = Box::new(OVERLAPPED::default());
        o.Anonymous.Anonymous.Offset = at as u32;
        o.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
        // SAFETY: a plain event.
        o.hEvent = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(of)?;
        Ok(Request(o))
    }
    /// The end of a request that was just made on `file`.
    fn end(&self, file: &File, made: windows::core::Result<()>) -> io::Result<usize> {
        if let Err(e) = made.map_err(of) {
            if !is(&e, &[ERROR_IO_PENDING]) {
                return Err(e);
            }
        }
        let mut n = 0;
        // SAFETY: the request made with this structure.
        unsafe { GetOverlappedResult(handle(file), &*self.0, &mut n, true) }.map_err(of)?;
        Ok(n as usize)
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        // SAFETY: made in `new`.
        let _ = unsafe { CloseHandle(self.0.hEvent) };
    }
}

fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    let mut r = Request::new(at)?;
    // SAFETY: the buffer and the structure live until the request has ended.
    let made = unsafe { ReadFile(handle(file), Some(buf), None, Some(&mut *r.0)) };
    match r.end(file, made)? {
        n if n == buf.len() => Ok(()),
        _ => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

/// A drive that fails, for the tests.
#[cfg(test)]
#[derive(Clone, Copy)]
enum Fault {
    None,
    /// Spoils so many writes.
    Spoil(u32),
    Refuse,
}
#[cfg(test)]
thread_local!(static FAULT: std::cell::Cell<Fault> = const { std::cell::Cell::new(Fault::None) });

fn write_at(file: &File, buf: &[u8], at: u64) -> io::Result<()> {
    #[cfg(test)]
    match FAULT.get() {
        Fault::Refuse => return Err(io::Error::from_raw_os_error(1117)),
        Fault::Spoil(n) if n > 0 => {
            FAULT.set(Fault::Spoil(n - 1));
            let mut other = AlignedBuf::new(buf.len());
            let spoiled = part(&mut other, 0, buf.len());
            spoiled.copy_from_slice(buf);
            spoiled[buf.len() / 2] ^= 1;
            return write_through(file, spoiled, at);
        }
        _ => {}
    }
    write_through(file, buf, at)
}

fn write_through(file: &File, buf: &[u8], at: u64) -> io::Result<()> {
    let mut r = Request::new(at)?;
    // SAFETY: as in `read_at`.
    let made = unsafe { WriteFile(handle(file), Some(buf), None, Some(&mut *r.0)) };
    match r.end(file, made)? {
        n if n == buf.len() => Ok(()),
        _ => Err(io::ErrorKind::WriteZero.into()),
    }
}

/// A file that is ours to write to until this is dropped. Who wants it
/// meanwhile waits for that.
struct Held {
    file: std::mem::ManuallyDrop<File>,
    /// Completes when somebody waits.
    asked: Request,
    _buffers: Box<(REQUEST_OPLOCK_INPUT_BUFFER, REQUEST_OPLOCK_OUTPUT_BUFFER)>,
    attributes: u32,
}

impl Held {
    /// `None`: it is not to be had now.
    fn new(file: File) -> io::Result<Option<Held>> {
        // First of all: until it is given, who opens the file is refused.
        let mut buffers = Box::new((
            REQUEST_OPLOCK_INPUT_BUFFER {
                StructureVersion: REQUEST_OPLOCK_CURRENT_VERSION as u16,
                StructureLength: size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u16,
                RequestedOplockLevel: OPLOCK_LEVEL_CACHE_READ | OPLOCK_LEVEL_CACHE_HANDLE,
                Flags: REQUEST_OPLOCK_INPUT_FLAG_REQUEST,
            },
            REQUEST_OPLOCK_OUTPUT_BUFFER::default(),
        ));
        let mut asked = Request::new(0)?;
        // SAFETY: both buffers and the structure are kept in `Held` until the
        // request has ended (`drop`).
        let made = unsafe {
            DeviceIoControl(
                handle(&file),
                FSCTL_REQUEST_OPLOCK,
                Some((&raw const buffers.0).cast()),
                size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u32,
                Some((&raw mut buffers.1).cast()),
                size_of::<REQUEST_OPLOCK_OUTPUT_BUFFER>() as u32,
                None,
                Some(&mut *asked.0),
            )
        };
        // Given, it goes on until it is taken away.
        match made.map_err(of) {
            Err(e) if is(&e, &[ERROR_IO_PENDING]) => {}
            _ => return Ok(None),
        }
        // Until the attributes are known: as if the archive one was set.
        let mut held = Held { file: std::mem::ManuallyDrop::new(file), asked, _buffers: buffers, attributes: FILE_ATTRIBUTE_ARCHIVE.0 };
        // A time of -1: what is done with this handle does not change it.
        set_basic(&held.file, FILE_BASIC_INFO { LastAccessTime: -1, LastWriteTime: -1, ChangeTime: -1, ..Default::default() })?;
        held.attributes = held.file.metadata()?.file_attributes();
        Ok(Some(held))
    }

    /// A program waits for the file.
    fn wanted(&self) -> bool {
        // SAFETY: the event of the request.
        unsafe { WaitForSingleObject(self.asked.0.hEvent, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // A write sets the archive attribute, whatever is done about the times.
        let archive = FILE_ATTRIBUTE_ARCHIVE.0;
        if self.attributes & archive == 0 {
            let now = self.file.metadata().map_or(0, |m| m.file_attributes());
            if now & archive != 0 {
                let mut info = FILE_BASIC_INFO { LastAccessTime: -1, LastWriteTime: -1, ChangeTime: -1, ..Default::default() };
                info.FileAttributes = match now & !archive {
                    0 => FILE_ATTRIBUTE_NORMAL.0,
                    other => other,
                };
                if let Err(e) = set_basic(&self.file, info) {
                    tracing::warn!(error = %e, "SSD refresh: the archive attribute stays set");
                }
            }
        }
        // Closed with the oplock still on it: who waits is let in, and nobody is
        // refused in between. That ends the request, if it has not ended.
        // SAFETY: not used after this; the event is of the request, whose
        // buffers live until it is over.
        unsafe {
            std::mem::ManuallyDrop::drop(&mut self.file);
            WaitForSingleObject(self.asked.0.hEvent, INFINITE);
        }
    }
}

fn set_basic(file: &File, info: FILE_BASIC_INFO) -> io::Result<()> {
    // SAFETY: the structure this class of information has.
    unsafe { SetFileInformationByHandle(handle(file), FileBasicInfo, (&raw const info).cast::<c_void>(), size_of::<FILE_BASIC_INFO>() as u32) }.map_err(of)
}

/// Whether files of the volume at `root` are written anew where they lie.
pub(crate) fn is_here(root: &Path) -> bool {
    sys::volume(root).is_ok_and(|v| v.fs.eq_ignore_ascii_case("NTFS")) && guarded()
}

/// Of other kinds NTFS does not write what it is given to the place where the
/// data lies.
fn here(kind: Kind) -> bool {
    matches!(kind, Kind::Normal | Kind::Sparse)
}

fn elsewhere(kind: Kind) -> bool {
    matches!(kind, Kind::Encrypted | Kind::Compressed)
}

/// The files whose move was cut short: the log has the hash of before it, and
/// the library compares.
fn half_moved(log: &Path) -> io::Result<HashSet<String>> {
    if !log.exists() {
        return Ok(HashSet::new());
    }
    let rows = read_refresh(log)?.into_iter();
    Ok(rows.filter(|r| r["status"] == "PARTIAL" && !r["sha_before"].is_empty()).filter_map(|mut r| r.remove("path")).collect())
}

/// Path, size and speed.
type Found = Vec<(PathBuf, u64, f64)>;

/// The files that wait: those written where they lie, and those that are moved.
fn both(report: &Path, log: &Path, force: bool) -> io::Result<(Found, Found)> {
    let half = half_moved(log)?;
    let (rest, stay) = waiting(report, log, force, here)?.into_iter().partition(|f| half.contains(&name(&f.0)));
    let mut moved: Found = rest;
    moved.extend(waiting(report, log, force, elsewhere)?);
    Ok((stay, moved))
}

/// What a refresh of `report` does here, for the warnings. Which files other
/// programs hold is not known yet.
pub(crate) fn work(report: &Path, log: Option<&Path>, mut work: Work) -> io::Result<Work> {
    let (stay, moved) = both(report, log.unwrap_or(Path::new("")), false)?;
    let secs = |files: &Found, of: fn(u64, f64) -> f64| files.iter().map(|f| of(f.1, f.2)).sum::<f64>();
    work.secs = secs(&stay, foretold) + secs(&moved, foretold_moved);
    work.in_place = true;
    work.moved_files = moved.len();
    work.moved_bytes = moved.iter().map(|f| f.1).sum();
    Ok(work)
}

/// The pieces of a file of `size` bytes from `from` on: whole sectors that lie
/// on the disk. Its last bytes, less than a sector, stay as they are: written
/// as a whole one they would make the file longer.
fn pieces(l: &Layout, size: u64, from: u64, sector: u64) -> Vec<Piece> {
    let whole = size / sector * sector;
    let mut out = Vec::new();
    for x in l.on_disk() {
        let Some(place) = x.physical else { continue };
        let end = (x.logical + x.len).min(whole);
        let mut at = x.logical;
        while at < end {
            let len = PIECE.min(end - at);
            if at >= from {
                out.push(Piece { logical: at, place: place + (at - x.logical), whole: len as usize, len, first: at == x.logical });
            }
            at += len;
        }
    }
    out
}

fn sector(root: &Path) -> io::Result<u64> {
    let mut path: Vec<u16> = root.as_os_str().encode_wide().collect();
    if path.last() != Some(&(b'\\' as u16)) {
        path.push(b'\\' as u16);
    }
    path.push(0);
    let mut bytes = 0;
    // SAFETY: a path that ends in a zero, and a number to fill.
    unsafe { GetDiskFreeSpaceW(PCWSTR(path.as_ptr()), None, Some(&mut bytes), None, None) }.map_err(of)?;
    match u64::from(bytes) {
        n if n.is_power_of_two() && n <= 4096 => Ok(n),
        n => Err(io::Error::other(format!("sectors of {n} bytes"))),
    }
}

/// What tells that the file is as it was at a stop. Not the whole key of the
/// library: the number of the last change in it is ours too.
pub(crate) fn state(m: &Meta) -> String {
    format!("{}:{}:{}", m.size, m.mtime, m.ctime)
}

struct Job<'a> {
    block: u64,
    sector: u64,
    buf: AlignedBuf,
    check: AlignedBuf,
    options: ReadOptions,
    stop: &'a (dyn Fn() -> bool + Sync),
    map: Option<Arc<Mutex<DiskMap>>>,
    meter: Meter,
    log: Log,
}

impl Job<'_> {
    /// Read each piece and write it back at once. Returns how many were, and
    /// why it cannot go on; the drive may still have them in its cache.
    fn write(&mut self, held: &Held, pieces: &[Piece], before: &mut Speed, mbps: f64) -> (usize, Option<Outcome>) {
        let mut at = 0;
        let begun = Instant::now();
        for (i, p) in pieces.iter().enumerate() {
            // They are compared before the file is let go.
            if i > 0 && begun.elapsed() > LONGEST {
                return (i, None);
            }
            if held.wanted() {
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
            match read_at(&held.file, bytes, p.logical) {
                Ok(()) => {}
                Err(e) if in_use(&e) => return (i, Some(Outcome::Busy)),
                Err(e) => return (i, Some(Outcome::Left("MOVE_FAILED", format!("Not read, at {}: {e}", p.logical)))),
            }
            before.add(p.len, start.elapsed().as_secs_f64(), &self.options);
            if let Some(map) = &self.map {
                let mut map = map.lock().unwrap();
                map.working_on(None);
                map.writing_to(Some((p.place, p.len)));
            }
            let put = put(&held.file, bytes, p.logical);
            if let Some(map) = &self.map {
                map.lock().unwrap().writing_to(None);
            }
            if let Err(e) = put {
                let there = part(&mut self.check, 0, bytes.len());
                let same = read_at(&held.file, there, p.logical).is_ok() && there == bytes;
                return (
                    i,
                    Some(match same {
                        true if in_use(&e) => Outcome::Busy,
                        // Not the drive's fault.
                        true if is(&e, &[ERROR_ACCESS_DENIED, ERROR_DISK_FULL]) => Outcome::Elsewhere,
                        true => Outcome::Refused(e),
                        false => Outcome::Damaged("VERIFY_FAILED", format!("Not written, at {}: {e}", p.logical)),
                    }),
                );
            }
            at += p.whole;
            self.meter.add(p.len, mbps);
            self.meter.tell(false);
        }
        (pieces.len(), None)
    }

    /// Read the pieces again and compare them with what was written; what is
    /// not the same is written once more.
    fn compare(&mut self, held: &Held, pieces: &[Piece], after: &mut Speed) -> Option<Outcome> {
        if pieces.is_empty() {
            return None;
        }
        let flushed = held.file.sync_all();
        let mut at = 0;
        let mut slow = Vec::new();
        for p in pieces {
            let mut found = Ok(false);
            for tries in 0..3 {
                let bytes = part(&mut self.buf, at, p.whole);
                if tries > 0 {
                    if let Err(e) = put(&held.file, bytes, p.logical).and_then(|()| held.file.sync_all()) {
                        found = Err(e);
                        continue;
                    }
                }
                let seen = part(&mut self.check, 0, p.whole);
                let start = Instant::now();
                found = read_at(&held.file, seen, p.logical).map(|()| seen == bytes);
                match &found {
                    Ok(true) => {
                        let mut one = Speed::default();
                        one.add(p.len, start.elapsed().as_secs_f64(), &self.options);
                        one.close(&self.options);
                        if one.slow && p.len >= PIECE {
                            slow.push((p.place, p.len));
                        }
                        after.add(p.len, one.secs, &self.options);
                        break;
                    }
                    // A reader locked it. It is all done once more later.
                    Err(e) if in_use(e) => return Some(Outcome::Busy),
                    _ => tracing::warn!(at = p.logical, place = p.place, tries, found = ?found, "SSD refresh: not the same when read again"),
                }
            }
            match found {
                Ok(true) => {}
                Ok(false) => return Some(Outcome::Damaged("MISMATCH", format!("Not what was written, at {}.", p.logical))),
                Err(e) => return Some(Outcome::Damaged("VERIFY_FAILED", format!("Not read again at {}: {e}", p.logical))),
            }
            at += p.whole;
        }
        if let Some(map) = &self.map {
            show_written(map, pieces, &slow);
        }
        // All of it is there, but the drive does not promise to keep it.
        flushed.err().map(Outcome::Refused)
    }
}

/// Written to the file. A drive that refuses once may not do so again.
fn put(file: &File, bytes: &[u8], at: u64) -> io::Result<()> {
    let mut last = Ok(());
    for tries in 0..3 {
        if tries > 0 {
            std::thread::sleep(Duration::from_millis(200));
        }
        last = write_at(file, bytes, at);
        if last.is_ok() {
            break;
        }
    }
    last
}

impl Rewrite for Job<'_> {
    fn rewrite(&mut self, f: &mut Slow) -> io::Result<Outcome> {
        let looks = match sys::open_meta(&f.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Left("SKIP_MISSING", e.to_string())),
            Err(_) => return Ok(Outcome::Elsewhere),
        };
        // Held by a program, running, or not ours to write to: the library
        // moves it if it can, and says why if not.
        let file = match open_alone(&f.path) {
            Ok(file) => file,
            Err(e) if in_use(&e) => return Ok(Outcome::Busy),
            Err(_) => return Ok(Outcome::Elsewhere),
        };
        let held = match Held::new(file) {
            Ok(Some(held)) => held,
            Ok(None) => return Ok(Outcome::Busy),
            Err(_) => return Ok(Outcome::Elsewhere),
        };
        let same = |a: io::Result<Meta>, b: io::Result<Meta>| matches!((a, b), (Ok(a), Ok(b)) if a.id == b.id && a.id.1 != 0);
        if !same(sys::meta(&looks), sys::meta(&held.file)) {
            return Ok(Outcome::Elsewhere);
        }
        // What a program wrote before must be on the disk. From here on the
        // file stays as it is.
        if held.file.sync_all().is_err() {
            return Ok(Outcome::Elsewhere);
        }
        let looked = sys::meta(&looks).and_then(|m| Ok((m, sys::layout(&looks, &m, self.block)?)));
        let Ok((meta, layout)) = looked else { return Ok(Outcome::Elsewhere) };
        if meta.size != f.size || !here(Kind::classify(&meta, &layout)) {
            return Ok(Outcome::Elsewhere);
        }
        if f.key.replace(state(&meta)).is_some_and(|k| k != state(&meta)) {
            self.meter.p.total_bytes += f.from;
            self.meter.total += foretold(f.from, f.mbps);
            f.from = 0;
        }
        let todo = pieces(&layout, meta.size, f.from, self.sector);
        let (mut before, mut after) = (Speed::default(), Speed::default());
        let mut noted = Instant::now();
        let mut rest = &todo[..];
        while !rest.is_empty() {
            let now = &rest[..batch(rest)];
            let (written, end) = self.write(&held, now, &mut before, f.mbps);
            if let Some(end) = self.compare(&held, &now[..written], &mut after) {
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
                    meta_key: state(&meta),
                    ..Default::default()
                })?;
            }
            if !over && cut {
                return Ok(if held.wanted() { Outcome::Busy } else { Outcome::Stopped });
            }
        }
        before.close(&self.options);
        after.close(&self.options);
        // A defragmenter may have moved it meanwhile, which NTFS lets go on
        // with what we write; or this file is not written where it lies.
        if sys::layout(&looks, &meta, self.block).is_ok_and(|l| l != layout) {
            tracing::warn!(file = %f.path.display(), "SSD refresh: the file lies elsewhere now");
        }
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
    fn stopped(&self) -> bool {
        (self.stop)()
    }
    fn meter(&mut self) -> &mut Meter {
        &mut self.meter
    }
    fn log(&mut self) -> &mut Log {
        &mut self.log
    }
}

/// As [`crate::refresh::run`], on the volume at `root`: first the files that
/// are written where they lie, then a move of the others.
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
    let volume = sys::volume(root)?;
    sys::refresh_check(&volume).map_err(io::Error::other)?;
    let mut from = if resume { reached(log)? } else { Default::default() };
    let (stay, moved) = both(report, if resume { log } else { Path::new("") }, force)?;
    let slow = |(path, size, mbps): (PathBuf, u64, f64)| {
        let (from, key) = from.remove(&name(&path)).map_or((0, None), |(at, key)| (at.min(size), Some(key)));
        Slow { path, size, mbps, from, key }
    };
    // The slowest first: a stop then leaves the least.
    let mut files: Vec<Slow> = stay.into_iter().map(slow).collect();
    files.sort_by(|a, b| a.mbps.total_cmp(&b.mbps));
    let left = |f: &Slow| f.size - f.from;
    let moved_bytes: u64 = moved.iter().map(|f| f.1).sum();
    let total_bytes = files.iter().map(left).sum::<u64>() + moved_bytes;
    tracing::info!(files = files.len(), moved = moved.len(), mib = total_bytes >> 20, "SSD refresh: the slow files are written anew in their places");
    let now = Instant::now();
    let mut job = Job {
        block: volume.block,
        sector: sector(root)?,
        buf: AlignedBuf::new(BATCH as usize),
        check: AlignedBuf::new(PIECE as usize),
        options: ReadOptions::default(),
        stop,
        map: map.clone(),
        meter: Meter {
            start: now,
            total: files.iter().map(|f| foretold(left(f), f.mbps)).sum::<f64>()
                + moved.iter().map(|f| foretold_moved(f.1, f.2)).sum::<f64>(),
            done: 0.0,
            p: Progress {
                stage: "refresh".into(),
                step: "rewrite".into(),
                total_files: (files.len() + moved.len()) as u64,
                total_bytes,
                ..Default::default()
            },
            told: now,
            speed: (now, 0),
            tell: on_progress.clone(),
        },
        log: Log::open(log, resume)?,
    };
    let status = all(&mut job, files);
    if let Some(map) = &map {
        map.lock().unwrap().working_on(None);
    }
    let (status, rest) = status?;
    let Job { mut meter, log: rows, .. } = job;
    drop(rows);
    // A run that goes on asks the library about the files it left busy, too.
    if status != RunStatus::Completed || rest.is_empty() && moved.is_empty() && !resume {
        meter.tell(true);
        if let Some(map) = &map {
            map.lock().unwrap().finish();
        }
        return summary(report, log, status);
    }
    tracing::info!(held = rest.len(), of_kind = moved.len(), "SSD refresh: the other files are moved");
    let so_far = meter.p;
    let on_progress = Arc::new(move |p: Progress| on_progress(added(&so_far, p)));
    crate::refresh::moved(root, report, log, true, force, stop, map, on_progress)
}

/// The progress of the move `p`, which follows the first part.
fn added(so_far: &Progress, p: Progress) -> Progress {
    let behind = so_far.percent.unwrap_or(0.0);
    Progress {
        files_done: so_far.files_done + p.files_done,
        total_files: so_far.files_done + p.total_files,
        bytes_done: so_far.bytes_done + p.bytes_done,
        total_bytes: so_far.bytes_done + p.total_bytes,
        percent: p.percent.map(|now| behind + (100.0 - behind) * now / 100.0),
        moved: so_far.moved + p.moved,
        kept: so_far.kept + p.kept,
        failed: so_far.failed + p.failed,
        ..p
    }
}

#[cfg(test)]
mod tests;
