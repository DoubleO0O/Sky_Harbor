use sky_harbor::{
    catalog::Catalog,
    fs_ops::{Control, DirectoryId, Failure, Operation, Outcome, Stamp, Transfer, trash::Trash},
    jobs::{self, Decision, Job},
};
use std::{fs, path::Path};
use tempfile::tempdir;
fn transfer(src: &Path, dst: &Path, op: Operation, labels: bool) -> Job {
    Job::Transfer {
        task: Transfer::new(src, dst, op)
            .expect_source(Stamp::read(src).unwrap())
            .expect_source_parent(DirectoryId::read(src.parent().unwrap()).unwrap())
            .expect_destination(DirectoryId::read(dst.parent().unwrap()).unwrap()),
        copy_labels: labels,
    }
}

#[test]
fn outcomes_pin_each_published_item_instead_of_resolving_its_name_on_refresh() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = root.join("source");
    let moving = root.join("moving");
    fs::write(&source, b"first").unwrap();
    fs::write(&moving, b"moved").unwrap();
    let create = |name: &str, directory| Job::Create {
        folder: root.to_owned(),
        id: DirectoryId::read(root).unwrap(),
        name: name.into(),
        directory,
    };
    let report = jobs::run(
        vec![
            create("created", false),
            create("folder", true),
            transfer(&source, &root.join("copy"), Operation::Copy, false),
            transfer(&moving, &root.join("renamed"), Operation::Move, false),
            Job::Trash {
                source: source.clone(),
                parent: DirectoryId::read(source.parent().unwrap()).unwrap(),
                stamp: Stamp::read(&source).unwrap(),
            },
        ],
        &Trash::in_data_dir(root),
        &root.join("catalog.json"),
        &Control::default(),
        |_| {},
        |_| panic!("No conflicts expected"),
    );
    assert_eq!(report.completed, 5, "{report:?}");
    assert_eq!(report.records.len(), 5);
    for record in &report.records {
        let Ok(Outcome::Done(item)) = &record.result else {
            panic!("{record:?}")
        };
        assert_eq!(Stamp::read(&item.path).unwrap(), item.published);
        assert_eq!(
            DirectoryId::read(item.path.parent().unwrap()).unwrap(),
            item.published_in
        );
        if record.trashed {
            continue;
        }
        let backup = item.path.with_extension("original");
        fs::rename(&item.path, &backup).unwrap();
        if backup.is_dir() {
            fs::create_dir(&item.path).unwrap();
        } else {
            fs::copy(&backup, &item.path).unwrap();
        }
        assert_ne!(Stamp::read(&item.path).unwrap(), item.published);
    }
}

#[test]
fn a_cancelled_queue_keeps_completed_skipped_and_unstarted_items_distinct() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let sub = home.join("copies");
    fs::create_dir(&sub).unwrap();
    let mut requests = vec![];
    for i in 0..5 {
        let input = home.join(i.to_string());
        let out = sub.join(i.to_string());
        fs::write(&input, [i]).unwrap();
        if i == 1 || i == 3 {
            fs::write(&out, b"existing").unwrap()
        }
        requests.push(transfer(&input, &out, Operation::Move, false))
    }
    fs::write(home.join("2"), "edited after enqueue").unwrap();
    let report = jobs::run(
        requests,
        &Trash::in_data_dir(home),
        &home.join("catalog.json"),
        &Control::default(),
        |_| {},
        |conflict| {
            if conflict.requested == sub.join("1") {
                fs::remove_file(conflict.requested).unwrap();
                Decision::Skip
            } else {
                Decision::Cancel
            }
        },
    );
    assert_eq!(
        (
            report.completed,
            report.skipped,
            report.failed,
            report.cancelled
        ),
        (1, 1, 1, 2)
    );
    assert_eq!(report.records.len(), 5);
    assert!(!home.join("0").exists());
    assert_eq!(fs::read(sub.join("0")).unwrap(), [0]);
    for i in 1..5 {
        assert!(home.join(i.to_string()).exists())
    }
    assert!(!sub.join("1").exists());
    assert_eq!(fs::read(sub.join("3")).unwrap(), b"existing");
    assert!(!sub.join("4").exists());
}

#[test]
fn queue_updates_tags_on_move_restore_and_only_opt_in_copy() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = root.join("labels.json");
    let trash = Trash::in_data_dir(root);
    let a = root.join("a");
    let b = root.join("b");
    let c = root.join("c");
    let d = root.join("d");
    fs::write(&a, "source").unwrap();
    Catalog::change(&db, |cat| cat.set_many(std::slice::from_ref(&a), 1, true)).unwrap();
    let run = |jobs| {
        jobs::run(
            jobs,
            &trash,
            &db,
            &Control::default(),
            |_| {},
            |_| Decision::KeepBoth,
        )
    };
    let r = run(vec![
        transfer(&a, &c, Operation::Copy, false),
        transfer(&a, &d, Operation::Copy, true),
        transfer(&a, &b, Operation::Move, false),
    ]);
    assert_eq!(r.completed, 3);
    let cat = Catalog::load(&db).unwrap();
    assert_eq!(cat.tags(&d).len(), 1);
    assert_eq!(cat.tags(&b).len(), 1);
    assert!(cat.tags(&c).is_empty());
    let r = run(vec![Job::Trash {
        source: b.clone(),
        parent: DirectoryId::read(b.parent().unwrap()).unwrap(),
        stamp: Stamp::read(&b).unwrap(),
    }]);
    assert_eq!(r.completed, 1);
    assert!(!b.exists());
    let entry = trash.entries().unwrap().pop().unwrap();
    fs::write(&b, "new occupant").unwrap();
    let r = run(vec![Job::Restore(entry)]);
    let Ok(Outcome::Done(receipt)) = &r.records[0].result else {
        panic!("expected restore")
    };
    assert_ne!(receipt.path, b);
    assert_eq!(fs::read(&b).unwrap(), b"new occupant");
    assert_eq!(fs::read(&receipt.path).unwrap(), b"source");
    assert_eq!(Catalog::load(&db).unwrap().tags(&receipt.path).len(), 1);
    assert!(Catalog::load(&db).unwrap().tags(&b).is_empty());
}
#[test]
fn conflict_decision_cannot_replace_a_new_generation_or_truncate_on_create() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let src = root.join("a");
    let dest = root.join("b");
    fs::write(&src, "unchanged").unwrap();
    fs::write(&dest, "old").unwrap();
    let job = transfer(&src, &dest, Operation::Move, false);
    let create = Job::Create {
        folder: root.into(),
        name: "b".into(),
        id: DirectoryId::read(root).unwrap(),
        directory: false,
    };
    let report = jobs::run(
        vec![job, create],
        &Trash::in_data_dir(root),
        &root.join("cat.json"),
        &Control::default(),
        |_| {},
        |old| {
            assert_eq!(old.existing.kind_name(), "文件");
            fs::write(&dest, "concurrent write").unwrap();
            Decision::Replace
        },
    );
    assert_eq!(report.failed, 2);
    assert!(matches!(report.records[0].result, Err(Failure::Changed)));
    assert_eq!(fs::read(&dest).unwrap(), b"concurrent write");
    assert_eq!(fs::read(&src).unwrap(), b"unchanged");
}
#[test]
fn damaged_catalog_never_gets_overwritten_by_a_file_move() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = root.join("cat.json");
    let a = root.join("file");
    let b = root.join("new");
    fs::write(&db, "{broken").unwrap();
    fs::write(&a, "keep").unwrap();
    let report = jobs::run(
        vec![transfer(&a, &b, Operation::Move, false)],
        &Trash::in_data_dir(root),
        &db,
        &Control::default(),
        |_| {},
        |_| Decision::Skip,
    );
    assert_eq!((report.completed, report.warnings), (1, 1));
    assert_eq!(fs::read(&db).unwrap(), b"{broken");
    assert_eq!(fs::read(&b).unwrap(), b"keep");
}

#[test]
fn queued_move_rejects_a_replaced_parent_even_when_the_same_inode_is_present() {
    for retry in [false, true] {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let selected = path.join("selected");
        let replacement = path.join("substitute");
        let held = path.join("held");
        let target = path.join("published");
        fs::create_dir(&selected).unwrap();
        fs::create_dir(&replacement).unwrap();
        let source = selected.join("file");
        fs::write(&source, "kept").unwrap();
        fs::hard_link(&source, replacement.join("file")).unwrap();
        let original = Stamp::read(&source).unwrap();
        let task = transfer(&source, &target, Operation::Move, false);
        let swap = || {
            fs::rename(&selected, &held).unwrap();
            fs::rename(&replacement, &selected).unwrap();
            assert_eq!(Stamp::read(&source).unwrap(), original);
        };
        if retry {
            fs::write(&target, "occupied").unwrap();
        } else {
            swap();
        }
        let mut asked = false;
        let report = jobs::run(
            vec![task],
            &Trash::in_data_dir(path),
            &path.join("catalog.json"),
            &Control::default(),
            |_| {},
            |_| {
                assert!(!asked);
                asked = true;
                swap();
                Decision::KeepBoth
            },
        );
        assert_eq!(asked, retry);
        assert!(
            matches!(report.records[0].result, Err(Failure::Changed)),
            "{report:?}"
        );
        assert_eq!(report.failed, 1);
        assert_eq!(fs::read(held.join("file")).unwrap(), b"kept");
        assert_eq!(fs::read(&source).unwrap(), b"kept");
        if retry {
            assert_eq!(fs::read(&target).unwrap(), b"occupied");
        } else {
            assert!(!target.exists());
        }
        assert_eq!(fs::read_dir(path).unwrap().count(), 2 + usize::from(retry));
    }
}
