use std::{
    collections::{HashMap, HashSet},
    fmt, ptr,
    sync::atomic::{compiler_fence, Ordering},
};

/// Classification of a removable storage block volume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VolumeKind {
    Filesystem,
    Encrypted,
}

/// Snapshot of a removable UDisks2 drive (`org.freedesktop.UDisks2.Drive`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemovableDrive {
    pub object_path: String,
    pub vendor: String,
    pub model: String,
    pub connection_bus: String,
    pub removable: bool,
    pub media_removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
    pub optical: bool,
    pub size_bytes: u64,
}

impl RemovableDrive {
    /// Human-readable display name (`"<vendor> <model>"`, falling back to `"Removable Drive"`).
    pub fn display_name(&self) -> String {
        let vendor = self.vendor.trim();
        let model = self.model.trim();
        match (vendor.is_empty(), model.is_empty()) {
            (false, false) => format!("{vendor} {model}"),
            (true, false) => model.to_string(),
            (false, true) => vendor.to_string(),
            (true, true) => "Removable Drive".to_string(),
        }
    }
}

/// Snapshot of a removable UDisks2 mountable or encrypted volume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemovableVolume {
    pub object_path: String,
    pub drive_path: String,
    pub crypto_backing_path: Option<String>,
    pub cleartext_path: Option<String>,
    pub device_path: String,
    pub label: String,
    pub uuid: String,
    pub fs_type: String,
    pub size_bytes: u64,
    pub kind: VolumeKind,
    pub mount_points: Vec<String>,
    pub locked: bool,
}

impl RemovableVolume {
    /// Human-readable display label (trimmed `label`, falling back to `drive_name`, then `"Volume"`).
    pub fn display_label(&self, drive_name: Option<&str>) -> String {
        let trimmed = self.label.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        if let Some(name) = drive_name.map(str::trim).filter(|s| !s.is_empty()) {
            return name.to_string();
        }
        "Volume".to_string()
    }

    /// Return whether this volume currently has at least one active mount point.
    pub fn is_mounted(&self) -> bool {
        !self.mount_points.is_empty()
    }
}

/// Outcome of a mutating UDisks2 storage operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StorageFeedbackKind {
    Mounted {
        object_path: String,
        crypto_backing_path: Option<String>,
        drive_path: String,
        label: String,
        mount_point: String,
        open_after: bool,
    },
    Unmounted {
        object_path: String,
        label: String,
    },
    Ejected {
        drive_path: String,
        drive_name: String,
    },
    Unlocked {
        object_path: String,
        cleartext_path: String,
        label: String,
    },
    Busy {
        target_name: String,
        message: String,
    },
    Error {
        object_path: Option<String>,
        target_name: String,
        message: String,
    },
}

/// Sequenced operation feedback event delivered to the shell UI loop.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageOpFeedback {
    pub seq: u64,
    pub kind: StorageFeedbackKind,
}

pub const MAX_STORAGE_FEEDBACK_QUEUE: usize = 16;

/// Snapshot of removable storage drives, volumes, and recent operation feedback.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StorageState {
    pub drives: Vec<RemovableDrive>,
    pub volumes: Vec<RemovableVolume>,
    pub initial_sync_done: bool,
    pub recent_feedback: Vec<StorageOpFeedback>,
}

impl StorageState {
    /// Push an operation feedback event into `recent_feedback`, capping at `MAX_STORAGE_FEEDBACK_QUEUE`.
    pub fn push_feedback(&mut self, feedback: StorageOpFeedback) {
        self.recent_feedback.push(feedback);
        if self.recent_feedback.len() > MAX_STORAGE_FEEDBACK_QUEUE {
            let excess = self.recent_feedback.len() - MAX_STORAGE_FEEDBACK_QUEUE;
            self.recent_feedback.drain(..excess);
        }
    }
}

fn zeroize_string(s: &mut String) {
    // SAFETY: `as_bytes_mut` exposes valid initialized bytes of `s`;
    // writing zeros preserves valid UTF-8 before `clear()`.
    unsafe {
        for b in s.as_bytes_mut() {
            ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    s.clear();
}

/// Zeroizing wrapper for a LUKS passphrase with redacted `Debug` and volatile wipe on `Drop`.
#[derive(Clone, Eq, PartialEq)]
pub struct ZeroizePassphrase(String);

impl ZeroizePassphrase {
    /// Construct a new zeroizing passphrase wrapper.
    pub fn new(passphrase: String) -> Self {
        Self(passphrase)
    }

    /// Borrow the underlying passphrase bytes as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ZeroizePassphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for ZeroizePassphrase {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

/// Command sent from the shell UI to the UDisks2 background runtime.
#[derive(Clone, Eq, PartialEq)]
pub enum StorageCommand {
    Refresh,
    Mount {
        object_path: String,
        open_after: bool,
    },
    Unmount {
        object_path: String,
    },
    PowerOffDrive {
        drive_path: String,
    },
    Unlock {
        object_path: String,
        passphrase: ZeroizePassphrase,
        mount_after: bool,
        open_after: bool,
    },
}

impl fmt::Debug for StorageCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refresh => f.write_str("Refresh"),
            Self::Mount { object_path, open_after } => f
                .debug_struct("Mount")
                .field("object_path", object_path)
                .field("open_after", open_after)
                .finish(),
            Self::Unmount { object_path } => f
                .debug_struct("Unmount")
                .field("object_path", object_path)
                .finish(),
            Self::PowerOffDrive { drive_path } => f
                .debug_struct("PowerOffDrive")
                .field("drive_path", drive_path)
                .finish(),
            Self::Unlock { object_path, mount_after, open_after, .. } => f
                .debug_struct("Unlock")
                .field("object_path", object_path)
                .field("passphrase", &"<redacted>")
                .field("mount_after", mount_after)
                .field("open_after", open_after)
                .finish(),
        }
    }
}

/// Raw D-Bus property snapshot of a UDisks2 Drive object (decoupled from wire decoding for unit testing).
#[derive(Clone, Debug, Default)]
pub struct RawUdisksDrive {
    pub object_path: String,
    pub vendor: String,
    pub model: String,
    pub connection_bus: String,
    pub removable: bool,
    pub media_removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
    pub optical: bool,
    pub size_bytes: u64,
}

/// Raw D-Bus property snapshot of a UDisks2 Block object.
#[derive(Clone, Debug, Default)]
pub struct RawUdisksBlock {
    pub object_path: String,
    pub drive_path: String,
    pub crypto_backing_path: String,
    pub device_path: String,
    pub label: String,
    pub uuid: String,
    pub fs_type: String,
    pub size_bytes: u64,
    pub hint_system: bool,
    pub hint_ignore: bool,
    pub has_filesystem: bool,
    pub mount_points: Vec<String>,
    pub has_encrypted: bool,
    pub cleartext_path: String,
}

/// Decode UDisks2 `MountPoints` (`aay`, NUL-terminated byte slices) into UTF-8 path strings.
pub fn decode_udisks_mount_points(raw: &[Vec<u8>]) -> Vec<String> {
    raw.iter()
        .filter_map(|bytes| {
            let mut slice = bytes.as_slice();
            while let Some(rest) = slice.strip_suffix(&[0]) {
                slice = rest;
            }
            if slice.is_empty() {
                return None;
            }
            let decoded = String::from_utf8_lossy(slice).into_owned();
            if decoded.is_empty() {
                None
            } else {
                Some(decoded)
            }
        })
        .collect()
}

/// Format byte count into a compact human-readable string (e.g. `"14.9 GB"`, `"512 MB"`).
pub fn format_capacity_bytes(bytes: u64) -> String {
    const UNITS: &[(&str, f64)] = &[
        ("TB", 1_000_000_000_000.0),
        ("GB", 1_000_000_000.0),
        ("MB", 1_000_000.0),
        ("KB", 1_000.0),
    ];

    let bytes_f64 = bytes as f64;
    for &(unit, divisor) in UNITS {
        if bytes_f64 >= divisor {
            let value = bytes_f64 / divisor;
            if value >= 100.0 {
                return format!("{value:.0} {unit}");
            }
            return format!("{value:.1} {unit}");
        }
    }
    format!("{bytes} B")
}

fn is_removable_drive(drive: &RawUdisksDrive) -> bool {
    drive.removable || drive.media_removable || drive.connection_bus.eq_ignore_ascii_case("usb")
}

fn non_root_object_path(path: &str) -> Option<String> {
    if path.is_empty() || path == "/" {
        None
    } else {
        Some(path.to_string())
    }
}

fn resolve_drive_path<'a>(
    block: &'a RawUdisksBlock,
    block_map: &HashMap<&'a str, &'a RawUdisksBlock>,
) -> Option<&'a str> {
    if !block.drive_path.is_empty() && block.drive_path != "/" {
        return Some(block.drive_path.as_str());
    }

    let mut backing_path = block.crypto_backing_path.as_str();
    for _ in 0..4 {
        if backing_path.is_empty() || backing_path == "/" {
            return None;
        }
        let backing = block_map.get(backing_path)?;
        if !backing.drive_path.is_empty() && backing.drive_path != "/" {
            return Some(backing.drive_path.as_str());
        }
        backing_path = backing.crypto_backing_path.as_str();
    }
    None
}

/// Filter and assemble removable drives & volumes from raw UDisks2 objects.
pub fn assemble_removable_storage(
    raw_drives: &[RawUdisksDrive],
    raw_blocks: &[RawUdisksBlock],
) -> (Vec<RemovableDrive>, Vec<RemovableVolume>) {
    let drive_map: HashMap<&str, &RawUdisksDrive> = raw_drives
        .iter()
        .map(|d| (d.object_path.as_str(), d))
        .collect();
    let block_map: HashMap<&str, &RawUdisksBlock> = raw_blocks
        .iter()
        .map(|b| (b.object_path.as_str(), b))
        .collect();

    let mut included_drive_paths: HashSet<&str> = HashSet::new();
    let mut volumes = Vec::new();

    for block in raw_blocks {
        if block.hint_system || block.hint_ignore {
            continue;
        }
        if !block.has_filesystem && !block.has_encrypted {
            continue;
        }

        let Some(drive_path) = resolve_drive_path(block, &block_map) else {
            continue;
        };
        let Some(drive) = drive_map.get(drive_path).copied() else {
            continue;
        };
        if !is_removable_drive(drive) {
            continue;
        }

        let kind = if block.has_encrypted && !block.has_filesystem {
            VolumeKind::Encrypted
        } else {
            VolumeKind::Filesystem
        };

        let (cleartext_path, locked) = match kind {
            VolumeKind::Encrypted => {
                let cleartext = non_root_object_path(&block.cleartext_path);
                let is_locked = cleartext.is_none();
                (cleartext, is_locked)
            }
            VolumeKind::Filesystem => (None, false),
        };

        included_drive_paths.insert(drive_path);
        volumes.push(RemovableVolume {
            object_path: block.object_path.clone(),
            drive_path: drive_path.to_string(),
            crypto_backing_path: non_root_object_path(&block.crypto_backing_path),
            cleartext_path,
            device_path: block.device_path.clone(),
            label: block.label.clone(),
            uuid: block.uuid.clone(),
            fs_type: block.fs_type.clone(),
            size_bytes: block.size_bytes,
            kind,
            mount_points: block.mount_points.clone(),
            locked,
        });
    }

    let mut drives: Vec<RemovableDrive> = raw_drives
        .iter()
        .filter(|d| {
            included_drive_paths.contains(d.object_path.as_str())
                || (is_removable_drive(d) && d.size_bytes > 0)
        })
        .map(|d| RemovableDrive {
            object_path: d.object_path.clone(),
            vendor: d.vendor.clone(),
            model: d.model.clone(),
            connection_bus: d.connection_bus.clone(),
            removable: d.removable,
            media_removable: d.media_removable,
            ejectable: d.ejectable,
            can_power_off: d.can_power_off,
            optical: d.optical,
            size_bytes: d.size_bytes,
        })
        .collect();

    drives.sort_by(|a, b| a.object_path.cmp(&b.object_path));
    volumes.sort_by(|a, b| {
        a.drive_path
            .cmp(&b.drive_path)
            .then_with(|| a.object_path.cmp(&b.object_path))
    });

    (drives, volumes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_drive(
        object_path: &str,
        vendor: &str,
        model: &str,
        connection_bus: &str,
        removable: bool,
        size_bytes: u64,
    ) -> RawUdisksDrive {
        RawUdisksDrive {
            object_path: object_path.to_string(),
            vendor: vendor.to_string(),
            model: model.to_string(),
            connection_bus: connection_bus.to_string(),
            removable,
            media_removable: removable,
            ejectable: removable,
            can_power_off: connection_bus == "usb",
            optical: false,
            size_bytes,
        }
    }

    #[test]
    fn assemble_filters_system_and_ignored_and_keeps_usb_and_removable() {
        let drives = vec![
            make_drive(
                "/org/freedesktop/UDisks2/drives/nvme0",
                "Samsung",
                "990 PRO",
                "pcie",
                false,
                1_000_000_000_000,
            ),
            make_drive(
                "/org/freedesktop/UDisks2/drives/usb_hdd",
                "WD",
                "Elements",
                "usb",
                false,
                2_000_000_000_000,
            ),
            make_drive(
                "/org/freedesktop/UDisks2/drives/sd_card",
                "SanDisk",
                "Extreme",
                "sdio",
                true,
                64_000_000_000,
            ),
        ];

        let blocks = vec![
            // Internal NVMe system partition -> skipped
            RawUdisksBlock {
                object_path: "/org/freedesktop/UDisks2/block_devices/nvme0n1p2".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/nvme0".to_string(),
                device_path: "/dev/nvme0n1p2".to_string(),
                label: "root".to_string(),
                fs_type: "ext4".to_string(),
                size_bytes: 990_000_000_000,
                hint_system: true,
                has_filesystem: true,
                ..Default::default()
            },
            // USB partition marked HintIgnore (e.g. EFI or recovery) -> skipped
            RawUdisksBlock {
                object_path: "/org/freedesktop/UDisks2/block_devices/sda1".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/usb_hdd".to_string(),
                device_path: "/dev/sda1".to_string(),
                label: "EFI".to_string(),
                fs_type: "vfat".to_string(),
                size_bytes: 100_000_000,
                hint_ignore: true,
                has_filesystem: true,
                ..Default::default()
            },
            // USB HDD partition with removable == false + connection_bus == "usb" -> kept
            RawUdisksBlock {
                object_path: "/org/freedesktop/UDisks2/block_devices/sda2".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/usb_hdd".to_string(),
                device_path: "/dev/sda2".to_string(),
                label: "Backup".to_string(),
                uuid: "1234-ABCD".to_string(),
                fs_type: "ext4".to_string(),
                size_bytes: 1_999_000_000_000,
                has_filesystem: true,
                mount_points: vec!["/run/media/user/Backup".to_string()],
                ..Default::default()
            },
            // SD card partition with removable == true + connection_bus == "sdio" -> kept
            RawUdisksBlock {
                object_path: "/org/freedesktop/UDisks2/block_devices/mmcblk0p1".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/sd_card".to_string(),
                device_path: "/dev/mmcblk0p1".to_string(),
                label: "CAMERA".to_string(),
                fs_type: "exfat".to_string(),
                size_bytes: 64_000_000_000,
                has_filesystem: true,
                ..Default::default()
            },
        ];

        let (kept_drives, kept_volumes) = assemble_removable_storage(&drives, &blocks);

        assert_eq!(kept_drives.len(), 2);
        assert_eq!(kept_drives[0].object_path, "/org/freedesktop/UDisks2/drives/sd_card");
        assert_eq!(kept_drives[0].display_name(), "SanDisk Extreme");
        assert_eq!(kept_drives[1].object_path, "/org/freedesktop/UDisks2/drives/usb_hdd");
        assert_eq!(kept_drives[1].display_name(), "WD Elements");

        assert_eq!(kept_volumes.len(), 2);
        assert_eq!(kept_volumes[0].label, "CAMERA");
        assert!(!kept_volumes[0].is_mounted());
        assert_eq!(kept_volumes[1].label, "Backup");
        assert!(kept_volumes[1].is_mounted());
        assert_eq!(kept_volumes[1].kind, VolumeKind::Filesystem);
    }

    #[test]
    fn assemble_resolves_unlocked_luks_cleartext_via_crypto_backing_device() {
        let drives = vec![make_drive(
            "/org/freedesktop/UDisks2/drives/usb_stick",
            "Kingston",
            "DataTraveler",
            "usb",
            true,
            32_000_000_000,
        )];

        let blocks = vec![
            // Encrypted backing partition on the USB drive (unlocked)
            RawUdisksBlock {
                object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                drive_path: "/org/freedesktop/UDisks2/drives/usb_stick".to_string(),
                crypto_backing_path: "/".to_string(),
                device_path: "/dev/sdb1".to_string(),
                uuid: "luks-uuid-1".to_string(),
                fs_type: "crypto_LUKS".to_string(),
                size_bytes: 32_000_000_000,
                has_encrypted: true,
                cleartext_path: "/org/freedesktop/UDisks2/block_devices/dm_2d0".to_string(),
                ..Default::default()
            },
            // Unlocked cleartext /dev/dm-0: UDisks2 sets Drive="/" and points CryptoBackingDevice to sdb1
            RawUdisksBlock {
                object_path: "/org/freedesktop/UDisks2/block_devices/dm_2d0".to_string(),
                drive_path: "/".to_string(),
                crypto_backing_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
                device_path: "/dev/dm-0".to_string(),
                label: "Vault".to_string(),
                uuid: "fs-uuid-2".to_string(),
                fs_type: "ext4".to_string(),
                size_bytes: 31_980_000_000,
                has_filesystem: true,
                mount_points: vec!["/run/media/user/Vault".to_string()],
                ..Default::default()
            },
        ];

        let (kept_drives, kept_volumes) = assemble_removable_storage(&drives, &blocks);

        assert_eq!(kept_drives.len(), 1);
        assert_eq!(kept_volumes.len(), 2);

        let dm0 = kept_volumes
            .iter()
            .find(|v| v.device_path == "/dev/dm-0")
            .expect("cleartext dm-0 volume should be included");
        assert_eq!(dm0.drive_path, "/org/freedesktop/UDisks2/drives/usb_stick");
        assert_eq!(
            dm0.crypto_backing_path.as_deref(),
            Some("/org/freedesktop/UDisks2/block_devices/sdb1")
        );
        assert_eq!(dm0.kind, VolumeKind::Filesystem);
        assert!(!dm0.locked);
        assert!(dm0.is_mounted());

        let sdb1 = kept_volumes
            .iter()
            .find(|v| v.device_path == "/dev/sdb1")
            .expect("encrypted parent sdb1 should be included");
        assert_eq!(sdb1.kind, VolumeKind::Encrypted);
        assert!(!sdb1.locked);
        assert_eq!(
            sdb1.cleartext_path.as_deref(),
            Some("/org/freedesktop/UDisks2/block_devices/dm_2d0")
        );
    }

    #[test]
    fn decode_mount_points_strips_nul_and_skips_empty() {
        let raw = vec![
            b"/run/media/alice/USB\0".to_vec(),
            b"/mnt/extra\0\0".to_vec(),
            b"\0".to_vec(),
            Vec::new(),
            b"/media/no-nul".to_vec(),
        ];

        assert_eq!(
            decode_udisks_mount_points(&raw),
            vec![
                "/run/media/alice/USB".to_string(),
                "/mnt/extra".to_string(),
                "/media/no-nul".to_string(),
            ]
        );
    }

    #[test]
    fn format_capacity_bytes_formats_common_sizes() {
        assert_eq!(format_capacity_bytes(0), "0 B");
        assert_eq!(format_capacity_bytes(512), "512 B");
        assert_eq!(format_capacity_bytes(1_000), "1.0 KB");
        assert_eq!(format_capacity_bytes(15_400), "15.4 KB");
        assert_eq!(format_capacity_bytes(512_000_000), "512 MB");
        assert_eq!(format_capacity_bytes(14_900_000_000), "14.9 GB");
        assert_eq!(format_capacity_bytes(2_000_000_000_000), "2.0 TB");
        assert_eq!(format_capacity_bytes(150_000_000_000_000), "150 TB");
    }

    #[test]
    fn zeroize_passphrase_and_storage_command_debug_redact_secret() {
        let secret = "correct-horse-battery-staple";
        let passphrase = ZeroizePassphrase::new(secret.to_string());
        assert_eq!(passphrase.as_str(), secret);
        let pass_dbg = format!("{passphrase:?}");
        assert_eq!(pass_dbg, "<redacted>");
        assert!(!pass_dbg.contains(secret));

        let cmd = StorageCommand::Unlock {
            object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_string(),
            passphrase,
            mount_after: true,
            open_after: false,
        };
        let cmd_dbg = format!("{cmd:?}");
        assert!(cmd_dbg.contains("Unlock"));
        assert!(cmd_dbg.contains("/org/freedesktop/UDisks2/block_devices/sdb1"));
        assert!(cmd_dbg.contains("<redacted>"));
        assert!(!cmd_dbg.contains(secret));

        let mut raw = String::from(secret);
        zeroize_string(&mut raw);
        assert!(raw.is_empty());
    }

    #[test]
    fn storage_feedback_error_carries_object_path() {
        let mut state = StorageState::default();
        state.push_feedback(StorageOpFeedback {
            seq: 1,
            kind: StorageFeedbackKind::Error {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sdb1".to_string()),
                target_name: "Vault".to_string(),
                message: "Wrong passphrase".to_string(),
            },
        });
        state.push_feedback(StorageOpFeedback {
            seq: 2,
            kind: StorageFeedbackKind::Error {
                object_path: None,
                target_name: "Storage".to_string(),
                message: "Global error".to_string(),
            },
        });

        assert_eq!(state.recent_feedback.len(), 2);
        assert_eq!(
            state.recent_feedback[0].kind,
            StorageFeedbackKind::Error {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sdb1".to_string()),
                target_name: "Vault".to_string(),
                message: "Wrong passphrase".to_string(),
            }
        );
        assert_eq!(
            state.recent_feedback[1].kind,
            StorageFeedbackKind::Error {
                object_path: None,
                target_name: "Storage".to_string(),
                message: "Global error".to_string(),
            }
        );
    }
}
