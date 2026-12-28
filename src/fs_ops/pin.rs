//! Keep kernel references to both parents until the operation returns.
//! A path replaced after validation cannot redirect staging or its cleanup.
use super::{Failure, Stamp, child, sync_directory};
use rustix::fs::{
    AtFlags, CWD, Mode, OFlags, ResolveFlags, StatxFlags, mkdirat, openat, openat2, statx, unlinkat,
};
use std::{
    fs::{self, File},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

const DIR_FLAGS: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryId {
    device: u64,
    inode: u64,
    pub(crate) mount: u64,
    unique_mount: Option<u64>,
    birth: Option<(i64, u32)>,
}
impl DirectoryId {
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::open(path).map(|(_, id)| id)
    }
    pub(crate) fn open(path: &Path) -> io::Result<(File, Self)> {
        let file = File::from(openat2(
            CWD,
            path,
            DIR_FLAGS,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        let id = Self::from_fd(&file)?;
        Ok((file, id))
    }
    pub(crate) fn from_fd(file: &File) -> io::Result<Self> {
        let stamp = Stamp::from_metadata(&file.metadata()?);
        let x = statx(
            file,
            "",
            AtFlags::EMPTY_PATH,
            StatxFlags::MNT_ID | StatxFlags::BTIME,
        )?;
        let mask = StatxFlags::from_bits_retain(x.stx_mask);
        if !mask.contains(StatxFlags::MNT_ID) {
            return Err(io::Error::other("无法核对挂载身份"));
        }
        // Since Linux 6.8 this ID is never recycled, unlike mountinfo IDs.
        // Ask for it separately: both results use the same statx field.
        const UNIQUE: StatxFlags = StatxFlags::from_bits_retain(0x4000);
        let extra = statx(file, "", AtFlags::EMPTY_PATH, UNIQUE)?;
        let unique_mount = (extra.stx_mask & UNIQUE.bits() != 0).then_some(extra.stx_mnt_id);
        Ok(Self {
            device: stamp.device,
            unique_mount,
            inode: stamp.inode,
            mount: x.stx_mnt_id,
            birth: mask
                .contains(StatxFlags::BTIME)
                .then_some((x.stx_btime.tv_sec, x.stx_btime.tv_nsec)),
        })
    }
    pub fn verify(&self, path: &Path) -> Result<(), Failure> {
        if Self::read(path).ok() != Some(*self) {
            return Err(Failure::Changed);
        }
        Ok(())
    }
}

pub(super) fn descriptor(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// A transient observation of one directory entry. A hard link in another
/// directory can have exactly the same Stamp, even for a relative symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryId {
    pub parent: DirectoryId,
    pub stamp: Stamp,
}

impl EntryId {
    pub fn read(path: &Path) -> io::Result<Self> {
        let dir = Parent::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?, None)
            .map_err(io::Error::other)?;
        let pinned = dir.entry(path).map_err(io::Error::other)?;
        let stamp = Stamp::read(&pinned)?;
        dir.verify().map_err(io::Error::other)?;
        Ok(Self {
            parent: dir.id,
            stamp,
        })
    }

    pub(crate) fn inspect<T>(
        self,
        path: &Path,
        observe: impl FnOnce(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        let dir = Parent::open(
            path.parent().ok_or(io::ErrorKind::InvalidInput)?,
            Some(self.parent),
        )
        .map_err(io::Error::other)?;
        let pinned = dir.entry(path).map_err(io::Error::other)?;
        self.stamp.verify(&pinned).map_err(io::Error::other)?;
        let observed = observe(&pinned)?;
        self.stamp.verify(&pinned).map_err(io::Error::other)?;
        dir.verify().map_err(io::Error::other)?;
        Ok(observed)
    }

    pub fn verify(self, path: &Path) -> io::Result<()> {
        self.inspect(path, |_| Ok(()))
    }

    /// A folder row may have been observed in a nested search result. Take
    /// the destination identity and its metadata from the very same handle.
    pub fn directory(self, path: &Path) -> io::Result<DirectoryId> {
        self.inspect(path, |pinned| {
            let target = File::from(openat(
                CWD,
                pinned,
                DIR_FLAGS | OFlags::NOFOLLOW,
                Mode::empty(),
            )?);
            if Stamp::from_metadata(&target.metadata()?) != self.stamp {
                return Err(io::Error::other(Failure::Changed));
            }
            DirectoryId::from_fd(&target)
        })
    }

    /// Inspect the inode without opening a device, FIFO or replacement for
    /// data. Only the verified regular inode can become a readable descriptor.
    pub(crate) fn open_regular(self, path: &Path) -> io::Result<File> {
        self.inspect(path, |pinned| {
            let node = File::from(openat(
                CWD,
                pinned,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            let metadata = node.metadata()?;
            if !metadata.is_file() || Stamp::from_metadata(&metadata) != self.stamp {
                return Err(io::Error::other(Failure::Changed));
            }
            let file = File::open(descriptor(&node))?;
            if Stamp::from_metadata(&file.metadata()?) != self.stamp {
                return Err(io::Error::other(Failure::Changed));
            }
            Ok(file)
        })
    }

    pub fn metadata(self, path: &Path) -> io::Result<fs::Metadata> {
        self.inspect(path, |p| {
            let metadata = fs::symlink_metadata(p)?;
            if Stamp::from_metadata(&metadata) != self.stamp {
                return Err(io::Error::other(Failure::Changed));
            }
            Ok(metadata)
        })
    }
}

fn current_directory(file: &File, id: DirectoryId) -> Option<PathBuf> {
    fs::read_link(descriptor(file))
        .ok()
        .filter(|p| p.is_absolute() && id.verify(p).is_ok())
}

pub(super) struct Parent {
    file: File,
    path: PathBuf,
    id: DirectoryId,
}
impl Parent {
    pub fn id(&self) -> DirectoryId {
        self.id
    }

    pub fn anchored_path(&self) -> PathBuf {
        descriptor(&self.file)
    }

    pub fn open(path: &Path, expected: Option<DirectoryId>) -> Result<Self, Failure> {
        let file = File::from(
            openat2(
                CWD,
                path,
                DIR_FLAGS,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .map_err(io::Error::from)?,
        );
        let id = DirectoryId::from_fd(&file)?;
        if expected.is_some_and(|old| old != id) {
            return Err(Failure::Changed);
        }
        Ok(Self {
            file,
            path: path.to_owned(),
            id,
        })
    }
    pub fn entry(&self, path: &Path) -> Result<PathBuf, Failure> {
        child(
            &self.anchored_path(),
            path.file_name().ok_or(Failure::InvalidName)?,
        )
    }
    pub fn public(&self, path: &Path) -> Result<PathBuf, Failure> {
        child(&self.path, path.file_name().ok_or(Failure::InvalidName)?)
    }
    pub fn verify(&self) -> Result<(), Failure> {
        self.id.verify(&self.path)
    }
    /// For a recovery message only. Never use a discovered path for writes.
    pub fn current_entry(&self, name: &Path, expected: Stamp) -> Option<PathBuf> {
        let dir = current_directory(&self.file, self.id)?;
        let pinned = self.entry(name).ok()?;
        expected.verify(&pinned).ok()?;
        self.id.verify(&dir).ok()?;
        Some(dir.join(name.file_name()?))
    }
    pub fn device(&self) -> u64 {
        self.id.device
    }
    pub fn sync(&self) -> io::Result<()> {
        sync_directory(&descriptor(&self.file))
    }
}

/// A stage keeps an explicit creation log. Its destructor never recursively
/// removes a pathname, a recovery copy, or data that arrived from elsewhere.
pub(super) struct Stage {
    dir: File,
    identity: DirectoryId,
    direct: PathBuf,
    pub visible: PathBuf,
    created: Vec<(PathBuf, Stamp, bool)>,
    retained: bool,
}
impl Stage {
    pub fn new(parent: &Parent, prefix: &str) -> Result<Self, Failure> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| io::Error::other("无法生成安全暂存名"))?;
        let name = format!("{prefix}{:032x}", u128::from_ne_bytes(random));
        mkdirat(&parent.file, &name, Mode::RWXU).map_err(io::Error::from)?;
        let dir = File::from(
            openat2(
                &parent.file,
                &name,
                DIR_FLAGS,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
            )
            .map_err(io::Error::from)?,
        );
        let direct = descriptor(&parent.file).join(&name);
        let visible = parent.path.join(&name);
        let identity = DirectoryId::from_fd(&dir)?;
        if identity.mount != parent.id.mount {
            return Err(Failure::Changed);
        }
        Ok(Self {
            dir,
            identity,
            direct,
            visible,
            created: vec![],
            retained: false,
        })
    }
    pub fn anchored_path(&self) -> PathBuf {
        descriptor(&self.dir)
    }
    pub fn payload(&self) -> PathBuf {
        self.anchored_path().join("payload")
    }
    /// One writer owns a stage. Keep an incomplete tree member outside
    /// payload, even on filesystems without anonymous temporary files.
    pub fn create_output(&mut self, root: bool) -> Result<(File, PathBuf, Stamp), Failure> {
        let name = if root { "payload" } else { "writing" };
        let output = File::from(
            openat(
                &self.dir,
                name,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(io::Error::from)?,
        );
        let id = Stamp::from_metadata(&output.metadata()?);
        let path = self.anchored_path().join(name);
        self.track(&path, id, false)?;
        Ok((output, path, id))
    }

    /// Install a complete child in the still-private tree. Move its cleanup
    /// record along with the file. A foreign name on either side is never
    /// adopted into the creation log.
    pub fn place_output(
        &mut self,
        parent: &File,
        path: &Path,
        leaf: &std::ffi::CStr,
        check: impl FnOnce(&Self) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let relative = path
            .strip_prefix(self.anchored_path())
            .map_err(|_| Failure::Changed)?
            .to_owned();
        let (old, id, directory) = self.created.last().ok_or(Failure::Changed)?;
        if *directory || old != Path::new("writing") {
            return Err(Failure::Changed);
        }
        let id = *id;
        self.verify_node(&self.anchored_path().join(old), id)?;
        check(self)?;
        rustix::fs::renameat_with(
            &self.dir,
            c"writing",
            parent,
            leaf,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        self.created.last_mut().ok_or(Failure::Changed)?.0 = relative;
        self.verify_node(path, id)
    }

    /// Pin the immediate parent within this stage. Never follow an intermediate
    /// symlink or cross a mount while resolving a hard link or a retired name.
    pub fn pin_payload(&self, relative: &Path) -> io::Result<(File, PathBuf)> {
        let item = if relative.as_os_str().is_empty() {
            PathBuf::from("payload")
        } else {
            Path::new("payload").join(relative)
        };
        let parent = item
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let dir = File::from(openat2(
            &self.dir,
            parent,
            DIR_FLAGS,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH | ResolveFlags::NO_XDEV,
        )?);
        let name = item
            .file_name()
            .ok_or_else(|| io::Error::other("无效清单"))?;
        let path = descriptor(&dir).join(name);
        Ok((dir, path))
    }
    pub fn sync(&self) -> io::Result<()> {
        sync_directory(&descriptor(&self.dir))
    }
    pub fn verify(&self) -> Result<(), Failure> {
        self.identity.verify(&self.visible)
    }
    /// Validate the live name independently of the handle used for writes.
    /// A held directory can move while the worker is reporting progress.
    pub fn verify_node(&self, path: &Path, expected: Stamp) -> Result<(), Failure> {
        self.verify()?;
        let relative = path
            .strip_prefix(descriptor(&self.dir))
            .map_err(|_| Failure::Changed)?;
        let fd = openat2(
            &self.dir,
            relative,
            OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH | ResolveFlags::NO_XDEV,
        )
        .map_err(|_| Failure::Changed)?;
        if !expected.same_node(Stamp::from_metadata(&File::from(fd).metadata()?)) {
            return Err(Failure::Changed);
        }
        Ok(())
    }
    /// If an ancestor was renamed, report the location that still names this
    /// private directory. Never treat a recycled path as proof of identity.
    pub fn recovery_path(&self) -> PathBuf {
        let visible =
            current_directory(&self.dir, self.identity).unwrap_or_else(|| self.visible.clone());
        visible.join("payload")
    }
    pub fn retain(&mut self) {
        self.retained = true;
    }
    pub fn track(&mut self, path: &Path, stamp: Stamp, directory: bool) -> Result<(), Failure> {
        let relative = path
            .strip_prefix(descriptor(&self.dir))
            .map_err(|_| Failure::Changed)?;
        self.created.push((relative.to_owned(), stamp, directory));
        Ok(())
    }
    pub fn published(&mut self) {
        self.created.clear()
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if self.retained || self.verify().is_err() {
            return;
        }
        for (path, stamp, directory) in self.created.iter().rev() {
            let Some(name) = path.file_name() else {
                continue;
            };
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let Ok(handle) = openat2(
                &self.dir,
                parent,
                DIR_FLAGS,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH | ResolveFlags::NO_XDEV,
            ) else {
                continue;
            };
            let fd = File::from(handle);
            if !Stamp::read(descriptor(&fd).join(name)).is_ok_and(|s| s.same_node(*stamp)) {
                continue;
            }
            let _ = unlinkat(
                &fd,
                name,
                if *directory {
                    AtFlags::REMOVEDIR
                } else {
                    AtFlags::empty()
                },
            );
        }
        if self.verify().is_ok() {
            let _ = fs::remove_dir(&self.direct);
        }
    }
}
