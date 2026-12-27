//! Streaming traversal for local directories. No symlink descent, no file content indexing.
use super::{Catalog, Label, Lookup};
use crate::{
    devices::Inventory,
    fs_ops::{Control, DirectoryId, EntryId, Failure, Stamp},
    navigation::Place,
};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use std::{
    collections::HashSet,
    fs, io,
    os::fd::AsRawFd,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub path: PathBuf,
    /// Identity of the actual containing directory, including its mount.
    pub parent: DirectoryId,
    pub name: String,
    pub kind: Kind,
    pub stamp: Stamp,
    pub modified: i64,
    pub tags: Vec<Label>,
}

pub use crate::path_text::display_name;

impl Item {
    pub fn id(&self) -> EntryId {
        EntryId {
            parent: self.parent,
            stamp: self.stamp,
        }
    }

    pub fn into_entry(self) -> (PathBuf, EntryId) {
        let id = self.id();
        (self.path, id)
    }

    pub fn read(path: PathBuf, labels: &Lookup<'_>) -> io::Result<Self> {
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let pin = fs::File::from(openat2(
            CWD,
            dir,
            OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::PATH,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        let parent = DirectoryId::from_fd(&pin)?;
        let entry = PathBuf::from(format!("/proc/self/fd/{}", pin.as_raw_fd())).join(name);
        let item = Self::read_at(path.clone(), &entry, parent, labels)?;
        parent.verify(dir).map_err(io::Error::other)?;
        Ok(item)
    }
    fn read_at(
        path: PathBuf,
        pinned: &Path,
        parent: DirectoryId,
        labels: &Lookup<'_>,
    ) -> io::Result<Self> {
        let meta = fs::symlink_metadata(pinned)?;
        let kind = if meta.is_symlink() {
            Kind::Symlink
        } else if meta.is_dir() {
            Kind::Directory
        } else if meta.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let name = display_name(path.file_name().unwrap_or(path.as_os_str()));
        let tags = labels.tags_at(&path, pinned);
        Ok(Self {
            path,
            parent,
            name,
            kind,
            stamp: Stamp::from_metadata(&meta),
            modified: meta.mtime(),
            tags,
        })
    }
}

#[derive(Debug, Default, Clone)]
pub struct Filter {
    pub text: String,
    pub tag: Option<u64>,
    pub hidden: bool,
    pub recursive: bool,
}
#[derive(Debug, Default)]
pub struct Stats {
    pub seen: usize,
    pub matched: usize,
    pub inaccessible: usize,
}

// Order cheap names before loading metadata. In a normal directory the
// visible rows then stay in place as later batches arrive. Slow filesystems
// and very large directories must still stream, and search skips lookahead.
const NAME_LIMIT: usize = 16_384;

fn ordered_entries(
    mut entries: fs::ReadDir,
    limit: usize,
    control: &Control,
) -> Result<impl Iterator<Item = io::Result<fs::DirEntry>>, Failure> {
    let mut prefix = Vec::new();
    let start = Instant::now();
    for entry in entries.by_ref().take(limit) {
        control.check()?;
        let key = entry.as_ref().ok().map(|raw| {
            let name = raw.file_name();
            let directory = raw.file_type().is_ok_and(|kind| kind.is_dir());
            (!directory, display_name(&name).to_lowercase(), name)
        });
        prefix.push((key, entry));
        if start.elapsed() >= Duration::from_millis(40) {
            break;
        }
    }
    prefix.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    control.check()?;
    Ok(prefix.into_iter().map(|(_, raw)| raw).chain(entries))
}

const DIR_FLAGS: OFlags = OFlags::DIRECTORY.union(OFlags::CLOEXEC).union(OFlags::PATH);

/// One short-lived pin for subscribing, enumerating and identifying the
/// visible directory. Never retain it in an idle tab or change watcher.
pub struct Directory<'a> {
    root: &'a Path,
    anchor: fs::File,
    id: DirectoryId,
    inventory: Option<&'a Inventory>,
}

impl<'a> Directory<'a> {
    fn pin(path: &'a Path) -> Result<Self, Failure> {
        let anchor = fs::File::from(
            openat2(
                CWD,
                path,
                DIR_FLAGS,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .map_err(io::Error::from)?,
        );
        Ok(Self {
            root: path,
            id: DirectoryId::from_fd(&anchor)?,
            anchor,
            inventory: None,
        })
    }

    pub fn open(place: &'a Place, inventory: &'a Inventory) -> Result<Self, Failure> {
        Self::open_expected(place, inventory, None)
    }

    /// Before a background reload, compare the newly opened descriptor with
    /// the directory that was visible. A matching path alone is insufficient.
    pub fn open_expected(
        place: &'a Place,
        inventory: &'a Inventory,
        expected: Option<DirectoryId>,
    ) -> Result<Self, Failure> {
        let path = place.path().ok_or(Failure::InvalidName)?;
        if !inventory.online(place) || !inventory.mounts_current() {
            return Err(Failure::MountChanged);
        }
        let mut directory = match expected {
            Some(id) => Self::reopen(path, id)?,
            None => Self::pin(path)?,
        };
        directory.inventory = Some(inventory);
        directory.verify()?;
        Ok(directory)
    }

    /// Check a previous identity against the new descriptor before reading entries.
    pub fn reopen(path: &'a Path, expected: DirectoryId) -> Result<Self, Failure> {
        let dir = Self::pin(path)?;
        if dir.id != expected {
            return Err(Failure::Changed);
        }
        Ok(dir)
    }

    pub fn file(&self) -> &fs::File {
        &self.anchor
    }

    pub fn id(&self) -> DirectoryId {
        self.id
    }

    pub fn verify(&self) -> Result<(), Failure> {
        self.id.verify(self.root)?;
        self.check_mount(self.root, self.id)
    }

    fn check_mount(&self, path: &Path, id: DirectoryId) -> Result<(), Failure> {
        if self
            .inventory
            .is_some_and(|inv| !inv.matches_mount(path, id))
        {
            return Err(Failure::MountChanged);
        }
        Ok(())
    }

    pub fn entry(&self, name: &std::ffi::OsStr, labels: &Lookup<'_>) -> io::Result<Item> {
        if Path::new(name).file_name() != Some(name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", self.anchor.as_raw_fd())).join(name);
        Item::read_at(self.root.join(name), &pinned, self.id, labels)
    }

    pub fn scan(
        &self,
        filter: &Filter,
        catalog: &Catalog,
        control: &Control,
        mut emit: impl FnMut(Vec<Item>) -> bool,
    ) -> Result<Stats, Failure> {
        let root = self.root;
        let anchor = &self.anchor;
        let search = filter.text.to_lowercase();
        let mut visits = HashSet::new();
        let mut pending = vec![PathBuf::new()];
        let mut stats = Stats::default();
        let labels = catalog.lookup();
        let mut batch = Vec::with_capacity(64);
        let mut last = Instant::now();
        control.check()?;
        while let Some(relative) = pending.pop() {
            control.check()?;
            let first = relative.as_os_str().is_empty();
            let dir = if first {
                root.to_owned()
            } else {
                root.join(&relative)
            };
            let result = (|| {
                let pin = if first {
                    anchor.try_clone()?
                } else {
                    fs::File::from(openat2(
                        anchor,
                        &relative,
                        DIR_FLAGS,
                        Mode::empty(),
                        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                    )?)
                };
                let meta = pin.metadata()?;
                if !visits.insert((meta.dev(), meta.ino())) {
                    return Ok(None);
                }
                let identity = DirectoryId::from_fd(&pin)?;
                Ok::<_, io::Error>(Some((pin, identity)))
            })();
            let (pin, identity) = match result {
                Ok(Some(entries)) => entries,
                Ok(None) => continue,
                Err(e) if first => return Err(e.into()),
                Err(_) => {
                    stats.inaccessible += 1;
                    continue;
                }
            };
            self.check_mount(&dir, identity)?;
            let entries = match fs::read_dir(format!("/proc/self/fd/{}", pin.as_raw_fd())) {
                Ok(entries) => entries,
                Err(e) if first => return Err(e.into()),
                Err(_) => {
                    stats.inaccessible += 1;
                    continue;
                }
            };
            let limit = if filter.recursive { 0 } else { NAME_LIMIT };
            let entries = ordered_entries(entries, limit, control)?;
            if !filter.recursive {
                last = Instant::now();
            }
            for raw in entries {
                control.check()?;
                let Ok(raw) = raw else {
                    stats.inaccessible += 1;
                    continue;
                };
                let name = raw.file_name();
                if !filter.hidden && name.as_bytes().starts_with(b".") {
                    continue;
                }
                stats.seen += 1;
                if filter.recursive && raw.file_type().is_ok_and(|t| t.is_dir()) {
                    pending.push(relative.join(&name))
                }
                if !search.is_empty() && !display_name(&name).to_lowercase().contains(&search) {
                    continue;
                }
                let Ok(item) = Item::read_at(dir.join(&name), &raw.path(), identity, &labels)
                else {
                    stats.inaccessible += 1;
                    continue;
                };
                if filter
                    .tag
                    .is_some_and(|id| !item.tags.iter().any(|label| label.id == id))
                {
                    continue;
                }
                stats.matched += 1;
                batch.push(item);
                if batch.len() >= if stats.matched <= 64 { 64 } else { 256 }
                    || last.elapsed() >= Duration::from_millis(40)
                {
                    control.check()?;
                    identity.verify(&dir)?;
                    self.check_mount(&dir, identity)?;
                    if !emit(std::mem::take(&mut batch)) {
                        return Err(Failure::Cancelled);
                    }
                    identity.verify(&dir)?;
                    last = Instant::now()
                }
            }
            identity.verify(&dir)?;
        }
        control.check()?;
        self.verify()?;
        if !batch.is_empty() && !emit(batch) {
            return Err(Failure::Cancelled);
        }
        Ok(stats)
    }
}

pub fn scan(
    root: &Path,
    filter: &Filter,
    catalog: &Catalog,
    control: &Control,
    emit: impl FnMut(Vec<Item>) -> bool,
) -> Result<Stats, Failure> {
    control.check()?;
    Directory::pin(root)?.scan(filter, catalog, control, emit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_device_names_alone_cannot_authorize_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let place = Place::folder(tmp.path());
        for inventory in [
            Inventory::default(),
            Inventory::unavailable(),
            Inventory::parse(br#"{"blockdevices":[]}"#).unwrap(),
        ] {
            assert!(matches!(
                Directory::open(&place, &inventory),
                Err(Failure::MountChanged)
            ));
        }
    }

    #[test]
    fn change_batches_stay_with_the_subscribed_parent_and_reject_path_components() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("one");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), "first").unwrap();
        let id = DirectoryId::read(&root).unwrap();
        let directory = Directory::reopen(&root, id).unwrap();
        fs::rename(&root, tmp.path().join("old")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), "other contents").unwrap();
        let catalog = Catalog::default();
        let labels = catalog.lookup();
        assert_eq!(
            directory
                .entry("file".as_ref(), &labels)
                .unwrap()
                .stamp
                .length,
            5
        );
        for name in ["", ".", "..", "../one/file", "/file", "file/"] {
            assert_eq!(
                directory.entry(name.as_ref(), &labels).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(directory.verify().is_err());
        assert!(matches!(
            Directory::reopen(&root, id),
            Err(Failure::Changed)
        ));
    }

    #[test]
    fn read_ahead_keeps_the_unread_tail_and_honors_cancellation() {
        let d = tempfile::tempdir().unwrap();
        for name in ["x", "C", "c", "d", "a", "z"] {
            fs::write(d.path().join(name), "").unwrap();
        }
        let control = Control::default();
        let open = || fs::read_dir(d.path()).unwrap();
        let original: Vec<_> = open().map(|e| e.unwrap().file_name()).collect();
        for limit in [0, 3, NAME_LIMIT] {
            let mut expected = original.clone();
            let end = limit.min(expected.len());
            expected[..end].sort_by_key(|n| (display_name(n).to_lowercase(), n.clone()));
            let actual: Vec<_> = ordered_entries(open(), limit, &control)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(actual, expected);
        }
        control.cancel();
        assert!(matches!(
            ordered_entries(open(), NAME_LIMIT, &control),
            Err(Failure::Cancelled)
        ));
    }
}
