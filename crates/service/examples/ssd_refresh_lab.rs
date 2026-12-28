//! «Обновление SSD» on a disposable Windows or Linux (PLAN §6в): the installed
//! service checks a slow disk, refreshes it, is stopped and goes on, with a
//! copy due meanwhile and a copy of another disk running beside it; then the
//! copies of before and after are restored and
//! every file is compared. `V:` — the slow disk with the files, `W:` — an
//! empty volume of the same size, `C:\Lab\img` — for the images. On Linux the
//! places are made by `scripts/lab/linux-ssd-refresh-scenario.sh`, and
//! `ssd_refresh_lab '{"op":"volumes"}'` sends one request and prints the reply.
#[cfg(any(windows, target_os = "linux"))]
mod lab {
    use own_backup_client::{ArchiveSecret, BackupClient, ClientEvent};
    use own_backup_core::{Job, JobRun};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    #[cfg(windows)]
    mod place {
        pub const SLOW: &str = "V:";
        pub const SLOW_ROOT: &str = r"V:\";
        pub const SLOW_SOURCE: &str = "V:";
        pub const OTHER_ROOT: &str = r"W:\";
        pub const OTHER_SOURCE: &str = "W:";
        pub const SYSTEM: &str = "C:";
        pub const IMAGES: &str = r"C:\Lab\img";
        pub const IMAGES_BESIDE: &str = r"C:\Lab\img-beside";
    }
    #[cfg(not(windows))]
    mod place {
        pub const SLOW: &str = "/mnt/ob-slow";
        pub const SLOW_ROOT: &str = SLOW;
        pub const SLOW_SOURCE: &str = "/dev/mapper/obslow-slow";
        pub const OTHER_ROOT: &str = "/mnt/ob-other";
        pub const OTHER_SOURCE: &str = "/dev/disk/by-partlabel/ob-other";
        pub const SYSTEM: &str = "/";
        pub const IMAGES: &str = "/mnt/ob-img/slow";
        pub const IMAGES_BESIDE: &str = "/mnt/ob-img/beside";
    }
    use place::*;
    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    async fn client() -> Result<BackupClient> {
        let config = own_backup_common::config::AppConfig::default();
        let token = std::fs::read_to_string(config.token_path())?;
        Ok(BackupClient::connect(config.grpc_address, token.trim()).await?)
    }

    fn tool(program: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
        std::process::Command::new(program).args(args).output()
    }

    fn end_service(how: &str) -> Result<()> {
        #[cfg(windows)]
        match how {
            "stop" => tool(SERVICE, &["/stop"])?,
            _ => tool("taskkill.exe", &["/f", "/im", "own-backup-service.exe"])?,
        };
        #[cfg(not(windows))]
        match how {
            "stop" => tool("systemctl", &["stop", "own-backup"])?,
            _ => tool("systemctl", &["kill", "-s", "KILL", "own-backup"])?,
        };
        Ok(())
    }
    #[cfg(windows)]
    const SERVICE: &str = r"C:\Program Files\OwnBackup\own-backup-service.exe";

    fn start_service() -> Result<()> {
        #[cfg(windows)]
        tool(SERVICE, &["/start"])?;
        #[cfg(not(windows))]
        tool("systemctl", &["start", "own-backup"])?;
        Ok(())
    }

    /// One request, for the checks that a shell script makes.
    pub async fn ask(op: &str) -> Result<()> {
        println!("{}", client().await?.ssd_refresh(&serde_json::from_str(op)?).await?);
        Ok(())
    }

    /// Each file under `root` with its size and a hash of its bytes.
    fn contents(root: &str) -> Result<BTreeMap<PathBuf, (u64, u64)>> {
        use std::hash::Hasher;
        // What is on the disk, not what the cache remembers.
        #[cfg(not(windows))]
        {
            tool("sync", &[])?;
            std::fs::write("/proc/sys/vm/drop_caches", "3")?;
        }
        let mut out = BTreeMap::new();
        let mut dirs = vec![PathBuf::from(root).join("data")];
        while let Some(dir) = dirs.pop() {
            for e in std::fs::read_dir(dir)? {
                let path = e?.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let bytes = std::fs::read(&path)?;
                let mut h = std::collections::hash_map::DefaultHasher::new();
                h.write(&bytes);
                out.insert(path.strip_prefix(root)?.into(), (bytes.len() as u64, h.finish()));
            }
        }
        Ok(out)
    }

    async fn last_run(c: &mut BackupClient, job: &str) -> Result<Option<JobRun>> {
        Ok(c.get_job(job).await?.and_then(|j| j.last_run))
    }

    /// The run of `job` that comes after the run `old`, once it ended.
    async fn finished(c: &mut BackupClient, job: &str, old: &str) -> Result<JobRun> {
        for _ in 0..3000 {
            if let Some(run) = last_run(c, job).await? {
                if run.id != old && !run.finished_at.is_empty() {
                    return Ok(run);
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err("the copy did not end".into())
    }

    async fn copy(c: &mut BackupClient, job: &str) -> Result<JobRun> {
        let old = last_run(c, job).await?.map(|r| r.id).unwrap_or_default();
        // A copy is in the activity a moment before it leaves the queue, and
        // the same job is not queued twice.
        tokio::time::sleep(Duration::from_secs(2)).await;
        c.run_job(job).await?;
        let run = finished(c, job, &old).await?;
        let size = std::fs::metadata(&run.image_path).map(|m| m.len() >> 20).unwrap_or(0);
        println!("COPY {} {} {} MiB {}", run.status, run.image_path, size, run.error);
        assert_eq!(run.status, "success");
        Ok(run)
    }

    async fn restored(c: &mut BackupClient, image: &str) -> Result<BTreeMap<PathBuf, (u64, u64)>> {
        // A copy is in the activity a moment before it lets go of the slot.
        tokio::time::sleep(Duration::from_secs(2)).await;
        #[cfg(windows)]
        {
            c.restore_volume(image, OTHER_SOURCE, &ArchiveSecret::default()).await?;
            tokio::time::sleep(Duration::from_secs(3)).await;
            contents(OTHER_ROOT)
        }
        #[cfg(not(windows))]
        {
            // The files lie in a subvolume of a btrfs, and two of one identity
            // are not mounted at once.
            use own_backup_common::engine_dto::IdentityChoice;
            let (choice, options) = match std::env::var("OB_LAB_SUBVOL") {
                Ok(s) => (IdentityChoice::Change, format!("ro,subvol={s}")),
                Err(_) => (IdentityChoice::Keep, "ro".into()),
            };
            c.restore_volume_choosing(image, OTHER_SOURCE, Some(choice), &ArchiveSecret::default()).await?;
            let mounted = tool("mount", &["-o", &options, OTHER_SOURCE, OTHER_ROOT])?;
            assert!(mounted.status.success(), "{mounted:?}");
            let found = contents(OTHER_ROOT);
            assert!(tool("umount", &[OTHER_ROOT])?.status.success());
            found
        }
    }

    /// What a window hears of the work: when each report came, what was done
    /// then, and the file it named; what each cell of the map shows, and the
    /// cells that were written.
    #[derive(Default)]
    struct Heard(Vec<(std::time::Instant, String, String)>, Vec<u8>, std::collections::BTreeSet<usize>);

    async fn listen(heard: std::sync::Arc<std::sync::Mutex<Heard>>, ready: tokio::sync::oneshot::Sender<()>) -> Result<()> {
        use tokio_stream::StreamExt;
        let mut c = client().await?;
        let mut events = std::pin::pin!(c.stream_events().await?);
        let _ = ready.send(());
        while let Some(event) = events.next().await {
            let ClientEvent::Unknown { kind, json } = event else { continue };
            if kind != "ssd_refresh" {
                continue;
            }
            let e: Value = serde_json::from_str(&json)?;
            if e["phase"] == "started" {
                let cells = e["map"]["cells"].as_str().unwrap_or("");
                heard.lock().unwrap().1 = cells.bytes().map(|c| c - b'0').collect();
            }
            if e["phase"] == "progress" {
                let number = |v: &Value| v.as_u64().unwrap() as usize;
                let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
                let mut heard = heard.lock().unwrap();
                for change in list(&e["map"]["changes"]) {
                    heard.1[number(&change[0])] = number(&change[1]) as u8;
                }
                heard.2.extend(list(&e["map"]["writing"]).iter().map(number));
                let text = |v: &Value| v.as_str().unwrap_or("").to_string();
                let p = &e["progress"];
                let what = format!("{} {}", text(&p["stage"]), text(&p["step"]));
                heard.0.push((std::time::Instant::now(), what, text(&p["file"])));
            }
        }
        Ok(())
    }

    impl Heard {
        /// Reports come once a second, and name files of the volume.
        fn check(&self) {
            let gaps: Vec<f64> = self.0.windows(2).map(|w| (w[1].0 - w[0].0).as_secs_f64()).collect();
            let mut sorted = gaps.clone();
            sorted.sort_by(f64::total_cmp);
            let middle = sorted[sorted.len() / 2];
            let named: std::collections::BTreeSet<&str> = self.0.iter().filter(|h| !h.2.is_empty()).map(|h| h.1.as_str()).collect();
            println!("HEARD {} reports, {middle:.2} s apart; files named in {named:?}, e.g. {:?}", self.0.len(), self.0.iter().rev().find(|h| !h.2.is_empty()).map(|h| &h.2));
            // What blinked as written is where the refreshed data is now, or is
            // free again: Btrfs writes its own records elsewhere each time.
            let moved = self.2.iter().filter(|&&c| self.1[c] >= 6).count();
            let other: Vec<(usize, u8)> = self.2.iter().map(|&c| (c, self.1[c])).filter(|c| c.1 < 6).collect();
            println!("WRITING {} cells blinked, {moved} of them show refreshed data at the end; the others {other:?}", self.2.len());
            assert!(moved > 0 && other.iter().all(|c| c.1 == 0));
            assert!((0.9..1.6).contains(&middle), "{sorted:?}");
            assert!(self.0.iter().any(|h| h.1.starts_with("refresh") && h.2.starts_with(SLOW)));
        }
    }

    /// A copy on another disk is opened while the SSD is refreshed.
    async fn mounted(c: &mut BackupClient, image: &str) -> Result<()> {
        let secret = ArchiveSecret::default();
        #[cfg(windows)]
        let at = c.mount_image(image, false, &secret).await?;
        #[cfg(not(windows))]
        let at = {
            let keep = Some(own_backup_common::engine_dto::IdentityChoice::Keep);
            c.mount_image_choosing(image, false, keep, &secret).await?
        };
        println!("MOUNTED {at}");
        c.unmount_image(image).await?;
        Ok(())
    }

    pub async fn run() -> Result<()> {
        let mut c = client().await?;
        let before = contents(SLOW_ROOT)?;
        println!("FILES {} {} MiB", before.len(), before.values().map(|f| f.0).sum::<u64>() >> 20);
        std::fs::create_dir_all(IMAGES)?;
        let mut job = Job {
            name: "Slow".into(),
            source: SLOW_SOURCE.into(),
            source_label: SLOW_SOURCE.into(),
            sources: vec![SLOW_SOURCE.into()],
            dest_folder: IMAGES.into(),
            image_format: own_backup_common::types::ImageFormat::Vhdx,
            ..Default::default()
        };
        job.schedule.kind = "none".into();
        job.scheme.method = "incremental".into();
        job.scheme.only_incremental = true;
        job.advanced.validate_after = false;
        job.advanced.retry_attempts = 0;
        let job = c.save_job(&job).await?;
        let full = copy(&mut c, &job.id).await?;
        let quiet = copy(&mut c, &job.id).await?;
        // A copy that has nothing to do with the slow disk. It asks for the
        // computer to be switched off: beside a refresh it must not be.
        let mut beside = Job {
            name: "Beside".into(),
            source: OTHER_SOURCE.into(),
            source_label: OTHER_SOURCE.into(),
            sources: vec![OTHER_SOURCE.into()],
            dest_folder: IMAGES_BESIDE.into(),
            ..job.clone()
        };
        beside.id.clear();
        beside.last_run = None;
        beside.advanced.after_backup = "shutdown".into();
        std::fs::create_dir_all(&beside.dest_folder)?;
        let beside = c.save_job(&beside).await?;
        assert_ne!(beside.id, job.id);

        let rows = c.ssd_refresh(&json!({"op": "volumes"})).await?;
        let of = |v: &str| rows.as_array().unwrap().iter().find(|r| r["volume"] == v).unwrap().clone();
        println!("VOLUMES {SLOW} {} | {SYSTEM} {}", of(SLOW)["unsuitable"], of(SYSTEM)["unsuitable"]);
        assert!(of(SLOW)["unsuitable"].is_null());
        let nothing = c.ssd_refresh(&json!({"op": "refresh", "volume": SLOW})).await;
        println!("REFRESH-UNCHECKED {:?}", nothing.as_ref().map_err(|e| e.to_string()));
        assert!(nothing.is_err());

        let scan = c.ssd_refresh(&json!({"op": "scan", "volume": SLOW})).await?;
        println!("SCAN {} s slow {}", scan["duration_secs"], scan["summary"]["slow_files"]);
        let slow = scan["summary"]["slow_files"].as_u64().unwrap_or(0);
        assert!(slow > 10);
        let facts = c.ssd_refresh(&json!({"op": "preflight", "volume": SLOW})).await?;
        println!("PREFLIGHT {facts}");
        assert_eq!((facts["files"].as_u64(), facts["resumes"].as_bool()), (Some(slow), Some(false)));
        assert_eq!(facts["jobs"][0]["name"], "Slow");
        #[cfg(windows)]
        assert!(facts["in_place"] == true && facts["moved_files"].as_u64() < Some(5));

        let heard = std::sync::Arc::new(std::sync::Mutex::new(Heard::default()));
        let (ready, listening) = tokio::sync::oneshot::channel();
        let listener = tokio::spawn({
            let heard = heard.clone();
            async move { listen(heard, ready).await.map_err(|e| e.to_string()) }
        });
        listening.await?;
        // A copy comes due in the middle; then the stop.
        let mut other = client().await?;
        let work = tokio::spawn(async move {
            other.ssd_refresh(&json!({"op": "refresh", "volume": SLOW})).await.map_err(|e| e.to_string())
        });
        let mut asked = false;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let state = c.ssd_refresh(&json!({"op": "state"})).await?;
            let running = &state["running"];
            if running.is_null() {
                if work.is_finished() {
                    break;
                }
                continue;
            }
            let p = &running["progress"];
            println!(
                "  {} {} moved {} {}/{} MiB {:.0} MB/s eta {} {:.0} % map moved {}",
                running["mode"].as_str().unwrap_or(""), p["step"].as_str().unwrap_or(""), p["moved"],
                p["bytes_done"].as_u64().unwrap_or(0) >> 20, p["total_bytes"].as_u64().unwrap_or(0) >> 20,
                p["mbps"].as_f64().unwrap_or(0.0), p["eta_secs"], p["percent"].as_f64().unwrap_or(0.0),
                running["map"]["totals"]["moved"].as_u64().unwrap_or(0) >> 20,
            );
            if !asked && p["moved"].as_u64().unwrap_or(0) >= 3 {
                c.run_job(&job.id).await?;
                tokio::time::sleep(Duration::from_secs(2)).await;
                let queue = c.get_queue().await?;
                println!("QUEUE {queue:?}");
                assert!(queue.current.is_none() && queue.pending == [job.id.clone()] && queue.machine.is_some());
                assert_eq!(queue.behind_machine, queue.pending);
                let other = copy(&mut c, &beside.id).await?;
                mounted(&mut c, &other.image_path).await?;
                let state = c.ssd_refresh(&json!({"op": "state"})).await?;
                let queue = c.get_queue().await?;
                println!("BESIDE refresh still runs: {} moved {} QUEUE {queue:?}", !state["running"].is_null(), state["running"]["progress"]["moved"]);
                assert!(!state["running"].is_null() && queue.pending == [job.id.clone()]);
                c.ssd_refresh(&json!({"op": "cancel"})).await?;
                asked = true;
            }
        }
        listener.abort();
        heard.lock().unwrap().check();
        let stopped: Value = work.await?.map_err(|e| format!("refresh: {e}"))?;
        println!("STOPPED {}", stopped["refresh"]["summary"]);
        assert_eq!(stopped["refresh"]["summary"]["status"], "stopped");
        let waited = finished(&mut c, &job.id, &quiet.id).await?;
        println!("COPY-AFTER-STOP {} {} MiB", waited.status, std::fs::metadata(&waited.image_path)?.len() >> 20);
        assert_eq!(waited.status, "success");
        assert_eq!(contents(SLOW_ROOT)?, before, "after the stop");

        let facts = c.ssd_refresh(&json!({"op": "preflight", "volume": SLOW})).await?;
        println!("PREFLIGHT-2 files {} resumes {}", facts["files"], facts["resumes"]);
        assert!(facts["resumes"] == true && facts["files"].as_u64() < Some(slow));
        // The service stopped in the middle, and then killed.
        let mut done_files = stopped["refresh"]["summary"]["done_files"].as_u64().unwrap_or(0);
        for (moved, end) in [(1, "stop"), (1, "kill")] {
            let mut other = client().await?;
            let work = tokio::spawn(async move {
                let _ = other.ssd_refresh(&json!({"op": "refresh", "volume": SLOW})).await;
            });
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let state = c.ssd_refresh(&json!({"op": "state"})).await?;
                if state["running"]["progress"]["moved"].as_u64().unwrap_or(0) >= moved {
                    break;
                }
                assert!(!work.is_finished(), "too few files: the refresh ended before it could be interrupted");
            }
            let at = std::time::Instant::now();
            end_service(end)?;
            println!("SERVICE {end} in {:.1} s", at.elapsed().as_secs_f64());
            work.abort();
            assert_eq!(contents(SLOW_ROOT)?, before, "after the service: {end}");
            tokio::time::sleep(Duration::from_secs(2)).await;
            start_service()?;
            tokio::time::sleep(Duration::from_secs(5)).await;
            c = client().await?;
            let last = c.ssd_refresh(&json!({"op": "last", "volume": SLOW})).await?;
            println!("AFTER-{end} {}", last["refresh"]["summary"]);
            let s = &last["refresh"]["summary"];
            assert!(s["status"] == "stopped" && s["done_files"].as_u64() < s["total_files"].as_u64());
            let now = s["done_files"].as_u64().unwrap_or(0);
            assert!(now > done_files, "{now} after {done_files}");
            done_files = now;
        }
        let done = c.ssd_refresh(&json!({"op": "refresh", "volume": SLOW})).await?;
        println!("DONE {}", done["refresh"]["summary"]);
        assert_eq!(done["refresh"]["summary"]["status"], "completed");
        assert_eq!(contents(SLOW_ROOT)?, before, "after the refresh");
        let over = c.ssd_refresh(&json!({"op": "refresh", "volume": SLOW})).await;
        assert!(over.is_err(), "it is over");

        // A later check compares the refreshed files with what they were, over
        // all parts of the refresh; and the check after it still does.
        for whole in [false, true] {
            let again = c.ssd_refresh(&json!({"op": "scan", "volume": SLOW, "whole": whole})).await?;
            println!("SINCE {}", again["since"]);
            println!("WHOLE {whole} read {} MiB", again["summary"]["read_bytes"].as_u64().unwrap_or(0) >> 20);
            assert_eq!(again["summary"]["whole"], whole);
            let (s, moved) = (&again["since"], &done["refresh"]["summary"]["moved_files"]);
            assert!(moved.as_u64() > Some(10) && s["files"] == *moved, "{moved} were moved");
            assert!(s["before_mbps"].as_f64() > Some(0.0) && s["now_mbps"].as_f64() > Some(0.0));
        }

        let last = copy(&mut c, &job.id).await?;
        assert_eq!(restored(&mut c, &full.image_path).await?, before, "the full copy");
        assert_eq!(restored(&mut c, &last.image_path).await?, before, "the copy after the refresh");
        println!("RESTORED both");
        for r in c.list_activity().await?.iter().filter(|r| r.operation == "ssd_refresh") {
            println!("ACTIVITY {} {} {:?}", r.status, r.error, r.ssd_refresh);
        }
        assert!(Path::new(&last.image_path).exists());
        println!("LAB-OK");
        Ok(())
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[tokio::main]
async fn main() {
    let done = match std::env::args().nth(1) {
        Some(op) => lab::ask(&op).await,
        None => lab::run().await,
    };
    if let Err(e) = done {
        println!("LAB-FAILED {e}");
        std::process::exit(1);
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {}
