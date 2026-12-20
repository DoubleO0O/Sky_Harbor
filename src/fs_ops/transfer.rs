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

/// Keep the historical publication path for refresh and diagnosis. Only add a
/// current location if the pinned parent and the exact published entry agree.
fn describe_location(mut failure: Failure, parent: &Parent, stamp: Stamp) -> Failure {
    if let Failure::Published {
        destination,
        reason,
        ..
    } = &mut failure
    {
        match parent.current_entry(destination, stamp) {
            Some(current) if current != *destination => {
                reason.push_str("\n    目标目录已移动，核对到的目标 ");
                reason.push_str(&crate::path_text::display_name(current.as_os_str()));
            }
            None => reason.push_str("\n    无法确认目标现址，请核对原卷和目录"),
            _ => {}
        }
    }
    failure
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
            match publish_new(&source, &requested, self.collision, control, || {
                from.verify()?;
                to.verify()?;
                before.verify(&source)
            }) {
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
                        .and_then(|_| published.verify(&path))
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
        let staged = manifest.staged_root()?;
        let ready = || {
            stage.verify()?;
            to.verify()?;
            from.verify()?;
            before.verify(&source)?;
            staged.verify(&payload)
        };
        let (path, backup) = if let Collision::Replace(confirmed) = self.collision {
            ready()?;
            control.check()?;
            let old = exchange_confirmed(
                &mut stage,
                &payload,
                &requested,
                &to.public(&requested)?,
                confirmed,
            )?;
            (requested.clone(), Some(old))
        } else {
            match publish_new(&payload, &requested, self.collision, control, ready) {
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
        // Release the empty stage before syncing the destination and before
        // the longer readback and retirement passes. A replacement keeps the
        // old target, so retain its handle for the final check and for errors.
        let retained = if backup.is_some() {
            Some(stage)
        } else {
            drop(stage);
            None
        };
        let public = to.public(&path)?;
        let backup_location = || {
            retained
                .as_ref()
                .map(|dir| dir.recovery_path().with_file_name("previous"))
        };
        let observed = Stamp::read(&path)
            .ok()
            .filter(|s| staged.same_after_rename(*s))
            .ok_or_else(|| partial(&public, backup_location(), Failure::Changed))?;
        let report = |err| describe_location(err, &to, observed);
        let incomplete = |err| report(partial(&public, backup_location(), err));
        let verify_backup = || {
            if let (Some(dir), Collision::Replace(old)) = (&retained, self.collision) {
                dir.verify()?;
                let previous = dir.payload().with_file_name("previous");
                if !Stamp::read(previous).is_ok_and(|s| old.same_after_rename(s)) {
                    return Err(Failure::Changed);
                }
            }
            Ok(())
        };
        to.sync().map_err(|e| incomplete(Failure::Io(e)))?;
        to.verify()
            .and_then(|_| from.verify())
            .and_then(|_| verify_backup())
            .and_then(|_| observed.verify(&path))
            .map_err(incomplete)?;
        let published = if move_item {
            let stamp = manifest
                .retire(&source, &path, &from, &to, control)
                .map_err(|err| report(interrupted_move(&public, backup_location(), err)))?;
            from.sync().map_err(|e| incomplete(Failure::Io(e)))?;
            stamp
        } else {
            manifest
                .check_published(&path, control)
                .map_err(|err| report(interrupted_copy(&public, backup_location(), err)))?
        };
        let bytes = manifest.bytes;
        let digest = manifest.root_digest();
        let generations = Some(Arc::new(manifest.into_generations()));
        // Verification, source retirement and journal conversion can all take
        // time. Do not acknowledge a path that now names a different object.
        from.verify()
            .and_then(|_| to.verify())
            .and_then(|_| verify_backup())
            .and_then(|_| published.verify(&path))
            .map_err(incomplete)?;
        Ok(Outcome::Done(Box::new(Receipt {
            path: public,
            published,
            published_in: to.id(),
            bytes,
            source_removed: move_item,
            backup,
            digest,
            generations,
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
    mut verify: impl FnMut() -> Result<(), Failure>,
) -> Result<PathBuf, Failure> {
    for attempt in 0..=100_000 {
        control.check()?;
        let candidate = unique_candidate(requested, attempt)?;
        // Keep-both can encounter many occupied names. Revalidate the
        // original entry on each attempt, not just when entering the loop.
        verify()?;
        control.check()?;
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
    fn a_recovery_message_follows_the_pinned_directory_but_never_a_different_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("selected");
        let moved = tmp.path().join("renamed\nfolder");
        let public = folder.join("report");
        fs::create_dir(&folder).unwrap();
        fs::write(&public, "original").unwrap();
        let parent = Parent::open(&folder, None).unwrap();
        let stamp = Stamp::read(&public).unwrap();
        let message = || {
            let error = partial(&public, None, Failure::Changed);
            let Failure::Published {
                destination,
                reason,
                ..
            } = describe_location(error, &parent, stamp)
            else {
                panic!()
            };
            assert_eq!(destination, public);
            reason
        };
        assert_eq!(message(), Failure::Changed.to_string());
        fs::rename(&folder, &moved).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(&public, "substitute").unwrap();
        let text = message();
        assert!(text.contains(r"renamed\nfolder/report"));
        assert!(!text.contains("renamed\nfolder/report"));
        fs::rename(moved.join("report"), moved.join("kept")).unwrap();
        fs::write(moved.join("report"), "another").unwrap();
        assert!(message().contains("无法确认目标现址"));
        assert!(!message().contains("renamed"));
        assert_eq!(fs::read(&public).unwrap(), b"substitute");
        assert_eq!(fs::read(moved.join("kept")).unwrap(), b"original");
    }

    #[test]
    fn retries_revalidate_the_source_before_trying_a_different_name() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("occupied");
        let saved = tmp.path().join("saved");
        fs::write(&source, "original").unwrap();
        fs::write(&target, "existing").unwrap();
        let original = Stamp::read(&source).unwrap();
        let mut attempt = 0;
        let result = publish_new(
            &source,
            &target,
            Collision::KeepBoth,
            &Control::default(),
            || {
                attempt += 1;
                if attempt == 2 {
                    fs::rename(&source, &saved).unwrap();
                    fs::write(&source, "later").unwrap();
                }
                original.verify(&source)
            },
        );
        assert_eq!(attempt, 2);
        assert!(matches!(result, Err(Failure::Changed)));
        assert_eq!(fs::read(&saved).unwrap(), b"original");
        assert_eq!(fs::read(&source).unwrap(), b"later");
        assert_eq!(fs::read(&target).unwrap(), b"existing");
        assert!(!unique_candidate(&target, 1).unwrap().exists());
    }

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
