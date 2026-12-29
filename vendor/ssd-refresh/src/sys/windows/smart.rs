//! Windows smart.
use super::*;

/// Queries physical disk number, drive model name, and SMART predict-failure status.
pub fn check_smart(device: &str) -> DiskHealth {
    let mut health = DiskHealth::default();
    let dev_w = wide(std::ffi::OsStr::new(device));
    let h_vol = unsafe {
        CreateFileW(
            dev_w.as_ptr(),
            0,
            SHARE_READ | SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if h_vol == INVALID {
        health.status = SmartStatus::Unknown(format!("Could not open device {device}"));
        return health;
    }

    let mut extents: VOLUME_DISK_EXTENTS = unsafe { std::mem::zeroed() };
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h_vol,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            std::ptr::null(),
            0,
            (&mut extents as *mut VOLUME_DISK_EXTENTS).cast(),
            std::mem::size_of::<VOLUME_DISK_EXTENTS>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(h_vol) };

    if ok == 0 || extents.number_of_disk_extents == 0 {
        health.status = SmartStatus::Unknown("Could not map volume to physical drive".to_string());
        return health;
    }

    let disk_num = extents.extents[0].disk_number;
    health.disk_number = Some(disk_num);

    let phys_name = format!(r"\\.\PhysicalDrive{}", disk_num);
    let phys_w = wide(std::ffi::OsStr::new(&phys_name));
    let h_phys = unsafe {
        CreateFileW(
            phys_w.as_ptr(),
            0,
            SHARE_READ | SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if h_phys == INVALID {
        health.status =
            SmartStatus::Unknown("Physical drive query requires administrator rights".to_string());
        return health;
    }

    // Query Device Model Name
    let query = STORAGE_PROPERTY_QUERY {
        property_id: 0,
        query_type: 0,
        additional_parameters: [0],
    };
    let mut desc_buf = [0u8; 1024];
    let mut desc_ret = 0u32;
    let desc_ok = unsafe {
        DeviceIoControl(
            h_phys,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&query as *const STORAGE_PROPERTY_QUERY).cast(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            desc_buf.as_mut_ptr().cast(),
            desc_buf.len() as u32,
            &mut desc_ret,
            std::ptr::null_mut(),
        )
    };
    if desc_ok != 0 {
        let product_id_offset = u32::from_le_bytes(desc_buf[16..20].try_into().unwrap()) as usize;
        if product_id_offset > 0 && product_id_offset < desc_buf.len() {
            let s = &desc_buf[product_id_offset..];
            let len = s.iter().position(|&b| b == 0).unwrap_or(s.len());
            let name = String::from_utf8_lossy(&s[..len]).trim().to_string();
            if !name.is_empty() {
                health.model = Some(name);
            }
        }
    }

    // Query SMART Predict Failure
    let mut pred: STORAGE_PREDICT_FAILURE = unsafe { std::mem::zeroed() };
    let mut pred_ret = 0u32;
    let pred_ok = unsafe {
        DeviceIoControl(
            h_phys,
            IOCTL_STORAGE_PREDICT_FAILURE,
            std::ptr::null(),
            0,
            (&mut pred as *mut STORAGE_PREDICT_FAILURE).cast(),
            std::mem::size_of::<STORAGE_PREDICT_FAILURE>() as u32,
            &mut pred_ret,
            std::ptr::null_mut(),
        )
    };

    if pred_ok != 0 {
        if pred.predict_failure != 0 {
            health.status = SmartStatus::Failing(
                "Drive controller reports imminent hardware failure".to_string(),
            );
        } else {
            health.status = SmartStatus::Healthy;
        }
    } else {
        // Fallback: Query NVMe SMART / Health Log Page (Log ID 2) via IOCTL_STORAGE_QUERY_PROPERTY
        //
        // Own Backup: built as in the Windows documentation. One buffer serves as input and
        // output: STORAGE_PROPERTY_QUERY up to AdditionalParameters (8 bytes), then
        // STORAGE_PROTOCOL_SPECIFIC_DATA (40 bytes), then room for the 512-byte log. The log
        // follows the protocol data, so ProtocolDataOffset = 40, and in the answer
        // (STORAGE_PROTOCOL_DATA_DESCRIPTOR: Version, Size, then the protocol data at byte 8)
        // the log starts at 8 + ProtocolDataOffset. The upstream query sent 48 bytes with no
        // room for the log (Windows answers ERROR_INVALID_FUNCTION, so the status stayed
        // Unknown and a failing NVMe drive was not refused) and read the answer 8 bytes early
        // (zeros, so it would always say Healthy).
        const PROTOCOL_DATA: usize = 8;
        const PROTOCOL_DATA_LEN: usize = 40;
        const LOG_LEN: usize = 512;
        let mut nvme_buf = [0u8; PROTOCOL_DATA + PROTOCOL_DATA_LEN + LOG_LEN];
        let put = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(&mut nvme_buf, 0, 50); // PropertyId: StorageDeviceProtocolSpecificProperty
        put(&mut nvme_buf, 4, 0); // QueryType: PropertyStandardQuery
        put(&mut nvme_buf, 8, 3); // ProtocolType: ProtocolTypeNvme
        put(&mut nvme_buf, 12, 2); // DataType: NVMeDataTypeLogPage
        put(&mut nvme_buf, 16, 2); // ProtocolDataRequestValue: SMART / Health Information
        put(&mut nvme_buf, 20, 0); // ProtocolDataRequestSubValue
        put(&mut nvme_buf, 24, PROTOCOL_DATA_LEN as u32); // ProtocolDataOffset
        put(&mut nvme_buf, 28, LOG_LEN as u32); // ProtocolDataLength
        let mut nvme_ret = 0u32;
        let nvme_ok = unsafe {
            DeviceIoControl(
                h_phys,
                IOCTL_STORAGE_QUERY_PROPERTY,
                nvme_buf.as_ptr().cast(),
                nvme_buf.len() as u32,
                nvme_buf.as_mut_ptr().cast(),
                nvme_buf.len() as u32,
                &mut nvme_ret,
                std::ptr::null_mut(),
            )
        };
        if nvme_ok != 0 && nvme_ret as usize >= PROTOCOL_DATA + PROTOCOL_DATA_LEN {
            let offset = u32::from_le_bytes(nvme_buf[24..28].try_into().unwrap_or([0; 4])) as usize;
            let at = PROTOCOL_DATA + offset;
            if offset > 0 && at < nvme_buf.len() && at < nvme_ret as usize {
                let critical_warning = nvme_buf[at];
                if critical_warning != 0 {
                    health.status = SmartStatus::Failing(format!(
                        "NVMe controller reports critical warning flag (0x{:02X})",
                        critical_warning
                    ));
                } else {
                    health.status = SmartStatus::Healthy;
                }
            } else {
                health.status = SmartStatus::Unknown(
                    "SMART predict failure query not supported on this interface".to_string(),
                );
            }
        } else {
            health.status = SmartStatus::Unknown(
                "SMART predict failure query not supported on this interface".to_string(),
            );
        }
    }
    unsafe { CloseHandle(h_phys) };

    health
}
