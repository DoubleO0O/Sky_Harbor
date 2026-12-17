//! Exercise the exact gap between the last successful content check and
//! retirement without relying on thread scheduling or a slow device.
use super::*;

fn edit_same_size(path: &Path) {
    let meta = fs::symlink_metadata(path).unwrap();
    let before = Stamp::from_metadata(&meta);
    let mut output = OpenOptions::new().write(true).open(path).unwrap();
    // A filesystem can reuse a clock tick. Require an actual generation change.
    for _ in 0..100 {
        output.rewind().unwrap();
        output.write_all(b"edited").unwrap();
        output.set_modified(meta.modified().unwrap()).unwrap();
        let after = Stamp::read(path).unwrap();
        assert!(before.same_after_rename(after));
        if before != after {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("no observable ctime change");
}

enum Edit {
    Root,
    Child,
    DuringCleanup,
}

fn exercise_late_edit(phase: Edit) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let from = Parent::open(root, None).unwrap();
    let to = Parent::open(root, None).unwrap();
    let source = root.join("original");
    let destination = root.join("published");
    let (input, output) = if !matches!(phase, Edit::Root) {
        fs::create_dir(&source).unwrap();
        (source.join("member"), destination.join("member"))
    } else {
        (source.clone(), destination.clone())
    };
    fs::write(&input, b"source").unwrap();
    let control = Control::default();
    let mut stage = Stage::new(&to, ".sky-harbor-part-").unwrap();
    let manifest = Manifest::build(&source, &mut stage, true, &control, &mut |_| {}).unwrap();
    stage.sync().unwrap();
    manifest.check_stage(&stage.payload(), &control).unwrap();
    exclusive_rename(&stage.payload(), &destination).unwrap();
    stage.published();
    to.sync().unwrap();
    let published = manifest
        .verify_target(&destination, Operation::Move, &control)
        .unwrap();
    assert_eq!(fs::read(&output).unwrap(), b"source");
    if matches!(phase, Edit::DuringCleanup) {
        let holding = Stage::new(&from, ".sky-harbor-retired-").unwrap();
        exclusive_rename(&source, &holding.payload()).unwrap();
        edit_same_size(&output);
        let result = Manifest::clear_retired(&manifest.entries, &holding, &published);
        assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
        let retained = holding.visible.join("payload/member");
        drop(holding);
        assert_eq!(fs::read(retained).unwrap(), b"source");
        assert_eq!(fs::read(&output).unwrap(), b"edited");
        return;
    }

    edit_same_size(&output);
    let result = manifest.retire_verified(&source, &published, &from, &to, &control);
    assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
    assert_eq!(fs::read(&input).unwrap(), b"source");
    assert_eq!(fs::read(&output).unwrap(), b"edited");
    drop(stage);
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn changed_child_after_readback_restores_the_source_tree() {
    exercise_late_edit(Edit::Child);
}

#[test]
fn changed_root_after_readback_restores_the_source_file() {
    exercise_late_edit(Edit::Root);
}

#[test]
fn late_child_edit_during_cleanup_preserves_the_recovery_copy() {
    exercise_late_edit(Edit::DuringCleanup);
}

// A rename and each unlink can legitimately change ctime. Interleave an
// editor with the real cleanup loop, without a timer or a worker thread.
fn retired_write(links: usize, edit: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let parent = Parent::open(tmp.path(), None).unwrap();
    let source = tmp.path().join("source");
    let destination = tmp.path().join("published");
    let input = if links == 1 {
        source.clone()
    } else {
        fs::create_dir(&source).unwrap();
        source.join("primary")
    };
    fs::write(&input, b"source").unwrap();
    for i in 1..links {
        fs::hard_link(&input, source.join(format!("link-{i}"))).unwrap();
    }
    let control = Control::default();
    let mut stage = Stage::new(&parent, ".sky-harbor-part-").unwrap();
    let manifest = Manifest::build(&source, &mut stage, true, &control, &mut |_| {}).unwrap();
    stage.sync().unwrap();
    manifest.check_stage(&stage.payload(), &control).unwrap();
    exclusive_rename(&stage.payload(), &destination).unwrap();
    stage.published();
    parent.sync().unwrap();
    let published = manifest
        .verify_target(&destination, Operation::Move, &control)
        .unwrap();
    let holding = Stage::new(&parent, ".sky-harbor-retired-").unwrap();
    exclusive_rename(&source, &holding.payload()).unwrap();
    let last = &manifest.entries[links - 1].relative;
    let retained = resolve(&holding.visible.join("payload"), last);
    let mut observed = false;
    let entries = manifest.entries.iter().inspect(|entry| {
        if entry.relative == *last {
            assert_eq!(fs::metadata(&retained).unwrap().nlink(), 1);
            assert_eq!(fs::read(&retained).unwrap(), b"source");
            if edit {
                edit_same_size(&retained);
            }
            observed = true;
        }
    });
    let result = Manifest::clear_retired(entries, &holding, &published);
    assert!(observed);
    drop(holding);
    for entry in manifest.entries.iter().take(links) {
        let path = resolve(&destination, &entry.relative);
        assert_eq!(fs::read(&path).unwrap(), b"source");
        assert_eq!(fs::metadata(path).unwrap().nlink(), links as u64);
    }
    if edit {
        assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
        assert_eq!(fs::read(retained).unwrap(), b"edited");
    } else {
        result.unwrap();
        assert!(!retained.exists());
    }
}

#[test]
fn root_write_with_restored_mtime_survives_retirement() {
    retired_write(1, true);
}

#[test]
fn last_hard_link_write_with_restored_mtime_survives_retirement() {
    retired_write(2, true);
    retired_write(4, true);
}

#[test]
fn unchanged_roots_and_hard_link_groups_finish_retirement() {
    retired_write(1, false);
    retired_write(2, false);
    retired_write(4, false);
}

#[test]
fn an_edit_before_the_post_unlink_stat_still_needs_a_digest_check() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("first");
    let last = tmp.path().join("last");
    let copy = tmp.path().join("published");
    fs::create_dir(&copy).unwrap();
    fs::write(&first, b"source").unwrap();
    fs::hard_link(&first, &last).unwrap();
    fs::write(copy.join("last"), b"source").unwrap();
    let source = Stamp::read(&first).unwrap();
    let entry = Entry {
        relative: "last".into(),
        source,
        source_links: 2,
        copy: Stamp::read(copy.join("last")).unwrap(),
        is_dir: false,
        hash: Some(sha256(&last, &Control::default()).unwrap()),
        access: Some(Arc::new(
            attributes::Access::read(&File::open(&last).unwrap(), true).unwrap(),
        )),
    };
    let published = Published {
        path: &copy,
        root: Stamp::read(&copy).unwrap(),
    };
    let pinned = open_input(&first, source).unwrap();
    fs::remove_file(first).unwrap();
    edit_same_size(&last);
    let after = pinned.metadata().unwrap();
    let mut files = RetiredFiles::default();
    files.remaining.insert(
        (source.device, source.inode),
        (Stamp::from_metadata(&after), after.nlink()),
    );
    let result = files.remove(&entry, &last, &published);
    assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
    assert_eq!(fs::read(last).unwrap(), b"edited");
    assert_eq!(fs::read(copy.join("last")).unwrap(), b"source");
}

// Delay publication until after the last preflight, without a clock race.
#[test]
fn a_root_copy_with_an_intervening_write_is_not_confirmed() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = Parent::open(tmp.path(), None).unwrap();
    let source = tmp.path().join("source");
    let destination = tmp.path().join("copy");
    fs::write(&source, b"source").unwrap();
    let control = Control::default();
    let mut stage = Stage::new(&parent, ".sky-harbor-part-").unwrap();
    let manifest = Manifest::build(&source, &mut stage, false, &control, &mut |_| {}).unwrap();
    stage.sync().unwrap();
    manifest.check_stage(&stage.payload(), &control).unwrap();
    edit_same_size(&stage.payload());
    exclusive_rename(&stage.payload(), &destination).unwrap();
    stage.published();
    parent.sync().unwrap();
    let result = manifest.check_published(&destination, &control);
    assert!(matches!(result, Err(Failure::Verification)), "{result:?}");
    assert_eq!(fs::read(source).unwrap(), b"source");
    assert_eq!(fs::read(destination).unwrap(), b"edited");
}

#[test]
fn an_unlisted_root_member_prevents_confirmation_and_retirement() {
    for moving in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let parent = Parent::open(tmp.path(), None).unwrap();
        let source = tmp.path().join("original");
        let destination = tmp.path().join("published");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("one"), b"source").unwrap();
        let control = Control::default();
        let mut stage = Stage::new(&parent, ".sky-harbor-part-").unwrap();
        let manifest = Manifest::build(&source, &mut stage, moving, &control, &mut |_| {}).unwrap();
        stage.sync().unwrap();
        let payload = stage.payload();
        manifest.check_stage(&payload, &control).unwrap();
        let dir = File::open(&payload).unwrap();
        let mtime = dir.metadata().unwrap().modified().unwrap();
        fs::write(payload.join("extra"), b"another writer").unwrap();
        dir.set_modified(mtime).unwrap();
        exclusive_rename(&payload, &destination).unwrap();
        stage.published();
        parent.sync().unwrap();
        let result = if moving {
            manifest.retire(&source, &destination, &parent, &parent, &control)
        } else {
            manifest.check_published(&destination, &control)
        };
        assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
        assert_eq!(fs::read(source.join("one")).unwrap(), b"source");
        assert_eq!(fs::read(destination.join("one")).unwrap(), b"source");
        assert_eq!(
            fs::read(destination.join("extra")).unwrap(),
            b"another writer"
        );
    }
}

#[test]
fn digest_rejects_short_and_long_reads_and_stops_after_one_extra_byte() {
    for n in [0, 1, 3, 4, 5, 9] {
        let control = Control::default();
        let expected = Sha256::digest(vec![42; n]).into();
        let mut buffer = [0; 4];
        let mut exact = io::repeat(42).take(n as u64);
        assert_eq!(
            read_digest(&mut exact, n as u64, &control, &mut buffer).unwrap(),
            Some(expected)
        );
        let mut growing = io::repeat(42).take(100);
        assert_eq!(
            read_digest(&mut growing, n as u64, &control, &mut buffer).unwrap(),
            None
        );
        assert_eq!(growing.limit(), 100 - n as u64 - 1);
        let mut short = io::repeat(42).take(n as u64);
        assert_eq!(
            read_digest(&mut short, n as u64 + 1, &control, &mut buffer).unwrap(),
            None
        );
    }
}

#[test]
fn digest_retries_interrupts_and_honors_cancellation_before_the_probe() {
    struct Interrupted {
        calls: u32,
        stop: Option<Control>,
    }
    impl Read for Interrupted {
        fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
            self.calls += 1;
            match self.calls {
                1 => Err(io::ErrorKind::Interrupted.into()),
                2 => {
                    target[0] = 7;
                    if let Some(control) = &self.stop {
                        control.cancel();
                    }
                    Ok(1)
                }
                3 => Ok(0),
                _ => panic!("unexpected read"),
            }
        }
    }
    let control = Control::default();
    let mut input = Interrupted {
        calls: 0,
        stop: None,
    };
    let mut buffer = [0; 8];
    let digest = read_digest(&mut input, 1, &control, &mut buffer).unwrap();
    assert_eq!(digest, Some(Sha256::digest([7]).into()));
    assert_eq!(input.calls, 3);
    let mut input = Interrupted {
        calls: 0,
        stop: Some(control.clone()),
    };
    assert!(matches!(
        read_digest(&mut input, 1, &control, &mut buffer),
        Err(Failure::Cancelled)
    ));
    assert_eq!(input.calls, 2);
}

#[test]
fn root_metadata_and_extra_aliases_survive_a_failed_move() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    for (tree, alias) in [(false, false), (true, false), (false, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let parent = Parent::open(tmp.path(), None).unwrap();
        let source = tmp.path().join("original");
        let destination = tmp.path().join("published");
        let other = tmp.path().join("outside");
        if tree {
            fs::create_dir(&source).unwrap();
        } else {
            fs::write(&source, b"bytes").unwrap();
        }
        let key = "user.test";
        setxattr(&source, key, b"original", XattrFlags::empty()).unwrap();
        let mut stage = Stage::new(&parent, ".sky-harbor-part-").unwrap();
        let control = Control::default();
        let manifest = Manifest::build(&source, &mut stage, true, &control, &mut |_| {}).unwrap();
        stage.sync().unwrap();
        let payload = stage.payload();
        manifest.check_stage(&payload, &control).unwrap();
        if alias {
            fs::hard_link(&payload, &other).unwrap();
        } else {
            setxattr(&payload, key, b"modified", XattrFlags::empty()).unwrap();
        }
        exclusive_rename(&payload, &destination).unwrap();
        stage.published();
        parent.sync().unwrap();
        let result = manifest.retire(&source, &destination, &parent, &parent, &control);
        assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
        let mut buf = [0u8; 16];
        let n = getxattr(&source, key, &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], b"original");
        if alias {
            assert_eq!(fs::metadata(&destination).unwrap().nlink(), 2);
            assert_eq!(fs::read(other).unwrap(), b"bytes");
        } else {
            let n = getxattr(&destination, key, &mut buf[..]).unwrap();
            assert_eq!(&buf[..n], b"modified");
        }
    }
}

#[test]
fn root_metadata_written_at_retirement_is_not_discarded() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    for tree in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let parent = Parent::open(tmp.path(), None).unwrap();
        let source = tmp.path().join("original");
        let destination = tmp.path().join("published");
        if tree {
            fs::create_dir(&source).unwrap();
        } else {
            fs::write(&source, b"bytes").unwrap();
        }
        let mut stage = Stage::new(&parent, ".sky-harbor-part-").unwrap();
        let control = Control::default();
        let manifest = Manifest::build(&source, &mut stage, true, &control, &mut |_| {}).unwrap();
        stage.sync().unwrap();
        exclusive_rename(&stage.payload(), &destination).unwrap();
        stage.published();
        parent.sync().unwrap();
        let published = manifest
            .verify_target(&destination, Operation::Move, &control)
            .unwrap();
        let holding = Stage::new(&parent, ".sky-harbor-retired-").unwrap();
        let key = "user.test";
        // An update before the private rename can share its new ctime.
        setxattr(&source, key, b"save", XattrFlags::empty()).unwrap();
        exclusive_rename(&source, &holding.payload()).unwrap();
        let result = Manifest::clear_retired(&manifest.entries, &holding, &published);
        assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
        let mut buf = [0u8; 16];
        let n = getxattr(holding.payload(), key, &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], b"save");
        assert!(destination.exists());
    }
}

#[test]
fn directory_verification_rechecks_members_and_access_after_sync() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    let tmp = tempfile::tempdir().unwrap();
    let inner = tmp.path().join("inner");
    fs::create_dir(&inner).unwrap();
    let dir = File::open(&inner).unwrap();
    let key = "user.sky-harbor-test";
    setxattr(&inner, key, b"before", XattrFlags::empty()).unwrap();
    fs::write(inner.join("one"), b"source").unwrap();
    let control = Control::default();
    let proof = attributes::Access::read(&dir, true).unwrap();
    let modified = dir.metadata().unwrap().modified().unwrap();
    let check = |expected, moving| verify_directory(&dir, &proof, expected, moving, &control);
    dir.sync_all().unwrap();
    check(1, true).unwrap();

    fs::write(inner.join("extra"), b"unlisted").unwrap();
    dir.set_modified(modified).unwrap();
    dir.sync_all().unwrap();
    for moving in [false, true] {
        assert!(matches!(check(1, moving), Err(Failure::Changed)));
        assert!(matches!(check(3, moving), Err(Failure::Changed)));
        check(2, moving).unwrap();
    }
    setxattr(&inner, key, b"edited", XattrFlags::empty()).unwrap();
    dir.sync_all().unwrap();
    for moving in [false, true] {
        assert!(matches!(check(2, moving), Err(Failure::Changed)));
    }
    let mut value = [0; 16];
    let n = getxattr(&inner, key, &mut value[..]).unwrap();
    assert_eq!(&value[..n], b"edited");
    assert_eq!(fs::read(inner.join("extra")).unwrap(), b"unlisted");
    control.cancel();
    assert!(matches!(check(2, true), Err(Failure::Cancelled)));
}

#[test]
fn updating_a_link_timestamp_never_retimes_a_substituted_name() {
    use rustix::fs::{Timestamps, utimensat};
    use rustix::time::Timespec;

    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let staged = tmp.path().join("staged");
    let saved = tmp.path().join("saved");
    let other = tmp.path().join("other");
    fs::write(&other, b"unrelated").unwrap();
    symlink("missing", &source).unwrap();
    symlink("missing", &staged).unwrap();
    let time = Timespec {
        tv_sec: 1_600_000_000,
        tv_nsec: 123_456_789,
    };
    let times = Timestamps {
        last_access: time,
        last_modification: time,
    };
    utimensat(CWD, &source, &times, AtFlags::SYMLINK_NOFOLLOW).unwrap();
    let meta = fs::symlink_metadata(&source).unwrap();
    let link = open_link(&staged).unwrap();
    fs::rename(&staged, &saved).unwrap();
    symlink("other", &staged).unwrap();
    let substitute = Stamp::read(&staged).unwrap();
    let referent = Stamp::read(&other).unwrap();
    let (_, written) = attributes::link(&source, &meta, &link, true).unwrap();
    assert_eq!(written, Stamp::read(&saved).unwrap());
    assert_eq!(written.modified, Stamp::from_metadata(&meta).modified);
    assert!(matches!(written.verify(&staged), Err(Failure::Changed)));
    substitute.verify(&staged).unwrap();
    referent.verify(&other).unwrap();
    assert_eq!(fs::read_link(staged).unwrap(), Path::new("other"));
    assert_eq!(fs::read_link(saved).unwrap(), Path::new("missing"));
    assert!(matches!(open_link(&other), Err(Failure::Changed)));
}
