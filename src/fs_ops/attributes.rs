//! Preserve transferable Linux access metadata on the private staging side.
//! Never install capabilities or a new security label on behalf of a file.
use super::Failure;
use rustix::{
    fs::{self, AtFlags, CWD, Timestamps, XattrFlags},
    io::Errno,
    time::Timespec,
};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{File, FileTimes, Metadata, Permissions},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::Path,
};

const LIMIT: usize = 65536;
const TOTAL_LIMIT: usize = 4 * 1024 * 1024;
type Attributes = BTreeMap<OsString, Vec<u8>>;

fn supported(value: rustix::io::Result<usize>) -> Result<usize, Failure> {
    match value {
        Ok(n) if n <= LIMIT => Ok(n),
        Ok(_) => Err(Failure::Metadata),
        Err(Errno::OPNOTSUPP) => Ok(0),
        Err(e) => Err(io::Error::from(e).into()),
    }
}

fn read(file: &File, strict: bool) -> Result<Attributes, Failure> {
    let mut attrs = Attributes::new();
    let size = supported(fs::flistxattr_query(file))?;
    if size == 0 {
        return Ok(attrs);
    }
    let mut names = vec![0; size];
    let len = fs::flistxattr(file, &mut names[..]).map_err(io::Error::from)?;
    if len != size || !names.ends_with(&[0]) {
        return Err(Failure::Changed);
    }
    let mut total = 0;
    for raw in names[..size - 1].split(|&b| b == 0) {
        if !(raw.starts_with(b"user.")
            || matches!(
                raw,
                b"system.posix_acl_access" | b"system.posix_acl_default"
            ))
        {
            if strict {
                return Err(Failure::Metadata);
            }
            continue;
        }
        let name = OsStr::from_bytes(raw);
        let len = fs::fgetxattr_query(file, name).map_err(io::Error::from)?;
        total += len;
        if len > LIMIT || total > TOTAL_LIMIT {
            return Err(Failure::Metadata);
        }
        let mut data = vec![0; len.max(1)];
        if fs::fgetxattr(file, name, &mut data[..]).map_err(io::Error::from)? != len {
            return Err(Failure::Changed);
        }
        data.truncate(len);
        attrs.insert(name.to_owned(), data);
    }
    Ok(attrs)
}

fn check_owner(meta: &Metadata, dest: &Metadata, moving: bool) -> Result<(), Failure> {
    if moving && (meta.mode() & 0o7000 != 0 || meta.uid() != dest.uid() || meta.gid() != dest.gid())
    {
        return Err(Failure::Metadata);
    }
    Ok(())
}

/// Validate attributes before the caller syncs file data and metadata together.
pub(super) fn apply(
    source: &File,
    meta: &Metadata,
    dest: &File,
    moving: bool,
) -> Result<(), Failure> {
    check_owner(meta, &dest.metadata()?, moving)?;
    let wanted = read(source, moving)?;
    let inherited = read(dest, false)?;
    // Default ACLs from the target parent can grant access even if no such
    // ACL existed on the source. Remove only those from the new private copy.
    for name in inherited.keys().filter(|key| !wanted.contains_key(*key)) {
        fs::fremovexattr(dest, name).map_err(|_| Failure::Metadata)?;
    }
    dest.set_permissions(Permissions::from_mode(meta.mode() & 0o777))?;
    for (name, value) in &wanted {
        fs::fsetxattr(dest, name, value, XattrFlags::empty()).map_err(|_| Failure::Metadata)?;
    }
    dest.set_times(FileTimes::new().set_modified(meta.modified()?))?;
    let after = dest.metadata()?;
    if read(dest, false)? != wanted
        || after.mode() & 0o7777 != meta.mode() & 0o777
        || (moving && (after.mtime(), after.mtime_nsec()) != (meta.mtime(), meta.mtime_nsec()))
    {
        return Err(Failure::Metadata);
    }
    Ok(())
}

pub(super) fn link(
    source: &Path,
    meta: &Metadata,
    dest: &Path,
    moving: bool,
) -> Result<(), Failure> {
    if moving && (meta.nlink() != 1 || supported(fs::llistxattr_query(source))? != 0) {
        return Err(Failure::Metadata);
    }
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec(),
        },
        last_modification: Timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec(),
        },
    };
    fs::utimensat(CWD, dest, &times, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    let after = std::fs::symlink_metadata(dest)?;
    check_owner(meta, &after, moving)?;
    if moving && (after.mtime(), after.mtime_nsec()) != (meta.mtime(), meta.mtime_nsec()) {
        return Err(Failure::Metadata);
    }
    Ok(())
}
