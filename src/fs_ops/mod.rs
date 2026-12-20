//! Linux file operations. Display strings never participate in path resolution.
//!
//! A transfer is a one-item transaction. A caller must inspect the publication and
//! source disposition of every item, including partial successes.
mod attributes;
mod manifest;
mod pin;
pub use manifest::sha256;
pub use pin::{DirectoryId, EntryId};
mod batch;
mod transfer;
pub mod trash;
pub use batch::{BatchItem, BatchUpdate, execute_batch};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use thiserror::Error;
pub use transfer::{Outcome, Receipt, Transfer};

/// Captures a specific observed file generation. Reading follows no final symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub device: u64,
    pub inode: u64,
    pub length: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    pub fn read(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self::from_metadata(&fs::symlink_metadata(path)?))
    }
    /// A directory entry's metadata length is not the size of its contents.
    /// Only a regular file has a byte length suitable for a file comparison.
    pub fn regular_file_size(self) -> Option<u64> {
        use rustix::fs::FileType;
        (FileType::from_raw_mode(self.mode) == FileType::RegularFile).then_some(self.length)
    }
    pub fn kind_name(self) -> &'static str {
        use rustix::fs::FileType;
        match FileType::from_raw_mode(self.mode) {
            FileType::Directory => "文件夹",
            FileType::RegularFile => "文件",
            FileType::Symlink => "符号链接",
            _ => "特殊项目",
        }
    }
    pub(crate) fn from_metadata(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            length: m.size(),
            mode: m.mode(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
    fn same_node(self, other: Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
    fn same_after_rename(self, other: Self) -> bool {
        self.same_node(other)
            && self.length == other.length
            && self.mode == other.mode
            && self.modified == other.modified
    }
    fn verify(self, path: &Path) -> Result<(), Failure> {
        if Self::read(path).ok() == Some(self) {
            Ok(())
        } else {
            Err(Failure::Changed)
        }
    }
}

#[derive(Debug, Error)]
pub enum Failure {
    #[error("目标已存在，请选择跳过、保留两份或明确替换")]
    Conflict(Stamp),
    #[error("源与目标相同，或目标位于源目录内")]
    SameObject,
    #[error("文件或目录已经变化，请刷新后再试")]
    Changed,
    #[error("挂载位置发生变化，请刷新并核对原卷")]
    MountChanged,
    #[error("已取消，未发布临时内容")]
    Cancelled,
    #[error("校验失败，已保留源文件")]
    Verification,
    #[error("不支持设备、套接字、跨挂载目录或过深的目录树")]
    Unsupported,
    #[error("目标无法完整保留权限、属性或硬链接关系，已保留源文件")]
    Metadata,
    #[error("请输入单个有效的文件名")]
    InvalidName,
    #[error("当前卷不支持安全回收，已保留源文件")]
    TrashUnavailable,
    #[error("目标已发布，需检查源文件或备份，详情见操作记录")]
    Published {
        destination: PathBuf,
        recovery: Option<PathBuf>,
        reason: String,
    },
    #[error("遇到并发操作，请检查恢复目录")]
    Recovery { path: PathBuf },
    #[error("{0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug, Default)]
pub struct Control(Arc<AtomicBool>);

impl Control {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release)
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub fn check(&self) -> Result<(), Failure> {
        if self.is_cancelled() {
            Err(Failure::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Copy,
    Move,
}

/// Replace is valid only for the generation the user actually saw.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Collision {
    #[default]
    Ask,
    Skip,
    KeepBoth,
    Replace(Stamp),
}

/// New names must not yield a path traversal, absolute name, empty or dot component.
pub fn child(parent: &Path, name: &OsStr) -> Result<PathBuf, Failure> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.contains(&0)
        || bytes.contains(&b'/')
        || bytes == b"."
        || bytes == b".."
    {
        return Err(Failure::InvalidName);
    }
    Ok(parent.join(name))
}

pub fn create(parent: &Path, name: &OsStr, directory: bool) -> Result<PathBuf, Failure> {
    let path = child(parent, name)?;
    create_leaf(&path, directory)?;
    Ok(path)
}

fn create_leaf(path: &Path, directory: bool) -> Result<Option<File>, Failure> {
    let result = if directory {
        fs::create_dir(path).map(|()| None)
    } else {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map(Some)
    };
    match result {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            Err(Failure::Conflict(Stamp::read(path)?))
        }
        Err(e) => Err(e.into()),
    }
}

/// Create a leaf in the exact folder displayed to the user.
pub fn create_checked(
    parent: &Path,
    expected: DirectoryId,
    name: &OsStr,
    directory: bool,
) -> Result<PathBuf, Failure> {
    create_observed(parent, expected, name, directory).map(|(path, _)| path)
}

pub(crate) fn create_observed(
    parent: &Path,
    expected: DirectoryId,
    name: &OsStr,
    directory: bool,
) -> Result<(PathBuf, Stamp), Failure> {
    let public = child(parent, name)?;
    let pin = pin::Parent::open(parent, Some(expected))?;
    let path = pin.entry(&public)?;
    let file = create_leaf(&path, directory)?;
    let observed = (|| {
        let metadata = match file {
            Some(file) => file.metadata()?,
            None => fs::symlink_metadata(&path)?,
        };
        if metadata.is_dir() != directory {
            return Err(Failure::Changed);
        }
        let stamp = Stamp::from_metadata(&metadata);
        pin.sync()?;
        pin.verify()?;
        stamp.verify(&path)?;
        Ok(stamp)
    })();
    let stamp = observed.map_err(|err| Failure::Published {
        destination: public.clone(),
        recovery: None,
        reason: err.to_string(),
    })?;
    Ok((public, stamp))
}

/// Resolve the parent while preserving the last component even for dangling links.
pub(crate) fn absolute_entry(path: &Path) -> Result<PathBuf, Failure> {
    let Some(Component::Normal(leaf)) = path.components().next_back() else {
        return Err(Failure::InvalidName);
    };
    if path.as_os_str().as_bytes().ends_with(b"/.") {
        return Err(Failure::InvalidName);
    }
    let parent = path.parent().ok_or(Failure::InvalidName)?;
    let resolved = if parent.as_os_str().is_empty() {
        std::env::current_dir()?
    } else {
        fs::canonicalize(parent)?
    };
    child(&resolved, leaf)
}

/// On Linux the kernel makes both the existence decision and the rename.
pub(crate) fn exclusive_rename(from: &Path, to: &Path) -> io::Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

fn unique_candidate(requested: &Path, index: u32) -> Result<PathBuf, Failure> {
    if index == 0 {
        return Ok(requested.to_path_buf());
    }
    let leaf = requested.file_name().ok_or(Failure::InvalidName)?;
    let ext = requested.extension();
    let mut base = requested.file_stem().unwrap_or(leaf).as_bytes();
    let mut suffix = format!(" ({index})").into_bytes();
    if let Some(ext) = ext.filter(|v| v.len() < 100) {
        suffix.push(b'.');
        suffix.extend_from_slice(ext.as_bytes())
    } else if ext.is_some() {
        base = leaf.as_bytes()
    }
    let mut cut = base.len().min(255usize.saturating_sub(suffix.len()));
    if let Ok(text) = std::str::from_utf8(base) {
        while !text.is_char_boundary(cut) {
            cut -= 1
        }
    }
    let mut raw = base[..cut].to_vec();
    raw.extend(suffix);
    Ok(requested.with_file_name(OsString::from_vec(raw)))
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub(crate) fn parent(path: &Path) -> Result<&Path, Failure> {
    path.parent().ok_or(Failure::InvalidName)
}
