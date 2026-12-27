//! Live color filters. A saved path can be absent or point at a substitute.
//! Subscribe before checking its identity, including for absent file names.
use super::{Catalog, scan::Item};
use crate::fs_ops::{Control, DirectoryId, Failure};
use rustix::fs::{
    CWD, Mode, OFlags, ResolveFlags,
    inotify::{self, CreateFlags, ReadFlags as R, WatchFlags as W},
    openat2,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
};

const MAX_DIRS: usize = 256;
const MAX_NAMES: usize = 4096;
const MAX_DEPTH: usize = 64;

pub struct Watch {
    fd: OwnedFd,
    names: BTreeMap<i32, BTreeSet<OsString>>,
}

impl AsRawFd for Watch {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Watch {
    fn new() -> rustix::io::Result<Self> {
        Ok(Self {
            fd: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?,
            names: BTreeMap::new(),
        })
    }

    fn register(&self, path: &Path, children: bool) -> Option<i32> {
        let pin = openat2(
            CWD,
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .ok()?;
        let pin = std::fs::File::from(pin);
        let identity = DirectoryId::from_fd(&pin).ok()?;
        let mut mask = W::ONLYDIR | W::MASK_ADD | W::MOVE_SELF | W::DELETE_SELF;
        if children {
            mask |= W::CREATE | W::DELETE | W::MOVE | W::ATTRIB | W::CLOSE_WRITE;
        }
        // An ancestor can also be a parent. Never replace an existing mask.
        let wd = inotify::add_watch(&self.fd, format!("/proc/self/fd/{}", pin.as_raw_fd()), mask)
            .ok()?;
        identity.verify(path).ok()?;
        Some(wd)
    }

    // Consume at most one buffer per dispatch, even in a busy directory.
    pub fn changed(&self) -> rustix::io::Result<bool> {
        let mut bytes = [MaybeUninit::uninit(); 16_384];
        let mut events = inotify::Reader::new(&self.fd, &mut bytes);
        loop {
            let event = match events.next() {
                Ok(event) => event,
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => return Ok(false),
                Err(e) => return Err(e),
            };
            if event.events().intersects(
                R::MOVE_SELF | R::DELETE_SELF | R::UNMOUNT | R::IGNORED | R::QUEUE_OVERFLOW,
            ) || event.file_name().is_none_or(|name| {
                self.names
                    .get(&event.wd())
                    .is_some_and(|names| names.contains(OsStr::from_bytes(name.to_bytes())))
            }) {
                return Ok(true);
            }
            if events.is_buffer_empty() {
                return Ok(false);
            }
        }
    }
}

#[derive(Default)]
struct Roots {
    // A failed subscription is remembered too, to bound retries per scan.
    dirs: BTreeMap<PathBuf, Option<(i32, bool)>>,
    count: usize,
}

impl Roots {
    fn add(&mut self, watch: &mut Watch, path: &Path, control: &Control) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        if self.count >= MAX_NAMES || !path.is_absolute() {
            return false;
        }
        self.count += 1;
        let mut complete = true;
        let mut wanted = Some(name);
        for (depth, dir) in parent.ancestors().enumerate() {
            if control.is_cancelled() || depth >= MAX_DEPTH {
                return false;
            }
            let children = wanted.is_some();
            let record = match self.dirs.get(dir) {
                Some(Some((wd, active))) if !children || *active => Some((*wd, *active)),
                Some(None) => None,
                _ => {
                    if self.dirs.len() >= MAX_DIRS && !self.dirs.contains_key(dir) {
                        return false;
                    }
                    let value = watch.register(dir, children).map(|wd| (wd, children));
                    self.dirs.insert(dir.to_owned(), value);
                    value
                }
            };
            match (record, wanted) {
                (Some((wd, _)), Some(key)) => {
                    watch.names.entry(wd).or_default().insert(key.to_owned());
                    wanted = None;
                }
                (None, _) => {
                    // If a parent vanished, watch its raw name in the nearest
                    // accessible ancestor. Never traverse a substitute symlink.
                    complete = false;
                    if children {
                        wanted = dir.file_name();
                    }
                }
                _ => (),
            }
        }
        complete
    }
}

pub struct Report {
    pub watch: Option<Watch>,
    pub incomplete: bool,
    pub skipped: usize,
}

/// Read a label on the listing worker. A failed or exhausted watch never
/// discards readable rows, and a path alone never authorizes a row.
pub fn scan(
    catalog: &Catalog,
    id: u64,
    exclude: &Path,
    control: &Control,
    mut emit: impl FnMut(Item) -> bool,
) -> Result<Report, Failure> {
    control.check()?;
    let lookup = catalog.lookup();
    let mut watch = Watch::new().ok();
    let mut roots = Roots::default();
    let mut incomplete = false;
    let mut skipped = 0;
    for entry in &catalog.entries.rows {
        control.check()?;
        if !entry.tags.contains(&id) || entry.path.starts_with(exclude) {
            continue;
        }
        if !watch
            .as_mut()
            .is_some_and(|w| roots.add(w, &entry.path, control))
        {
            incomplete = true;
        }
        control.check()?;
        // Use the same pinned parent and identity lookup as a directory row.
        // Missing or replaced bindings stay dormant until the original returns.
        match Item::read(entry.path.clone(), &lookup) {
            Ok(item) if item.tags.iter().any(|tag| tag.id == id) => {
                if !item
                    .id()
                    .inspect(&entry.path, super::Identity::read)
                    .is_ok_and(|value| value == entry.identity)
                {
                    skipped += 1;
                    continue;
                }
                if !emit(item) {
                    return Err(Failure::Cancelled);
                }
            }
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => skipped += 1,
        }
    }
    control.check()?;
    Ok(Report {
        watch: watch.filter(|w| !w.names.is_empty()),
        incomplete,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn listing(c: &Catalog, root: &Path) -> (Vec<PathBuf>, Report) {
        let mut paths = Vec::new();
        let report = scan(c, 1, &root.join("trash"), &Control::default(), |item| {
            assert!(item.tags.iter().any(|label| label.id == 1));
            paths.push(item.path);
            true
        })
        .unwrap();
        (paths, report)
    }

    #[test]
    fn detects_same_name_swaps_and_only_restores_the_original() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let original = root.join(OsStr::from_bytes(b"doc\xff"));
        let same_display = root.join(OsStr::from_bytes(b"doc\xfe"));
        let saved = root.join("saved");
        let swap = root.join("incoming");
        fs::write(&original, b"original").unwrap();
        let mut c = Catalog::default();
        c.set_many(std::slice::from_ref(&original), 1, true)
            .unwrap();
        let (paths, report) = listing(&c, root);
        assert_eq!(paths, std::slice::from_ref(&original));
        assert!(!report.incomplete);
        let watch = report.watch.unwrap();
        fs::write(same_display, b"other").unwrap();
        fs::write(&swap, b"incoming").unwrap();
        assert!(!watch.changed().unwrap());
        fs::rename(&original, &saved).unwrap();
        fs::rename(&swap, &original).unwrap();
        assert!(watch.changed().unwrap());
        let (paths, report) = listing(&c, root);
        assert!(paths.is_empty());
        assert_eq!(report.skipped, 0);
        let dormant = report.watch.unwrap();
        assert!(!dormant.changed().unwrap());
        fs::rename(&saved, &original).unwrap();
        assert!(dormant.changed().unwrap());
        // Some filesystems only have change time. A rename there can
        // conservatively expire the label on the original as well.
        assert_eq!(listing(&c, root).0, c.paths(1).collect::<Vec<_>>());
        assert_eq!(fs::read(original).unwrap(), b"original");
    }

    #[test]
    fn watches_both_an_ancestor_and_its_own_tracked_children() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("parent");
        let branch = dir.join("sub");
        fs::create_dir_all(&branch).unwrap();
        let file = branch.join("name");
        let peer = dir.join("sibling");
        fs::write(&file, b"data").unwrap();
        fs::write(&peer, b"peer").unwrap();
        let mut c = Catalog::default();
        c.set_many(&[file.clone(), peer.clone()], 1, true).unwrap();
        let (items, report) = listing(&c, root);
        assert_eq!(items.len(), 2);
        assert!(!report.incomplete);
        let watch = report.watch.unwrap();
        fs::write(dir.join("name"), b"wrong parent").unwrap();
        fs::write(branch.join("sibling"), b"wrong parent").unwrap();
        assert!(!watch.changed().unwrap());
        fs::write(&peer, b"edited").unwrap();
        assert!(watch.changed().unwrap());
        let watch = listing(&c, root).1.watch.unwrap();
        fs::rename(&dir, root.join("renamed")).unwrap();
        assert!(watch.changed().unwrap());
        symlink(root.join("renamed"), &dir).unwrap();
        let (items, report) = listing(&c, root);
        assert!(items.is_empty() && report.incomplete);
        let fallback = report.watch.unwrap();
        fs::write(root.join("renamed/sub/name"), b"unrelated change").unwrap();
        assert!(!fallback.changed().unwrap());
        fs::remove_file(dir).unwrap();
        assert!(fallback.changed().unwrap());
    }

    #[test]
    fn observes_a_missing_subtree_returning_to_its_original_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let folder = root.join(OsStr::from_bytes(b"dir\xff"));
        let parent = folder.join("sub");
        let original = parent.join("name");
        fs::create_dir_all(&parent).unwrap();
        fs::write(&original, b"kept").unwrap();
        let mut c = Catalog::default();
        c.set_many(std::slice::from_ref(&original), 1, true)
            .unwrap();
        let away = root.join("away");
        fs::rename(&folder, &away).unwrap();
        let (rows, report) = listing(&c, root);
        assert!(rows.is_empty() && report.incomplete);
        let watcher = report.watch.unwrap();
        assert_eq!(watcher.names.len(), 1);
        fs::create_dir(root.join(OsStr::from_bytes(b"dir\xfe"))).unwrap();
        assert!(!watcher.changed().unwrap());
        fs::rename(&away, &folder).unwrap();
        assert!(watcher.changed().unwrap());
        let (rows, report) = listing(&c, root);
        assert!(!report.incomplete);
        assert_eq!(rows, vec![original]);
    }

    #[test]
    fn listens_before_emitting_and_skips_trash_other_tags_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let trash = root.join("trash");
        fs::create_dir(&trash).unwrap();
        let tracked = root.join("wanted");
        let other = root.join("other");
        let removed = trash.join("recycled");
        for p in [&tracked, &other, &removed] {
            fs::write(p, b"before").unwrap();
        }
        let mut c = Catalog::default();
        c.set_many(&[tracked.clone(), removed.clone()], 1, true)
            .unwrap();
        c.set_many(std::slice::from_ref(&other), 2, true).unwrap();
        let control = Control::default();
        let watch = listing(&c, root).1.watch.unwrap();
        fs::write(other, b"after").unwrap();
        fs::write(removed, b"after").unwrap();
        assert!(!watch.changed().unwrap());
        let report = scan(&c, 1, &trash, &control, |item| {
            assert_eq!(item.path, tracked);
            fs::remove_file(&tracked).unwrap();
            true
        })
        .unwrap();
        assert!(report.watch.unwrap().changed().unwrap());
        control.cancel();
        assert!(matches!(
            scan(&c, 1, &trash, &control, |_| panic!()),
            Err(Failure::Cancelled)
        ));
    }

    #[test]
    fn bounded_subscriptions_do_not_discard_rows() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let first = root.join("file");
        fs::write(&first, b"data").unwrap();
        let mut roots = Roots {
            count: MAX_NAMES - 1,
            ..Roots::default()
        };
        let mut watch = Watch::new().unwrap();
        let control = Control::default();
        assert!(roots.add(&mut watch, &first, &control));
        assert!(!roots.add(&mut watch, &root.join("next"), &control));
        assert_eq!(watch.names.len(), 1);
        let mut c = Catalog::default();
        c.set_many(std::slice::from_ref(&first), 1, true).unwrap();
        let nested = (0..MAX_DEPTH).fold(root.to_owned(), |base, _| base.join("d"));
        fs::create_dir_all(&nested).unwrap();
        let second = nested.join("next");
        fs::write(&second, b"kept").unwrap();
        c.set_many(std::slice::from_ref(&second), 1, true).unwrap();
        let (rows, report) = listing(&c, root);
        assert!(report.incomplete);
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&first) && rows.contains(&second));
        assert!(matches!(
            scan(&c, 1, &root.join("trash"), &control, |_| false),
            Err(Failure::Cancelled)
        ));
    }
}
