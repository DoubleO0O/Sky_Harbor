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
        let result = manifest.clear_retired(&holding, &published);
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
