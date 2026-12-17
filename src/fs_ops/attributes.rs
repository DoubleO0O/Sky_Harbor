//! Preserve transferable Linux access metadata on the private staging side.
//! Never install capabilities or a new security label on behalf of a file.
use super::{Failure, Stamp};
use rustix::{
    fs::{self, AtFlags, Timestamps, XattrFlags},
    io::Errno,
    time::Timespec,
};
use sha2::{Digest, Sha256};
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

/// Rename and hard-link operations can advance ctime. Preserve independent
/// evidence for metadata that does not participate in the data digest.
/// Use bounded storage even when a file has large user attributes.
#[derive(PartialEq, Eq)]
pub(super) struct Access {
    uid: u32,
    gid: u32,
    mode: u32,
    digest: Option<[u8; 32]>,
}

impl Access {
    fn new(meta: &Metadata, attrs: &Attributes) -> Self {
        let digest = (!attrs.is_empty()).then(|| {
            let mut hash = Sha256::new();
            for (name, value) in attrs {
                for part in [name.as_bytes(), value.as_slice()] {
                    hash.update((part.len() as u64).to_le_bytes());
                    hash.update(part);
                }
            }
            hash.finalize().into()
        });
        Self {
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
            digest,
        }
    }

    pub(super) fn read(file: &File, strict: bool) -> Result<Self, Failure> {
        Ok(Self::new(&file.metadata()?, &read(file, strict)?))
    }

    pub(super) fn verify(&self, file: &File, strict: bool) -> Result<(), Failure> {
        if Self::read(file, strict)? != *self {
            return Err(Failure::Changed);
        }
        Ok(())
    }

    pub(super) fn verify_link(&self, path: &Path, strict: bool) -> Result<(), Failure> {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_symlink()
            || meta.nlink() != 1
            || (strict && supported(fs::llistxattr_query(path))? != 0)
            || Self::new(&meta, &Attributes::new()) != *self
        {
            return Err(Failure::Changed);
        }
        Ok(())
    }
}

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
) -> Result<(Access, Stamp), Failure> {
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
    check_owner(meta, &after, moving)?;
    if (after.is_file() && after.nlink() != 1)
        || read(dest, false)? != wanted
        || after.mode() & 0o7777 != meta.mode() & 0o777
        || (moving && (after.mtime(), after.mtime_nsec()) != (meta.mtime(), meta.mtime_nsec()))
    {
        return Err(Failure::Metadata);
    }
    Ok((Access::new(&after, &wanted), Stamp::from_metadata(&after)))
}

pub(super) fn link(
    source: &Path,
    meta: &Metadata,
    dest: &File,
    moving: bool,
) -> Result<(Access, Stamp), Failure> {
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
    // Use the link itself even if its original name has been replaced.
    fs::utimensat(
        dest,
        "",
        &times,
        AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(io::Error::from)?;
    let after = dest.metadata()?;
    check_owner(meta, &after, moving)?;
    if !after.is_symlink()
        || after.nlink() != 1
        || (moving && (after.mtime(), after.mtime_nsec()) != (meta.mtime(), meta.mtime_nsec()))
    {
        return Err(Failure::Metadata);
    }
    Ok((
        Access::new(&after, &Attributes::new()),
        Stamp::from_metadata(&after),
    ))
}
