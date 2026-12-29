//! Which physical disks a job touches: a copy may run beside a check or a
//! refresh of an SSD it has nothing to do with (`crate::busy`).
//!
//! `None` everywhere here is "could not be told", and such a job waits: only
//! a job known to stay off the disk goes on beside the work on it.

use own_backup_backup::source_identity::{
    extents_of_source, locate_destination, DestLocation, Extent,
};

use crate::Job;

/// The disks `job` reads, writes its copies to, and cleans before the copy.
/// Asks the system: call it off the runtime's threads.
pub fn disks_of(job: &Job) -> Option<Vec<u32>> {
    // A saved `part:<disk>:…` names a disk by a number that may have moved.
    #[cfg(target_os = "windows")]
    let live = {
        use crate::source_refresh::{reconcile_with_live_disks, Refreshed};
        match tokio::runtime::Handle::current().block_on(reconcile_with_live_disks(job)) {
            Refreshed::Unchanged => None,
            Refreshed::Updated(r) => Some(r.job),
            Refreshed::Missing(_) => return None,
        }
    };
    #[cfg(target_os = "windows")]
    let job = live.as_ref().unwrap_or(job);

    let mut sources = job.source_list();
    if job.advanced.cleanup_before {
        sources.push(system_volume());
    }
    disks(
        &sources,
        locate_destination(&job.dest_folder),
        extents_of_source,
    )
}

/// The disks the folder of a job's copies is on; none for a network share.
pub fn disks_of_folder(folder: &str) -> Option<Vec<u32>> {
    disks(&[], locate_destination(folder), extents_of_source)
}

/// The disks the volume `X:` is on; on Linux, the volume mounted at `volume`.
pub fn disks_of_volume(volume: &str) -> Option<Vec<u32>> {
    if !cfg!(windows) {
        return disks_of_folder(volume);
    }
    disks(
        &[format!("{}\\", volume.trim_end_matches('\\'))],
        DestLocation::Network,
        extents_of_source,
    )
}

/// What a cleanup before the copy works on.
fn system_volume() -> String {
    if cfg!(windows) {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        format!("{drive}\\")
    } else {
        "/".into()
    }
}

fn disks(
    sources: &[String],
    destination: DestLocation,
    extents_of: impl Fn(&str) -> Option<Vec<Extent>>,
) -> Option<Vec<u32>> {
    let mut all = match destination {
        DestLocation::Network => Vec::new(),
        DestLocation::Local(e) if !e.is_empty() => e,
        DestLocation::Local(_) | DestLocation::Unknown(_) => return None,
    };
    for source in sources {
        all.extend(extents_of(source).filter(|e| !e.is_empty())?);
    }
    let mut out: Vec<u32> = all.iter().map(|e| e.disk).collect();
    out.sort_unstable();
    out.dedup();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(disk: u32) -> Vec<Extent> {
        vec![Extent {
            disk,
            offset: 0,
            length: 1,
            through: None,
        }]
    }

    #[test]
    fn a_folder_that_names_no_place_is_on_no_known_disk() {
        for folder in ["", "copies", r"\copies"] {
            assert_eq!(disks_of_folder(folder), None, "{folder:?}");
        }
        #[cfg(windows)]
        {
            let drive = std::env::var("SystemDrive").unwrap();
            assert_eq!(disks_of_folder(&drive), disks_of_folder(&format!(r"{drive}\not\yet")));
        }
    }

    #[test]
    fn a_job_touches_its_sources_and_its_destination_and_doubt_is_not_an_answer() {
        let at = |s: &str| match s {
            "C:" => Some(on(1)),
            "D:" => Some(on(2)),
            "spanned" => Some([on(2), on(5)].concat()),
            "empty" => Some(vec![]),
            _ => None,
        };
        let of = |sources: &[&str], dest| {
            let sources: Vec<String> = sources.iter().map(|s| s.to_string()).collect();
            disks(&sources, dest, at)
        };
        assert_eq!(
            of(&["D:", "C:"], DestLocation::Local(on(3))),
            Some(vec![1, 2, 3])
        );
        assert_eq!(
            of(&["spanned"], DestLocation::Local(on(2))),
            Some(vec![2, 5])
        );
        assert_eq!(of(&["C:"], DestLocation::Network), Some(vec![1]));
        assert_eq!(of(&["C:", "gone"], DestLocation::Network), None);
        assert_eq!(of(&["empty"], DestLocation::Network), None);
        assert_eq!(of(&["C:"], DestLocation::Unknown("?".into())), None);
        assert_eq!(of(&["C:"], DestLocation::Local(vec![])), None);
    }
}
