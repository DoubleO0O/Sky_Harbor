//! FreeDesktop home trash. Foreign mounts are refused until a private,
//! same-filesystem trash location can be proven for them.
use super::{
    Collision, Control, DirectoryId, Failure, Operation, Outcome, Stamp, Transfer, absolute_entry,
    exclusive_rename, parent, pin::Parent,
};
use chrono::Local;
use rustix::process::getuid;
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Trash {
    root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub original: PathBuf,
    pub payload: PathBuf,
    pub deletion_date: String,
    info: PathBuf,
    info_stamp: Stamp,
    pub(crate) payload_stamp: Stamp,
    info_directory: DirectoryId,
    files_directory: DirectoryId,
    // The FreeDesktop record contains a path, not a persistent directory ID.
    // Keep an unavailable entry visible without authorizing a future namesake.
    original_directory: Option<DirectoryId>,
}

impl Entry {
    pub fn payload_id(&self) -> super::EntryId {
        super::EntryId {
            parent: self.files_directory,
            stamp: self.payload_stamp,
        }
    }
}

fn private_dir(path: &Path) -> Result<(), Failure> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != getuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(Failure::TrashUnavailable);
    }
    Ok(())
}

/// Encode the raw Unix path, including embedded newlines and literal percent signs.
fn escape(path: &Path) -> String {
    let mut result = String::new();
    for &c in path.as_os_str().as_bytes() {
        if c.is_ascii_alphanumeric() || b"/._-~".contains(&c) {
            result.push(char::from(c));
        } else {
            use std::fmt::Write as _;
            let _ = write!(result, "%{c:02X}");
        }
    }
    result
}

fn unescape(s: &str) -> Option<PathBuf> {
    let mut bytes = Vec::new();
    let mut chars = s.bytes();
    while let Some(c) = chars.next() {
        let decoded = if c == b'%' {
            let hi = char::from(chars.next()?).to_digit(16)?;
            let lo = char::from(chars.next()?).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            c
        };
        if decoded == 0 {
            return None;
        }
        bytes.push(decoded);
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    (path.is_absolute()
        && path.file_name().is_some()
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir)))
    .then_some(path)
}

impl Trash {
    pub fn in_data_dir(data: &Path) -> Self {
        Self {
            root: data.join("Trash"),
        }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn prepare(&self) -> Result<(PathBuf, PathBuf), Failure> {
        if !self.root.is_absolute() {
            return Err(Failure::TrashUnavailable);
        }
        fs::create_dir_all(parent(&self.root)?)?;
        private_dir(&self.root)?;
        let info = self.root.join("info");
        let files = self.root.join("files");
        private_dir(&info)?;
        private_dir(&files)?;
        Ok((info, files))
    }

    pub fn put(&self, path: &Path, expected: Stamp) -> Result<Entry, Failure> {
        let source = absolute_entry(path)?;
        let source_parent = DirectoryId::read(parent(&source)?)?;
        self.put_resolved(source, expected, source_parent)
    }

    /// Reject a replaced source parent even if a hard link to the same inode
    /// is now visible at the requested path.
    pub fn put_from(
        &self,
        path: &Path,
        expected: Stamp,
        source_parent: DirectoryId,
    ) -> Result<Entry, Failure> {
        self.put_resolved(absolute_entry(path)?, expected, source_parent)
    }

    fn put_resolved(
        &self,
        source: PathBuf,
        expected: Stamp,
        source_parent: DirectoryId,
    ) -> Result<Entry, Failure> {
        let origin = Parent::open(parent(&source)?, Some(source_parent))?;
        let pinned_source = origin.entry(&source)?;
        expected.verify(&pinned_source)?;
        if self.root.starts_with(&source) || source.starts_with(&self.root) {
            return Err(Failure::TrashUnavailable);
        }
        let (info, files) = self.prepare()?;
        let real = fs::canonicalize(&self.root)?;
        if real.starts_with(&source)
            || source.starts_with(&real)
            || Stamp::read(&files)?.device != expected.device
        {
            return Err(Failure::TrashUnavailable);
        }
        let metadata = Parent::open(&info, None)?;
        let objects = Parent::open(&files, None)?;
        expected.verify(&pinned_source)?;
        let date = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        let mut draft = tempfile::Builder::new()
            .prefix("harbor-")
            .suffix(".trashinfo")
            .tempfile_in(metadata.anchored_path())?;
        writeln!(
            draft,
            "[Trash Info]\nPath={}\nDeletionDate={date}",
            escape(&source)
        )?;
        draft.as_file().sync_all()?;
        let name = draft.path().file_stem().ok_or(Failure::InvalidName)?;
        let payload = files.join(name);
        let written = Stamp::from_metadata(&draft.as_file().metadata()?);
        let metadata_path = metadata.public(draft.path())?;
        let pinned_payload = objects.entry(&payload)?;
        let (_draft, pinned_info) = draft.keep().map_err(|e| e.error)?;
        let result = (|| {
            metadata.sync()?;
            metadata.verify()?;
            objects.verify()?;
            origin.verify()?;
            written.verify(&pinned_info)?;
            expected.verify(&pinned_source)?;
            exclusive_rename(&pinned_source, &pinned_payload)?;
            Ok::<_, Failure>(())
        })();
        if let Err(e) = result {
            if written.verify(&pinned_info).is_ok() && fs::remove_file(&pinned_info).is_ok() {
                let _ = metadata.sync();
            }
            return Err(e);
        }
        let committed = (|| {
            objects.sync()?;
            origin.sync()?;
            origin.verify()?;
            objects.verify()?;
            metadata.verify()?;
            let item = self.parse(&metadata_path, &files)?;
            if item.info_stamp != written
                || item.original != source
                || item.original_directory != Some(source_parent)
                || !item.payload_stamp.same_after_rename(expected)
            {
                return Err(Failure::Changed);
            }
            Ok::<_, Failure>(item)
        })();
        committed.map_err(|err| Failure::Published {
            destination: payload,
            recovery: Some(metadata_path),
            reason: err.to_string(),
        })
    }

    fn parse(&self, path: &Path, files: &Path) -> Result<Entry, Failure> {
        let info_directory = DirectoryId::read(parent(path)?)?;
        let files_directory = DirectoryId::read(files)?;
        if path.extension() != Some(std::ffi::OsStr::new("trashinfo"))
            || !fs::symlink_metadata(path)?.is_file()
        {
            return Err(Failure::InvalidName);
        }
        let info_stamp = Stamp::read(path)?;
        let mut text = String::new();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(path)?;
        if Stamp::from_metadata(&file.metadata()?) != info_stamp {
            return Err(Failure::Changed);
        }
        file.take(65537).read_to_string(&mut text)?;
        if text.len() > 65536 {
            return Err(Failure::InvalidName);
        }
        let mut lines = text.lines();
        if lines.next() != Some("[Trash Info]") {
            return Err(Failure::InvalidName);
        }
        let mut original = None;
        let mut date = None;
        for line in lines {
            if let Some(v) = line.strip_prefix("Path=") {
                if original.is_some() {
                    return Err(Failure::InvalidName);
                }
                original = Some(unescape(v).ok_or(Failure::InvalidName)?);
            }
            if let Some(v) = line.strip_prefix("DeletionDate=") {
                if date.is_some() || v.is_empty() || v.chars().any(char::is_control) {
                    return Err(Failure::InvalidName);
                }
                date = Some(v.to_string());
            }
        }
        let original = original.ok_or(Failure::InvalidName)?;
        if original.starts_with(&self.root) {
            return Err(Failure::InvalidName);
        }
        let original_directory = DirectoryId::read(parent(&original)?).ok();
        let name = path.file_stem().ok_or(Failure::InvalidName)?;
        let payload = super::child(files, name)?;
        let payload_stamp = Stamp::read(&payload)?;
        info_stamp.verify(path)?;
        info_directory.verify(parent(path)?)?;
        files_directory.verify(files)?;
        Ok(Entry {
            original,
            payload,
            deletion_date: date.ok_or(Failure::InvalidName)?,
            info: path.to_owned(),
            info_stamp,
            payload_stamp,
            info_directory,
            files_directory,
            original_directory,
        })
    }

    /// Ignore other desktops' incomplete metadata without removing it.
    pub fn entries(&self) -> Result<Vec<Entry>, Failure> {
        if !self.root.try_exists()? {
            return Ok(Vec::new());
        }
        let (info, files) = self.prepare()?;
        let mut result = Vec::new();
        for record in fs::read_dir(info)? {
            if let Ok(entry) = self.parse(&record?.path(), &files) {
                result.push(entry)
            }
        }
        result.sort_unstable_by(|a, b| b.deletion_date.cmp(&a.deletion_date));
        Ok(result)
    }

    pub fn restore(
        &self,
        entry: &Entry,
        collision: Collision,
        control: &Control,
    ) -> Result<Outcome, Failure> {
        if entry.info.parent() != Some(self.root.join("info").as_path())
            || entry.payload.parent() != Some(self.root.join("files").as_path())
        {
            return Err(Failure::TrashUnavailable);
        }
        control.check()?;
        let target = entry.original_directory.ok_or(Failure::Changed)?;
        let metadata = Parent::open(parent(&entry.info)?, Some(entry.info_directory))?;
        let objects = Parent::open(parent(&entry.payload)?, Some(entry.files_directory))?;
        let pinned_info = metadata.entry(&entry.info)?;
        entry.info_stamp.verify(&pinned_info)?;
        let fresh = self.parse(&entry.info, &self.root.join("files"))?;
        if fresh.original != entry.original
            || fresh.original_directory != Some(target)
            || fresh.payload != entry.payload
            || fresh.payload_stamp != entry.payload_stamp
            || fresh.info_stamp != entry.info_stamp
            || fresh.info_directory != entry.info_directory
            || fresh.files_directory != entry.files_directory
        {
            return Err(Failure::Changed);
        }
        let folder = parent(&entry.original)?;
        if !folder.is_dir()
            || fs::canonicalize(folder)? != folder
            || Stamp::read(folder)?.device != entry.payload_stamp.device
        {
            return Err(Failure::TrashUnavailable);
        }
        metadata.verify()?;
        objects.verify()?;
        let outcome = Transfer::new(&entry.payload, &entry.original, Operation::Move)
            .expect_source(entry.payload_stamp)
            .expect_source_parent(entry.files_directory)
            .expect_destination(target)
            .with(collision)
            .run(control)?;
        if let Outcome::Done(done) = &outcome {
            let clear = (|| {
                metadata.verify()?;
                objects.verify()?;
                entry.info_stamp.verify(&pinned_info)?;
                fs::remove_file(&pinned_info)?;
                metadata.sync()?;
                Ok::<_, Failure>(())
            })();
            if let Err(err) = clear {
                return Err(Failure::Published {
                    destination: done.path.clone(),
                    recovery: Some(entry.info.clone()),
                    reason: err.to_string(),
                });
            }
        }
        Ok(outcome)
    }
}
