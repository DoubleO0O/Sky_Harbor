//! Stage files by opening non-following descriptors and checking every byte of
//! each new regular file. A symlink is always transferred as link text.
#[cfg(test)]
mod published_tests;
mod sync;

use self::sync::FileSync;
use super::{
    Control, Failure, Stamp, attributes, exclusive_rename,
    pin::{Parent, Stage, descriptor},
};
use rustix::fs::{AtFlags, CWD, OFlags, StatxFlags, statx};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
};

const BLOCK: usize = 256 * 1024;
const MAX_DEPTH: usize = 256;
// Bound both open handles and unverified data. The filesystem can coalesce
// writes to the same journal transaction without weakening individual fsyncs.
const PENDING_FILES: usize = 32;

fn mount_id(path: &Path) -> Result<u64, Failure> {
    let info = statx(
        CWD,
        path,
        AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
        StatxFlags::MNT_ID,
    )
    .map_err(io::Error::from)?;
    if !StatxFlags::from_bits_retain(info.stx_mask).contains(StatxFlags::MNT_ID) {
        return Err(Failure::Unsupported);
    }
    Ok(info.stx_mnt_id)
}

struct Entry {
    relative: PathBuf,
    source: Stamp,
    source_links: u64,
    copy: Stamp,
    is_dir: bool,
    hash: Option<[u8; 32]>,
}

/// Only the root is renamed at publication. From the first observation of
/// its new name, even the root must keep its complete generation (ctime too).
struct Published<'a> {
    path: &'a Path,
    root: Stamp,
}

impl Published<'_> {
    fn checked_path(&self, entry: &Entry) -> Result<PathBuf, Failure> {
        let path = resolve(self.path, &entry.relative);
        let expected = if entry.relative.as_os_str().is_empty() {
            self.root
        } else {
            entry.copy
        };
        if Stamp::read(&path)? != expected {
            return Err(Failure::Changed);
        }
        Ok(path)
    }
}

/// Only our own unlink may advance the generation of a remaining alias.
/// Hold that inode across the unlink and remember its new stamp and link count.
#[derive(Default)]
struct RetiredFiles {
    remaining: HashMap<(u64, u64), (Stamp, u64)>,
    buffer: Vec<u8>,
}

impl RetiredFiles {
    fn remove(
        &mut self,
        entry: &Entry,
        origin: &Path,
        published: &Published<'_>,
    ) -> Result<(), Failure> {
        let key = (entry.source.device, entry.source.inode);
        let root = entry.relative.as_os_str().is_empty();
        let meta = fs::symlink_metadata(origin)?;
        let node = Stamp::from_metadata(&meta);
        let (expected, links) = self
            .remaining
            .remove(&key)
            .unwrap_or((entry.source, entry.source_links));
        let matches = if root {
            expected.same_after_rename(node)
        } else {
            expected == node
        };
        if !matches || meta.nlink() != links {
            return Err(Failure::Changed);
        }

        if links > 1 {
            let pinned = open_input(origin, node)?;
            published.checked_path(entry)?;
            node.verify(origin)?;
            fs::remove_file(origin)?;
            let after = pinned.metadata()?;
            let stamp = Stamp::from_metadata(&after);
            if !node.same_after_rename(stamp) || after.nlink() != links - 1 {
                return Err(Failure::Changed);
            }
            self.remaining.insert(key, (stamp, links - 1));
            return Ok(());
        }

        // A root rename or an earlier unlink can mask a concurrent write in
        // ctime, even when the writer restored mtime. Before losing the last
        // name, compare the bytes with the digest captured during staging.
        if (root || entry.source_links > 1)
            && let Some(hash) = entry.hash
        {
            // Do not chase an appending writer during the committed cleanup.
            let mut input = open_input(origin, node)?.take(node.length.saturating_add(1));
            self.buffer.resize(BLOCK, 0);
            if read_digest(&mut input, &Control::default(), &mut self.buffer)? != hash {
                return Err(Failure::Changed);
            }
        }
        published.checked_path(entry)?;
        node.verify(origin)?;
        fs::remove_file(origin)?;
        Ok(())
    }
}

struct LinkGroup {
    first: PathBuf,
    stamp: Stamp,
    hash: [u8; 32],
    count: u64,
    expected: u64,
}

#[derive(Default)]
pub(super) struct Manifest {
    entries: Vec<Entry>,
    directories: HashSet<(u64, u64)>,
    pub bytes: u64,
}

fn open_input(path: &Path, expected: Stamp) -> Result<File, Failure> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || Stamp::from_metadata(&m) != expected {
        return Err(Failure::Changed);
    }
    Ok(f)
}

pub fn sha256(path: &Path, control: &Control) -> Result<[u8; 32], Failure> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_file() {
        return Err(Failure::Unsupported);
    }
    let expected = Stamp::from_metadata(&m);
    let mut file = open_input(path, expected)?;
    let hash = read_digest(&mut file, control, &mut vec![0; BLOCK])?;
    expected.verify(path)?;
    Ok(hash)
}

fn read_digest(
    file: &mut impl Read,
    control: &Control,
    buffer: &mut [u8],
) -> Result<[u8; 32], Failure> {
    let mut h = Sha256::new();
    loop {
        control.check()?;
        let n = match file.read(buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if n == 0 {
            break;
        }
        h.update(&buffer[..n]);
    }
    Ok(h.finalize().into())
}

struct PendingFile {
    file: File,
    path: PathBuf,
    stamp: Stamp,
    digest: [u8; 32],
}

impl Manifest {
    pub fn build(
        source: &Path,
        staging: &mut Stage,
        moving: bool,
        control: &Control,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Self, Failure> {
        let device = Stamp::read(source)?.device;
        let mut journal = Self::default();
        let dest = staging.payload();
        let mut work = Traversal {
            root: &dest,
            mount: mount_id(source)?,
            staging,
            moving,
            links: HashMap::new(),
            device,
            control,
            progress,
            buffer: vec![0; BLOCK],
            pending: Vec::with_capacity(PENDING_FILES),
            sync: FileSync::new(control),
        };
        work.stage(&mut journal, source, &dest, 0)?;
        work.verify_files()?;
        work.finish_links(&mut journal, &dest)?;
        Ok(journal)
    }
    pub fn root_digest(&self) -> Option<[u8; 32]> {
        self.entries.last().and_then(|e| e.hash)
    }
    pub fn into_generations(self) -> HashMap<PathBuf, (Stamp, Stamp)> {
        self.entries
            .into_iter()
            .map(|e| (e.relative, (e.source, e.copy)))
            .collect()
    }
    fn publication<'a>(&self, path: &'a Path) -> Result<Published<'a>, Failure> {
        let root = Stamp::read(path)?;
        // Entries are postorder. Only the root can acquire a new ctime here.
        if !self
            .entries
            .last()
            .is_some_and(|e| e.relative.as_os_str().is_empty() && e.copy.same_after_rename(root))
        {
            return Err(Failure::Changed);
        }
        Ok(Published { path, root })
    }
    pub fn check_published(&self, destination: &Path) -> Result<Stamp, Failure> {
        let published = self.publication(destination)?;
        for entry in &self.entries {
            published.checked_path(entry)?;
        }
        Ok(published.root)
    }
    pub fn check_stage(&self, payload: &Path, control: &Control) -> Result<(), Failure> {
        for entry in &self.entries {
            control.check()?;
            entry.copy.verify(&resolve(payload, &entry.relative))?;
        }
        Ok(())
    }

    /// Verify the inventory including directory generations immediately before publication.
    pub fn check_source(&self, source: &Path, control: &Control) -> Result<(), Failure> {
        for entry in &self.entries {
            control.check()?;
            entry.source.verify(&resolve(source, &entry.relative))?;
        }
        Ok(())
    }

    /// No source item is removed until the entire published inventory was checked.
    /// The cleanup pass is non-recursive and cannot delete an unlisted child.
    pub fn retire(
        &self,
        source: &Path,
        destination: &Path,
        from: &Parent,
        to: &Parent,
        control: &Control,
    ) -> Result<Stamp, Failure> {
        self.check_source(source, control)?;
        let published = self.verify_move_target(destination, control)?;
        self.retire_verified(source, &published, from, to, control)?;
        Ok(published.root)
    }

    fn verify_move_target<'a>(
        &self,
        destination: &'a Path,
        control: &Control,
    ) -> Result<Published<'a>, Failure> {
        let published = self.publication(destination)?;
        for entry in &self.entries {
            control.check()?;
            let target = published.checked_path(entry)?;
            if let Some(hash) = entry.hash
                && sha256(&target, control)? != hash
            {
                return Err(Failure::Verification);
            }
        }
        Ok(published)
    }

    fn retire_verified(
        &self,
        source: &Path,
        published: &Published<'_>,
        from: &Parent,
        to: &Parent,
        control: &Control,
    ) -> Result<(), Failure> {
        self.check_source(source, control)?;
        let holding = Stage::new(from, ".sky-harbor-retired-")?;
        let retired = holding.payload();
        from.verify()?;
        to.verify()?;
        holding.verify()?;
        control.check()?;
        // The entire tree has been published, read back and synced. Commit
        // removal in one same-directory rename. Cancellation never removes a
        // subset of children from a still-visible source tree.
        exclusive_rename(source, &retired)?;
        let recovery = || Failure::Recovery {
            path: holding.visible.join("payload"),
        };
        let validate = || -> Result<(), Failure> {
            for entry in &self.entries {
                let at = resolve(&retired, &entry.relative);
                let actual = Stamp::read(&at)?;
                let valid = if entry.relative.as_os_str().is_empty() {
                    entry.source.same_after_rename(actual)
                } else {
                    actual == entry.source
                };
                if !valid {
                    return Err(Failure::Changed);
                }
                published.checked_path(entry)?;
            }
            to.verify()?;
            from.verify()?;
            holding.sync()?;
            from.sync()?;
            Ok(())
        };
        if let Err(err) = validate() {
            exclusive_rename(&retired, source).map_err(|_| recovery())?;
            from.sync()?;
            return Err(err);
        }
        Self::clear_retired(&self.entries, &holding, published).map_err(|_| recovery())
    }

    fn clear_retired<'a>(
        entries: impl IntoIterator<Item = &'a Entry>,
        holding: &Stage,
        published: &Published<'_>,
    ) -> Result<(), Failure> {
        // No interruptible work past this point. The stage owns only the
        // explicitly verified manifest. Unlisted entries can never be unlinked.
        let mut files = RetiredFiles::default();
        for entry in entries {
            let (_parent, origin) = holding.pin_retired(&entry.relative)?;
            if entry.is_dir {
                published.checked_path(entry)?;
                if !entry.source.same_node(Stamp::read(&origin)?) {
                    return Err(Failure::Changed);
                }
                fs::remove_dir(&origin)?;
            } else {
                files.remove(entry, &origin, published)?;
            }
        }
        Ok(())
    }
}

fn resolve(base: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        base.to_owned()
    } else {
        base.join(relative)
    }
}

struct Traversal<'a> {
    root: &'a Path,
    mount: u64,
    staging: &'a mut Stage,
    moving: bool,
    links: HashMap<(u64, u64), LinkGroup>,
    device: u64,
    control: &'a Control,
    progress: &'a mut dyn FnMut(u64),
    buffer: Vec<u8>,
    pending: Vec<PendingFile>,
    sync: FileSync,
}

impl Traversal<'_> {
    fn verify_files(&mut self) -> Result<(), Failure> {
        self.sync.flush(&mut self.pending)?;
        for mut item in self.pending.drain(..) {
            self.control.check()?;
            item.file.rewind()?;
            if read_digest(&mut item.file, self.control, &mut self.buffer)? != item.digest {
                return Err(Failure::Verification);
            }
            // Read the descriptor that we created, and also require its name
            // to still refer to that exact generation in the private tree.
            item.stamp.verify(&item.path)?;
        }
        Ok(())
    }

    fn finish_links(&mut self, journal: &mut Manifest, root: &Path) -> Result<(), Failure> {
        if self.links.is_empty() {
            return Ok(());
        }
        for group in self.links.values_mut() {
            self.control.check()?;
            if self.moving && group.expected != group.count {
                return Err(Failure::Metadata);
            }
            // Creating an alias changes ctime. An edit that restores mtime
            // could otherwise be mistaken for our own link operation. Check
            // the bytes once per inode before accepting its final generation.
            let meta = fs::symlink_metadata(&group.first)?;
            let actual = Stamp::from_metadata(&meta);
            if !group.stamp.same_after_rename(actual)
                || meta.nlink() != group.count
                || (group.count == 1 && actual != group.stamp)
            {
                return Err(Failure::Changed);
            }
            let mut file = open_input(&group.first, actual)?.take(actual.length.saturating_add(1));
            if read_digest(&mut file, self.control, &mut self.buffer)? != group.hash {
                return Err(Failure::Verification);
            }
            actual.verify(&group.first)?;
            group.stamp = actual;
        }
        for entry in &mut journal.entries {
            self.control.check()?;
            if let Some(group) = self.links.get(&(entry.source.device, entry.source.inode)) {
                group.stamp.verify(&resolve(root, &entry.relative))?;
                entry.copy = group.stamp;
            }
        }
        Ok(())
    }
    fn stage(
        &mut self,
        journal: &mut Manifest,
        source: &Path,
        dest: &Path,
        depth: usize,
    ) -> Result<(), Failure> {
        self.control.check()?;
        let meta = fs::symlink_metadata(source)?;
        let stamp = Stamp::from_metadata(&meta);
        if depth > MAX_DEPTH || stamp.device != self.device || mount_id(source)? != self.mount {
            return Err(Failure::Unsupported);
        }
        let mut hash = None;
        let mut created = None;
        if meta.is_symlink() {
            let text = fs::read_link(source)?;
            symlink(&text, dest)?;
            self.staging.track(dest, Stamp::read(dest)?, false)?;
            if fs::read_link(dest)? != text {
                return Err(Failure::Verification);
            }
            attributes::link(source, &meta, dest, self.moving)?;
        } else if meta.is_dir() {
            if !journal.directories.insert((meta.dev(), meta.ino())) {
                return Err(Failure::Unsupported);
            }
            let input = OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
                .open(source)?;
            if Stamp::from_metadata(&input.metadata()?) != stamp {
                return Err(Failure::Changed);
            }
            fs::create_dir(dest)?;
            self.staging.track(dest, Stamp::read(dest)?, true)?;
            let mut planned = 0usize;
            // Keep the original directory pinned across progress callbacks.
            // A replacement named like it cannot redirect subsequent reads.
            for entry in fs::read_dir(descriptor(&input))? {
                self.control.check()?;
                let entry = entry?;
                self.stage(
                    journal,
                    &entry.path(),
                    &dest.join(entry.file_name()),
                    depth + 1,
                )?;
                planned += 1;
            }
            // A directory is never committed before all its file contents.
            self.verify_files()?;
            let mut staged = 0usize;
            for entry in fs::read_dir(dest)? {
                self.control.check()?;
                entry?;
                staged += 1;
            }
            if staged != planned {
                return Err(Failure::Changed);
            }
            let f = OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
                .open(dest)?;
            attributes::apply(&input, &meta, &f, self.moving)?;
            f.sync_all()?;
            created = Some(Stamp::from_metadata(&f.metadata()?));
        } else if meta.is_file()
            && let Some(group) = self.links.get_mut(&(meta.dev(), meta.ino()))
        {
            if !group.stamp.same_after_rename(Stamp::read(&group.first)?)
                || meta.nlink() != group.expected
            {
                return Err(Failure::Changed);
            }
            fs::hard_link(&group.first, dest).map_err(|_| Failure::Metadata)?;
            self.staging.track(dest, Stamp::read(dest)?, false)?;
            group.count += 1;
            hash = Some(group.hash);
        } else if meta.is_file() {
            let mut input = open_input(source, stamp)?;
            let mut output = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dest)?;
            self.staging
                .track(dest, Stamp::from_metadata(&output.metadata()?), false)?;
            let mut digest = Sha256::new();
            let mut copied = 0u64;
            loop {
                self.control.check()?;
                let n = match input.read(&mut self.buffer) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => other?,
                };
                if n == 0 {
                    break;
                }
                copied += n as u64;
                if copied > stamp.length {
                    return Err(Failure::Changed);
                }
                output.write_all(&self.buffer[..n])?;
                digest.update(&self.buffer[..n]);
                journal.bytes += n as u64;
                (self.progress)(journal.bytes);
            }
            self.control.check()?;
            if copied != stamp.length || stamp != Stamp::from_metadata(&input.metadata()?) {
                return Err(Failure::Changed);
            }
            let expected: [u8; 32] = digest.finalize().into();
            attributes::apply(&input, &meta, &output, self.moving)?;
            let written = Stamp::from_metadata(&output.metadata()?);
            created = Some(written);
            self.pending.push(PendingFile {
                file: output,
                path: dest.to_owned(),
                stamp: written,
                digest: expected,
            });
            // A hard-link operation changes ctime; finish the first member
            // before creating any aliases. Never defer large-file readback.
            if self.pending.len() == PENDING_FILES || copied > BLOCK as u64 || meta.nlink() > 1 {
                self.verify_files()?;
            }
            if meta.nlink() > 1 {
                self.links.insert(
                    (meta.dev(), meta.ino()),
                    LinkGroup {
                        first: dest.to_owned(),
                        stamp: written,
                        hash: expected,
                        count: 1,
                        expected: meta.nlink(),
                    },
                );
            }
            hash = Some(expected);
        } else {
            return Err(Failure::Unsupported);
        }
        stamp.verify(source)?;
        let copy = Stamp::read(dest)?;
        if created.is_some_and(|expected| copy != expected) {
            return Err(Failure::Changed);
        }
        journal.entries.push(Entry {
            relative: dest
                .strip_prefix(self.root)
                .map_err(|_| Failure::Changed)?
                .to_path_buf(),
            source: stamp,
            source_links: meta.nlink(),
            copy,
            hash,
            is_dir: meta.is_dir(),
        });
        Ok(())
    }
}
