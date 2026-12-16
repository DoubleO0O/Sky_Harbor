use sky_harbor::fs_ops::{trash::Trash, *};
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::symlink},
};
use tempfile::tempdir;

#[test]
fn trash_restore_round_trips_bytes_and_rechecks_conflict() {
    let d = tempdir().unwrap();
    let trash = Trash::in_data_dir(&d.path().join("data"));
    let source = d
        .path()
        .join(OsString::from_vec(vec![0xff, b'%', b'\n', b' ']));
    fs::write(&source, "mine").unwrap();
    let entry = trash.put(&source, Stamp::read(&source).unwrap()).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&entry.payload).unwrap(), b"mine");
    let list = trash.entries().unwrap();
    assert_eq!(list[0].original, source);
    fs::write(&source, "other").unwrap();
    let control = Control::default();
    assert!(matches!(
        trash.restore(&list[0], Collision::Ask, &control),
        Err(Failure::Conflict(_))
    ));
    assert!(matches!(
        trash.restore(&list[0], Collision::Skip, &control),
        Ok(Outcome::Skipped)
    ));
    assert_eq!(trash.entries().unwrap().len(), 1);
    let Outcome::Done(receipt) = trash
        .restore(&list[0], Collision::KeepBoth, &control)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(fs::read(&source).unwrap(), b"other");
    assert_eq!(fs::read(receipt.path).unwrap(), b"mine");
    assert!(trash.entries().unwrap().is_empty());
}
#[test]
fn invalid_trash_never_deletes_the_source() {
    let d = tempdir().unwrap();
    let trash = Trash::in_data_dir(d.path());
    let source = d.path().join("document");
    fs::write(&source, "keep").unwrap();
    symlink(d.path(), trash.root()).unwrap();
    assert!(trash.put(&source, Stamp::read(&source).unwrap()).is_err());
    assert_eq!(fs::read(source).unwrap(), b"keep");
}
#[test]
fn missing_parent_and_swapped_payload_refuse_restore() {
    let d = tempdir().unwrap();
    let trash = Trash::in_data_dir(&d.path().join("data"));
    let folder = d.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let source = folder.join("report");
    fs::write(&source, "safe").unwrap();
    let entry = trash.put(&source, Stamp::read(&source).unwrap()).unwrap();
    fs::remove_dir(&folder).unwrap();
    assert!(
        trash
            .restore(&entry, Collision::Ask, &Control::default())
            .is_err()
    );
    fs::create_dir(folder).unwrap();
    fs::rename(&entry.payload, d.path().join("kept")).unwrap();
    fs::write(&entry.payload, b"changed").unwrap();
    assert!(matches!(
        trash.restore(&entry, Collision::Ask, &Control::default()),
        Err(Failure::Changed)
    ));
    assert!(!source.exists());
}
#[test]
fn batch_does_not_collapse_partial_success() {
    let d = tempdir().unwrap();
    let file = |name: &str| d.path().join(name);
    for name in ["one", "two", "conflict", "three"] {
        fs::write(file(name), name).unwrap()
    }
    let tasks = vec![
        Transfer::new(file("one"), file("done"), Operation::Move),
        Transfer::new(file("two"), file("conflict"), Operation::Move),
        Transfer::new(file("three"), file("cancelled"), Operation::Move),
    ];
    let mut results = vec![];
    let ctl = Control::default();
    execute_batch(tasks, &ctl, |event| {
        if let BatchUpdate::Finished(item) = event {
            if item.index == 1 {
                ctl.cancel()
            }
            results.push(item.outcome)
        }
    });
    assert!(matches!(
        &results[..],
        [
            Ok(Outcome::Done(_)),
            Err(Failure::Conflict(_)),
            Err(Failure::Cancelled)
        ]
    ));
    assert_eq!(fs::read(file("done")).unwrap(), b"one");
    assert!(!file("one").exists());
    for name in ["two", "conflict", "three"] {
        assert_eq!(fs::read(file(name)).unwrap(), name.as_bytes())
    }
}

#[test]
fn create_rejects_non_leaf_names_and_never_truncates() {
    let d = tempdir().unwrap();
    for name in ["", "..", ".", "a/b", "/tmp/escape", "a\0b"] {
        assert!(matches!(
            create(d.path(), name.as_ref(), false),
            Err(Failure::InvalidName)
        ));
    }
    let p = create(d.path(), "note".as_ref(), false).unwrap();
    fs::write(&p, b"text").unwrap();
    assert!(matches!(
        create(d.path(), "note".as_ref(), false),
        Err(Failure::Conflict(_))
    ));
    assert_eq!(fs::read(&p).unwrap(), b"text");
}

#[test]
fn restoring_rejects_a_replaced_bin_even_when_the_leaf_is_moved_back() {
    for which in ["files", "info"] {
        let d = tempdir().unwrap();
        let trash = Trash::in_data_dir(&d.path().join("user-data"));
        let source = d.path().join("document");
        fs::write(&source, "restore me").unwrap();
        let entry = trash.put(&source, Stamp::read(&source).unwrap()).unwrap();
        let old_dir = trash.root().join(which);
        let parked = d.path().join("parked");
        fs::rename(&old_dir, &parked).unwrap();
        fs::create_dir(&old_dir).unwrap();
        let original = fs::read_dir(&parked).unwrap().next().unwrap().unwrap();
        fs::rename(original.path(), old_dir.join(original.file_name())).unwrap();
        assert!(matches!(
            trash.restore(&entry, Collision::Ask, &Control::default()),
            Err(Failure::Changed)
        ));
        assert!(!source.exists());
        assert_eq!(fs::read(&entry.payload).unwrap(), b"restore me");
        assert_eq!(fs::read_dir(trash.root().join("info")).unwrap().count(), 1);
    }
}

#[test]
fn duplicate_trash_paths_and_cancelled_restore_never_touch_either_destination() {
    let d = tempdir().unwrap();
    let trash = Trash::in_data_dir(&d.path().join("data"));
    let source = d.path().join("one");
    let other = d.path().join("two");
    fs::write(&source, "restorable").unwrap();
    let item = trash.put(&source, Stamp::read(&source).unwrap()).unwrap();
    let stop = Control::default();
    stop.cancel();
    assert!(matches!(
        trash.restore(&item, Collision::Ask, &stop),
        Err(Failure::Cancelled)
    ));
    let info = fs::read_dir(trash.root().join("info"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let exact = fs::read_to_string(&info).unwrap();
    for extra in [
        format!("Path={}", other.display()),
        "DeletionDate=2026-01-01T12:00:00".to_owned(),
    ] {
        let duplicate = format!("{exact}{extra}\n");
        fs::write(&info, &duplicate).unwrap();
        assert!(trash.entries().unwrap().is_empty());
        assert!(
            trash
                .restore(&item, Collision::Ask, &Control::default())
                .is_err()
        );
        assert_eq!(fs::read_to_string(&info).unwrap(), duplicate);
        assert_eq!(fs::read(&item.payload).unwrap(), b"restorable");
        assert!(!source.exists() && !other.exists());
    }
}
