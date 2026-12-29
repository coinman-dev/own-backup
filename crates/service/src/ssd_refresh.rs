//! `SsdRefresh` — the window's «Обновление SSD» (PLAN §6в): the volumes on
//! offer, the speed check with its volume map, its stop, the last result of
//! each volume.
//!
//! Started, and its results read, by an administrator only: it reads every
//! file of the volume, everyone's, and its report lists their paths. The check
//! that runs is shown to every window. The reports are kept in a
//! folder of the service's data folder that only SYSTEM and the
//! Administrators may open, not in the data folder itself, which every user
//! may read. One check at a time, and nothing else meanwhile: the check
//! takes the whole machine's slot (`busy::Doing::new`), as a restore does —
//! another program's reads and writes would spoil the timing. Scheduled
//! copies wait for it.
//!
//! On Linux a volume is a mount point and the file system is ext4, btrfs,
//! NTFS, exFAT or FAT32:
//! what is different there is in [`linux`].

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(any(not(target_os = "linux"), test))]
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use own_backup_common::disk::DiskInfo;
#[cfg(any(not(target_os = "linux"), test))]
use own_backup_common::disk::DiskKind;
use own_backup_common::tr;
use own_backup_common::types::FileSystem;
use own_backup_refresh::map::{DiskMap, MapChanges, MapSnapshot};
use own_backup_refresh::refresh::{KeptFile, RefreshSummary, Work};
use own_backup_refresh::since::{History, Since};
use own_backup_refresh::scan::{Progress, ScanSummary, Settings, SlowFile};
#[cfg(any(not(target_os = "linux"), test))]
use own_backup_refresh::suitability;
use own_backup_refresh::suitability::Unsuitable;
use serde::{Deserialize, Serialize};

/// What the window asks.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// The volumes, offered or not, each with its last check. Not those on
    /// spinning disks: this is of no use to them.
    Volumes,
    /// The last check of a volume.
    Last { volume: String },
    /// A page of the files its last check found slow, or of those the refresh
    /// after it left where they were.
    Files {
        volume: String,
        list: FileList,
        /// Of the files left: only those with this [`KeptFile::reason`].
        #[serde(default)]
        reason: Option<String>,
        offset: usize,
        limit: usize,
    },
    /// Check the read speed of the volume (`"C:"`, `"/home"`); returns when
    /// it ends. `whole`: large files to their end, not in pieces.
    Scan {
        volume: String,
        #[serde(default)]
        whole: bool,
    },
    /// What a refresh of the volume would do, for the warnings before it.
    Preflight { volume: String },
    /// Move the slow files its last check found to new places; or go on with
    /// the refresh that was stopped. Returns when it ends.
    Refresh { volume: String },
    /// Stop the check or the refresh that runs.
    Cancel,
    /// The check that runs, with the whole map: for a window that opens in
    /// the middle of one.
    State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileList {
    /// [`SlowFile`]s, slowest first.
    Slow,
    /// Those of them that an earlier refresh had made fast.
    SlowAgain,
    /// [`KeptFile`]s.
    Kept,
}

/// The most files of one [`Request::Files`].
const PAGE_MAX: usize = 500;

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FileRow {
    Slow(SlowFile),
    Kept(KeptFile),
}

#[derive(Debug, Clone, Serialize)]
pub struct FilesPage {
    /// Of the whole list.
    pub total: usize,
    pub files: Vec<FileRow>,
}

/// A list read from a report, for the next page of it: that of a system
/// volume names hundreds of thousands of files.
struct Listed {
    list: FileList,
    file: PathBuf,
    /// Its length: a refresh that goes on adds to its log.
    len: u64,
    rows: Arc<Vec<FileRow>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskRow {
    /// `\\.\PhysicalDriveN`'s N; none on Linux.
    pub number: Option<u32>,
    pub model: String,
    /// "NVMe SSD", "SATA HDD" — for showing.
    pub media_type: String,
}

/// One volume of the table.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeRow {
    /// `C:`; on Linux the mount point, `/home`.
    pub volume: String,
    /// A btrfs: the other places where its subvolumes are mounted.
    pub also: Vec<String>,
    pub label: String,
    pub file_system: FileSystem,
    /// `ext2` or `ext3`, which `file_system` calls ext4; else empty.
    pub fs_name: String,
    pub size_bytes: u64,
    pub used_bytes: u64,
    pub is_system: bool,
    pub disks: Vec<DiskRow>,
    /// Why it is not offered; `None`: it is.
    pub unsuitable: Option<Unsuitable>,
    pub last: Option<LastBrief>,
}

/// A check as the table shows it.
#[derive(Debug, Clone, Serialize)]
pub struct LastBrief {
    pub finished_at: String,
    pub status: String,
    pub total_files: usize,
    pub slow_files: usize,
    pub slow_file_bytes: u64,
    /// The refresh made from it: when it ended, how, and the files it moved.
    pub refreshed_at: Option<String>,
    pub refresh_status: Option<String>,
    pub moved_files: usize,
}

/// The last check of a volume, kept in the private folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastScan {
    pub volume: String,
    /// The file system's serial number, to know it is still the volume under
    /// that letter or at that mount point.
    pub volume_id: u64,
    pub started_at: String,
    pub finished_at: String,
    pub duration_secs: f64,
    /// The library's report, a file name in the private folder: where a
    /// refresh starts from.
    pub report: String,
    pub summary: ScanSummary,
    /// The refresh made from this check, if any.
    #[serde(default)]
    pub refresh: Option<LastRefresh>,
    /// The files that were refreshed before this check, as it found them.
    #[serde(default)]
    pub since: Option<Since>,
}

/// A refresh, with all its parts when it was stopped and continued.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastRefresh {
    pub started_at: String,
    pub finished_at: String,
    /// Of all parts together, without the time between them.
    pub duration_secs: f64,
    /// The library's log, a file name in the private folder.
    pub log: String,
    /// It runs, or the service ended in the middle of it: the summary is
    /// that of before this part.
    #[serde(default)]
    pub under_way: bool,
    pub summary: RefreshSummary,
}

impl LastRefresh {
    /// It was stopped and may go on. Not after data that did not match.
    pub fn unfinished(&self) -> bool {
        self.summary.status == "stopped"
    }
}

/// A job that copies the volume, in [`Preflight`].
#[derive(Debug, Clone, Serialize)]
pub struct JobOfVolume {
    pub name: String,
    /// Its last good copy; `None`: it has none.
    pub last_copy: Option<String>,
    /// Its next copy stores what changed: all that is moved.
    pub grows: bool,
}

/// What the window shows before a refresh, for the person to decide on.
#[derive(Debug, Clone, Serialize)]
pub struct Preflight {
    pub volume: String,
    #[serde(flatten)]
    pub work: Work,
    /// Goes on with a refresh that was stopped.
    pub resumes: bool,
    pub is_system: bool,
    pub free_bytes: u64,
    pub health: own_backup_refresh::scan::Health,
    pub jobs: Vec<JobOfVolume>,
    /// Shadow copies of the volume, on Linux LVM snapshots; `None`: could not
    /// be asked.
    pub shadow_copies: Option<usize>,
    /// A computer that runs on its battery now.
    pub on_battery: bool,
}

impl LastScan {
    pub fn brief(&self) -> LastBrief {
        LastBrief {
            finished_at: self.finished_at.clone(),
            status: self.summary.status.clone(),
            total_files: self.summary.total_files,
            slow_files: self.summary.slow_files,
            slow_file_bytes: self.summary.slow_file_bytes,
            refreshed_at: self.refresh.as_ref().map(|r| r.finished_at.clone()),
            refresh_status: self.refresh.as_ref().map(|r| r.summary.status.clone()),
            moved_files: self.refresh.as_ref().map_or(0, |r| r.summary.moved_files),
        }
    }
}

/// The check that runs, for [`Request::State`].
#[derive(Debug, Clone, Serialize)]
pub struct RunningDto {
    /// `scan` or `refresh`.
    pub mode: &'static str,
    pub volume: String,
    pub started_at: String,
    pub progress: Progress,
    pub map: MapSnapshot,
}

#[derive(Debug, Clone, Serialize)]
pub struct StateReply {
    /// The window asking is an administrator's: only one may start a check
    /// (it reads everyone's files). Another window is told so and offered to
    /// start again as one, decided by this field rather than by an error text.
    pub admin: bool,
    pub running: Option<RunningDto>,
}

/// How often the window is told (owner, 27.12). A little less than a second:
/// the work reports each quarter of one.
const TELL_EVERY: std::time::Duration = std::time::Duration::from_millis(950);

/// An `ssd_refresh` event for a window that is not an administrator's: the
/// names of other people's files are not for it.
pub fn without_file_names(json: &str) -> String {
    let Ok(mut event) = serde_json::from_str::<serde_json::Value>(json) else {
        return String::new();
    };
    if let Some(file) = event.pointer_mut("/progress/file") {
        *file = "".into();
    }
    event.to_string()
}

/// What goes out as `ssd_refresh` events while a check runs.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum EventDto {
    /// It started: the whole map before anything is read.
    Started {
        mode: &'static str,
        volume: String,
        started_at: String,
        map: MapSnapshot,
    },
    /// Once a second ([`TELL_EVERY`]), and once more at the end.
    Progress {
        volume: String,
        progress: Progress,
        map: MapChanges,
    },
    /// The check ended, however it ended (`error` when it failed).
    Finished {
        volume: String,
        last: Option<LastBrief>,
        error: String,
    },
}

/// A check runs already.
#[derive(Debug)]
pub struct Busy;

#[derive(Clone)]
struct Running {
    mode: &'static str,
    volume: String,
    started_at: String,
    stop: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
    map: Arc<Mutex<DiskMap>>,
}

pub struct Refresher {
    dir: PathBuf,
    running: Mutex<Option<Running>>,
    /// The map the last check left, for the refresh to go on with. Lost with
    /// the service: the refresh then starts from what is in use.
    checked: Mutex<Option<(String, Arc<Mutex<DiskMap>>)>>,
    listed: Mutex<Option<Listed>>,
}

/// The volume the window names: a letter, on Linux a mount point.
pub fn volume_name(volume: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    return linux::volume_name(volume);
    #[cfg(not(target_os = "linux"))]
    letter_name(volume)
}

/// `C:`, from "c", "C:", "C:\".
#[cfg(any(not(target_os = "linux"), test))]
fn letter_name(volume: &str) -> Option<String> {
    let letter = volume.chars().next()?.to_ascii_uppercase();
    let rest: String = volume.chars().skip(1).collect();
    (letter.is_ascii_alphabetic() && matches!(rest.as_str(), "" | ":" | ":\\" | ":/"))
        .then(|| format!("{letter}:"))
}

/// The table: what this machine's disks and volumes are, and what of them is
/// offered.
pub fn table(disks: &[DiskInfo]) -> Vec<VolumeRow> {
    #[cfg(target_os = "linux")]
    return linux::volume_rows(disks);
    #[cfg(not(target_os = "linux"))]
    volume_rows(disks, &disk_kind)
}

#[cfg(any(not(target_os = "linux"), test))]
fn disk_number(device_id: &str) -> Option<u32> {
    let lower = device_id.to_ascii_lowercase();
    let at = lower.rfind("physicaldrive")? + "physicaldrive".len();
    device_id[at..].parse().ok()
}

/// Every volume with a drive letter, each with its disks and whether it is
/// offered. `kind_of` asks a disk what it is.
#[cfg(any(not(target_os = "linux"), test))]
fn volume_rows(
    disks: &[DiskInfo],
    kind_of: &dyn Fn(&DiskInfo) -> Option<DiskKind>,
) -> Vec<VolumeRow> {
    let mut rows: BTreeMap<char, (VolumeRow, Vec<Option<DiskKind>>)> = BTreeMap::new();
    for disk in disks {
        let kind = kind_of(disk);
        for p in &disk.partitions {
            let Some(letter) = p.volume_letter.map(|c| c.to_ascii_uppercase()) else {
                continue;
            };
            let row = rows.entry(letter).or_insert_with(|| {
                (
                    VolumeRow {
                        volume: format!("{letter}:"),
                        also: Vec::new(),
                        label: p.volume_label.clone(),
                        file_system: p.filesystem,
                        fs_name: String::new(),
                        size_bytes: 0,
                        used_bytes: p.used_bytes,
                        is_system: false,
                        disks: Vec::new(),
                        unsuitable: None,
                        last: None,
                    },
                    Vec::new(),
                )
            });
            // A volume spanning disks has a partition on each.
            row.0.size_bytes += p.size_bytes;
            row.0.is_system |= p.is_system;
            let number = disk_number(&disk.device_id);
            if !row
                .0
                .disks
                .iter()
                .any(|d| d.number == number && d.model == disk.model)
            {
                row.0.disks.push(DiskRow {
                    number,
                    model: disk.model.clone(),
                    media_type: disk.media_type.clone(),
                });
                row.1.push(kind);
            }
        }
    }
    rows.into_values()
        .map(|(mut row, kinds)| {
            row.unsuitable = suitability::judge(
                suitability::file_system_supported(row.file_system),
                &kinds,
            )
            .err();
            row
        })
        .collect()
}

impl Refresher {
    pub fn new(dir: PathBuf) -> Self {
        Refresher {
            dir,
            running: Mutex::new(None),
            checked: Mutex::new(None),
            listed: Mutex::new(None),
        }
    }

    fn record_path(&self, volume: &str) -> PathBuf {
        self.dir.join(format!("{}.json", file_stem(volume)))
    }

    /// The last check of `volume`, if it is still that volume under the
    /// letter (`volume_id`: `None` when it cannot be told).
    pub fn last(&self, volume: &str, volume_id: Option<u64>) -> Option<LastScan> {
        let text = std::fs::read_to_string(self.record_path(volume)).ok()?;
        let mut last: LastScan = serde_json::from_str(&text).ok()?;
        if !volume_id.is_none_or(|id| id == last.volume_id) {
            return None;
        }
        // A service that was killed in a refresh left no summary of it.
        let died = last.refresh.as_mut().filter(|r| r.under_way);
        if let Some(r) = died.filter(|_| self.running.lock().unwrap().is_none()) {
            let (report, log) = (self.dir.join(&last.report), self.dir.join(&r.log));
            if let Ok(s) = own_backup_refresh::refresh::cut_short(&report, &log) {
                r.summary = s;
                r.under_way = false;
                let _ = self.write_record(&last);
            }
        }
        Some(last)
    }

    /// The table with each offered volume's last check.
    pub fn volumes(&self, rows: Vec<VolumeRow>) -> Vec<VolumeRow> {
        rows.into_iter()
            .filter(|row| row.unsuitable != Some(Unsuitable::Hdd))
            .map(|mut row| {
                if row.unsuitable.is_none() && self.record_path(&row.volume).exists() {
                    let id = volume_id(&row.volume);
                    row.last = self.last(&row.volume, id).map(|l| l.brief());
                }
                row
            })
            .collect()
    }

    /// The check that runs. `admin`: the window asking is an administrator's.
    pub fn state(&self, admin: bool) -> StateReply {
        let running = self.running.lock().unwrap().clone();
        StateReply {
            admin,
            running: running.map(|r| RunningDto {
                mode: r.mode,
                volume: r.volume,
                started_at: r.started_at,
                progress: {
                    let mut p = r.progress.lock().unwrap().clone();
                    if !admin {
                        p.file.clear();
                    }
                    p
                },
                map: r.map.lock().unwrap().snapshot(),
            }),
        }
    }

    pub fn cancel(&self) {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            r.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Check `volume` (`C:`), with the machine's slot already held. Blocks
    /// until the check ends. `cancelled`: the slot's own cancel (the stop
    /// button of the engine, the service stopping). `emit` sends an event.
    /// `whole`: see [`Settings::whole`].
    pub fn scan(
        &self,
        volume: &str,
        whole: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
        emit: &(dyn Fn(&EventDto) + Sync),
    ) -> Result<io::Result<LastScan>, Busy> {
        let map = match own_backup_refresh::scan::volume_map(&root(volume)) {
            Ok(m) => Arc::new(Mutex::new(m)),
            Err(e) => return Ok(Err(e)),
        };
        self.with_events("scan", volume, map, cancelled, emit, |w| self.scan_with(w, whole))
    }

    fn scan_with(&self, w: &Run<'_>, whole: bool) -> io::Result<LastScan> {
        ensure_private_dir(&self.dir)?;
        let name = self.file_name(w.volume, w.started, "");
        let report = self.dir.join(&name);
        let result = own_backup_refresh::scan::run(
            &root(w.volume),
            &report,
            &Settings { whole, ..Settings::default() },
            w.stopped,
            Some(w.map.clone()),
            w.on_progress.clone(),
        );
        let finished = chrono::Utc::now();
        let summary = match result {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_file(&report);
                return Err(e);
            }
        };
        *self.checked.lock().unwrap() = Some((w.volume.into(), w.map.clone()));
        let mut last = LastScan {
            volume: w.volume.into(),
            volume_id: volume_id(w.volume).unwrap_or_default(),
            started_at: w.started.to_rfc3339(),
            finished_at: finished.to_rfc3339(),
            duration_secs: seconds(w.started, finished),
            report: name,
            summary,
            refresh: None,
            since: None,
        };
        // The previous report of this volume goes: a report lists every file
        // and can take hundreds of megabytes. So does the log of the refresh
        // made from it, once it is known what it moved.
        let previous = self.last(w.volume, None);
        let earlier = previous.as_ref().filter(|p| p.volume_id == last.volume_id);
        last.since = self.since(&last, earlier).unwrap_or_else(|e| {
            tracing::warn!(volume = %last.volume, error = %e, "the refreshed files could not be compared");
            None
        });
        self.write_record(&last)?;
        if let Some(prev) = previous.filter(|p| p.report != last.report) {
            let _ = std::fs::remove_file(self.dir.join(prev.report));
            if let Some(refresh) = prev.refresh {
                let _ = std::fs::remove_file(self.dir.join(refresh.log));
            }
        }
        Ok(last)
    }

    /// What is kept of the refreshed files of `volume`.
    fn moved_path(&self, volume: &str) -> PathBuf {
        self.dir.join(format!("{}.moved", file_stem(volume)))
    }

    /// How the files refreshed before the check `last` do now; `earlier`: the
    /// check before it, with the refresh made from that.
    fn since(&self, last: &LastScan, earlier: Option<&LastScan>) -> io::Result<Option<Since>> {
        let file = self.moved_path(&last.volume);
        let mut history = History::load(&file, last.volume_id);
        if let Some(refresh) = earlier.and_then(|e| e.refresh.as_ref()) {
            let log = self.dir.join(&refresh.log);
            if log.exists() {
                history.add(&log)?;
            }
        }
        if history.is_empty() {
            let _ = std::fs::remove_file(&file);
            return Ok(None);
        }
        // Kept before it is compared: the log goes with this check.
        history.save(&file)?;
        let since = history.compare(&self.dir.join(&last.report))?;
        history.save(&file)?;
        Ok(since)
    }

    /// `limit` files of a list from `offset` on. An empty page past its end.
    pub fn files(
        &self,
        last: &LastScan,
        list: FileList,
        reason: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> io::Result<FilesPage> {
        let file = match (list, &last.refresh) {
            (FileList::Slow | FileList::SlowAgain, _) => self.dir.join(&last.report),
            (FileList::Kept, Some(r)) => self.dir.join(&r.log),
            (FileList::Kept, None) => return Ok(FilesPage { total: 0, files: Vec::new() }),
        };
        let len = std::fs::metadata(&file)?.len();
        let mut listed = self.listed.lock().unwrap();
        let known = listed.as_ref().filter(|l| l.list == list && l.file == file && l.len == len);
        let rows = match known {
            Some(l) => l.rows.clone(),
            None => {
                let rows: Vec<FileRow> = match list {
                    FileList::Slow => own_backup_refresh::scan::slow_files(&file)?
                        .into_iter()
                        .map(FileRow::Slow)
                        .collect(),
                    // The history stays as this check left it until the next.
                    FileList::SlowAgain => History::load(&self.moved_path(&last.volume), last.volume_id)
                        .slow_again(&file)?
                        .into_iter()
                        .map(FileRow::Slow)
                        .collect(),
                    FileList::Kept => own_backup_refresh::refresh::kept_files(&file)?
                        .into_iter()
                        .map(FileRow::Kept)
                        .collect(),
                };
                let rows = Arc::new(rows);
                *listed = Some(Listed { list, file, len, rows: rows.clone() });
                rows
            }
        };
        let asked = |row: &&FileRow| match (row, reason) {
            (FileRow::Kept(f), Some(reason)) => f.reason == reason,
            _ => true,
        };
        let page = rows.iter().filter(asked).skip(offset).take(limit.min(PAGE_MAX));
        Ok(FilesPage {
            files: page.cloned().collect(),
            total: rows.iter().filter(asked).count(),
        })
    }

    /// What a refresh of `volume` (its disks healthy or not: `last` says)
    /// would move now; `None`: it was not checked, or nothing is slow.
    pub fn work(&self, last: &LastScan) -> io::Result<Work> {
        // One that ended needs a new check first.
        if last.refresh.as_ref().is_some_and(|r| !r.unfinished()) {
            return Ok(Work::default());
        }
        let log = last.refresh.as_ref().map(|r| self.dir.join(&r.log));
        let root = root(&last.volume);
        own_backup_refresh::refresh::work_on(&root, &self.dir.join(&last.report), log.as_deref())
    }

    /// Move the slow files that `last`, the last check of the volume, found;
    /// or go on where a stop left. The rest as in [`Self::scan`].
    pub fn refresh(
        &self,
        last: LastScan,
        cancelled: &(dyn Fn() -> bool + Sync),
        emit: &(dyn Fn(&EventDto) + Sync),
    ) -> Result<io::Result<LastScan>, Busy> {
        let volume = last.volume.clone();
        let checked = self.checked.lock().unwrap().clone();
        let map = match checked.filter(|(v, _)| *v == volume) {
            Some((_, map)) => map,
            // The service was restarted since the check.
            None => match self.recalled(&last) {
                Ok(m) => Arc::new(Mutex::new(m)),
                Err(e) => return Ok(Err(e)),
            },
        };
        *self.checked.lock().unwrap() = Some((volume.clone(), map.clone()));
        self.with_events("refresh", &volume, map, cancelled, emit, |w| self.refresh_with(w, last))
    }

    /// The map as the last check and its refresh left it; without what they
    /// found if their files cannot be read.
    fn recalled(&self, last: &LastScan) -> io::Result<DiskMap> {
        own_backup_refresh::refresh::prepare();
        let root = root(&last.volume);
        let log = last.refresh.as_ref().map(|r| self.dir.join(&r.log));
        let report = self.dir.join(&last.report);
        let within = std::time::Duration::from_secs(15);
        own_backup_refresh::refresh::recall(&root, &report, log.as_deref(), within).or_else(|e| {
            tracing::warn!(volume = %last.volume, error = %e, "the map starts without what the last check found");
            own_backup_refresh::scan::volume_map(&root)
        })
    }

    fn refresh_with(&self, w: &Run<'_>, mut last: LastScan) -> io::Result<LastScan> {
        let earlier = last.refresh.take().filter(LastRefresh::unfinished);
        let last_report = last.report.clone();
        let log = match &earlier {
            Some(r) => r.log.clone(),
            None => self.file_name(w.volume, w.started, "-refresh"),
        };
        let started_at = earlier.as_ref().map_or(w.started.to_rfc3339(), |r| r.started_at.clone());
        let before = earlier.as_ref().map_or(0.0, |r| r.duration_secs);
        let mut record = |summary: RefreshSummary, under_way| -> io::Result<LastScan> {
            let finished = chrono::Utc::now();
            last.refresh = Some(LastRefresh {
                started_at: started_at.clone(),
                finished_at: finished.to_rfc3339(),
                duration_secs: before + seconds(w.started, finished),
                log: log.clone(),
                under_way,
                summary,
            });
            self.write_record(&last)?;
            Ok(last.clone())
        };
        // Written before the first move: a service that dies in the middle
        // still knows that there is something to go on with.
        let so_far = earlier.as_ref().map(|r| r.summary.clone()).unwrap_or_default();
        let so_far = RefreshSummary { status: "stopped".into(), ..so_far };
        record(so_far, true)?;
        let report = self.dir.join(&last_report);
        let run = || {
            own_backup_refresh::refresh::run(
                &root(w.volume),
                &report,
                &self.dir.join(&log),
                earlier.is_some(),
                false,
                w.stopped,
                Some(w.map.clone()),
                w.on_progress.clone(),
            )
        };
        own_backup_refresh::refresh::prepare();
        // Files that even the service may not write to are left alone.
        #[cfg(windows)]
        let summary = own_backup_backup::privileges_win::without_restore_privilege(run)
            .map_err(|e| io::Error::other(e.to_string()))??;
        #[cfg(not(windows))]
        let summary = run()?;
        record(summary, false)
    }

    /// To the millisecond: a check of a small fast volume takes less than a
    /// second, and the next one must not find its report there already.
    fn file_name(&self, volume: &str, at: chrono::DateTime<chrono::Utc>, what: &str) -> String {
        format!("{}-{}{what}.csv", file_stem(volume), at.format("%Y%m%d-%H%M%S%3f"))
    }

    fn write_record(&self, last: &LastScan) -> io::Result<()> {
        write_atomic(
            &self.record_path(&last.volume),
            serde_json::to_string_pretty(last)
                .map_err(io::Error::other)?
                .as_bytes(),
        )
    }

    /// One run at a time, with its events: the start with the map, and the
    /// progress with what changed on it. `work` runs on a thread of its own.
    fn with_events(
        &self,
        mode: &'static str,
        volume: &str,
        map: Arc<Mutex<DiskMap>>,
        cancelled: &(dyn Fn() -> bool + Sync),
        emit: &(dyn Fn(&EventDto) + Sync),
        work: impl FnOnce(&Run<'_>) -> io::Result<LastScan> + Send,
    ) -> Result<io::Result<LastScan>, Busy> {
        let started = chrono::Utc::now();
        let running = Running {
            mode,
            volume: volume.into(),
            started_at: started.to_rfc3339(),
            stop: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Mutex::new(Progress::default())),
            map,
        };
        {
            let mut slot = self.running.lock().unwrap();
            if slot.is_some() {
                return Err(Busy);
            }
            *slot = Some(running.clone());
        }
        struct Clear<'a>(&'a Mutex<Option<Running>>);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = None;
            }
        }
        let _clear = Clear(&self.running);
        let first = {
            let mut map = running.map.lock().unwrap();
            let first = map.snapshot();
            map.snapshot_sent();
            first
        };
        emit(&EventDto::Started {
            mode,
            volume: volume.into(),
            started_at: running.started_at.clone(),
            map: first,
        });
        // `emit` lives only for this call: events leave through a channel
        // drained below, on this thread.
        let (tx, rx) = std::sync::mpsc::channel::<EventDto>();
        let on_progress = {
            let (progress, map) = (running.progress.clone(), running.map.clone());
            let volume = volume.to_string();
            let tx = Mutex::new(tx);
            let told = Mutex::new(None::<(std::time::Instant, String)>);
            Arc::new(move |p: Progress| {
                *progress.lock().unwrap() = p.clone();
                {
                    let mut told = told.lock().unwrap();
                    if told.as_ref().is_some_and(|(at, stage)| at.elapsed() < TELL_EVERY && *stage == p.stage) {
                        return;
                    }
                    *told = Some((std::time::Instant::now(), p.stage.clone()));
                }
                let changes = map.lock().unwrap().take_changes();
                let _ = tx.lock().unwrap().send(EventDto::Progress {
                    volume: volume.clone(),
                    progress: p,
                    map: changes,
                });
            }) as Arc<dyn Fn(Progress) + Send + Sync>
        };
        let stop = running.stop.clone();
        let stopped = move || stop.load(Ordering::SeqCst) || cancelled();
        let map = running.map.clone();
        Ok(std::thread::scope(|s| {
            let worker = s.spawn(move || {
                // Dropped with this closure, and the channel with it.
                let w = Run {
                    volume,
                    started,
                    map,
                    stopped: &stopped,
                    on_progress,
                };
                work(&w)
            });
            for event in rx {
                emit(&event);
            }
            // What came after the last second: the map stays on the screen.
            emit(&EventDto::Progress {
                volume: volume.into(),
                progress: running.progress.lock().unwrap().clone(),
                map: running.map.lock().unwrap().take_changes(),
            });
            worker.join().unwrap_or_else(|_| Err(io::Error::other("the work panicked")))
        }))
    }
}

/// What a run gets from [`Refresher::with_events`].
struct Run<'a> {
    volume: &'a str,
    started: chrono::DateTime<chrono::Utc>,
    map: Arc<Mutex<DiskMap>>,
    stopped: &'a (dyn Fn() -> bool + Sync),
    on_progress: Arc<dyn Fn(Progress) + Send + Sync>,
}

/// The folder at the top of `volume`: `C:\`; a mount point is one itself.
pub fn root(volume: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("{volume}\\"))
    } else {
        PathBuf::from(volume)
    }
}

/// `volume` as the beginning of a file name.
fn file_stem(volume: &str) -> String {
    #[cfg(target_os = "linux")]
    return linux::file_stem(volume);
    #[cfg(not(target_os = "linux"))]
    volume.trim_end_matches(':').to_string()
}

/// Whether a source of a job is on the volume, for [`jobs_of_volume`].
pub fn on_same_place(volume: &str) -> Box<dyn Fn(&str) -> bool> {
    #[cfg(target_os = "linux")]
    {
        let device = linux::device_of(volume);
        Box::new(move |source| device.as_deref().is_some_and(|d| linux::copies_device(d, source)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        use own_backup_backup::source_identity::extents_of_source;
        let here = extents_of_source(&format!(r"\\.\{volume}")).unwrap_or_default();
        Box::new(move |source| {
            extents_of_source(source)
                .is_some_and(|there| there.iter().any(|a| here.iter().any(|b| a.overlaps(b))))
        })
    }
}

/// [`Preflight::shadow_copies`] of the volume.
pub fn shadow_copies(volume: &str) -> Option<usize> {
    #[cfg(windows)]
    return own_backup_backup::volume_win::volume_root_for_path(&format!("{volume}\\"))
        .and_then(|v| own_backup_snapshot::count_shadow_copies(&v).ok());
    #[cfg(target_os = "linux")]
    return linux::device_of(volume).map(|d| linux::lvm_snapshots(&d));
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = volume;
        None
    }
}

fn seconds(from: chrono::DateTime<chrono::Utc>, to: chrono::DateTime<chrono::Utc>) -> f64 {
    (to - from).num_milliseconds() as f64 / 1000.0
}

/// The jobs that copy the volume lettered `volume`: `at` tells where a
/// source lies on the disks.
pub fn jobs_of_volume(
    volume: &str,
    jobs: &[own_backup_core::Job],
    last_copy: &dyn Fn(&str) -> Option<String>,
    same: &dyn Fn(&str) -> bool,
) -> Vec<JobOfVolume> {
    let letter = own_backup_core::drive_letter_of(volume);
    jobs.iter()
        .filter(|job| {
            job.source_list()
                .iter()
                .any(|s| own_backup_core::drive_letter_of(s).map_or_else(|| same(s), |l| Some(l) == letter))
        })
        .map(|job| JobOfVolume {
            name: job.name.clone(),
            last_copy: last_copy(&job.id),
            grows: job.scheme.method != "full",
        })
        .collect()
}

/// Runs on its battery now. A desktop, or an answer that does not come: no.
pub fn on_battery() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        let mut s = SYSTEM_POWER_STATUS::default();
        // SAFETY: fills the structure it is given.
        unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.ACLineStatus == 0
    }
    #[cfg(target_os = "linux")]
    return linux::on_battery(Path::new("/sys/class/power_supply"));
    #[cfg(not(any(windows, target_os = "linux")))]
    false
}

/// What a disk is, by its bus and seek penalty; `None` where nobody can tell,
/// which offers nothing.
#[cfg(not(target_os = "linux"))]
fn disk_kind(disk: &DiskInfo) -> Option<DiskKind> {
    #[cfg(windows)]
    {
        own_backup_inventory::win_disks::disk_kind(&disk.device_id)
    }
    #[cfg(not(windows))]
    {
        let _ = disk;
        None
    }
}

/// The file system's serial number of the volume, as the library reads it.
pub fn volume_id(volume: &str) -> Option<u64> {
    own_backup_refresh::scan::volume_serial(&root(volume))
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

/// The activity record of a check.
pub fn activity_record(
    volume: &str,
    started: chrono::DateTime<chrono::Utc>,
    result: &Result<LastScan, String>,
    cancelled: bool,
    refresh: bool,
) -> own_backup_core::JobRun {
    let finished = chrono::Utc::now();
    if refresh {
        return refresh_record(volume, started, finished, result, cancelled);
    }
    let (status, error, summary) = match result {
        Ok(last) => (
            if last.summary.status == "stopped" || cancelled {
                "cancelled"
            } else {
                "success"
            },
            String::new(),
            Some(&last.summary),
        ),
        Err(e) => ("error", e.clone(), None),
    };
    own_backup_core::JobRun {
        operation: "ssd_refresh".into(),
        id: uuid::Uuid::new_v4().to_string(),
        job_name: volume.into(),
        started_at: started.to_rfc3339(),
        finished_at: finished.to_rfc3339(),
        duration_secs: (finished - started).num_milliseconds() as f64 / 1000.0,
        status: status.into(),
        error,
        ssd_refresh: Some(own_backup_core::SsdRefreshSummary {
            mode: "scan".into(),
            volume: volume.into(),
            files: summary.map_or(0, |s| s.total_files as u64),
            measured: summary.map_or(0, |s| s.measured_files as u64),
            errors: summary.map_or(0, |s| s.error_files as u64),
            slow_files: summary.map_or(0, |s| s.slow_files as u64),
            slow_file_bytes: summary.map_or(0, |s| s.slow_file_bytes),
            slow_bytes: summary.map_or(0, |s| s.slow_bytes),
            read_bytes: summary.map_or(0, |s| s.read_bytes),
            whole: summary.is_some_and(|s| s.whole),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The activity record of a refresh: of all its parts, once it was stopped
/// and continued. Data that did not match is an error, however it ended.
fn refresh_record(
    volume: &str,
    started: chrono::DateTime<chrono::Utc>,
    finished: chrono::DateTime<chrono::Utc>,
    result: &Result<LastScan, String>,
    cancelled: bool,
) -> own_backup_core::JobRun {
    let summary = result.as_ref().ok().and_then(|l| l.refresh.as_ref()).map(|r| &r.summary);
    let damaged = summary.map_or(0, |s| s.damaged.len());
    let (status, error) = match (result, summary) {
        (Err(e), _) => ("error", e.clone()),
        (_, Some(s)) if damaged > 0 => (
            "error",
            tr!("grpc_server.ssd_refresh_mismatch", files = s.damaged.join(", ")).into_owned(),
        ),
        (_, Some(s)) if s.status == "stopped" || cancelled => ("cancelled", String::new()),
        _ => ("success", String::new()),
    };
    own_backup_core::JobRun {
        operation: "ssd_refresh".into(),
        id: uuid::Uuid::new_v4().to_string(),
        job_name: volume.into(),
        started_at: started.to_rfc3339(),
        finished_at: finished.to_rfc3339(),
        duration_secs: seconds(started, finished),
        status: status.into(),
        error,
        ssd_refresh: Some(own_backup_core::SsdRefreshSummary {
            mode: "refresh".into(),
            volume: volume.into(),
            slow_files: summary.map_or(0, |s| s.total_files as u64),
            slow_file_bytes: summary.map_or(0, |s| s.total_bytes),
            moved_files: summary.map_or(0, |s| s.moved_files as u64),
            moved_bytes: summary.map_or(0, |s| s.moved_bytes),
            before_mbps: summary.map_or(0.0, |s| s.before_mbps),
            after_mbps: summary.map_or(0.0, |s| s.after_mbps),
            kept_files: summary.map_or(0, |s| s.kept.values().sum::<usize>() as u64),
            damaged_files: damaged as u64,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The reports' folder: SYSTEM and the Administrators alone, nothing
/// inherited from the data folder that every user may read. Made so when it
/// is created; one that exists was made by the service (users cannot create
/// anything in the data folder) and is left as it is.
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        use windows::Win32::Storage::FileSystem::CreateDirectoryW;
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sddl: Vec<u16> = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
            .encode_utf16()
            .chain([0])
            .collect();
        let mut psd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut psd,
                None,
            )
        }
        .map_err(|e| io::Error::other(e.to_string()))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: psd.0,
            bInheritHandle: false.into(),
        };
        let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `path` is NUL-terminated and `attributes` points at a live
        // descriptor for the duration of the call.
        let made = unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes as *const _)) };
        // SAFETY: the descriptor came from ConvertString…W, which documents
        // LocalFree as its deallocator; nothing refers to it any more.
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(windows::Win32::Foundation::HLOCAL(psd.0));
        }
        made.map_err(|e| io::Error::other(e.to_string()))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use own_backup_common::disk::PartitionInfo;

    fn disk(number: u32, kind_model: &str, parts: &[(char, FileSystem, u64)]) -> DiskInfo {
        let mut d: DiskInfo = serde_json::from_value(serde_json::json!({
            "device_id": format!(r"\\.\PhysicalDrive{number}"),
            "model": kind_model,
            "serial": "",
            "size_bytes": 1u64 << 40,
            "sector_size_logical": 512,
            "sector_size_physical": 4096,
            "media_type": kind_model,
            "partition_table": "gpt",
            "disk_guid": "",
            "partitions": [],
        }))
        .unwrap();
        for (i, &(letter, fs, size)) in parts.iter().enumerate() {
            let mut p: PartitionInfo = serde_json::from_value(serde_json::json!({
                "index": i,
                "offset_bytes": 0,
                "size_bytes": size,
                "gpt_type_guid": "",
                "gpt_partition_guid": "",
                "filesystem": fs,
                "volume_letter": null,
                "volume_label": format!("L{letter}"),
                "fs_uuid": "",
                "is_system": letter == 'C',
                "is_boot": false,
            }))
            .unwrap();
            p.volume_letter = (letter != '-').then_some(letter);
            d.partitions.push(p);
        }
        d
    }

    fn kind(d: &DiskInfo) -> Option<DiskKind> {
        let ssd = d.model.contains("SSD");
        Some(DiskKind {
            solid_state: Some(ssd),
            external: d.model.contains("USB"),
            virtual_disk: d.model.contains("iSCSI"),
        })
    }

    /// The work reports four times a second; the window hears once, at once of
    /// a new stage, and of what came last.
    #[test]
    fn the_window_is_told_once_a_second_and_nothing_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let ssd = Refresher::new(dir.path().to_path_buf());
        let map = Arc::new(Mutex::new(DiskMap::with_cells(64 << 20, 64)));
        let told = Mutex::new(Vec::new());
        let emit = |e: &EventDto| {
            if let EventDto::Progress { progress, map, .. } = e {
                told.lock().unwrap().push((progress.stage.clone(), progress.files_done, map.changes.len()));
            }
        };
        let work = |w: &Run<'_>| -> io::Result<LastScan> {
            for i in 0..=9u64 {
                w.map.lock().unwrap().mark_used(&[0xFF; 2048], (i + 1) * 256, 4096);
                let stage = if i == 0 { "find" } else { "read" };
                (w.on_progress)(Progress { stage: stage.into(), files_done: i, ..Default::default() });
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(io::Error::other("over"))
        };
        assert!(ssd.with_events("scan", "C:", map, &|| false, &emit, work).unwrap().is_err());
        let told = told.into_inner().unwrap();
        assert_eq!((told[0].0.as_str(), told[1].0.as_str(), told[1].1), ("find", "read", 1), "{told:?}");
        assert!((4..=5).contains(&told.len()), "{told:?}");
        assert_eq!(told.last().unwrap().1, 9, "{told:?}");
        assert_eq!(told.iter().map(|t| t.2).sum::<usize>(), 10, "every changed cell once: {told:?}");
    }

    #[test]
    fn two_checks_of_one_second_have_reports_of_their_own() {
        let ssd = Refresher::new(PathBuf::new());
        let at = |ms: i64| chrono::DateTime::from_timestamp_millis(1_798_390_506_000 + ms).unwrap();
        assert_ne!(ssd.file_name("H:", at(100), ""), ssd.file_name("H:", at(900), ""));
        assert!(ssd.file_name("H:", at(7), "-refresh").ends_with("-20261227-165506007-refresh.csv"));
    }

    #[test]
    fn a_window_without_rights_does_not_hear_names_of_files() {
        let event = EventDto::Progress {
            volume: "C:".into(),
            progress: Progress { file: r"C:\Users\a\secret.txt".into(), files_done: 5, ..Default::default() },
            map: MapChanges::default(),
        };
        let json = without_file_names(&serde_json::to_string(&event).unwrap());
        assert!(!json.contains("secret"), "{json}");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!((v["phase"].as_str(), v["progress"]["files_done"].as_u64()), (Some("progress"), Some(5)));
        let other = without_file_names(r#"{"phase":"finished","volume":"C:"}"#);
        assert!(other.contains("finished"));
    }

    #[test]
    fn requests_read_as_the_window_sends_them() {
        let r: Request = serde_json::from_str(r#"{"op":"scan","volume":"C:"}"#).unwrap();
        assert!(matches!(r, Request::Scan { volume, whole: false } if volume == "C:"));
        let r = serde_json::from_str(r#"{"op":"scan","volume":"C:","whole":true}"#).unwrap();
        assert!(matches!(r, Request::Scan { whole: true, .. }));
        let r: Request = serde_json::from_str(r#"{"op":"volumes"}"#).unwrap();
        assert!(matches!(r, Request::Volumes));
    }

    #[test]
    fn a_volume_is_named_by_its_letter_only() {
        assert_eq!(letter_name("c").as_deref(), Some("C:"));
        assert_eq!(letter_name("D:\\").as_deref(), Some("D:"));
        assert_eq!(letter_name("E:/").as_deref(), Some("E:"));
        assert_eq!(letter_name("C:\\Windows"), None);
        assert_eq!(letter_name("\\\\?\\Volume{x}"), None);
        assert_eq!(letter_name(""), None);
    }

    #[test]
    fn the_table_lists_lettered_volumes_with_their_disks_and_reasons() {
        let disks = vec![
            disk(5, "NVMe SSD", &[('-', FileSystem::Fat32, 100), ('C', FileSystem::Ntfs, 500), ('D', FileSystem::Ntfs, 400)]),
            disk(2, "SATA HDD", &[('F', FileSystem::Ntfs, 2000)]),
            disk(7, "USB SSD", &[('G', FileSystem::ExFat, 64)]),
            disk(3, "SATA SSD", &[('H', FileSystem::ReFs, 960)]),
            disk(9, "iSCSI SSD", &[('Z', FileSystem::Ntfs, 50)]),
        ];
        let rows = volume_rows(&disks, &kind);
        let names: Vec<&str> = rows.iter().map(|r| r.volume.as_str()).collect();
        assert_eq!(names, ["C:", "D:", "F:", "G:", "H:", "Z:"]);
        let why: Vec<Option<Unsuitable>> = rows.iter().map(|r| r.unsuitable).collect();
        assert_eq!(why[0], None);
        assert_eq!(why[2], Some(Unsuitable::Hdd));
        assert_eq!(why[3], Some(Unsuitable::External));
        assert_eq!(why[4], Some(Unsuitable::FileSystem));
        assert_eq!(why[5], Some(Unsuitable::Virtual));
        assert!(rows[0].is_system && !rows[1].is_system);
        // The table has none of a spinning disk.
        let dir = tempfile::tempdir().unwrap();
        let shown = Refresher::new(dir.path().to_path_buf()).volumes(rows.clone());
        let shown: Vec<&str> = shown.iter().map(|r| r.volume.as_str()).collect();
        assert_eq!(shown, ["C:", "D:", "G:", "H:", "Z:"]);
        assert_eq!(rows[0].disks[0].number, Some(5));
        assert_eq!(rows[0].label, "LC");
    }

    #[test]
    fn a_volume_on_two_disks_is_judged_by_both() {
        let disks = vec![
            disk(1, "SATA SSD", &[('S', FileSystem::Ntfs, 100)]),
            disk(2, "SATA HDD", &[('S', FileSystem::Ntfs, 100)]),
        ];
        let rows = volume_rows(&disks, &kind);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].size_bytes, 200);
        assert_eq!(rows[0].disks.len(), 2);
        assert_eq!(rows[0].unsuitable, Some(Unsuitable::Hdd));
        assert_eq!(volume_rows(&disks, &|_| None)[0].unsuitable, Some(Unsuitable::NoDisk));
    }

    #[test]
    fn the_last_check_is_read_back_only_for_the_same_volume() {
        let dir = tempfile::tempdir().unwrap();
        let r = Refresher::new(dir.path().to_path_buf());
        let last = LastScan {
            volume: "C:".into(),
            volume_id: 42,
            started_at: "a".into(),
            finished_at: "b".into(),
            duration_secs: 1.0,
            report: "C-1.csv".into(),
            summary: ScanSummary {
                status: "completed".into(),
                slow_files: 3,
                ..Default::default()
            },
            since: None,
            refresh: None,
        };
        write_atomic(&r.record_path("C:"), serde_json::to_string(&last).unwrap().as_bytes()).unwrap();
        assert_eq!(r.last("C:", Some(42)).unwrap().summary.slow_files, 3);
        assert!(r.last("C:", Some(7)).is_none(), "another volume under the letter");
        assert!(r.last("C:", None).is_some());
        assert!(r.last("D:", None).is_none());
    }

    #[test]
    fn the_activity_says_what_the_check_found() {
        let started = chrono::Utc::now();
        let ok = Ok(LastScan {
            volume: "C:".into(),
            volume_id: 1,
            started_at: String::new(),
            finished_at: String::new(),
            duration_secs: 0.0,
            report: String::new(),
            summary: ScanSummary {
                status: "completed".into(),
                total_files: 10,
                slow_files: 2,
                slow_bytes: 5,
                ..Default::default()
            },
            since: None,
            refresh: None,
        });
        let run = activity_record("C:", started, &ok, false, false);
        assert_eq!((run.operation.as_str(), run.status.as_str()), ("ssd_refresh", "success"));
        let s = run.ssd_refresh.unwrap();
        assert_eq!((s.mode.as_str(), s.files, s.slow_files, s.slow_bytes), ("scan", 10, 2, 5));
        assert_eq!(activity_record("C:", started, &ok, true, false).status, "cancelled");
        let failed = activity_record("C:", started, &Err("denied".into()), false, false);
        assert_eq!((failed.status.as_str(), failed.error.as_str()), ("error", "denied"));
    }

    fn refreshed(summary: RefreshSummary) -> LastScan {
        LastScan {
            volume: "C:".into(),
            volume_id: 1,
            started_at: String::new(),
            finished_at: String::new(),
            duration_secs: 0.0,
            report: String::new(),
            summary: ScanSummary::default(),
            since: None,
            refresh: Some(LastRefresh {
                started_at: String::new(),
                finished_at: String::new(),
                duration_secs: 0.0,
                log: String::new(),
                under_way: false,
                summary,
            }),
        }
    }

    #[test]
    fn the_activity_says_what_the_refresh_did() {
        let started = chrono::Utc::now();
        let run = |summary, cancelled| {
            activity_record("C:", started, &Ok(refreshed(summary)), cancelled, true)
        };
        let done = RefreshSummary {
            status: "completed".into(),
            total_files: 5,
            moved_files: 3,
            moved_bytes: 700,
            before_mbps: 20.0,
            after_mbps: 400.0,
            kept: [("busy".to_string(), 1), ("fast".to_string(), 1)].into(),
            ..Default::default()
        };
        let r = run(done.clone(), false);
        assert_eq!(r.status, "success");
        let s = r.ssd_refresh.unwrap();
        assert_eq!((s.mode.as_str(), s.slow_files, s.moved_files, s.kept_files), ("refresh", 5, 3, 2));
        assert_eq!((s.moved_bytes, s.after_mbps), (700, 400.0));
        let stopped = RefreshSummary { status: "stopped".into(), ..done.clone() };
        assert_eq!(run(stopped, true).status, "cancelled");
        // Data that is not what it was is an error, and the file is named.
        let bad = RefreshSummary {
            status: "mismatch".into(),
            damaged: vec!["C:\\a.bin".into()],
            ..done
        };
        let r = run(bad, false);
        assert_eq!((r.status.as_str(), r.ssd_refresh.unwrap().damaged_files), ("error", 1));
        assert!(r.error.contains("C:\\a.bin"), "{}", r.error);
    }

    #[test]
    fn a_refresh_the_service_died_in_is_summed_up_from_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let r = Refresher::new(dir.path().to_path_buf());
        let mut last = refreshed(RefreshSummary { status: "stopped".into(), ..Default::default() });
        last.report = "C-1.csv".into();
        let refresh = last.refresh.as_mut().unwrap();
        (refresh.log, refresh.under_way) = ("C-1-refresh.csv".into(), true);
        let header = "path,size,kind,extents,disk_bytes,read_ms,mbps,min_extent_mbps,slow,slow_bytes,confirmed,sha256,status,error";
        let row = |path: &str| format!("{path},1000,normal,1,1000,1,20,20,1,1000,1,,OK,");
        std::fs::write(dir.path().join("C-1.csv"), [header.into(), row("a"), row("b")].join("\n") + "\n").unwrap();
        r.write_record(&last).unwrap();
        let read = r.last("C:", None).unwrap();
        let s = &read.refresh.as_ref().unwrap().summary;
        assert_eq!((s.status.as_str(), s.done_files, s.total_files), ("stopped", 0, 2));
        assert_eq!(r.work(&read).unwrap().files, 2);
        // Its lists, page by page.
        let page = |list, offset, limit| {
            let p = r.files(&read, list, None, offset, limit).unwrap();
            let paths: Vec<String> = p
                .files
                .iter()
                .map(|f| match f {
                    FileRow::Slow(f) => f.path.clone(),
                    FileRow::Kept(f) => format!("{} {}", f.path, f.reason),
                })
                .collect();
            (p.total, paths.join(","))
        };
        assert_eq!(page(FileList::Slow, 0, 1), (2, "a".into()));
        assert_eq!(page(FileList::Slow, 1, 50), (2, "b".into()));
        assert_eq!(page(FileList::Slow, 2, 50), (2, String::new()));
        // Those of them that were refreshed before, and fast then.
        let moved = |slow: bool| format!(r#"{{"size":1000,"before":20,"after":300,"slow":{slow},"at":1}}"#);
        let history = format!(r#"{{"volume_id":1,"files":{{"a":{},"b":{},"c":{}}}}}"#, moved(true), moved(false), moved(false));
        std::fs::write(r.moved_path("C:"), history).unwrap();
        assert_eq!(page(FileList::SlowAgain, 0, 50), (1, "b".into()));
        let log = "path,size,status,before_mbps,after_mbps,before_slow,after_slow,moved_bytes,moves,move_failures,extents_before,extents_after,writers,meta_changed,sha_before,sha_after,detail,time,meta_key,before_first_slow,after_first_slow\n";
        let kept = |path: &str, status: &str| format!("{path},9,{status},0,0,0,0,0,0,0,1,0,0,0,,,x,1,,0,0\n");
        let file = dir.path().join("C-1-refresh.csv");
        std::fs::write(&file, format!("{log}{}", kept("a", "SKIP_BUSY"))).unwrap();
        assert_eq!(page(FileList::Kept, 0, 50), (1, "a busy".into()));
        // The refresh went on: the list is read anew.
        std::fs::write(&file, format!("{log}{}{}", kept("a", "SKIP_BUSY"), kept("b", "SKIP_FLUSH"))).unwrap();
        assert_eq!(page(FileList::Kept, 0, 50), (2, "a busy,b protected".into()));
        let protected = r.files(&read, FileList::Kept, Some("protected"), 0, 50).unwrap();
        assert_eq!((protected.total, protected.files.len()), (1, 1));
        assert_eq!(page(FileList::Slow, 0, 50).0, 2);
        std::fs::remove_file(&file).unwrap();
        // Over: nothing more to do before another check.
        let mut done = read;
        done.refresh.as_mut().unwrap().summary.status = "completed".into();
        assert_eq!(r.work(&done).unwrap(), Work::default());
    }

    #[test]
    fn a_check_from_before_the_refresh_existed_is_read() {
        let last = refreshed(RefreshSummary { status: "stopped".into(), ..Default::default() });
        assert!(last.refresh.as_ref().unwrap().unfinished());
        let mut json = serde_json::to_value(&last).unwrap();
        json.as_object_mut().unwrap().remove("refresh");
        let old: LastScan = serde_json::from_value(json).unwrap();
        assert!(old.refresh.is_none());
    }

    #[test]
    fn the_jobs_of_a_volume_are_found_by_letter_and_by_place() {
        let job = |name: &str, sources: &[&str], method: &str| {
            let mut j = own_backup_core::Job {
                id: name.into(),
                name: name.into(),
                sources: sources.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            };
            j.scheme.method = method.into();
            j
        };
        let jobs = [
            job("letter", &["C:", "H:"], "incremental"),
            job("guid", &["\\\\?\\Volume{h}\\"], "full"),
            job("other", &["E:", "\\\\?\\Volume{x}\\"], "incremental"),
        ];
        let last = |id: &str| (id == "letter").then(|| "yesterday".to_string());
        let found = jobs_of_volume("H:", &jobs, &last, &|s| s.contains("{h}"));
        let found: Vec<_> = found.iter().map(|j| (j.name.as_str(), j.last_copy.as_deref(), j.grows)).collect();
        assert_eq!(found, [("letter", Some("yesterday"), true), ("guid", None, false)]);
    }

    #[test]
    fn the_private_folder_is_made_for_its_owner_alone() {
        let dir = tempfile::tempdir().unwrap();
        let reports = dir.path().join("a").join("ssd-refresh");
        ensure_private_dir(&reports).unwrap();
        assert!(reports.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&reports).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        ensure_private_dir(&reports).unwrap();
    }

    /// On a real Windows machine (PLAN §6в, native acceptance): what this
    /// machine's disks are, which volumes are offered, the map of one, and a
    /// check of a folder with its map. Prints; asserts only what must hold
    /// everywhere. `OB_SSD_PROBE_VOLUME` (default `C:`), `OB_SSD_PROBE_DIR` (a
    /// folder to check), `OB_SSD_PROBE_OUT` (a folder for the report and the
    /// private folder test).
    #[cfg(windows)]
    #[test]
    #[ignore = "native: reads this machine's disks and a folder"]
    fn native_probe() {
        use own_backup_inventory::DiskInventory;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let disks = rt
            .block_on(async {
                own_backup_inventory::WindowsInventory::new()
                    .unwrap()
                    .enumerate_disks()
                    .await
            })
            .unwrap();
        for d in &disks {
            println!(
                "DISK {} | {} | {} | kind {:?}",
                d.device_id,
                d.model,
                d.media_type,
                disk_kind(d)
            );
        }
        for r in volume_rows(&disks, &disk_kind) {
            println!(
                "VOLUME {} | {:?} | size {} | used {} | system {} | disks {:?} | unsuitable {:?}",
                r.volume,
                r.file_system,
                r.size_bytes,
                r.used_bytes,
                r.is_system,
                r.disks.iter().map(|d| (d.number, d.model.clone(), d.media_type.clone())).collect::<Vec<_>>(),
                r.unsuitable
            );
        }
        let volume = std::env::var("OB_SSD_PROBE_VOLUME").unwrap_or_else(|_| "C:".into());
        let root = PathBuf::from(format!("{volume}\\"));
        println!("SERIAL {volume} {:?}", own_backup_refresh::scan::volume_serial(&root));
        match own_backup_refresh::scan::volume_map(&root) {
            Ok(map) => {
                let s = map.snapshot();
                println!(
                    "MAP {volume} | cells {} | cell_bytes {} | volume_bytes {} | totals {:?}",
                    s.cells.len(),
                    s.cell_bytes,
                    s.volume_bytes,
                    s.totals
                );
            }
            Err(e) => println!("MAP {volume} error: {e}"),
        }
        let (Ok(dir), Ok(out)) = (std::env::var("OB_SSD_PROBE_DIR"), std::env::var("OB_SSD_PROBE_OUT"))
        else {
            return;
        };
        let out = PathBuf::from(out);
        let private = out.join(format!("private-{}", std::process::id()));
        ensure_private_dir(&private).unwrap();
        let wrote = std::fs::write(private.join("probe.txt"), b"x");
        println!("PRIVATE {} | write as this user: {:?}", private.display(), wrote.map_err(|e| e.kind()));
        let dir = PathBuf::from(dir);
        let letter = dir.to_string_lossy().chars().next().unwrap();
        let map = Arc::new(Mutex::new(
            own_backup_refresh::scan::volume_map(Path::new(&format!("{letter}:\\"))).unwrap(),
        ));
        let report = out.join(format!("probe-{}.csv", std::process::id()));
        let settings = Settings::default();
        let changes = Arc::new(Mutex::new(0usize));
        let on_progress = {
            let (map, changes) = (map.clone(), changes.clone());
            Arc::new(move |p: Progress| {
                let c = map.lock().unwrap().take_changes();
                *changes.lock().unwrap() += c.changes.len();
                println!(
                    "PROGRESS {} r{} | files {}/{} | bytes {}/{} | {:.0} MB/s | check {} slow {} errors {} | current {:?}",
                    p.stage, p.round, p.files_done, p.total_files, p.bytes_done, p.total_bytes,
                    p.mbps, p.check, p.slow, p.errors, c.current
                );
            }) as Arc<dyn Fn(Progress) + Send + Sync>
        };
        let summary = own_backup_refresh::scan::run(
            &dir,
            &report,
            &settings,
            &|| false,
            Some(map.clone()),
            on_progress,
        )
        .unwrap();
        println!(
            "SUMMARY {} | files {} measured {} skipped {} errors {} in_use {} | slow {} ({} B, {} slow B) | read {} | fast_after_wait {} | health {:?}",
            summary.status, summary.total_files, summary.measured_files, summary.skipped_files,
            summary.error_files, summary.in_use_files, summary.slow_files, summary.slow_file_bytes,
            summary.slow_bytes, summary.read_bytes, summary.fast_after_wait, summary.health
        );
        for f in own_backup_refresh::scan::slow_files(&report).unwrap() {
            println!("SLOW {} | {} B | {:.1} MB/s | min {:?}", f.path, f.size, f.mbps, f.min_mbps);
        }
        let snap = map.lock().unwrap().snapshot();
        println!("MAP AFTER | totals {:?} | changes sent {}", snap.totals, changes.lock().unwrap());
        println!("REPORT {} | {} B", report.display(), std::fs::metadata(&report).map(|m| m.len()).unwrap_or(0));
        assert!(summary.total_files > 0);
        assert!(snap.totals.ok + snap.totals.check + snap.totals.slow > 0, "the map saw nothing read");
    }
}
