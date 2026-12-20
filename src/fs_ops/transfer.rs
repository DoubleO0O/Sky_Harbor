use super::{
    Collision, Control, Failure, Operation, Stamp, absolute_entry, exclusive_rename,
    manifest::Manifest,
    parent,
    pin::{DirectoryId, Parent, Stage},
    unique_candidate,
};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone)]
pub struct Transfer {
    pub source: PathBuf,
    pub requested: PathBuf,
    pub operation: Operation,
    pub collision: Collision,
    pub expected: Option<Stamp>,
    pub expected_source_parent: Option<DirectoryId>,
    pub expected_destination: Option<DirectoryId>,
}

#[derive(Debug, Clone)]
pub struct Receipt {
    pub path: PathBuf,
    /// Identity observed at publication, before another writer can replace
    /// the result and a later UI refresh reads the same name.
    pub published: Stamp,
    /// Parent pinned by the operation, never re-read from the result path.
    pub published_in: DirectoryId,
    pub bytes: u64,
    pub source_removed: bool,
    /// Previous target retained after an explicitly approved replacement.
    pub backup: Option<PathBuf>,
    /// SHA-256 of a staged regular file. Same-volume renames do not copy data.
    pub digest: Option<[u8; 32]>,
    /// Discarded before a job reaches the UI. Labels must use this inventory
    /// rather than infer the new object's identity from its path.
    pub(crate) generations: Option<Arc<HashMap<PathBuf, (Stamp, Stamp)>>>,
}
impl Receipt {
    pub(crate) fn confirms(&self, relative: &Path, original: Stamp, observed: Stamp) -> bool {
        let expected = match &self.generations {
            Some(map) => match map.get(relative) {
                Some((source, copy)) if *source == original => *copy,
                _ => return false,
            },
            None if self.source_removed => original,
            None => return false,
        };
        if relative.as_os_str().is_empty() {
            expected.same_after_rename(self.published) && self.published == observed
        } else {
            expected == observed
        }
    }
}
#[derive(Debug, Clone)]
pub enum Outcome {
    Done(Box<Receipt>),
    Skipped,
}

enum Placement {
    Absent,
    Present(Stamp),
}

fn inspect(path: &Path) -> Result<Placement, Failure> {
    match Stamp::read(path) {
        Ok(s) => Ok(Placement::Present(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Placement::Absent),
        Err(e) => Err(e.into()),
    }
}

fn partial(destination: &Path, recovery: Option<PathBuf>, reason: impl ToString) -> Failure {
    Failure::Published {
        destination: destination.to_path_buf(),
        recovery,
        reason: reason.to_string(),
    }
}

fn interrupted_copy(destination: &Path, backup: Option<PathBuf>, cause: Failure) -> Failure {
    match cause {
        Failure::Cancelled => partial(destination, backup, "已停止核对副本，源文件仍在原位置"),
        error => partial(destination, backup, error),
    }
}

fn interrupted_move(destination: &Path, backup: Option<PathBuf>, cause: Failure) -> Failure {
    match cause {
        Failure::Recovery { path } => {
            let mut message = String::from("源已转入恢复目录，需要核对");
            if let Some(previous) = backup {
                message.push_str("\n    原目标备份 ");
                message.push_str(&crate::path_text::display_name(previous.as_os_str()));
            }
            partial(destination, Some(path), message)
        }
        Failure::Cancelled => partial(destination, backup, "已停止移动，源文件仍在原位置"),
        error => partial(destination, backup, error),
    }
}

impl Transfer {
    pub fn new(
        source: impl Into<PathBuf>,
        destination: impl Into<PathBuf>,
        operation: Operation,
    ) -> Self {
        Self {
            source: source.into(),
            requested: destination.into(),
            operation,
            collision: Collision::Ask,
            expected: None,
            expected_source_parent: None,
            expected_destination: None,
        }
    }
    pub fn with(mut self, policy: Collision) -> Self {
        self.collision = policy;
        self
    }
    pub fn expect_source(mut self, expected: Stamp) -> Self {
        self.expected = Some(expected);
        self
    }
    /// Two directory entries can share every file attribute, including the
    /// inode. Keep the directory observed at selection across queue retries.
    pub fn expect_source_parent(mut self, parent: DirectoryId) -> Self {
        self.expected_source_parent = Some(parent);
        self
    }
    pub fn expect_destination(mut self, expected: DirectoryId) -> Self {
        self.expected_destination = Some(expected);
        self
    }
    pub fn run(&self, control: &Control) -> Result<Outcome, Failure> {
        self.run_observed(control, |_| {})
    }

    /// Callback reports staged bytes, never a completion signal.
    pub fn run_observed(
        &self,
        control: &Control,
        mut progress: impl FnMut(u64),
    ) -> Result<Outcome, Failure> {
        control.check()?;
        let source = absolute_entry(&self.source)?;
        let requested = absolute_entry(&self.requested)?;
        let meta = fs::symlink_metadata(&source)?;
        let before = Stamp::from_metadata(&meta);
        if self.expected.is_some_and(|s| s != before) {
            return Err(Failure::Changed);
        }
        let destination_parent = parent(&requested)?;
        if requested == source
            || (meta.is_dir() && destination_parent.starts_with(&source))
            || (source.starts_with(&requested) && !requested.is_symlink())
        {
            return Err(Failure::SameObject);
        }
        if !meta.is_file() && !meta.is_dir() && !meta.is_symlink() {
            return Err(Failure::Unsupported);
        }
        let from = Parent::open(parent(&source)?, self.expected_source_parent)?;
        let to = Parent::open(destination_parent, self.expected_destination)?;
        let source = from.entry(&source)?;
        let requested = to.entry(&requested)?;
        before.verify(&source)?;
        let existing = inspect(&requested)?;
        if let Placement::Present(current) = existing {
            if before.same_node(current) || same_target(&source, &requested) {
                return Err(Failure::SameObject);
            }
            match self.collision {
                Collision::Ask => return Err(Failure::Conflict(current)),
                Collision::Skip => return Ok(Outcome::Skipped),
                Collision::Replace(confirmed) if current != confirmed => {
                    return Err(Failure::Changed);
                }
                _ => {}
            }
        } else if matches!(self.collision, Collision::Replace(_)) {
            return Err(Failure::Changed);
        }

        let move_item = self.operation == Operation::Move;
        let replace = matches!(self.collision, Collision::Replace(_));
        if move_item && !replace && to.device() == before.device {
            from.verify()?;
            to.verify()?;
            before.verify(&source)?;
            control.check()?;
            match publish_new(&source, &requested, self.collision, control) {
                Ok(path) => {
                    let public = to.public(&path)?;
                    let published = Stamp::read(&path)
                        .ok()
                        .filter(|s| s.same_after_rename(before))
                        .ok_or_else(|| partial(&public, None, Failure::Changed))?;
                    to.sync()
                        .and_then(|_| from.sync())
                        .map_err(|e| partial(&public, None, e))?;
                    to.verify()
                        .and_then(|_| from.verify())
                        .map_err(|e| partial(&public, None, e))?;
                    return Ok(Outcome::Done(Box::new(Receipt {
                        path: public,
                        published,
                        published_in: to.id(),
                        bytes: 0,
                        source_removed: true,
                        backup: None,
                        digest: None,
                        generations: None,
                    })));
                }
                Err(Failure::Io(e)) if e.kind() == io::ErrorKind::CrossesDevices => {}
                Err(Failure::Conflict(_)) if self.collision == Collision::Skip => {
                    return Ok(Outcome::Skipped);
                }
                Err(err) => return Err(err),
            }
        }

        // A private directory on the destination filesystem isolates incomplete
        // data from the final name. An interrupted process leaves a recognizable
        // stage for inspection. Recovery must never replay writes automatically.
        let mut stage = Stage::new(&to, ".sky-harbor-part-")?;
        let payload = stage.payload();
        let manifest = Manifest::build(&source, &mut stage, move_item, control, &mut progress)?;
        before.verify(&source)?;
        manifest.check_source(&source, control)?;
        stage.sync()?;
        manifest.check_stage(&payload, control)?;
        stage.verify()?;
        to.verify()?;
        from.verify()?;
        control.check()?;
        let (path, backup) = if let Collision::Replace(confirmed) = self.collision {
            let old = exchange_confirmed(
                &mut stage,
                &payload,
                &requested,
                &to.public(&requested)?,
                confirmed,
            )?;
            (requested.clone(), Some(old))
        } else {
            match publish_new(&payload, &requested, self.collision, control) {
                Ok(path) => {
                    stage.published();
                    (path, None)
                }
                Err(Failure::Conflict(_)) if self.collision == Collision::Skip => {
                    return Ok(Outcome::Skipped);
                }
                Err(e) => return Err(e),
            }
        };
        let public = to.public(&path)?;
        to.sync().map_err(|e| partial(&public, backup.clone(), e))?;
        to.verify()
            .and_then(|_| from.verify())
            .map_err(|e| partial(&public, backup.clone(), e))?;
        let published = if move_item {
            let stamp = manifest
                .retire(&source, &path, &from, &to, control)
                .map_err(|err| interrupted_move(&public, backup.clone(), err))?;
            from.sync()
                .map_err(|e| partial(&public, backup.clone(), e))?;
            stamp
        } else {
            manifest
                .check_published(&path, control)
                .map_err(|err| interrupted_copy(&public, backup.clone(), err))?
        };
        Ok(Outcome::Done(Box::new(Receipt {
            path: public,
            published,
            published_in: to.id(),
            bytes: manifest.bytes,
            source_removed: move_item,
            backup,
            digest: manifest.root_digest(),
            generations: Some(Arc::new(manifest.into_generations())),
        })))
    }
}

fn same_target(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => Stamp::from_metadata(&x).same_node(Stamp::from_metadata(&y)),
        _ => false,
    }
}

fn publish_new(
    source: &Path,
    requested: &Path,
    policy: Collision,
    control: &Control,
) -> Result<PathBuf, Failure> {
    for attempt in 0..=100_000 {
        control.check()?;
        let candidate = unique_candidate(requested, attempt)?;
        match exclusive_rename(source, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if policy != Collision::KeepBoth {
                    return Err(Failure::Conflict(Stamp::read(&candidate)?));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "无法分配不冲突的名称").into())
}

fn exchange_confirmed(
    stage: &mut Stage,
    payload: &Path,
    requested: &Path,
    public: &Path,
    confirmed: Stamp,
) -> Result<PathBuf, Failure> {
    confirmed.verify(requested)?;
    let staged = Stamp::read(payload)?;
    // Disarm even the per-item destructor before exchanging with user data.
    // The old item survives even a crash immediately after RENAME_EXCHANGE.
    stage.retain();
    let retained = stage.visible.clone();
    let exchange = || renameat_with(CWD, payload, CWD, requested, RenameFlags::EXCHANGE);
    if let Err(error) = exchange() {
        return Err(Failure::Io(io::Error::new(
            io::Error::from(error).kind(),
            "目标卷无法安全交换文件，源文件和暂存内容均保留",
        )));
    }
    let old = Stamp::read(payload).map_err(|_| Failure::Recovery {
        path: retained.clone(),
    })?;
    if !old.same_after_rename(confirmed) {
        if Stamp::read(requested).is_ok_and(|s| staged.same_after_rename(s)) && exchange().is_ok() {
            return Err(Failure::Changed);
        }
        return Err(Failure::Recovery { path: retained });
    }
    let previous = payload.with_file_name("previous");
    exclusive_rename(payload, &previous)
        .map_err(|e| partial(public, Some(retained.join("payload")), e))?;
    let backup = retained.join("previous");
    stage
        .sync()
        .map_err(|e| partial(public, Some(backup.clone()), e))?;
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_after_publication_does_not_claim_the_target_is_absent() {
        let target = Path::new("visible");
        let backup = PathBuf::from("previous");
        let Failure::Published {
            destination,
            recovery,
            reason,
        } = interrupted_move(target, Some(backup.clone()), Failure::Cancelled)
        else {
            panic!("missing published status");
        };
        assert_eq!(destination, target);
        assert_eq!(recovery, Some(backup));
        assert!(reason.contains("源文件仍在原位置"));
        assert!(!reason.contains("未发布"));
    }

    #[test]
    fn stopping_the_copy_readback_reports_the_published_target_and_backup() {
        let target = Path::new("visible");
        let backup = PathBuf::from("previous");
        let Failure::Published {
            destination,
            recovery,
            reason,
        } = interrupted_copy(target, Some(backup.clone()), Failure::Cancelled)
        else {
            panic!("missing published status");
        };
        assert_eq!(destination, target);
        assert_eq!(recovery, Some(backup));
        assert!(reason.contains("停止核对副本"));
        assert!(!reason.contains("未发布"));
    }

    #[test]
    fn cleanup_report_preserves_both_recovery_locations() {
        let saved = PathBuf::from("retired/payload");
        let Failure::Published {
            recovery, reason, ..
        } = interrupted_move(
            Path::new("visible"),
            Some(PathBuf::from("old\nname/previous")),
            Failure::Recovery {
                path: saved.clone(),
            },
        )
        else {
            panic!("missing published status");
        };
        assert_eq!(recovery, Some(saved));
        assert!(reason.contains(r"old\nname/previous"));
        assert!(!reason.contains("old\nname/previous"));
    }
}
