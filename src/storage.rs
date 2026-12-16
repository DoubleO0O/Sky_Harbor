//! Versioned, private state snapshots on the user's data volume.
use rustix::fs::{FlockOperation, OFlags, flock};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub const LIMIT: u64 = 16 * 1024 * 1024;

/// Keep Unix path bytes lossless in a JSON sequence. Never restore a NUL path.
pub mod path_bytes {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::{Path, PathBuf},
    };
    pub fn serialize<S: Serializer>(value: &Path, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(value.as_os_str().as_bytes())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        let raw = Vec::<u8>::deserialize(d)?;
        if raw.contains(&0) || raw.len() > 65536 {
            return Err(D::Error::custom("invalid Unix path"));
        }
        Ok(OsString::from_vec(raw).into())
    }
}

pub fn data_dir() -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|v| v.is_absolute())
    {
        return Ok(dir);
    }
    home().map(|h| h.join(".local/share"))
}

pub fn home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|v| v.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未设置用户主目录"))
}

pub fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "状态文件损坏、过大或版本不兼容，已保留原件",
    )
}

pub fn load<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(invalid());
    }
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|_| invalid())
}

/// Staging and replacing share one directory. A failed write never truncates
/// the previous good snapshot. A directory sync failure is reported to callers.
pub fn write<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let data = serde_json::to_vec(value).map_err(io::Error::other)?;
    if data.len() as u64 > LIMIT {
        return Err(invalid());
    }
    let folder = path.parent().ok_or_else(invalid)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    let mut temp = NamedTempFile::new_in(folder)?;
    temp.write_all(&data)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    File::open(folder)?.sync_all()
}

/// All writers of the same state file obtain this lock before reading it.
/// GUI callers run the entire transaction on a worker.
pub fn transaction<T: Serialize + DeserializeOwned + Default, R>(
    path: &Path,
    edit: impl FnOnce(&mut T) -> io::Result<R>,
) -> io::Result<R> {
    let _lock = state_lock(path)?;
    let mut state = load(path)?.unwrap_or_default();
    let result = edit(&mut state)?;
    write(path, &state)?;
    Ok(result)
}

pub(crate) fn state_lock(path: &Path) -> io::Result<File> {
    let dir = path.parent().ok_or_else(invalid)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    flock(&lock, FlockOperation::LockExclusive).map_err(io::Error::from)?;
    Ok(lock)
}
