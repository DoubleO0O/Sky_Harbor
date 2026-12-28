//! Enumerate real block volumes and their current mount points.
//! No formatting, raw device access, privilege escalation or forced unmount.
mod mounts;

use crate::{
    fs_ops::Control,
    navigation::{Place, VolumeRef},
    process,
};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub device: PathBuf,
    pub drive: PathBuf,
    pub name: String,
    pub uuid: Option<String>,
    pub fs_type: String,
    /// The device card opens one location, but every mount guards navigation.
    pub mount: Option<PathBuf>,
    other_mounts: BTreeSet<PathBuf>,
    pub removable: bool,
    pub readonly: bool,
    pub total: u64,
    pub available: Option<u64>,
    pub serial: Option<String>,
}

impl Volume {
    fn mounts(&self) -> impl Iterator<Item = &PathBuf> {
        self.mount.iter().chain(&self.other_mounts)
    }

    fn mounted_at(&self, path: &Path) -> bool {
        self.mount.as_deref() == Some(path) || self.other_mounts.contains(path)
    }

    fn same_medium(&self, other: &Self) -> bool {
        self.device == other.device
            && self.drive == other.drive
            && self.uuid.is_some()
            && self.uuid == other.uuid
            && self.serial == other.serial
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub volumes: Vec<Volume>,
    // A failed scan does not establish the absence of a covering volume.
    unknown: bool,
    // Only a live discovery can authorize a directory descriptor.
    mounts: Option<Arc<mounts::Mounts>>,
}

#[derive(Deserialize)]
struct Report {
    blockdevices: Vec<Block>,
}
#[derive(Deserialize)]
struct Block {
    path: PathBuf,
    #[serde(rename = "type")]
    kind: String,
    label: Option<String>,
    uuid: Option<String>,
    fstype: Option<String>,
    serial: Option<String>,
    model: Option<String>,
    tran: Option<String>,
    #[serde(default)]
    mountpoints: Vec<Option<PathBuf>>,
    #[serde(default)]
    children: Vec<Block>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    rm: bool,
    #[serde(default)]
    ro: bool,
    #[serde(default)]
    hotplug: bool,
}

struct MountSpace {
    total: u64,
    available: u64,
    readonly: bool,
}

impl MountSpace {
    fn from_stat(s: rustix::fs::StatVfs, device_readonly: bool) -> Self {
        let unit = s.f_frsize;
        Self {
            total: unit.saturating_mul(s.f_blocks),
            available: unit.saturating_mul(s.f_bavail),
            // A writable block device can still have a read-only mount.
            readonly: device_readonly || s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY),
        }
    }

    fn read(mounts: &mut mounts::Mounts, path: &Path, device_readonly: bool) -> Option<Self> {
        let directory = mounts.open_root(path)?;
        let stat = rustix::fs::fstatvfs(&directory).ok()?;
        Some(Self::from_stat(stat, device_readonly))
    }
}

fn useful(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(String::from)
}

impl Inventory {
    /// Capacity readings can change without changing any device actions.
    pub fn same_layout(&self, other: &Self) -> bool {
        self.unknown == other.unknown
            && self.volumes.len() == other.volumes.len()
            && self.volumes.iter().zip(&other.volumes).all(|(a, b)| {
                let mut card = a.clone();
                card.available = b.available;
                card.total = b.total;
                card == *b
                    && a.mounts()
                        .all(|root| self.visible(root) == other.visible(root))
            })
    }

    fn visible(&self, root: &Path) -> bool {
        self.mounts.as_ref().is_none_or(|m| m.contains(root))
    }

    pub(crate) fn matches_mount(&self, path: &Path, id: crate::fs_ops::DirectoryId) -> bool {
        !self.unknown
            && self
                .mounts
                .as_ref()
                .is_some_and(|m| m.matches(path, id.mount))
    }

    pub(crate) fn mounts_current(&self) -> bool {
        self.mounts.as_ref().is_some_and(|m| m.current())
    }

    pub fn available(&self) -> bool {
        !self.unknown
    }

    pub fn unavailable() -> Self {
        Self {
            unknown: true,
            ..Self::default()
        }
    }

    /// Do not infer a successful eject from a failed scan or a remount.
    pub fn detached(&self, expected: &Volume) -> bool {
        !self.unknown
            && !self.volumes.iter().any(|v| {
                (v.drive == expected.drive || (expected.uuid.is_some() && v.uuid == expected.uuid))
                    && v.mount.is_some()
            })
    }

    pub fn discover() -> io::Result<Self> {
        let mut mounts = mounts::Mounts::capture()?;
        let out=process::run(Command::new("/usr/bin/lsblk").env("LC_ALL","C").args(["--json","--bytes","--output",
            "NAME,PATH,TYPE,PKNAME,LABEL,UUID,FSTYPE,MOUNTPOINTS,MODEL,SIZE,TRAN,RM,RO,HOTPLUG,SERIAL"]),
            &Control::default(),Duration::from_secs(5),4*1024*1024)?;
        let mut result = Self::parse(&out)?;
        for volume in &mut result.volumes {
            // A hidden alias also makes a device-wide operation unsafe.
            for root in &volume.other_mounts {
                drop(mounts.open_root(root));
            }
            if let Some(path) = &volume.mount
                && let Some(space) = MountSpace::read(&mut mounts, path, volume.readonly)
            {
                volume.total = space.total;
                volume.available = Some(space.available);
                volume.readonly = space.readonly;
            }
        }
        if !result
            .volumes
            .iter()
            .any(|v| v.mount.as_deref() == Some(Path::new("/")))
            && let Some(space) = MountSpace::read(&mut mounts, Path::new("/"), false)
        {
            result.volumes.insert(
                0,
                Volume {
                    device: PathBuf::new(),
                    drive: PathBuf::new(),
                    name: "根目录".into(),
                    uuid: None,
                    fs_type: String::new(),
                    mount: Some("/".into()),
                    other_mounts: BTreeSet::new(),
                    removable: false,
                    readonly: space.readonly,
                    total: space.total,
                    available: Some(space.available),
                    serial: None,
                },
            );
        }
        if !mounts.current() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "探测时挂载发生变化",
            ));
        }
        result.mounts = Some(Arc::new(mounts));
        Ok(result)
    }

    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let report: Report = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        let mut result = Self::default();
        for node in &report.blockdevices {
            if matches!(node.kind.as_str(), "loop" | "rom" | "zram") {
                continue;
            }
            result.collect(node, node, false);
        }
        result.volumes.sort_by_key(|v| {
            (
                v.removable,
                v.mount.as_deref() != Some(Path::new("/")),
                v.name.to_lowercase(),
            )
        });
        result.volumes.dedup_by(|a, b| a.device == b.device);
        Ok(result)
    }
    fn collect(&mut self, root: &Block, node: &Block, external: bool) {
        let removable = external || node.rm || node.hotplug || node.tran.as_deref() == Some("usb");
        if let Some(fs_type) = useful(&node.fstype)
            && !matches!(
                fs_type.as_str(),
                "swap" | "crypto_LUKS" | "LVM2_member" | "linux_raid_member"
            )
        {
            let mut other_mounts: BTreeSet<_> = node
                .mountpoints
                .iter()
                .flatten()
                .filter(|p| p.is_absolute())
                .cloned()
                .collect();
            // Keep a stable primary even when lsblk reorders equal-depth paths.
            let mount = other_mounts
                .iter()
                .min_by_key(|p| p.components().count())
                .cloned();
            if let Some(root) = &mount {
                other_mounts.remove(root);
            }
            if node.path.starts_with("/dev")
                && (removable || mount.is_some() || node.kind == "part")
            {
                let name = useful(&node.label)
                    .or_else(|| useful(&root.model))
                    .unwrap_or_else(|| node.path.to_string_lossy().into_owned());
                self.volumes.push(Volume {
                    device: node.path.clone(),
                    drive: root.path.clone(),
                    name,
                    uuid: useful(&node.uuid),
                    fs_type,
                    mount,
                    other_mounts,
                    removable,
                    readonly: node.ro,
                    total: node.size,
                    available: None,
                    serial: useful(&root.serial),
                });
            }
        }
        for child in &node.children {
            self.collect(root, child, removable)
        }
    }

    /// Longest enclosing mount wins. Removable locations always carry a guard.
    pub fn folder(&self, path: impl Into<PathBuf>) -> Place {
        let path = path.into();
        let volume = self
            .volumes
            .iter()
            .flat_map(|v| v.mounts().map(move |root| (root, v)))
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .and_then(|(root, v)| {
                if root == Path::new("/") {
                    return None;
                }
                Some(VolumeRef {
                    uuid: v.uuid.clone().unwrap_or_else(|| "unidentified".into()),
                    root: root.clone(),
                })
            });
        Place::Directory { path, volume }
    }

    pub fn online(&self, place: &Place) -> bool {
        let Place::Directory { path, volume } = place else {
            return true;
        };
        // An old local tab must not silently switch to a newly mounted
        // volume covering that path, even when the tab had no UUID.
        if self.unknown || self.folder(path) != *place {
            return false;
        }
        let Some(v) = volume else { return true };
        if !self.unambiguous(&v.uuid) || !self.visible(&v.root) {
            return false;
        }
        // More than one filesystem can be stacked at the same mountpoint.
        self.volumes
            .iter()
            .filter(|record| record.mounted_at(&v.root))
            .count()
            == 1
    }
    fn unambiguous(&self, uuid: &str) -> bool {
        !uuid.is_empty()
            && uuid != "unidentified"
            && self
                .volumes
                .iter()
                .filter(|v| v.uuid.as_deref() == Some(uuid))
                .count()
                == 1
    }
    /// Revalidate the clicked device or a completed mount against a fresh
    /// inventory. A stale card must not navigate to a replacement filesystem.
    pub fn confirmed_root(&self, expected: &Volume, root: &Path) -> Option<Place> {
        if !self.visible(root) || expected.mount.as_deref().is_some_and(|old| old != root) {
            return None;
        }
        let mut matches = self.volumes.iter().filter(|v| v.mounted_at(root));
        let current = matches.next()?;
        if matches.next().is_some() || current.mount.as_deref() != Some(root) {
            return None;
        }
        // The system root can be synthetic or have no filesystem UUID.
        let system_root = root == Path::new("/")
            && expected.mount.as_deref() == Some(root)
            && expected.device == current.device
            && expected.drive == current.drive
            && expected.serial == current.serial
            && expected.uuid == current.uuid;
        if !system_root && !current.same_medium(expected) {
            return None;
        }
        let place = self.folder(root);
        self.online(&place).then_some(place)
    }

    pub fn can_manage(&self, volume: &Volume) -> bool {
        self.manageable(volume).is_some()
    }
    fn manageable(&self, expected: &Volume) -> Option<&Volume> {
        const SYSTEM: &[&str] = &[
            "/",
            "/boot",
            "/boot/efi",
            "/efi",
            "/usr",
            "/var",
            "/home",
            "/etc",
            "/run",
        ];
        let volume = self.volumes.iter().find(|v| {
            v.same_medium(expected)
                && v.mount == expected.mount
                && v.other_mounts == expected.other_mounts
        })?;
        (volume.removable
            && expected.removable
            && volume.mounts().all(|root| self.visible(root))
            && volume.uuid.as_ref().is_some_and(|u| self.unambiguous(u))
            && !self.volumes.iter().any(|v| {
                let shared_mount =
                    volume.device != v.device && volume.mounts().any(|root| v.mounted_at(root));
                let system = v.drive == volume.drive
                    && SYSTEM.iter().any(|root| v.mounted_at(Path::new(root)));
                shared_mount || system
            }))
        .then_some(volume)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Mount,
    Eject,
}
#[derive(Clone, Debug)]
pub enum DeviceResult {
    Mounted(PathBuf),
    SafeToRemove,
    UnmountedOnly,
}

fn request(op: &str, node: &Path) -> io::Result<()> {
    if !node.starts_with("/dev") || node.components().count() != 3 {
        return Err(io::Error::other("无法确认设备节点"));
    }
    process::run(
        Command::new("/usr/bin/udisksctl")
            .args([op, "--no-user-interaction", "--block-device"])
            .arg(node),
        &Control::default(),
        Duration::from_secs(25),
        64 * 1024,
    )
    .map(|_| ())
}

/// An occupied filesystem must refuse eject. Never issue force, lazy or detach on error.
pub fn operate(expected: &Volume, action: Action) -> io::Result<DeviceResult> {
    let now = Inventory::discover()?;
    let v = now
        .manageable(expected)
        .ok_or_else(|| io::Error::other("卷已变化或无法核对身份，请刷新设备"))?;
    match action {
        Action::Mount => {
            if let Some(root) = &v.mount {
                return Ok(DeviceResult::Mounted(root.clone()));
            }
            request("mount", &v.device)?;
            let after = Inventory::discover()?;
            let root = after
                .volumes
                .iter()
                .find(|n| n.same_medium(v) && after.can_manage(n))
                .and_then(|n| n.mount.clone())
                .ok_or_else(|| io::Error::other("已发送请求，尚未确认挂载点"))?;
            Ok(DeviceResult::Mounted(root))
        }
        Action::Eject => {
            if now
                .volumes
                .iter()
                .any(|n| n.drive == v.drive && n.device != v.device && n.mount.is_some())
            {
                return Err(io::Error::other("同一设备还有已挂载的卷，请先关闭并卸载"));
            }
            if v.mount.is_some() {
                request("unmount", &v.device).map_err(|_| {
                    io::Error::other("设备正忙或没有卸载权限，请关闭正在使用它的文件后重试")
                })?
            }
            let after = Inventory::discover()?;
            if after
                .volumes
                .iter()
                .any(|n| n.drive == v.drive && n.mount.is_some())
            {
                return Err(io::Error::other("设备仍有已挂载卷"));
            }
            if !after
                .volumes
                .iter()
                .any(|n| n.same_medium(v) && after.can_manage(n))
            {
                return Ok(DeviceResult::UnmountedOnly);
            }
            match request("power-off", &v.drive) {
                Ok(()) => Ok(DeviceResult::SafeToRemove),
                Err(_) => Ok(DeviceResult::UnmountedOnly),
            }
        }
    }
}
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    let mut level = 0;
    while size >= 1024.0 && level + 1 < UNITS.len() {
        size /= 1024.0;
        level += 1
    }
    format!("{size:.1} {}", UNITS[level])
}

#[cfg(test)]
mod tests {
    use super::MountSpace;
    use rustix::fs::{StatVfsMountFlags as Flags, statvfs};

    #[test]
    fn refreshing_an_open_directory_rejects_a_replacement_on_the_same_mount() {
        use crate::{
            catalog::scan::Directory,
            fs_ops::{DirectoryId, Failure},
        };
        let root = tempfile::tempdir().unwrap();
        let here = root.path().canonicalize().unwrap();
        let path = here.join("current");
        let kept = here.join("kept");
        std::fs::create_dir(&path).unwrap();
        let inv = super::Inventory {
            mounts: Some(super::mounts::Mounts::capture().unwrap().into()),
            ..Default::default()
        };
        let place = inv.folder(&path);
        let id = DirectoryId::read(&path).unwrap();
        let reload = || Directory::open_expected(&place, &inv, Some(id));
        assert_eq!(reload().unwrap().id(), id);
        std::fs::rename(&path, &kept).unwrap();
        assert!(reload().is_err());
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("different"), b"replacement").unwrap();
        assert!(matches!(reload(), Err(Failure::Changed)));
        let other = Directory::open(&place, &inv).unwrap().id();
        assert_ne!(other, id);
        std::fs::rename(&path, here.join("other")).unwrap();
        std::fs::rename(&kept, &path).unwrap();
        assert!(matches!(
            Directory::open_expected(&place, &inv, Some(other)),
            Err(Failure::Changed)
        ));
        assert_eq!(reload().unwrap().id(), id);
    }

    #[test]
    fn mount_and_device_readonly_flags_are_independent() {
        let root = tempfile::tempdir().unwrap();
        for hardware in [false, true] {
            for mounted in [false, true] {
                let mut s = statvfs(root.path()).unwrap();
                s.f_flag = Flags::NOEXEC;
                if mounted {
                    s.f_flag |= Flags::RDONLY;
                }
                s.f_frsize = 4096;
                s.f_blocks = 5;
                s.f_bfree = 3;
                s.f_bavail = 2;
                let space = MountSpace::from_stat(s, hardware);
                assert_eq!(space.readonly, hardware || mounted);
                assert_eq!((space.total, space.available), (20480, 8192));
            }
        }
    }
}
