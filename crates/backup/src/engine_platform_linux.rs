//! The Linux answers to the shared engine's questions
//! ([`crate::engine_core::platform`]).
//!
//! Linux has no VSS and no filesystem driver the engine could ask about a
//! volume. A source is read through the snapshot its caller prepared
//! (`own_backup_snapshot::linux`) — never a device nobody vouched for; an idle
//! device is claimed exclusively for the length of the copy, so that it stays
//! idle; the NTFS used map comes from the engine's own `$Bitmap` reader; VHDX
//! images are made in userspace with the geometry Windows gives them; and the
//! names of excluded NTFS files are deleted inside the finished image by
//! ntfs-3g over our own NBD device (`ntfs_names_linux`).

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};

use own_backup_common::gpt::DiskLayout;
use own_backup_common::{tr, OwnBackupError, Result};
use own_backup_snapshot::Snapshot;

use crate::block_reader::{BlockReader, RawVolumeBlockReader};
use crate::efivars::BootBackup;
use crate::engine_core::platform::{
    userspace_vhdx, DiskIdentity, DiskPlatform, DiskRef, DiskWindow, EnginePlatform, FinishedImage,
    NativeUsedMap, OpenedContainer, PhysicalVolume, PvVolume, SourceSession, VolumeSpan,
};
use crate::exclusions::{ByteRanges, ExcludedPath, ExclusionScan};
use crate::linux_device::LinuxRawDevice;
use crate::ntfs_map::NtfsUsedMap;
use crate::ntfs_names_linux::{NamedVolume, NbdExposer, VolumeExposer, VolumeLen};
use crate::removal_types::InsideRemoval;
use crate::sidecar::BlockChecksum;
use crate::used_sectors::UsedSectorMap;
use crate::vhdx_format::VhdxWriter;

/// The platform the Linux engine runs on: the snapshots its caller took, by
/// the source device each was taken of.
pub(crate) struct LinuxPlatform {
    snapshots: HashMap<String, Snapshot>,
    /// How a volume of a finished image is handed to ntfs-3g for its names
    /// to be deleted: our NBD device, or in tests a file standing in for it.
    exposer: Box<dyn VolumeExposer>,
    /// Where those volumes are mounted meanwhile.
    mount_base: PathBuf,
}

impl LinuxPlatform {
    /// Each source is read through its snapshot as the caller took it
    /// (`LinuxSnapshotProvider::create_snapshot`); a source without one is
    /// refused. The caller keeps the snapshots: it checks they are still whole
    /// before an image is published and releases them afterwards
    /// (`engine_linux::backup_volume`).
    pub(crate) fn new(snapshots: impl IntoIterator<Item = Snapshot>) -> Self {
        Self {
            snapshots: snapshots
                .into_iter()
                .map(|s| (s.source_device.clone(), s))
                .collect(),
            exposer: Box::new(NbdExposer),
            mount_base: PathBuf::from(crate::ntfs_names_linux::MOUNT_BASE),
        }
    }

    /// The same, with the volumes whose names are deleted handed to ntfs-3g
    /// by `exposer` and mounted under `mount_base` — how a test without the
    /// kernel NBD module runs the pass.
    #[cfg(test)]
    pub(crate) fn with_name_removal(
        mut self,
        exposer: Box<dyn VolumeExposer>,
        mount_base: PathBuf,
    ) -> Self {
        self.exposer = exposer;
        self.mount_base = mount_base;
        self
    }

    fn session(&self, source: &str) -> Result<LinuxSession> {
        let snapshot = self.snapshots.get(source).ok_or_else(|| {
            OwnBackupError::Config(format!(
                "{source}: no snapshot was prepared for this source, and it is not read without one"
            ))
        })?;
        // A key directory that cannot be left out by name (decision 6/E4):
        // refused before the source is held.
        let key_store = match crate::seal::local::key_store_rule(source) {
            crate::seal::local::KeyStoreRule::Nothing => false,
            crate::seal::local::KeyStoreRule::ExcludeByName => true,
            crate::seal::local::KeyStoreRule::Refuse(why) => {
                return Err(crate::engine_core::volume_exclusions::key_store_refusal(
                    source, &why,
                ))
            }
        };
        let read_path = snapshot.snapshot_device_path.clone();
        let mode = snapshot.metadata.get("mode").map(String::as_str);
        // A physical volume in use: its logical volumes, each with its own
        // answer to the key store rule.
        let pv = match own_backup_snapshot::linux::pv_layout(snapshot)? {
            Some(layout) => Some(physical_volume_of(&layout)?),
            None => None,
        };
        // An idle device holds still only while nobody else can take it:
        // claimed exclusively, it cannot be mounted (or claimed by mkfs,
        // device-mapper, md) until the session lets go (decision R5). Readers
        // without the claim — ours included — still read it.
        let hold = match mode {
            Some("idle") => Some(hold_exclusively(&read_path)?),
            _ => None,
        };
        // A partition whose opened LUKS container is read through its
        // mapping: the header is on the partition.
        let container = own_backup_snapshot::linux::opened_container(snapshot).map(
            |(partition, mapping, data_offset)| OpenedContainer {
                partition,
                data_offset,
                mapping,
            },
        );
        Ok(LinuxSession {
            key_store,
            container,
            read_path,
            snapshot: matches!(mode, Some("lvm" | "dm" | "pv")),
            frozen: own_backup_snapshot::linux::is_frozen(snapshot),
            quiesced: own_backup_snapshot::linux::taken_frozen(snapshot),
            _hold: hold,
            pv,
        })
    }
}

/// The engine's view of a physical volume's snapshot: each logical volume
/// read from its snapshot, which holds still and was taken frozen, and
/// whether the service's key directory is on it — asked of the volume
/// itself, whose extents now run through the snapshot's layer.
fn physical_volume_of(layout: &own_backup_common::lvm_pv::PvSnapshot) -> Result<PhysicalVolume> {
    let mut volumes = Vec::with_capacity(layout.volumes.len());
    for v in &layout.volumes {
        let name = own_backup_snapshot::pv::lv_display(&v.name);
        let key_store = match crate::seal::local::key_store_rule(&v.origin) {
            crate::seal::local::KeyStoreRule::Nothing => false,
            crate::seal::local::KeyStoreRule::ExcludeByName => true,
            crate::seal::local::KeyStoreRule::Refuse(why) => {
                return Err(crate::engine_core::volume_exclusions::key_store_refusal(
                    &format!("{} ({name})", layout.device),
                    &why,
                ))
            }
        };
        volumes.push(PvVolume {
            name,
            read_path: v.snapshot.clone(),
            len: v.size,
            segments: v.segments.clone(),
            frozen: true,
            quiesced: true,
            key_store,
        });
    }
    Ok(PhysicalVolume { volumes })
}

/// Claim the idle device at `path` for the length of a copy (`O_EXCL` on a
/// block device: the kernel's exclusive open, the one `mount` takes).
fn hold_exclusively(path: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL)
        .open(path)
        .map_err(|e| hold_error(path, e))
}

/// `EBUSY`: between the assessment and the copy the device was mounted or
/// claimed — it is no longer idle, and read without a snapshot it would not
/// be one point in time. Anything else is the error it is.
fn hold_error(path: &str, e: std::io::Error) -> OwnBackupError {
    if e.raw_os_error() == Some(libc::EBUSY) {
        OwnBackupError::NoSnapshotProvider(
            tr!("engine.source_became_busy", volume = path).into_owned(),
        )
    } else {
        OwnBackupError::Device(format!("{path}: {e}"))
    }
}

/// A source as its snapshot shows it.
pub(crate) struct LinuxSession {
    read_path: String,
    snapshot: bool,
    frozen: bool,
    quiesced: bool,
    /// The service's key directory lies on this source
    /// (`seal::local::key_store_on_source`).
    key_store: bool,
    /// The exclusive claim on an idle device, held until the session ends.
    _hold: Option<std::fs::File>,
    /// An LVM physical volume held through its logical volumes' snapshots.
    pv: Option<PhysicalVolume>,
    /// An opened LUKS container read through its mapping.
    container: Option<OpenedContainer>,
}

impl SourceSession for LinuxSession {
    fn read_path(&self) -> &str {
        &self.read_path
    }

    /// An LVM or device-mapper snapshot, not the device itself.
    fn snapshot_used(&self) -> bool {
        self.snapshot
    }

    /// What the session reads holds still while it is read
    /// (`own_backup_snapshot::linux::is_frozen`): a snapshot, a partition held
    /// still, a device only mounted read-only, an idle device this session
    /// claimed, a file its caller vouched for.
    fn frozen(&self) -> bool {
        self.frozen
    }

    /// Taken with the filesystem frozen: an LVM or device-mapper snapshot, a
    /// partition frozen or remounted read-only for its copy.
    fn quiesced(&self) -> bool {
        self.quiesced
    }

    /// Nothing to do here: the snapshot is the caller's to check and release.
    /// The claim on an idle device lasts until the session is dropped, after
    /// the engine's last read of the source.
    fn complete(&mut self) -> Option<Result<()>> {
        None
    }

    fn must_exclude_key_store(&self) -> bool {
        self.key_store
    }

    fn physical_volume(&self) -> Option<&PhysicalVolume> {
        self.pv.as_ref()
    }

    fn opened_container(&self) -> Option<&OpenedContainer> {
        self.container.as_ref()
    }
}

/// The NTFS used map, read from the volume's own `$Bitmap` — what Windows
/// hands out through `FSCTL_GET_VOLUME_BITMAP` is not available here.
pub(crate) struct LinuxNtfsMap {
    map: NtfsUsedMap,
    read_path: String,
    block_size: u32,
    /// Everything excluded so far: each exclusion rebuilds the map from the
    /// bitmap, and the rebuilt map must keep the earlier ones out too.
    excluded: ByteRanges,
}

impl UsedSectorMap for LinuxNtfsMap {
    fn is_block_used(&self, block_number: u64) -> bool {
        self.map.is_block_used(block_number)
    }

    fn used_block_count(&self) -> u64 {
        self.map.used_block_count()
    }
}

impl NativeUsedMap for LinuxNtfsMap {
    fn open(read_path: &str, block_size: u32) -> Result<Self> {
        let mut dev = LinuxRawDevice::open_read(read_path)?;
        Ok(Self {
            map: crate::ntfs_map::build_ntfs_used_map(&mut dev, block_size)?,
            read_path: read_path.to_string(),
            block_size,
            excluded: ByteRanges::new(),
        })
    }

    fn cluster_size(&self) -> u32 {
        self.map.cluster_size
    }

    /// The map is built again without the excluded clusters, as for NTFS
    /// inside a decrypted container: whether a block holds nothing but
    /// excluded data shows only on clusters, and a finished map has none.
    fn apply_excluded_ranges(&mut self, ranges: &ByteRanges) -> Result<()> {
        for (start, end) in ranges.iter() {
            self.excluded.add(start, end);
        }
        self.excluded.finalize();
        let mut dev = LinuxRawDevice::open_read(&self.read_path)?;
        self.map = crate::ntfs_map::build_ntfs_used_map_excl(
            &mut dev,
            self.block_size,
            Some(&self.excluded),
        )?;
        Ok(())
    }

    /// The map keeps no bitmap: nothing to free.
    fn release_bitmap(&mut self) {}
}

impl EnginePlatform for LinuxPlatform {
    type Dev = LinuxRawDevice;
    type NativeMap = LinuxNtfsMap;
    type Session = LinuxSession;
    type OsUnlock = Infallible;

    const SOURCE_OS: &'static str = "linux";
    const METADATA_NEEDS_FROZEN: bool = true;

    /// Device paths are used as given: a job keeps the stable `/dev/disk/…`
    /// name, and resolving it here would record the unstable one.
    fn normalize_source(&self, source: &str) -> String {
        source.to_string()
    }

    /// The service runs as root, which reads every device and file.
    fn prepare_privileges(&self) {}

    /// Whether to snapshot was the caller's decision, taken when it prepared
    /// the snapshot (`use_snapshot` is a Windows wish); an unprepared source is
    /// refused rather than read live.
    fn open_volume_session(&self, source: &str, _use_snapshot: bool) -> Result<LinuxSession> {
        self.session(source)
    }

    fn block_reader(&self, read_path: &str, block_size: u32) -> Result<Box<dyn BlockReader>> {
        Ok(Box::new(RawVolumeBlockReader::new(
            Box::new(LinuxRawDevice::open_read(read_path)?),
            block_size,
        )?))
    }

    /// The device itself: no filter driver sits above a locked volume here,
    /// so its ciphertext reads through its own device node.
    fn ciphertext_extents(&self, read_path: &str) -> Result<Vec<DiskWindow>> {
        let length = LinuxRawDevice::open_read(read_path)?.length();
        Ok(vec![DiskWindow {
            device: read_path.to_string(),
            offset: 0,
            length,
        }])
    }

    fn unlock_with_os(&self, read_path: &str, _passphrase: &str) -> Result<Infallible> {
        Err(OwnBackupError::NotImplemented(format!(
            "{read_path}: unlocking a volume through the system is not available on Linux"
        )))
    }

    /// No directory walk: the MFT read from a frozen snapshot is the only way
    /// to the files here, and without it the engine says the rules were not
    /// applied.
    fn walk_exclusions(
        &self,
        _read_path: &str,
        _cluster_size: u32,
        _patterns: &[String],
        _tick: &mut dyn FnMut(u64) -> Result<()>,
    ) -> Result<Option<ExclusionScan>> {
        Ok(None)
    }

    fn create_vhdx(&self, path: &Path, size: u64, sector_size: u32) -> Result<VhdxWriter> {
        userspace_vhdx(path, size, sector_size)
    }

    fn create_vhdx_child(&self, path: &Path, parent: &Path) -> Result<VhdxWriter> {
        // The has-parent bit and a parent locator with the DataWriteGuid
        // linkage, written in userspace — what CreateVirtualDisk does on
        // Windows, which opens, writes and merges such a child (CHECKS 12).
        VhdxWriter::create_differencing(path, parent)
    }

    /// Matching the rules inside the image of a volume whose files could not
    /// be listed (a locked BitLocker volume) needs a walk of the image's
    /// filesystem, which Linux does not have yet; the engine says the rules
    /// did not run.
    fn exclude_inside_image(
        &self,
        _image: &FinishedImage<'_>,
        _span: VolumeSpan,
        _patterns: &[String],
        _checksums: &mut Vec<BlockChecksum>,
        _tick: &mut dyn FnMut(u64, u64),
    ) -> Result<Option<InsideRemoval>> {
        Ok(None)
    }

    /// ntfs-3g deletes them inside the image, over a scratch the image gets
    /// only once every volume went through (`ntfs_names_linux`).
    fn remove_from_image(
        &self,
        image: &FinishedImage<'_>,
        span: VolumeSpan,
        paths: &[ExcludedPath],
        checksums: &mut Vec<BlockChecksum>,
        tick: &mut dyn FnMut(u64, u64),
    ) -> Result<Option<u64>> {
        let volume = NamedVolume {
            offset: span.data_offset,
            len: VolumeLen::Exact(span.volume_len),
            paths,
        };
        crate::ntfs_names_linux::remove_names(
            image,
            span,
            &[volume],
            checksums,
            tick,
            self.exposer.as_ref(),
            &self.mount_base,
        )
    }

    fn entries_kept_reason(&self) -> own_backup_common::lang::Localized {
        own_backup_common::tr_both!("engine.entries_kept_linux")
    }
}

impl DiskPlatform for LinuxPlatform {
    fn open_partition_session(&self, device: &str) -> Result<LinuxSession> {
        self.session(device)
    }

    fn read_disk_layout(&self, disk: &DiskRef) -> Result<DiskLayout> {
        let path = disk.device.as_deref().ok_or_else(|| {
            OwnBackupError::Config(format!(
                "disk {} has no device path — a Linux disk is named by /dev/disk/by-id",
                disk.number
            ))
        })?;
        let dev = LinuxRawDevice::open_read(path)?;
        let sector = dev.sector_size();
        let disk_size = dev.length();
        // Protective MBR, primary header and a 128-entry array, as on Windows.
        let want = (34 * sector as u64).min(disk_size) as usize;
        let mut head = vec![0u8; want];
        dev.read_at(0, &mut head)?;
        crate::gpt_reader::parse_disk_layout(&head, sector, disk_size)
    }

    /// From sysfs: the partition's one extent must be on this disk (its device
    /// number) at `offset`. `None` when the disk has no device or either side
    /// cannot be resolved.
    fn partition_in_slot(&self, device: &str, disk: &DiskRef, offset: u64) -> Option<bool> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let meta = std::fs::metadata(disk.device.as_deref()?).ok()?;
        if !meta.file_type().is_block_device() {
            return None;
        }
        let rdev = meta.rdev();
        let key = crate::source_identity::linux::disk_key(libc::major(rdev), libc::minor(rdev));
        // The slot on this disk itself: `extents_of_source` would follow a
        // loop disk to its backing file's filesystem, and no partition of a
        // loop disk would ever be in its slot.
        crate::source_identity::partition_slot(device).map(|(disk, at)| disk == key && at == offset)
    }

    /// The by-id path (decision R1): it names the same disk after a reboot,
    /// which `/dev/sdb` does not.
    fn disk_identity(&self, disk: &DiskRef) -> DiskIdentity {
        let name = disk
            .device
            .clone()
            .unwrap_or_else(|| format!("disk{}", disk.number));
        DiskIdentity {
            device_id: name.clone(),
            name: name.clone(),
            source_id: name,
        }
    }

    /// From efivarfs, in the format both systems write. A BIOS machine has
    /// none, which the caller reports and the copy simply goes without.
    fn export_boot_entries(&self) -> Result<BootBackup> {
        let machine = own_backup_common::media_mode::meaningful_machine_name().unwrap_or_default();
        crate::efivars_linux::Efivarfs::default().export(&machine)
    }

    /// Each partition's volume is sized by its own boot sector, within its
    /// partition; a whole-disk image is checksummed from its first byte.
    fn remove_from_disk_image(
        &self,
        image: &FinishedImage<'_>,
        image_size: u64,
        partitions: &[(u64, u64, Vec<ExcludedPath>)],
        checksums: &mut Vec<BlockChecksum>,
        tick: &mut dyn FnMut(u64, u64),
    ) -> Result<Option<u64>> {
        let volumes: Vec<NamedVolume<'_>> = partitions
            .iter()
            .map(|(offset, len, paths)| NamedVolume {
                offset: *offset,
                len: VolumeLen::WithinPartition(*len),
                paths,
            })
            .collect();
        let grid = VolumeSpan {
            data_offset: 0,
            volume_len: image_size,
        };
        crate::ntfs_names_linux::remove_names(
            image,
            grid,
            &volumes,
            checksums,
            tick,
            self.exposer.as_ref(),
            &self.mount_base,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use own_backup_common::gpt::GptPartitionEntry;
    use own_backup_common::types::ImageFormat;

    const MIB: u64 = 1024 * 1024;

    fn snapshot(source: &str, read: &str, mode: &str) -> Snapshot {
        Snapshot {
            provider_name: "linux".into(),
            source_device: source.into(),
            snapshot_device_path: read.into(),
            created_at: chrono::Utc::now(),
            metadata: HashMap::from([("mode".to_string(), mode.to_string())]),
        }
    }

    fn file_with(dir: &Path, name: &str, data: &[u8]) -> String {
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn vhdx_has_the_geometry_windows_gives_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.vhdx");
        let p = LinuxPlatform::new([]);
        let mut writer = p.create_vhdx(&path, 5 * MIB + 512, 4096).unwrap();
        assert_eq!(writer.length(), 6 * MIB, "rounded up to a MiB");
        writer.write_at(2 * MIB, &[0xA5; 4096]).unwrap();
        writer.finish().unwrap();
        let alloc = crate::vhdx_bat::allocated_payload_blocks(&path).unwrap();
        assert_eq!(alloc.block_size, MIB, "1 MiB blocks, as CreateVirtualDisk");
        assert_eq!(alloc.virtual_size, 6 * MIB);
        assert_eq!(alloc.blocks, vec![2]);
        let mut back = [0u8; 4096];
        crate::vhdx_bat::read_vhdx_guest_at(&path, 2 * MIB, &mut back).unwrap();
        assert_eq!(back, [0xA5; 4096]);

        // A child reads as its parent until written.
        let child = dir.path().join("c.avhdx");
        p.create_vhdx_child(&child, &path)
            .unwrap()
            .finish()
            .unwrap();
        crate::vhdx_bat::read_vhdx_guest_at(&child, 2 * MIB, &mut back).unwrap();
        assert_eq!(back, [0xA5; 4096]);
        assert!(crate::vhdx_bat::vhdx_parent_linkage_matches(&child, &path).unwrap());
    }

    #[test]
    fn a_source_without_a_snapshot_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let file = file_with(dir.path(), "src.img", &data);
        let vouched = file_with(dir.path(), "vouched.img", &data);
        let mut vouched_snap = snapshot(&vouched, &vouched, "file");
        own_backup_snapshot::linux::assert_file_frozen(&mut vouched_snap);
        // An idle "device" that is a file: the exclusive claim is the
        // kernel's for block devices only, a file opens all the same.
        let idle = file_with(dir.path(), "idle.img", &data);
        let p = LinuxPlatform::new([
            snapshot(&file, &file, "file"),
            vouched_snap,
            snapshot("/dev/vg/root", "/dev/vg/obk-snap-1", "lvm"),
            snapshot("/dev/sdz9", "/dev/sdz9", "idle"),
            snapshot(&idle, &idle, "idle"),
            snapshot("/dev/sdy1", "/dev/sdy1", "freeze"),
        ]);

        assert!(matches!(
            p.open_volume_session("/dev/sdz2", true),
            Err(OwnBackupError::Config(_))
        ));
        assert!(p.open_partition_session("/dev/sdz2").is_err());

        // A file is read as it is: no snapshot, and nothing vouches it holds still.
        let mut s = p.open_volume_session(&file, false).unwrap();
        assert_eq!(s.read_path(), file);
        assert!(!s.snapshot_used() && !s.frozen() && !s.quiesced());
        assert!(s.complete().is_none(), "the caller releases its snapshot");
        // Unless its caller vouches for it — and even then nobody froze it.
        let s = p.open_volume_session(&vouched, false).unwrap();
        assert!(!s.snapshot_used() && s.frozen() && !s.quiesced());

        let s = p.open_volume_session("/dev/vg/root", true).unwrap();
        assert_eq!(s.read_path(), "/dev/vg/obk-snap-1");
        assert!(s.snapshot_used() && s.frozen() && s.quiesced());

        // A partition held still for its copy: the device itself, frozen.
        let s = p.open_volume_session("/dev/sdy1", true).unwrap();
        assert!(!s.snapshot_used() && s.frozen() && s.quiesced());

        // Idle: read directly and held still by the session's own claim —
        // which must be had, or there is no session at all.
        let s = p.open_partition_session(&idle).unwrap();
        assert_eq!(s.read_path(), idle);
        assert!(!s.snapshot_used() && s.frozen() && !s.quiesced());
        assert!(s._hold.is_some(), "the idle device is claimed");
        assert!(matches!(
            p.open_volume_session("/dev/sdz9", true),
            Err(OwnBackupError::Device(_))
        ));

        let mut reader = p.block_reader(&file, 1024).unwrap();
        assert_eq!(reader.total_blocks(), 3);
        assert_eq!(reader.read_block(2).unwrap(), data[2048..]);
        assert_eq!(
            p.ciphertext_extents(&file).unwrap(),
            vec![DiskWindow {
                device: file.clone(),
                offset: 0,
                length: 3000
            }]
        );
        assert_eq!(p.normalize_source("/dev/disk/by-id/x"), "/dev/disk/by-id/x");
        assert_eq!(<LinuxPlatform as EnginePlatform>::SOURCE_OS, "linux");
    }

    /// A device someone mounted after it was found idle is refused in words,
    /// as a snapshot refusal; any other failure to claim it stays what it is.
    #[test]
    fn a_device_taken_since_it_was_found_idle_is_refused() {
        let busy = hold_error("/dev/sdz1", std::io::Error::from_raw_os_error(libc::EBUSY));
        let OwnBackupError::NoSnapshotProvider(text) = busy else {
            panic!("EBUSY must be a snapshot refusal: {busy:?}");
        };
        assert!(text.contains("/dev/sdz1") && !text.contains("engine.source_became_busy"));
        assert!(matches!(
            hold_error("/dev/sdz1", std::io::Error::from_raw_os_error(libc::EACCES)),
            OwnBackupError::Device(_)
        ));
    }

    #[test]
    fn ntfs_map_is_the_bitmap_reader_and_keeps_every_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let image = crate::ntfs_map::tests::tiny_ntfs_image();
        let path = file_with(dir.path(), "ntfs.img", &image);
        let mut dev = LinuxRawDevice::open_read(&path).unwrap();
        let blocks = image.len() as u64 / 512;
        let same = |a: &dyn UsedSectorMap, b: &dyn UsedSectorMap| {
            a.used_block_count() == b.used_block_count()
                && (0..blocks).all(|n| a.is_block_used(n) == b.is_block_used(n))
        };

        let mut map = LinuxNtfsMap::open(&path, 512).unwrap();
        let plain = crate::ntfs_map::build_ntfs_used_map(&mut dev, 512).unwrap();
        assert!(same(&map, &plain));
        assert_eq!(map.cluster_size(), 512);
        assert_eq!(map.used_block_count(), 6);

        // Clusters 16 and 17, then 20: the second rebuild keeps the first out.
        let mut first = ByteRanges::new();
        first.add(16 * 512, 18 * 512);
        first.finalize();
        map.apply_excluded_ranges(&first).unwrap();
        let want = crate::ntfs_map::build_ntfs_used_map_excl(&mut dev, 512, Some(&first)).unwrap();
        assert!(same(&map, &want));
        assert_eq!(map.used_block_count(), 4);

        let mut second = ByteRanges::new();
        second.add(20 * 512, 21 * 512);
        second.finalize();
        map.apply_excluded_ranges(&second).unwrap();
        let mut both = first.clone();
        both.add(20 * 512, 21 * 512);
        both.finalize();
        let want = crate::ntfs_map::build_ntfs_used_map_excl(&mut dev, 512, Some(&both)).unwrap();
        assert!(same(&map, &want));
        assert_eq!(map.used_block_count(), 3);

        map.release_bitmap();
        assert_eq!(map.used_block_count(), 3, "the map stays valid");

        let other = file_with(dir.path(), "zero.img", &[0u8; 64 * 512]);
        assert!(LinuxNtfsMap::open(&other, 512).is_err(), "not NTFS");
    }

    #[test]
    fn disk_layout_is_read_off_the_disk() {
        let layout = DiskLayout {
            disk_guid: "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0".into(),
            sector_size: 512,
            size_bytes: 32 * MIB,
            partitions: vec![
                GptPartitionEntry {
                    index: 1,
                    type_guid: "C12A7328-F81F-11D2-BA4B-00A0C93EC93B".into(),
                    part_guid: "11111111-0000-0000-0000-000000000001".into(),
                    first_lba: 2048,
                    last_lba: 6143,
                    attributes: 0,
                    name: "EFI system partition".into(),
                },
                GptPartitionEntry {
                    index: 2,
                    type_guid: "0FC63DAF-8483-4772-8E79-3D69D8477DE4".into(),
                    part_guid: "11111111-0000-0000-0000-000000000002".into(),
                    first_lba: 6144,
                    last_lba: 63487,
                    attributes: 0,
                    name: "root".into(),
                },
            ],
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(layout.size_bytes).unwrap();
        {
            use std::os::unix::fs::FileExt;
            for op in crate::gpt_writer::disk_gpt_write_ops(&layout, layout.size_bytes).unwrap() {
                file.write_all_at(&op.bytes, op.offset).unwrap();
            }
        }
        drop(file);
        let device = path.to_str().unwrap().to_string();
        let p = LinuxPlatform::new([]);
        let disk = DiskRef {
            number: 0,
            device: Some(device.clone()),
        };

        assert_eq!(p.read_disk_layout(&disk).unwrap(), layout);
        assert!(matches!(
            p.read_disk_layout(&DiskRef::number(0)),
            Err(OwnBackupError::Config(_))
        ));

        assert_eq!(
            p.disk_identity(&disk),
            DiskIdentity {
                device_id: device.clone(),
                name: device.clone(),
                source_id: device.clone()
            }
        );
        assert_eq!(p.disk_identity(&DiskRef::number(3)).source_id, "disk3");
        // A file is no disk: where a partition lies on it cannot be told.
        assert_eq!(p.partition_in_slot(&device, &disk, 2048 * 512), None);
        assert_eq!(p.partition_in_slot(&device, &DiskRef::number(0), 0), None);
    }

    #[test]
    fn what_linux_cannot_do_is_said_not_faked() {
        let dir = tempfile::tempdir().unwrap();
        let file = file_with(dir.path(), "vol.img", &[0u8; 4096]);
        let p = LinuxPlatform::new([]);
        assert!(matches!(
            p.unlock_with_os(&file, "pass"),
            Err(OwnBackupError::NotImplemented(_))
        ));
        assert!(p
            .walk_exclusions(&file, 4096, &["*.tmp".into()], &mut |_| Ok(()))
            .unwrap()
            .is_none());
        // The boot entries are read from efivarfs now; a machine without
        // it (BIOS, a container) says why, and is never told "not done".
        assert!(!matches!(
            p.export_boot_entries(),
            Err(OwnBackupError::NotImplemented(_))
        ));

        let image = FinishedImage {
            path: Path::new(&file),
            format: ImageFormat::Vhdx,
            encryption: None,
            block_size: MIB as u32,
            zstd_level: 0,
        };
        let span = VolumeSpan {
            data_offset: MIB,
            volume_len: 4096,
        };
        let mut checksums = Vec::new();
        let mut tick = |_: u64, _: u64| {};
        assert!(p
            .exclude_inside_image(&image, span, &["*.sys".into()], &mut checksums, &mut tick)
            .unwrap()
            .is_none());
        // Deleting the names inside an image is done (ntfs_names_linux, with
        // its own tests); with no paths there is nothing to do or to claim.
        assert!(p
            .remove_from_image(&image, span, &[], &mut checksums, &mut tick)
            .unwrap()
            .is_none());
        // Honest about the names left behind, and no promise about the next run.
        let reason = p.entries_kept_reason();
        assert!(!reason.is_empty() && reason.current() != "engine.entries_kept_linux");
    }
}
