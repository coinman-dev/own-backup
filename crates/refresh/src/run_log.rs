//! What the refreshes made here, not by the library, have in common: which
//! files wait, and the log, which is that of the library (`REFRESH_HEADER`), so
//! the summary, the list of files left and the map after a restart are made as
//! on other volumes.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use ssd_refresh::common::Kind;
use ssd_refresh::csv::CsvWriter;
use ssd_refresh::report::{read_refresh, read_scan, REFRESH_HEADER};

use crate::refresh::unfinished;

/// The files of `report` that wait: slow, of a kind that `moves`, and not done
/// in `log`. Each with its size and how fast it was read (MB/s).
pub(crate) fn waiting(report: &Path, log: &Path, force: bool, moves: fn(Kind) -> bool) -> io::Result<Vec<(PathBuf, u64, f64)>> {
    let done: HashSet<String> = match log.exists() {
        true => read_refresh(log)?
            .into_iter()
            .filter(|r| !unfinished(&r["status"]))
            .map(|mut r| r.remove("path").unwrap_or_default())
            .collect(),
        false => HashSet::new(),
    };
    Ok(read_scan(report)?
        .into_iter()
        .filter(|r| r.status == "OK" && Kind::parse(&r.kind).is_some_and(moves) && (r.slow || force) && !done.contains(&r.path))
        .map(|r| (r.path.into(), r.size, r.mbps))
        .collect())
}

/// One row: what became of a file.
#[derive(Default)]
pub(crate) struct Row<'a> {
    pub path: &'a str,
    pub size: u64,
    pub status: &'a str,
    /// Its speed before and after (MB/s); 0: not known.
    pub before_mbps: f64,
    pub after_mbps: f64,
    pub after_slow: bool,
    pub moved_bytes: u64,
    pub moves: usize,
    pub extents: usize,
    pub sha_before: Option<[u8; 32]>,
    pub sha_after: Option<[u8; 32]>,
    pub detail: &'a str,
    pub meta_key: String,
}

pub(crate) struct Log {
    rows: CsvWriter,
    file: File,
}

impl Log {
    pub fn open(log: &Path, resume: bool) -> io::Result<Log> {
        Ok(Log { rows: CsvWriter::create(log, &REFRESH_HEADER, resume)?, file: File::open(log)? })
    }

    pub fn write(&mut self, r: Row<'_>) -> io::Result<()> {
        let hex = |h: Option<[u8; 32]>| h.map(|h| h.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap_or_default();
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let flag = |v: bool| u8::from(v).to_string();
        self.rows.row([
            r.path.to_string(),
            r.size.to_string(),
            r.status.to_string(),
            format!("{:.1}", r.before_mbps),
            format!("{:.1}", r.after_mbps),
            "1".into(),
            flag(r.after_slow),
            r.moved_bytes.to_string(),
            r.moves.to_string(),
            "0".into(),
            r.extents.to_string(),
            r.extents.to_string(),
            "0".into(),
            flag(r.status == "CHANGED"),
            hex(r.sha_before),
            hex(r.sha_after),
            r.detail.to_string(),
            at.to_string(),
            r.meta_key,
            "1".into(),
            flag(r.after_slow),
        ])?;
        // A run that is cut short goes on from here.
        self.file.sync_data()
    }
}

/// A path as the reports write it.
pub(crate) fn name(p: &Path) -> String {
    String::from_utf8_lossy(p.as_os_str().as_bytes()).into_owned()
}
