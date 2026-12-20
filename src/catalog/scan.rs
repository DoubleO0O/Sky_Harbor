//! Streaming traversal for local directories. No symlink descent, no file content indexing.
use super::{Catalog, Label, Lookup};
use crate::fs_ops::{Control, DirectoryId, Failure, Stamp};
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

pub fn scan(
    root: &Path,
    filter: &Filter,
    catalog: &Catalog,
    control: &Control,
    mut emit: impl FnMut(Vec<Item>) -> bool,
) -> Result<Stats, Failure> {
    let search = filter.text.to_lowercase();
    let mut visits = HashSet::new();
    let mut pending = vec![PathBuf::new()];
    let mut stats = Stats::default();
    let labels = catalog.lookup();
    let mut batch = Vec::with_capacity(64);
    let mut last = Instant::now();
    control.check()?;
    let flags = OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::PATH;
    let anchor = fs::File::from(
        openat2(CWD, root, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS)
            .map_err(io::Error::from)?,
    );
    let boundary = DirectoryId::from_fd(&anchor)?;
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
                    &anchor,
                    &relative,
                    flags,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                )?)
            };
            let meta = pin.metadata()?;
            if !visits.insert((meta.dev(), meta.ino())) {
                return Ok(None);
            }
            let identity = DirectoryId::from_fd(&pin)?;
            let entries = fs::read_dir(format!("/proc/self/fd/{}", pin.as_raw_fd()))?;
            Ok::<_, io::Error>(Some((pin, identity, entries)))
        })();
        let (_pin, identity, entries) = match result {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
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
            let Ok(item) = Item::read_at(dir.join(&name), &raw.path(), identity, &labels) else {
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
    boundary.verify(root)?;
    if !batch.is_empty() && !emit(batch) {
        return Err(Failure::Cancelled);
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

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
