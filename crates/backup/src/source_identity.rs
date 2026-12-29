//! Who a source volume really is, and where a destination folder really sits.
//!
//! Both questions used to be answered by comparing NAMES (audit AUD-10):
//!
//! * "is the destination on a volume being copied?" compared drive LETTERS, so
//!   a source given as `\\?\Volume{…}`, as `part:<disk>:<offset>:<len>` or
//!   through a mount point matched nothing at all — and the image could be
//!   written onto the volume being imaged, which grows the source while it is
//!   being read;
//! * "which chain does this volume's images belong to?" went through the image
//!   FILE NAME, whose token is the drive letter or, for an encrypted `part:`
//!   source with no letter, its cleaned-up label. Two volumes labelled the same
//!   are then one volume as far as chain planning is concerned, and an
//!   increment can be written over a parent that is a copy of a different disk.
//!
//! What a volume is called is for showing to people. What it IS, for these two
//! decisions, is the range of sectors it occupies — and, for the chain, an
//! identity that survives being renamed and relettered.
//!
//! Every answer here can also be "I could not work it out", and that is a third
//! answer, not a quiet yes. A destination that cannot be located is not a
//! destination that is known to be safe.

use own_backup_common::{tr, Result};

/// A drive named directly, including Win32 device aliases. A path inside a
/// drive is a different question: a mounted volume there may belong to another
/// disk, so it must not be mistaken for the containing drive's letter.
pub fn direct_drive_letter(path: &str) -> Option<char> {
    let path = path
        .strip_prefix(r"\\.\")
        .or_else(|| path.strip_prefix(r"\\?\"))
        .unwrap_or(path);
    let bytes = path.as_bytes();
    if (bytes.len() == 2 || (bytes.len() == 3 && matches!(bytes[2], b'\\' | b'/')))
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
    {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

/// What an image of a whole Windows disk records as its source: the GUID of
/// the disk's partition table. It goes with the disk, where the number Windows
/// gives it (`disk4`, recorded before) moves when another disk is plugged in:
/// both jobs of the owner started anew then, and their old copies stayed
/// (2026-12-27). `None`: no GUID, or not a real one.
pub fn gpt_disk_id(guid: &str) -> Option<String> {
    let guid = uuid::Uuid::parse_str(guid.trim())
        .ok()
        .filter(|g| !g.is_nil())?;
    Some(format!("{GPT_DISK}{}", guid.to_string().to_uppercase()))
}

const GPT_DISK: &str = "gpt:";

/// Whether `id` is one of [`gpt_disk_id`].
pub fn is_gpt_disk_id(id: &str) -> bool {
    id.starts_with(GPT_DISK)
}

/// Whether `id` only says the number of a disk, as images did before
/// [`gpt_disk_id`]: `disk4`.
pub fn is_disk_number(id: &str) -> bool {
    id.strip_prefix("disk")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// [`gpt_disk_id`] of the disk that is `PhysicalDrive<number>` now.
#[cfg(target_os = "windows")]
pub fn windows_disk_id(number: u32) -> Option<String> {
    gpt_disk_id(&crate::gpt_reader::read_disk_layout(number).ok()?.disk_guid)
}

/// Where something lives: a disk and a byte range on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub disk: u32,
    pub offset: u64,
    pub length: u64,
    /// Set when the range was reached through a file-backed device (a Linux
    /// loop device): that device and the range of it. `disk`/`offset`/
    /// `length` are then the whole filesystem holding the backing file —
    /// where the bytes may be, not where they are.
    pub through: Option<Through>,
}

/// A byte range of a file-backed device, by its device number (as
/// `linux::disk_key` on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Through {
    pub device: u32,
    pub offset: u64,
    pub length: u64,
}

fn ranges_overlap(a: u64, a_len: u64, b: u64, b_len: u64) -> bool {
    a < b.saturating_add(b_len) && b < a.saturating_add(a_len)
}

impl Extent {
    /// Do these two ranges share a byte?
    ///
    /// Two ranges reached through the same file-backed device are compared
    /// on that device: distinct offsets of one file are distinct bytes,
    /// however the filesystem holding it lays them out. Two logical volumes
    /// of a physical volume that is a loop device are two places, not "the
    /// whole filesystem the image file is on" twice.
    pub fn overlaps(&self, other: &Extent) -> bool {
        if let (Some(a), Some(b)) = (self.through, other.through) {
            if a.device == b.device {
                return ranges_overlap(a.offset, a.length, b.offset, b.length);
            }
        }
        self.disk == other.disk
            && ranges_overlap(self.offset, self.length, other.offset, other.length)
    }
}

/// Whether the destination folder sits on something the job is copying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestPlacement {
    /// Nowhere near any source.
    Clear,
    /// It is on one of them, named.
    OnSource(String),
    /// It could not be located — a network share, or a path whose volume could
    /// not be resolved. The reason, in words.
    CannotTell(String),
}

/// Parse `part:<disk>:<offset>:<len>`, the form used for a partition with no
/// mounted volume (an encrypted container, a Linux partition).
pub fn parse_part_spec(device: &str) -> Option<Extent> {
    let rest = device.trim().strip_prefix("part:")?;
    let mut it = rest.split(':');
    let disk = it.next()?.parse::<u32>().ok()?;
    let offset = it.next()?.parse::<u64>().ok()?;
    let length = it.next()?.parse::<u64>().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some(Extent {
        disk,
        offset,
        length,
        through: None,
    })
}

/// The volume root VSS wants for a source device, or `None` when the device is
/// not a volume at all.
///
/// `AddToSnapshotSet` takes a volume NAME with a trailing backslash — a drive
/// letter root like `C:\`, or the canonical GUID form
/// `\\?\Volume{…}\`. Both are equally valid to it.
///
/// This used to accept only `\\.\X:` (found 2026-09-20). Every source without a
/// drive letter therefore got no shadow copy at all — an ESP, a recovery
/// partition, any letterless data volume — and the log said "not a lettered
/// volume; skipping VSS" as though that were a policy rather than the parser
/// giving up. The cost was double: a crash-consistent copy of a live volume,
/// AND the loss of the fast `$MFT` exclusion path, which refuses to read raw
/// metadata of a source nobody froze.
pub fn volume_root_for_snapshot(device_path: &str) -> Option<String> {
    let rest = device_path
        .strip_prefix(r"\\.\")
        .or_else(|| device_path.strip_prefix(r"\\?\"))?;
    let trimmed = rest.trim_end_matches('\\');
    let bytes = trimmed.as_bytes();
    // A drive letter: `\\.\C:` → `C:\`
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some(format!("{trimmed}\\"));
    }
    // A volume GUID path, in either namespace. VSS is given the `\\?\` form,
    // which is the one Windows documents for a volume name.
    if trimmed.len() > "Volume{".len()
        && trimmed[.."Volume{".len()].eq_ignore_ascii_case("Volume{")
        && trimmed.ends_with('}')
    {
        return Some(format!(r"\\?\{trimmed}\"));
    }
    // A physical drive, a partition range, anything else: not a volume.
    None
}

/// Is this a path on another machine? Those have no local extent, and that is
/// an answer rather than a failure to find one.
pub fn is_network_path(path: &str) -> bool {
    let p = path.trim();
    // `\\?\` and `\\.\` are local device namespaces, not UNC shares.
    (p.starts_with(r"\\") && !p.starts_with(r"\\?\") && !p.starts_with(r"\\.\"))
        || p.starts_with("//")
}

/// The file-name token of a Linux source device, or `None` when `device` is
/// not one. `own_backup_core::source_token` answers for every other form, and
/// the window mirrors both (`lib/sourceToken.ts`).
///
/// * `/dev/disk/by-partuuid/<PARTUUID>` → `U` + its first 8 hex digits, or
///   all 10 for the MBR form `<disk signature>-<partition number>`: the first
///   8 of those are the same for every partition of the disk;
/// * `/dev/disk/by-uuid/<filesystem UUID>` → `F` + its first 8 hex digits;
/// * any other absolute path (`/dev/mapper/<name>`, `/dev/sdb2`) → `H` + the
///   top 8 hex digits of an xxh64 of the whole path: the same path always
///   gives the same token, another path almost never does.
///
/// Before this every Linux device was "no drive letter", that is "X": one
/// saved password, one file name and one chain for all of them. A path that
/// starts with `//` is a share in Windows' sense and keeps the answer it had.
pub fn unix_device_token(device: &str) -> Option<String> {
    let d = device.trim();
    if !d.starts_with('/') || d.starts_with("//") {
        return None;
    }
    let hex = |id: &str| -> String {
        id.chars()
            .filter(char::is_ascii_hexdigit)
            .collect::<String>()
            .to_ascii_uppercase()
    };
    if let Some(id) = d.strip_prefix("/dev/disk/by-partuuid/") {
        let digits = hex(id);
        let take = if is_mbr_partuuid(id) { 10 } else { 8 };
        if digits.len() >= take {
            return Some(format!("U{}", &digits[..take]));
        }
    }
    if let Some(id) = d.strip_prefix("/dev/disk/by-uuid/") {
        let digits = hex(id);
        if digits.len() >= 8 {
            return Some(format!("F{}", &digits[..8]));
        }
    }
    let hash = xxhash_rust::xxh64::xxh64(d.as_bytes(), 0);
    Some(format!("H{:08X}", hash >> 32))
}

/// `4955b993-01`: an MBR disk's signature and the partition's number, which is
/// what Linux reports as the PARTUUID of a partition with no GPT behind it.
fn is_mbr_partuuid(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 11
        && b[8] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_hexdigit())
}

/// Where a destination folder is, as far as [`where_the_destination_sits`]
/// is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestLocation {
    /// On another machine — a share, a network filesystem. No local source
    /// can be under it.
    Network,
    /// These ranges of local disks.
    Local(Vec<Extent>),
    /// It could not be worked out. The reason, in words.
    Unknown(String),
}

/// Locate the destination folder.
///
/// On Windows: a UNC share is another machine, everything else is the volume
/// the nearest existing ancestor sits on. On Linux the filesystem the folder
/// is mounted from decides, network or not, and its device is followed down
/// to the disks under it (see [`linux`]).
pub fn locate_destination(dest_folder: &str) -> DestLocation {
    #[cfg(target_os = "linux")]
    {
        linux::Host::real().locate_destination(dest_folder)
    }
    #[cfg(not(target_os = "linux"))]
    {
        if is_network_path(dest_folder) {
            return DestLocation::Network;
        }
        // Without a drive Windows would answer for the current one, and an
        // empty path for its root.
        let placed = matches!(
            std::path::Path::new(dest_folder).components().next(),
            Some(std::path::Component::Prefix(_))
        );
        match extents_of_destination(dest_folder).filter(|_| placed) {
            Some(e) => DestLocation::Local(e),
            None => DestLocation::Unknown(
                tr!("source_identity.dest_volume_unknown", folder = dest_folder).into_owned(),
            ),
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use crate::volume_win::{volume_extents, volume_root_for_path};

    /// The sectors a source device occupies.
    ///
    /// Three shapes reach this: a drive letter or path (`C:`, `D:\Mount\Data`),
    /// a volume GUID path (`\\?\Volume{…}`), and `part:<disk>:<offset>:<len>`
    /// for a partition Windows has not mounted. The first two go through the
    /// volume manager, which is what makes a mount point resolve to the volume
    /// it leads to rather than to the one it sits in.
    pub fn extents_of_source(device: &str) -> Option<Vec<Extent>> {
        if let Some(e) = parse_part_spec(device) {
            return Some(vec![e]);
        }
        let root = volume_root_for_path(device)
            .or_else(|| volume_root_for_path(&format!("{}\\", device.trim_end_matches('\\'))))?;
        let out: Vec<Extent> = volume_extents(&root)
            .into_iter()
            .map(|e| Extent {
                disk: e.disk_number,
                offset: e.offset,
                length: e.length,
                through: None,
            })
            .collect();
        (!out.is_empty()).then_some(out)
    }

    /// The sectors the destination folder's volume occupies. A folder that does
    /// not exist yet is answered for by the nearest ancestor that does — which
    /// is the volume it would be created on.
    pub fn extents_of_destination(folder: &str) -> Option<Vec<Extent>> {
        let mut at = std::path::PathBuf::from(folder);
        loop {
            if let Some(e) = extents_of_source(&at.to_string_lossy()) {
                return Some(e);
            }
            if !at.pop() {
                return None;
            }
            if at.as_os_str().is_empty() {
                return None;
            }
        }
    }

    /// An identity for this source that survives a rename and a new drive
    /// letter — see [`crate::sidecar::SidecarInfo::source_id`].
    pub fn stable_source_id(device: &str) -> Option<String> {
        // A partition with no mounted volume: the disk's own GUID and the
        // offset within it. The disk NUMBER is deliberately not in it — that
        // is the part which moves when a drive is replugged.
        if let Some(e) = parse_part_spec(device) {
            let disk_guid = crate::gpt_reader::read_disk_layout(e.disk).ok()?.disk_guid;
            if disk_guid.is_empty() {
                return None;
            }
            return Some(format!("disk:{}:{}", disk_guid.to_uppercase(), e.offset));
        }
        // A mounted volume: its GUID path, which is what Windows itself uses
        // to name a volume independently of where it is mounted.
        let root = volume_root_for_path(device)
            .or_else(|| volume_root_for_path(&format!("{}\\", device.trim_end_matches('\\'))))?;
        let root = root.trim_end_matches('\\').to_string();
        (!root.is_empty()).then_some(root.to_uppercase())
    }
}

#[cfg(target_os = "windows")]
pub use win::{extents_of_destination, extents_of_source, stable_source_id};

/// The sectors a Linux source device occupies, followed through symlinks
/// (`/dev/disk/by-partuuid/…`, `/dev/mapper/…`) and stacked devices (LUKS,
/// LVM) down to the disks — see [`linux::Host::extents_of_source`].
#[cfg(target_os = "linux")]
pub fn extents_of_source(device: &str) -> Option<Vec<Extent>> {
    linux::Host::real().extents_of_source(device)
}

/// The sectors the filesystem holding the destination folder occupies; `None`
/// for a network filesystem as much as for one that cannot be resolved —
/// [`locate_destination`] tells those apart.
#[cfg(target_os = "linux")]
pub fn extents_of_destination(folder: &str) -> Option<Vec<Extent>> {
    match linux::Host::real().locate_destination(folder) {
        DestLocation::Local(e) => Some(e),
        DestLocation::Network | DestLocation::Unknown(_) => None,
    }
}

/// The disk (as [`linux::disk_key`]) and byte offset of the partition slot
/// `device` is — see [`linux::Host::partition_slot`].
#[cfg(target_os = "linux")]
pub fn partition_slot(device: &str) -> Option<(u32, u64)> {
    linux::Host::real().partition_slot(device)
}

/// An identity for this source that survives a reboot and a renamed device
/// node — see [`linux::Host::stable_source_id`].
#[cfg(target_os = "linux")]
pub fn stable_source_id(device: &str) -> Option<String> {
    linux::Host::real().stable_source_id(device)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn extents_of_source(device: &str) -> Option<Vec<Extent>> {
    parse_part_spec(device).map(|e| vec![e])
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn extents_of_destination(_folder: &str) -> Option<Vec<Extent>> {
    None
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn stable_source_id(_device: &str) -> Option<String> {
    None
}

/// Does the destination folder sit on any of these sources?
///
/// The comparison is between the actual ranges, so a DIFFERENT partition of
/// the same disk is fine — writing there does not grow what is being read, and
/// refusing it would be refusing a thing that works (audit AUD-10, point 4).
pub fn where_the_destination_sits(sources: &[String], dest_folder: &str) -> DestPlacement {
    #[cfg(target_os = "linux")]
    {
        // One look at the mount table for the whole question.
        let host = linux::Host::real();
        placement(sources, host.locate_destination(dest_folder), |s| {
            host.extents_of_source(s)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        placement(sources, locate_destination(dest_folder), extents_of_source)
    }
}

/// [`where_the_destination_sits`] with the two lookups handed in, so the
/// decision itself can be tested against a made-up machine.
fn placement(
    sources: &[String],
    dest: DestLocation,
    extents_of_source: impl Fn(&str) -> Option<Vec<Extent>>,
) -> DestPlacement {
    let dest = match dest {
        DestLocation::Network => return DestPlacement::Clear, // another machine's disk entirely
        DestLocation::Unknown(why) => return DestPlacement::CannotTell(why),
        DestLocation::Local(extents) => extents,
    };
    let mut unresolved: Vec<&str> = Vec::new();
    for source in sources {
        let Some(src) = extents_of_source(source) else {
            unresolved.push(source.as_str());
            continue;
        };
        if src.iter().any(|s| dest.iter().any(|d| s.overlaps(d))) {
            return DestPlacement::OnSource(source.clone());
        }
    }
    if !unresolved.is_empty() {
        return DestPlacement::CannotTell(
            tr!(
                "source_identity.sources_unknown",
                sources = unresolved.join(", ")
            )
            .into_owned(),
        );
    }
    DestPlacement::Clear
}

/// The same question, answered as a `Result` for callers that want to refuse.
pub fn refuse_destination_on_a_source(sources: &[String], dest_folder: &str) -> Result<()> {
    match where_the_destination_sits(sources, dest_folder) {
        DestPlacement::Clear => Ok(()),
        DestPlacement::OnSource(s) => Err(own_backup_common::OwnBackupError::Config(
            tr!(
                "source_identity.dest_on_source",
                folder = dest_folder,
                source = s
            )
            .into_owned(),
        )),
        DestPlacement::CannotTell(why) => Err(own_backup_common::OwnBackupError::Config(
            tr!("source_identity.cannot_verify_dest", reason = why).into_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_disk_is_known_by_its_guid_and_not_by_its_number() {
        let id = gpt_disk_id("cefe2db3-0cfe-4f78-d1c8-5a9915267a71").unwrap();
        assert_eq!(id, "gpt:CEFE2DB3-0CFE-4F78-D1C8-5A9915267A71");
        assert!(is_gpt_disk_id(&id) && !is_disk_number(&id));
        for not_one in ["", "disk-4", "00000000-0000-0000-0000-000000000000"] {
            assert_eq!(gpt_disk_id(not_one), None, "{not_one}");
        }
        assert!(is_disk_number("disk4") && is_disk_number("disk12"));
        for other in [
            "disk",
            "disk-4",
            "diskHC3711ED2",
            "disk:GUID:1048576",
            "/dev/sda",
        ] {
            assert!(!is_disk_number(other), "{other}");
        }
    }

    #[test]
    fn a_partition_spec_is_a_range_on_a_disk() {
        assert_eq!(
            parse_part_spec("part:4:1048576:1000"),
            Some(Extent {
                disk: 4,
                offset: 1048576,
                length: 1000,
                through: None,
            })
        );
        assert_eq!(parse_part_spec("C:"), None);
        assert_eq!(
            parse_part_spec("part:4:1048576"),
            None,
            "a range needs three numbers"
        );
        assert_eq!(
            parse_part_spec("part:4:1048576:1000:5"),
            None,
            "and no more than three"
        );
        assert_eq!(parse_part_spec("part:x:1:2"), None);
    }

    /// The whole point of comparing ranges rather than names: a different
    /// partition of the same disk is a perfectly good destination.
    #[test]
    fn two_partitions_of_one_disk_do_not_overlap() {
        let a = Extent {
            disk: 0,
            offset: 1024 * 1024,
            length: 100 * 1024 * 1024,
            through: None,
        };
        let b = Extent {
            disk: 0,
            offset: 200 * 1024 * 1024,
            length: 100 * 1024 * 1024,
            through: None,
        };
        assert!(!a.overlaps(&b));
        assert!(!b.overlaps(&a));
    }

    /// Ranges reached through one file-backed device are compared on it;
    /// through different ones, or one of them not, on the disks underneath.
    #[test]
    fn ranges_through_one_loop_device_are_compared_on_it() {
        let fs = |through| Extent {
            disk: 7,
            offset: 0,
            length: 1 << 30,
            through,
        };
        let on = |device, offset, length| {
            Some(Through {
                device,
                offset,
                length,
            })
        };
        let a = fs(on(6, 0, 4096));
        let b = fs(on(6, 4096, 4096));
        assert!(!a.overlaps(&b), "two places of one loop device");
        assert!(a.overlaps(&fs(on(6, 2048, 4096))));
        assert!(a.overlaps(&fs(on(9, 4096, 4096))), "another loop device");
        assert!(a.overlaps(&fs(None)), "the filesystem holding the file");
        assert!(!a.overlaps(&Extent {
            disk: 8,
            ..fs(None)
        }));
    }

    #[test]
    fn the_same_range_on_the_same_disk_overlaps() {
        let a = Extent {
            disk: 2,
            offset: 1024,
            length: 4096,
            through: None,
        };
        assert!(a.overlaps(&a));
        // Touching but not sharing a byte is not an overlap.
        let after = Extent {
            disk: 2,
            offset: 1024 + 4096,
            length: 4096,
            through: None,
        };
        assert!(!a.overlaps(&after));
        // One byte inside is.
        let inside = Extent {
            disk: 2,
            offset: 1024 + 4095,
            length: 4096,
            through: None,
        };
        assert!(a.overlaps(&inside));
    }

    #[test]
    fn the_same_range_on_a_different_disk_is_a_different_place() {
        let a = Extent {
            disk: 0,
            offset: 1024,
            length: 4096,
            through: None,
        };
        let b = Extent {
            disk: 1,
            offset: 1024,
            length: 4096,
            through: None,
        };
        assert!(!a.overlaps(&b));
    }

    /// A length that would run past the end of the address space must not wrap
    /// into "no overlap".
    #[test]
    fn a_length_that_would_wrap_is_clamped_not_wrapped() {
        let huge = Extent {
            disk: 0,
            offset: u64::MAX - 10,
            length: u64::MAX,
            through: None,
        };
        let low = Extent {
            disk: 0,
            offset: 0,
            length: 4096,
            through: None,
        };
        // Saturating means `huge` reaches the end of the disk, not back to 0.
        assert!(!huge.overlaps(&low));
        let at_the_top = Extent {
            disk: 0,
            offset: u64::MAX - 5,
            length: 2,
            through: None,
        };
        assert!(huge.overlaps(&at_the_top));
    }

    #[test]
    fn a_share_on_another_machine_is_not_a_local_volume() {
        assert!(is_network_path(r"\\server\backups"));
        assert!(is_network_path("//server/backups"));
        assert!(!is_network_path(
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}"
        ));
        assert!(!is_network_path(r"\\.\PhysicalDrive0"));
        assert!(!is_network_path(r"D:\Backups"));
    }

    /// A network destination is answered, not left as "could not tell": it is
    /// another machine's disk, and no local source can be on it. (On Linux
    /// `\\nas\backups` is a relative file name, and a network filesystem is
    /// recognised by its type instead — `linux::tests`.)
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_network_destination_is_clear_rather_than_unknown() {
        assert_eq!(
            where_the_destination_sits(&["C:".into()], r"\\nas\backups"),
            DestPlacement::Clear
        );
    }

    /// The decision itself, the same on every system: a network destination
    /// is clear without asking about the sources, an unknown one is "cannot
    /// tell" with its reason, and a local one is compared by ranges.
    #[test]
    fn the_placement_follows_where_the_destination_is() {
        let sources = vec!["A".to_string(), "B".to_string()];
        let none = |_: &str| -> Option<Vec<Extent>> { panic!("sources need not be asked") };
        assert_eq!(
            placement(&sources, DestLocation::Network, none),
            DestPlacement::Clear
        );
        assert_eq!(
            placement(&sources, DestLocation::Unknown("why".into()), none),
            DestPlacement::CannotTell("why".into())
        );
        let at = |disk, offset| Extent {
            disk,
            offset,
            length: 100,
            through: None,
        };
        let src = |s: &str| match s {
            "A" => Some(vec![at(1, 0)]),
            "B" => Some(vec![at(2, 0), at(3, 500)]),
            _ => None,
        };
        assert_eq!(
            placement(&sources, DestLocation::Local(vec![at(3, 550)]), src),
            DestPlacement::OnSource("B".into())
        );
        assert_eq!(
            placement(&sources, DestLocation::Local(vec![at(1, 100)]), src),
            DestPlacement::Clear
        );
        let with_unknown = vec!["A".to_string(), "?".to_string()];
        assert!(matches!(
            placement(&with_unknown, DestLocation::Local(vec![at(1, 100)]), src),
            DestPlacement::CannotTell(_)
        ));
        // A source on the destination wins over one that cannot be located.
        assert_eq!(
            placement(&with_unknown, DestLocation::Local(vec![at(1, 50)]), src),
            DestPlacement::OnSource("A".into())
        );
    }

    #[test]
    fn a_linux_device_gets_a_token_of_its_own() {
        // GPT PARTUUID: its first 8 hex digits.
        assert_eq!(
            unix_device_token("/dev/disk/by-partuuid/2d272048-0d61-4a8c-a715-08d35535ed93")
                .as_deref(),
            Some("U2D272048")
        );
        // MBR PARTUUID: the disk signature is shared by every partition of the
        // disk, so the partition number stays in.
        assert_eq!(
            unix_device_token("/dev/disk/by-partuuid/4955b993-01").as_deref(),
            Some("U4955B99301")
        );
        assert_eq!(
            unix_device_token("/dev/disk/by-partuuid/4955b993-02").as_deref(),
            Some("U4955B99302")
        );
        // Filesystem UUIDs come in several shapes; their hex digits are what
        // counts.
        assert_eq!(
            unix_device_token("/dev/disk/by-uuid/060B-E961").as_deref(),
            Some("F060BE961")
        );
        assert_eq!(
            unix_device_token("/dev/disk/by-uuid/60104DD5104DB2B8").as_deref(),
            Some("F60104DD5")
        );
        assert_eq!(
            unix_device_token("/dev/disk/by-uuid/a2649700-5dbb-4f7b-833d-f57c7c812ef4").as_deref(),
            Some("FA2649700")
        );
        // Anything else: a hash of the whole path. Pinned values, because the
        // window computes the same (`lib/sourceToken.ts`) and both must agree.
        let mapper = "/dev/mapper/luks-16e1f072-b3b5-4aa7-b296-67b738edf0ca";
        assert_eq!(unix_device_token(mapper).as_deref(), Some("H29CA025F"));
        assert_eq!(unix_device_token("/dev/sda2").as_deref(), Some("H1BCE3BBF"));
        assert_ne!(
            unix_device_token("/dev/sda2"),
            unix_device_token("/dev/sdb2")
        );
        // Too few hex digits to be a UUID's: hashed like any other path.
        let short = unix_device_token("/dev/disk/by-uuid/zz").unwrap();
        assert!(short.starts_with('H') && short.len() == 9, "{short}");
        // Every token is filename-safe and has no underscore (the image name
        // parser splits on it).
        for t in [mapper, "/dev/sda2", "/dev/disk/by-uuid/060B-E961"] {
            let t = unix_device_token(t).unwrap();
            assert!(t.chars().all(|c| c.is_ascii_alphanumeric()), "{t}");
        }
        // Not Linux paths: someone else's question.
        for d in [
            "C:",
            r"\\?\Volume{1a2b}",
            "part:1:2:3",
            "//server/share",
            "",
        ] {
            assert_eq!(unix_device_token(d), None, "{d}");
        }
    }

    /// And a local one that cannot be located says so, instead of passing.
    /// Not knowing where the copy will land is not the same as knowing it is
    /// somewhere safe (audit AUD-10, point 2).
    #[test]
    fn a_destination_that_cannot_be_located_is_not_called_safe() {
        let answer = where_the_destination_sits(&["C:".into()], "Z:\\nowhere-at-all");
        assert!(
            matches!(answer, DestPlacement::CannotTell(_)),
            "expected an explicit 'cannot tell', got {answer:?}"
        );
        assert!(refuse_destination_on_a_source(&["C:".into()], "Z:\\nowhere-at-all").is_err());
    }

    // --- Какой том отдать VSS (найдено живым прогоном 2026-09-20) ----------
    //
    // Разбирался только `\.\X:`, поэтому любой источник без буквы оставался
    // без снимка, а журнал писал «не том с буквой — VSS пропускаем», будто это
    // правило, а не разборщик, который сдался. Платилось дважды: копия живого
    // тома выходила crash-consistent, и терялся быстрый путь исключений —
    // читать сырой `$MFT` у незамороженного источника нельзя.

    #[test]
    fn a_lettered_volume_becomes_its_root() {
        assert_eq!(volume_root_for_snapshot(r"\\.\C:"), Some(r"C:\".into()));
        assert_eq!(volume_root_for_snapshot(r"\\.\e:"), Some(r"e:\".into()));
    }

    /// Случай, которого не хватало: ESP и раздел восстановления буквы не имеют,
    /// а VSS про них знает ровно столько же, сколько про C:.
    #[test]
    fn a_volume_with_no_letter_is_a_volume_too() {
        let guid = "Volume{fb002532-838c-4818-8f14-7824d64763b7}";
        let want = Some(format!(r"\\?\{guid}\"));
        // В каком бы пространстве имён он ни пришёл и с хвостовой чертой или без.
        assert_eq!(volume_root_for_snapshot(&format!(r"\\?\{guid}")), want);
        assert_eq!(volume_root_for_snapshot(&format!(r"\\?\{guid}\")), want);
        assert_eq!(volume_root_for_snapshot(&format!(r"\\.\{guid}")), want);
    }

    /// Не том — значит нечего и снимать: физический диск, диапазон разделов,
    /// путь в никуда.
    #[test]
    fn what_is_not_a_volume_gets_no_snapshot() {
        assert_eq!(volume_root_for_snapshot(r"\\.\PhysicalDrive0"), None);
        assert_eq!(volume_root_for_snapshot("part:4:1048576:1000"), None);
        assert_eq!(
            volume_root_for_snapshot("C:"),
            None,
            "путь должен быть уже нормализован"
        );
        assert_eq!(
            volume_root_for_snapshot(r"\\.\Volume"),
            None,
            "без скобок это не GUID"
        );
        assert_eq!(volume_root_for_snapshot(r"\\?\Volume{"), None);
        assert_eq!(volume_root_for_snapshot(""), None);
    }
}

#[cfg(test)]
mod restore_letter_tests {
    use super::direct_drive_letter;
    #[test]
    fn restore_remembers_direct_letters_for_both_user_and_device_paths() {
        for path in ["t:", "T:\\", r"\\.\T:", r"\\?\t:", r"\\.\T:\", "T:/"] {
            assert_eq!(direct_drive_letter(path), Some('T'), "{path}");
        }
        for path in [
            "",
            "C:\\mounted\\volume",
            r"\\?\Volume{abc}\",
            r"part:1:4096:1024",
            r"\\.\PhysicalDrive1",
            r"\\server\share",
        ] {
            assert_eq!(direct_drive_letter(path), None, "{path}");
        }
    }
}
