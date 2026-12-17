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
    let published = manifest.verify_move_target(&destination, &control).unwrap();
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
    let published = manifest.verify_move_target(&destination, &control).unwrap();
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
