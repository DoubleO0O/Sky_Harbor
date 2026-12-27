//! Match a directory descriptor to the mount namespace observed during lsblk.
//! A mount ID from mountinfo can be reused. Keep the change notification on
//! the very same open file description, without pinning any removable mount.
use rustix::event::{PollFd, PollFlags, poll};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{self, Read},
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

const BYTE_LIMIT: u64 = 8 * 1024 * 1024;
type Points = BTreeMap<PathBuf, Option<u64>>;

#[derive(Debug)]
pub(super) struct Mounts {
    points: Points,
    events: Mutex<Option<File>>,
}

impl PartialEq for Mounts {
    fn eq(&self, other: &Self) -> bool {
        self.points == other.points
    }
}
impl Eq for Mounts {}

impl Mounts {
    pub(super) fn capture() -> io::Result<Self> {
        let file = File::open("/proc/self/mountinfo")?;
        let mut data = Vec::new();
        if (&file).take(BYTE_LIMIT + 1).read_to_end(&mut data)? > BYTE_LIMIT as usize {
            return Err(io::Error::other("挂载清单过大"));
        }
        Ok(Self {
            points: parse(&data)?,
            events: Mutex::new(Some(file)),
        })
    }

    pub(super) fn current(&self) -> bool {
        // POLLPRI (plus POLLERR) is consumed by poll. Never allow a second
        // reader to use the same snapshot after the first observed a change.
        let Ok(mut guard) = self.events.lock() else {
            return false;
        };
        let Some(file) = guard.as_ref() else {
            return false;
        };
        let mut fds = [PollFd::new(file, PollFlags::PRI)];
        if poll(&mut fds, Some(&Default::default())) == Ok(0) {
            true
        } else {
            guard.take();
            false
        }
    }

    /// A mount can still be listed under a parent that has been covered.
    /// Keep the invalidation, but never retain an open volume in the inventory.
    pub(super) fn open_root(&mut self, root: &Path) -> Option<File> {
        let entry = self.points.get_mut(root)?;
        let expected = (*entry)?;
        match crate::fs_ops::DirectoryId::open(root) {
            Ok((file, id)) if id.mount == expected => Some(file),
            _ => {
                *entry = None;
                None
            }
        }
    }

    pub(super) fn contains(&self, root: &Path) -> bool {
        self.points.get(root).is_some_and(Option::is_some)
    }

    pub(super) fn matches(&self, path: &Path, mount_id: u64) -> bool {
        enclosing(&self.points, path) == Some(mount_id) && self.current()
    }
}

fn enclosing(points: &Points, path: &Path) -> Option<u64> {
    // Do not fall through a stacked mount to the next parent.
    path.ancestors()
        .find_map(|p| points.get(p))
        .copied()
        .flatten()
}

fn parse(bytes: &[u8]) -> io::Result<Points> {
    let invalid = io::ErrorKind::InvalidData;
    let mut points = Points::new();
    if !bytes.ends_with(b"\n") {
        return Err(invalid.into());
    }
    for line in bytes[..bytes.len() - 1].split(|c| *c == b'\n') {
        let mut fields = line.split(|c| *c == b' ');
        let id = fields
            .next()
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .ok_or(invalid)?;
        let point = decode(fields.nth(3).ok_or(invalid)?)?;
        if fields.next().is_none() || points.len() >= 65_536 {
            return Err(invalid.into());
        }
        points
            .entry(point)
            .and_modify(|id| *id = None)
            .or_insert(Some(id));
    }
    if !points.contains_key(Path::new("/")) {
        return Err(invalid.into());
    }
    Ok(points)
}

fn decode(mut bytes: &[u8]) -> io::Result<PathBuf> {
    if !bytes.starts_with(b"/") || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut raw = Vec::with_capacity(bytes.len());
    while let Some((&first, tail)) = bytes.split_first() {
        if first == b'\\' {
            let value = match tail.get(..3) {
                Some(b"040") => b' ',
                Some(b"011") => b'\t',
                Some(b"012") => b'\n',
                Some(b"134") => b'\\',
                _ => return Err(io::ErrorKind::InvalidData.into()),
            };
            raw.push(value);
            bytes = &tail[3..];
        } else {
            raw.push(first);
            bytes = tail;
        }
    }
    Ok(OsString::from_vec(raw).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_ops::DirectoryId;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    #[test]
    fn match_raw_mount_points_by_component_and_reject_stacks() {
        let table = parse(
            b"5 1 8:0 / / rw - ext4 /dev/a rw\n\
            6 5 8:0 /sub /mnt rw - ext4 /dev/a rw\n\
            7 6 0:2 / /mnt/f\\040\\011\\012\\134\xff rw - tmpfs tmpfs rw\n\
            8 5 8:1 / /dup rw - ext4 /dev/b rw\n\
            9 8 0:3 / /dup ro - fuse gvfs ro\n",
        )
        .unwrap();
        let dir = Path::new(OsStr::from_bytes(b"/mnt/f \t\n\\\xff/file"));
        assert_eq!(enclosing(&table, dir), Some(7));
        assert_eq!(enclosing(&table, Path::new("/mnt/child")), Some(6));
        assert_eq!(enclosing(&table, Path::new("/mnt-two")), Some(5));
        assert_eq!(enclosing(&table, Path::new("/dup/file")), None);
    }

    #[test]
    fn truncated_missing_or_malformed_mounts_do_not_authorize_paths() {
        for data in [
            "",
            "5 1 8:0 / / rw",
            "5 1 8:0 / /tmp rw\n",
            "5 1 8:0 / / rw\n6 5 0:2 / /m\\001 rw\n",
            "5 1 8:0 / / rw\n6 5 0:2 / missing rw\n",
            "5 1 8:0 / / rw\nx 5 0:2 / /m rw\n",
        ] {
            assert!(parse(data.as_bytes()).is_err());
        }
    }

    #[test]
    fn match_open_descriptor_and_keep_invalidation_across_readers() {
        let root = Path::new("/");
        let table = Mounts::capture().unwrap();
        let id = DirectoryId::read(root).unwrap().mount;
        assert!(table.matches(root, id));
        assert!(!table.matches(root, id ^ 1));
        assert!(table.matches(root, id));
        // A hung-up pipe is a deterministic poll error, without any mount
        // privileges. Verify that the consumed event retires the descriptor.
        let (reader, writer) = io::pipe().unwrap();
        drop(writer);
        let fd = std::os::fd::OwnedFd::from(reader);
        *table.events.lock().unwrap() = Some(File::from(fd));
        assert!(!table.matches(root, id));
        assert!(table.events.lock().unwrap().is_none());
        assert!(!table.current());
    }

    #[test]
    fn a_listed_mount_must_resolve_to_its_own_directory_descriptor() {
        let mut table = Mounts::capture().unwrap();
        let root = Path::new("/");
        let file = table.open_root(root).unwrap();
        let actual = DirectoryId::from_fd(&file).unwrap().mount;
        assert_eq!(table.points[root], Some(actual));
        assert!(rustix::fs::fstatvfs(&file).is_ok());
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        let id = DirectoryId::read(&path).unwrap().mount;
        table.points.insert(path.clone(), Some(id ^ 1));
        assert!(table.open_root(&path).is_none());
        assert!(!table.contains(&path));
        assert_eq!(enclosing(&table.points, &path.join("file")), None);
        let missing = path.join("missing");
        table.points.insert(missing.clone(), Some(id));
        assert!(table.open_root(&missing).is_none());
        assert!(!table.contains(&missing));
        assert!(table.contains(root));
    }

    fn with_mounts(points: &str) -> crate::devices::Inventory {
        let mut inventory = crate::devices::Inventory::parse(
            br#"{"blockdevices":[
                {"path":"/dev/sdb","type":"disk","tran":"usb","serial":"card",
                 "uuid":"first","fstype":"ext4","mountpoints":["/dock","/alias/dock"]}
            ]}"#,
        )
        .unwrap();
        let table = format!("5 1 8:0 / / rw - ext4 /dev/a rw\n{points}");
        inventory.mounts = Some(
            Mounts {
                points: parse(table.as_bytes()).unwrap(),
                events: Mutex::new(None),
            }
            .into(),
        );
        inventory
    }

    const MOUNTED: &str = "6 5 8:16 / /dock rw - ext4 /dev/sdb rw\n\
        7 5 8:16 / /alias/dock rw - ext4 /dev/sdb rw\n";

    #[test]
    fn device_actions_follow_mount_visibility_even_when_lsblk_is_unchanged() {
        let clear = with_mounts(MOUNTED);
        let card = &clear.volumes[0];
        let root = Path::new("/dock");
        assert!(clear.can_manage(card));
        assert_eq!(clear.confirmed_root(card, root), Some(clear.folder(root)));
        let elsewhere = with_mounts(&format!(
            "{MOUNTED}10 5 0:9 / /elsewhere rw - tmpfs tmpfs rw\n"
        ));
        assert!(elsewhere.same_layout(&clear));
        for next in [
            with_mounts(&format!("{MOUNTED}8 6 0:3 / /dock rw - tmpfs tmpfs rw\n")),
            with_mounts("7 5 8:16 / /alias/dock rw - ext4 /dev/sdb rw\n"),
        ] {
            assert_eq!(next.volumes, clear.volumes);
            assert!(next.confirmed_root(card, root).is_none());
            assert!(!next.can_manage(card));
            assert!(!clear.same_layout(&next));
            assert!(!next.same_layout(&clear));
        }
    }

    #[test]
    fn hidden_secondary_mount_blocks_eject_but_keeps_a_verified_primary_root() {
        let clear = with_mounts(MOUNTED);
        let hidden = with_mounts(&format!(
            "{MOUNTED}8 7 0:3 / /alias/dock ro - tmpfs tmpfs ro\n"
        ));
        let card = &clear.volumes[0];
        let root = Path::new("/dock");
        assert!(hidden.online(&clear.folder(root)));
        assert_eq!(hidden.confirmed_root(card, root), Some(clear.folder(root)));
        assert!(!hidden.online(&clear.folder("/alias/dock")));
        assert!(!hidden.can_manage(card));
        assert!(!clear.same_layout(&hidden));
    }
}
