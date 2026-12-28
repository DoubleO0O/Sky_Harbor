use sky_harbor::{
    catalog::{
        Catalog, CloudTarget, Color,
        scan::{Filter, Item, Kind, scan},
    },
    fs_ops::{Control, DirectoryId, EntryId, Failure, Operation, Outcome, Transfer},
};
use std::{fs, os::unix::fs::symlink, path::PathBuf};
use tempfile::tempdir;

#[test]
fn tags_survive_bulk_edit_move_and_process_reload_but_not_a_new_namesake() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("catalog.json");
    let a = dir.path().join("file");
    let b = dir.path().join("folder");
    fs::create_dir(&b).unwrap();
    fs::write(&a, "a").unwrap();
    let (catalog, custom) = Catalog::change(&path, |c| {
        let id = c.add_label("项目 A", Color::Violet)?;
        c.set_many(&[a.clone(), b.clone()], 1, true)?;
        c.set_many(&[a.clone(), b.clone()], id, true)?;
        Ok(id)
    })
    .unwrap();
    assert_eq!(catalog.tags(&a).len(), 2);
    assert_eq!(catalog.paths(custom).count(), 2);
    let plan = catalog.plan(&a);
    let renamed = dir.path().join("moved");
    let Outcome::Done(receipt) = Transfer::new(&a, &renamed, Operation::Move)
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    Catalog::change(&path, |c| c.published(&plan, &receipt, false)).unwrap();
    let catalog = Catalog::load(&path).unwrap();
    assert_eq!(catalog.tags(&renamed).len(), 2);
    assert!(catalog.tags(&a).is_empty());
    fs::remove_file(&renamed).unwrap();
    fs::write(&renamed, "different").unwrap();
    assert!(catalog.tags(&renamed).is_empty());
    assert_eq!(catalog.paths(custom).collect::<Vec<_>>(), [b.as_path()]);
    Catalog::change(&path, |c| {
        c.set_many(std::slice::from_ref(&b), custom, false)
    })
    .unwrap();
    assert_eq!(Catalog::load(&path).unwrap().tags(&b).len(), 1);
}

#[test]
fn copying_a_folder_preserves_descendants_only_when_requested() {
    let d = tempdir().unwrap();
    let root = d.path().join("d");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("note"), "x").unwrap();
    let mut c = Catalog::default();
    c.set_many(&[root.clone(), root.join("note")], 2, true)
        .unwrap();
    for (dest, preserve) in [("default", false), ("explicit", true)] {
        let plan = c.plan(&root);
        let new = d.path().join(dest);
        let Outcome::Done(receipt) = Transfer::new(&root, &new, Operation::Copy)
            .run(&Control::default())
            .unwrap()
        else {
            panic!()
        };
        c.published(&plan, &receipt, preserve).unwrap();
        assert_eq!(!c.tags(&new).is_empty(), preserve);
        assert_eq!(!c.tags(&new.join("note")).is_empty(), preserve);
    }
    let plan = c.plan(&root);
    let moved = d.path().join("other");
    let Outcome::Done(receipt) = Transfer::new(root, &moved, Operation::Move)
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    c.published(&plan, &receipt, false).unwrap();
    assert_eq!(c.tags(&moved.join("note")).len(), 1);
    assert_eq!(c.paths(2).count(), 4);
}

#[test]
fn external_rename_or_removal_never_reassigns_a_label_by_name() {
    let d = tempdir().unwrap();
    let path = d.path().join("x");
    fs::write(&path, "old").unwrap();
    let mut c = Catalog::default();
    c.set_many(std::slice::from_ref(&path), 3, true).unwrap();
    fs::rename(&path, d.path().join("outside")).unwrap();
    fs::write(&path, "new").unwrap();
    assert_eq!(c.paths(3).count(), 0);
    c.set_many(std::slice::from_ref(&path), 2, true).unwrap();
    assert_eq!(c.tags(&path).iter().map(|l| l.id).collect::<Vec<_>>(), [2]);
}

#[test]
fn search_reports_original_paths_and_does_not_escape_links() {
    let d = tempdir().unwrap();
    let root = d.path().join("folder");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(d.path().join("secret.txt"), "outside").unwrap();
    fs::write(root.join("sub/NOTE.txt"), "inside").unwrap();
    fs::write(root.join(".hidden.txt"), "hidden").unwrap();
    symlink(d.path(), root.join("outside")).unwrap();
    symlink(".", root.join("loop")).unwrap();
    let mut c = Catalog::default();
    c.set_many(&[root.join("sub/NOTE.txt")], 1, true).unwrap();
    let mut items = vec![];
    let f = Filter {
        text: ".txt".into(),
        recursive: true,
        ..Filter::default()
    };
    let stats = scan(&root, &f, &c, &Control::default(), |chunk| {
        items.extend(chunk);
        true
    })
    .unwrap();
    assert_eq!(stats.matched, 1);
    assert_eq!(items[0].path, root.join("sub/NOTE.txt"));
    assert_eq!(items[0].kind, Kind::File);
    assert_eq!(items[0].tags[0].name, "重要");
    let f = Filter {
        hidden: true,
        recursive: true,
        tag: Some(1),
        ..Filter::default()
    };
    assert_eq!(
        scan(&root, &f, &c, &Control::default(), |_| true)
            .unwrap()
            .matched,
        1
    );
}

#[test]
fn ordinary_directory_streams_directories_first_without_following_links() {
    let d = tempdir().unwrap();
    let root = d.path();
    fs::create_dir(root.join("Z")).unwrap();
    fs::create_dir(root.join("Folder")).unwrap();
    std::os::unix::fs::symlink("Z", root.join("a")).unwrap();
    for name in ["A", "c", "B", ".hidden"] {
        fs::write(root.join(name), "").unwrap();
    }
    let mut rows = Vec::new();
    let stats = scan(
        root,
        &Filter::default(),
        &Catalog::default(),
        &Control::default(),
        |chunk| {
            rows.extend(chunk.into_iter().map(|f| (f.name, f.kind)));
            true
        },
    )
    .unwrap();
    assert_eq!(stats.matched, 6);
    assert_eq!(
        rows,
        [
            ("Folder".into(), Kind::Directory),
            ("Z".into(), Kind::Directory),
            ("A".into(), Kind::File),
            ("a".into(), Kind::Symlink),
            ("B".into(), Kind::File),
            ("c".into(), Kind::File),
        ]
    );
}

#[test]
fn cancellation_prevents_late_batches() {
    let d = tempdir().unwrap();
    let stop = Control::default();
    for n in 0..600 {
        fs::write(d.path().join(n.to_string()), "").unwrap()
    }
    let mut counts = vec![];
    let result = scan(
        d.path(),
        &Filter::default(),
        &Catalog::default(),
        &stop,
        |chunk| {
            counts.push(chunk.len());
            stop.cancel();
            true
        },
    );
    assert!(matches!(result, Err(Failure::Cancelled)));
    assert_eq!(counts.len(), 1);
    assert!((1..=64).contains(&counts[0]));
}

#[test]
fn shortcuts_distinguish_directories_with_trailing_whitespace() {
    use sky_harbor::devices::Inventory;
    let d = tempdir().unwrap();
    let inv = Inventory::default();
    let mut catalog = Catalog::default();
    for (index, suffix) in ["", " ", "  ", "\u{a0}", "\u{3000}"].iter().enumerate() {
        let dir = d.path().join(format!("资料{suffix}"));
        fs::create_dir(&dir).unwrap();
        let dest = CloudTarget::from_input(dir.to_str().unwrap());
        assert_eq!(dest, CloudTarget::Mounted(dir.clone()));
        catalog
            .add_cloud_in(&format!("folder-{index}"), dest, &inv)
            .unwrap();
        let entry = &catalog.clouds[index];
        assert_eq!(
            entry.mounted_place(&inv).unwrap().path(),
            Some(dir.canonicalize().unwrap().as_path())
        );
    }
    let plain = d.path().join("other");
    fs::create_dir(&plain).unwrap();
    let absent = d.path().join("other ");
    let padded = format!(" {}", plain.display());
    for invalid in [absent.to_str().unwrap(), padded.as_str()] {
        assert!(
            catalog
                .add_cloud_in("missing", CloudTarget::from_input(invalid), &inv)
                .is_err()
        );
    }
    assert_eq!(catalog.clouds.len(), 5);
    let saved = serde_json::to_vec(&catalog).unwrap();
    let restored: Catalog = serde_json::from_slice(&saved).unwrap();
    assert_eq!(restored.clouds, catalog.clouds);
    let original = d.path().join("资料 ");
    fs::rename(&original, d.path().join("kept")).unwrap();
    fs::create_dir(&original).unwrap();
    assert!(restored.clouds[1].mounted_place(&inv).is_err());
    assert!(restored.clouds[0].mounted_place(&inv).is_ok());
    assert_eq!(
        CloudTarget::from_input(" https://example.org/ "),
        CloudTarget::Website("https://example.org/".into())
    );
}

#[test]
fn cloud_only_accepts_web_or_an_existing_mounted_directory() {
    let d = tempdir().unwrap();
    let mut c = Catalog::default();
    for uri in [
        "file:///tmp",
        "javascript:alert(1)",
        "https://user:pass@example.org",
        "https://",
    ] {
        assert!(
            c.add_cloud("site", CloudTarget::Website(uri.into()))
                .is_err()
        )
    }
    assert!(
        c.add_cloud(
            "missing",
            CloudTarget::Mounted(PathBuf::from("/nonexistent-123"))
        )
        .is_err()
    );
    c.add_cloud("网页", CloudTarget::Website("https://example.org/".into()))
        .unwrap();
    c.add_cloud("已挂载目录", CloudTarget::Mounted(d.path().to_owned()))
        .unwrap();
    assert_eq!(c.clouds.len(), 2)
}

#[test]
fn multi_label_dialog_keeps_mixed_tags_and_rejects_replacement_atomically() {
    use std::collections::BTreeMap;
    let d = tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    fs::write(&a, "one").unwrap();
    fs::write(&b, "two").unwrap();
    let mut c = Catalog::default();
    c.set_many(std::slice::from_ref(&b), 3, true).unwrap();
    let selection = [
        (a.clone(), EntryId::read(&a).unwrap()),
        (b.clone(), EntryId::read(&b).unwrap()),
    ];
    c.edit_many(&selection, &BTreeMap::from([(1, true), (2, true)]))
        .unwrap();
    assert_eq!(c.tags(&b).len(), 3);
    assert_eq!(c.tags(&a).len(), 2);
    c.edit_many(&selection, &BTreeMap::from([(1, false)]))
        .unwrap();
    assert_eq!(c.tags(&b).len(), 2);
    fs::rename(&b, d.path().join("previous")).unwrap();
    fs::write(&b, "different").unwrap();
    assert!(
        c.edit_many(&selection, &BTreeMap::from([(3, true), (2, false)]))
            .is_err()
    );
    assert_eq!(c.tags(&a), vec![c.label(2).unwrap().clone()]);
    assert!(c.tags(&b).is_empty());
}

#[test]
fn a_replaced_parent_aborts_the_whole_label_transaction_even_for_a_hard_link() {
    use std::collections::BTreeMap;
    let d = tempdir().unwrap();
    let parent = d.path().join("parent");
    let other = d.path().join("other");
    let stable = d.path().join("stable");
    let item = parent.join("item");
    let db = d.path().join("catalog.json");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(&stable, "stable").unwrap();
    fs::write(&item, "shared").unwrap();
    fs::hard_link(&item, other.join("item")).unwrap();
    let selected = [
        (stable.clone(), EntryId::read(&stable).unwrap()),
        (item.clone(), EntryId::read(&item).unwrap()),
    ];
    Catalog::change(&db, |c| {
        c.edit_many(&selected, &BTreeMap::from([(1, true)]))
    })
    .unwrap();
    let bytes = fs::read(&db).unwrap();
    fs::rename(&parent, d.path().join("kept")).unwrap();
    fs::rename(&other, &parent).unwrap();
    let now = EntryId::read(&item).unwrap();
    assert_eq!(selected[1].1.stamp, now.stamp);
    assert_ne!(selected[1].1.parent, now.parent);
    let changed = Catalog::change(&db, |c| {
        let added = c.add_label("Ocean", Color::Teal)?;
        c.edit_many(&selected, &BTreeMap::from([(1, false), (added, true)]))
    });
    assert!(changed.is_err());
    assert_eq!(fs::read(&db).unwrap(), bytes);
    let saved = Catalog::load(&db).unwrap();
    assert_eq!(saved.tags(&stable), [saved.label(1).unwrap().clone()]);
    assert_eq!(saved.labels.len(), 3);
}

#[test]
fn a_move_receipt_cannot_rebind_labels_in_a_substitute_parent() {
    let d = tempdir().unwrap();
    let from = d.path().join("original");
    let parent = d.path().join("parent");
    let other = d.path().join("other");
    let to = parent.join("result");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(&from, "shared").unwrap();
    fs::hard_link(&from, other.join("result")).unwrap();
    let mut c = Catalog::default();
    c.set_many(std::slice::from_ref(&from), 2, true).unwrap();
    let plan = c.plan(&from);
    let Outcome::Done(receipt) = Transfer::new(&from, &to, Operation::Move)
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    fs::rename(&parent, d.path().join("kept")).unwrap();
    fs::rename(&other, &parent).unwrap();
    let now = EntryId::read(&to).unwrap();
    assert_eq!(receipt.published, now.stamp);
    assert_ne!(receipt.published_in, now.parent);
    assert!(c.published(&plan, &receipt, false).is_err());
    assert!(c.tags(&to).is_empty());
}

#[test]
fn label_definition_changes_follow_existing_bindings_by_id() {
    let d = tempdir().unwrap();
    let mut c = Catalog::default();
    c.set_many(&[d.path().to_owned()], 1, true).unwrap();
    c.edit_label(1, "  收件箱  ", Color::Violet).unwrap();
    assert_eq!(c.tags(d.path())[0].color, Color::Violet);
    assert_eq!(c.tags(d.path())[0].name, "收件箱");
    assert!(c.edit_label(2, "收件箱", Color::Blue).is_err());
    assert!(c.edit_label(1, "\u{202e}txt.exe", Color::Blue).is_err());
    c.delete_label(1);
    assert!(c.tags(d.path()).is_empty());
    assert!(d.path().is_dir());
    c.validate().unwrap();
}

#[test]
fn receipt_refuses_a_replaced_published_file_even_if_bytes_are_identical() {
    for op in [Operation::Copy, Operation::Move] {
        let dir = tempdir().unwrap();
        let from = dir.path().join("in");
        let to = dir.path().join("out");
        fs::write(&from, "equal").unwrap();
        let mut c = Catalog::default();
        c.set_many(std::slice::from_ref(&from), 1, true).unwrap();
        let plan = c.plan(&from);
        let Outcome::Done(receipt) = Transfer::new(&from, &to, op)
            .run(&Control::default())
            .unwrap()
        else {
            panic!()
        };
        fs::rename(&to, dir.path().join("kept")).unwrap();
        fs::write(&to, "equal").unwrap();
        assert!(c.published(&plan, &receipt, true).is_err());
        assert!(c.tags(&to).is_empty());
        assert_eq!(c.tags(&from).len(), usize::from(op == Operation::Copy));
        assert_eq!(fs::read(&to).unwrap(), b"equal");
    }
}

#[test]
fn changed_descendant_aborts_the_whole_binding_transaction() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("album");
    let to = dir.path().join("copy");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a"), "one").unwrap();
    fs::write(root.join("b"), "two").unwrap();
    let mut c = Catalog::default();
    c.set_many(&[root.join("a"), root.join("b")], 2, true)
        .unwrap();
    let plan = c.plan(&root);
    let Outcome::Done(receipt) = Transfer::new(&root, &to, Operation::Copy)
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    fs::rename(to.join("b"), to.join("original")).unwrap();
    fs::write(to.join("b"), "other").unwrap();
    assert!(c.published(&plan, &receipt, true).is_err());
    assert!(c.tags(&to.join("b")).is_empty());
    assert!(c.tags(&to.join("a")).is_empty());
    assert_eq!(c.paths(2).count(), 2);
}

#[test]
fn cloud_entry_rejects_a_different_volume_and_reused_local_path() {
    use sky_harbor::devices::Inventory;
    let d = tempdir().unwrap();
    let mount = d.path().join("mounted");
    let dir = mount.join("cloud");
    fs::create_dir_all(&dir).unwrap();
    let inv = |uuid: &str| {
        let report = serde_json::json!({"blockdevices": [
            {"path":"/dev/sdb", "type":"disk", "tran":"usb","uuid":uuid,"label":"Same",
             "size": 1000000,"fstype":"ext4","mountpoints":[mount]}
        ]});
        Inventory::parse(report.to_string().as_bytes()).unwrap()
    };
    let mut c = Catalog::default();
    c.add_cloud_in("素材", CloudTarget::Mounted(dir.clone()), &inv("disk-one"))
        .unwrap();
    let c = serde_json::to_value(&c).unwrap();
    let mut legacy = c.clone();
    legacy["clouds"][0]
        .as_object_mut()
        .unwrap()
        .remove("identity");
    let legacy: Catalog = serde_json::from_value(legacy).unwrap();
    assert!(legacy.clouds[0].mounted_place(&inv("disk-one")).is_err());
    let mut c: Catalog = serde_json::from_value(c).unwrap();
    let first = c.clouds[0].clone();
    assert!(first.mounted_place(&inv("disk-one")).is_ok());
    assert!(first.mounted_place(&inv("disk-two")).is_err());
    assert!(first.mounted_place(&Inventory::default()).is_err());
    fs::rename(&dir, mount.join("elsewhere")).unwrap();
    fs::create_dir(&dir).unwrap();
    assert!(first.mounted_place(&inv("disk-one")).is_err());
    c.remove_cloud(&first).unwrap();
    assert!(c.clouds.is_empty());
    assert!(dir.is_dir() && mount.join("elsewhere").is_dir());
    assert!(c.remove_cloud(&first).is_err());
}

#[test]
fn swapping_a_directory_during_a_search_stops_remaining_batches() {
    for swap_root in [false, true] {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("scope");
        let sub = root.join("deep");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(outside.join("deep")).unwrap();
        for i in 0..180 {
            fs::write(sub.join(format!("{i}.txt")), b"a").unwrap();
            let elsewhere = if swap_root {
                outside.join("deep")
            } else {
                outside.clone()
            };
            fs::write(elsewhere.join(format!("{i}.txt")), b"NOT THE ORIGINAL").unwrap();
        }
        let mut batches = 0;
        let filter = Filter {
            text: ".txt".into(),
            recursive: true,
            ..Filter::default()
        };
        let result = scan(
            &root,
            &filter,
            &Catalog::default(),
            &Control::default(),
            |items| {
                assert!(
                    items
                        .iter()
                        .all(|i| i.path.starts_with(&root) && i.stamp.length == 1)
                );
                batches += 1;
                if batches == 1 {
                    let attacked = if swap_root { &root } else { &sub };
                    fs::rename(attacked, tmp.path().join("previous")).unwrap();
                    symlink(&outside, attacked).unwrap();
                }
                true
            },
        );
        assert!(matches!(result, Err(Failure::Changed)));
        assert_eq!(batches, 1);
    }
}

#[test]
fn search_and_move_distinguish_a_non_utf8_name_from_visible_lookalikes() {
    use sky_harbor::fs_ops::{Operation, Transfer};
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let invalid = root
        .path()
        .join(std::ffi::OsStr::from_bytes(b"bad-\xff.txt"));
    let similar = root.path().join("bad-�.txt");
    let literal = root.path().join(r"bad-\xFF.txt");
    fs::write(&invalid, [0xff]).unwrap();
    fs::write(&similar, b"replacement").unwrap();
    fs::write(&literal, b"literal").unwrap();
    let control = Control::default();
    let find = |text: &str| {
        let mut entries = Vec::new();
        scan(
            root.path(),
            &Filter {
                text: text.into(),
                ..Default::default()
            },
            &Catalog::default(),
            &control,
            |items| {
                entries.extend(items);
                true
            },
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        entries.pop().unwrap()
    };
    assert_eq!(find("�").path, similar);
    assert_eq!(find(r"bad-\\x").path, literal);
    let entry = find(r"bad-\xFF");
    assert_eq!(entry.path, invalid);
    let renamed = root.path().join("renamed");
    Transfer::new(&entry.path, &renamed, Operation::Move)
        .expect_source(entry.stamp)
        .run(&control)
        .unwrap();
    assert!(!invalid.exists());
    assert_eq!(fs::read(renamed).unwrap(), [0xff]);
    assert_eq!(fs::read(similar).unwrap(), b"replacement");
    assert_eq!(fs::read(literal).unwrap(), b"literal");
}

#[test]
fn a_later_root_edit_cannot_reuse_the_publication_receipt() {
    use sky_harbor::fs_ops::Stamp;

    for op in [Operation::Copy, Operation::Move] {
        let dir = tempdir().unwrap();
        let from = dir.path().join("in");
        let to = dir.path().join("out");
        fs::write(&from, b"start").unwrap();
        let mut c = Catalog::default();
        c.set_many(std::slice::from_ref(&from), 1, true).unwrap();
        let plan = c.plan(&from);
        let Outcome::Done(receipt) = Transfer::new(&from, &to, op)
            .run(&Control::default())
            .unwrap()
        else {
            panic!()
        };
        let mtime = fs::metadata(&to).unwrap().modified().unwrap();
        for _ in 0..100 {
            fs::write(&to, b"later").unwrap();
            fs::File::open(&to).unwrap().set_modified(mtime).unwrap();
            if Stamp::read(&to).unwrap() != receipt.published {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_ne!(Stamp::read(&to).unwrap(), receipt.published);
        assert!(c.published(&plan, &receipt, true).is_err());
        assert!(c.tags(&to).is_empty());
        assert_eq!(fs::read(&to).unwrap(), b"later");
    }
}

#[test]
fn a_folder_drop_uses_the_original_search_parent_and_never_follows_links() {
    let d = tempdir().unwrap();
    let parent = d.path().join("nested");
    let kept = d.path().join("previous");
    let folder = parent.join("drop");
    fs::create_dir_all(&folder).unwrap();
    let row = Item::read(folder.clone(), &Catalog::default().lookup()).unwrap();
    let observed = row.id();
    let target = DirectoryId::read(&folder).unwrap();
    assert_eq!(observed.directory(&folder).unwrap(), target);
    fs::rename(&parent, &kept).unwrap();
    // The old path still resolves to the exact same directory and stamp.
    symlink(&kept, &parent).unwrap();
    assert_eq!(
        sky_harbor::fs_ops::Stamp::read(&folder).unwrap(),
        observed.stamp
    );
    assert!(observed.directory(&folder).is_err());
    fs::remove_file(&parent).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&folder).unwrap();
    assert!(observed.directory(&folder).is_err());
    let fresh = EntryId::read(&folder).unwrap();
    assert_ne!(fresh.directory(&folder).unwrap(), target);
    let alias = parent.join("alias");
    symlink("drop", &alias).unwrap();
    assert!(EntryId::read(&alias).unwrap().directory(&alias).is_err());
    let plain = parent.join("file");
    fs::write(&plain, b"plain").unwrap();
    assert!(EntryId::read(&plain).unwrap().directory(&plain).is_err());
}

#[test]
fn search_results_keep_the_actual_parent_even_for_two_links_to_the_same_file() {
    let root = tempdir().unwrap();
    let first = root.path().join("one");
    let second = root.path().join("two");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    fs::write(first.join("test"), "preserved").unwrap();
    fs::hard_link(first.join("test"), second.join("test")).unwrap();
    let catalog = Catalog::default();
    let mut rows = vec![];
    scan(
        root.path(),
        &Filter {
            recursive: true,
            text: "test".into(),
            ..Filter::default()
        },
        &catalog,
        &Control::default(),
        |items| {
            rows.extend(items);
            true
        },
    )
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].stamp, rows[1].stamp);
    assert_ne!(rows[0].parent, rows[1].parent);
    for row in rows {
        let directory = DirectoryId::read(row.path.parent().unwrap()).unwrap();
        let single = Item::read(row.path.clone(), &catalog.lookup()).unwrap();
        assert_eq!(row.parent, directory);
        assert_eq!(single.parent, directory);
        assert_eq!(single.stamp, row.stamp);
    }
}

#[test]
fn readers_share_binding_paths_until_an_edit_and_still_check_identity() {
    let root = tempdir().unwrap();
    let path = root.path().join("kept");
    let moved = root.path().join("old");
    fs::write(&path, b"original").unwrap();
    let mut active = Catalog::default();
    active
        .set_many(std::slice::from_ref(&path), 1, true)
        .unwrap();
    let before = serde_json::to_vec(&active).unwrap();
    let reader = active.clone();
    let old_view = reader.lookup();
    assert_eq!(old_view.tags(&path)[0].name, "重要");
    assert!(
        std::ptr::eq(
            reader.paths(1).next().unwrap(),
            active.paths(1).next().unwrap()
        ),
        "starting a background read copied the bound path"
    );

    active
        .set_many(std::slice::from_ref(&path), 1, false)
        .unwrap();
    assert!(active.lookup().tags(&path).is_empty());
    assert_eq!(old_view.tags(&path)[0].id, 1);
    fs::rename(&path, &moved).unwrap();
    fs::write(&path, b"replacement").unwrap();
    assert!(old_view.tags(&path).is_empty());
    active
        .set_many(std::slice::from_ref(&path), 2, true)
        .unwrap();
    assert_eq!(active.lookup().tags(&path)[0].id, 2);
    assert!(old_view.tags(&path).is_empty());
    assert_eq!(serde_json::to_vec(&reader).unwrap(), before);
}

#[test]
fn indexed_readers_see_their_own_order_after_deletion_edit_and_move() {
    let root = tempdir().unwrap();
    let [a, b, z, target] = ["a", "b", "z", "0"].map(|n| root.path().join(n));
    for path in [&a, &b, &z] {
        fs::write(path, b"label").unwrap();
    }
    let mut catalog = Catalog::default();
    for (path, id) in [(&z, 1), (&a, 2), (&b, 3)] {
        catalog
            .set_many(std::slice::from_ref(path), id, true)
            .unwrap();
    }
    let encoded = serde_json::to_value(&catalog).unwrap();
    assert_eq!(encoded["entries"].as_array().unwrap().len(), 3);
    assert_eq!(encoded["entries"][0]["tags"], serde_json::json!([1]));
    let mut current: Catalog = serde_json::from_value(encoded.clone()).unwrap();
    current.validate().unwrap();
    let tags = |c: &Catalog, p: &std::path::Path| {
        c.lookup()
            .tags(p)
            .into_iter()
            .map(|l| l.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(tags(&current, &a), [2]);
    let old = current.clone();
    current.delete_label(2);
    assert!(tags(&current, &a).is_empty());
    assert_eq!(tags(&old, &a), [2]);
    assert_eq!(tags(&current, &b), [3]);
    current.set_many(std::slice::from_ref(&a), 3, true).unwrap();
    assert_eq!(tags(&current, &a), [3]);
    let plan = current.plan(&z);
    let Outcome::Done(receipt) = Transfer::new(&z, &target, Operation::Move)
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    current.published(&plan, &receipt, false).unwrap();
    assert!(tags(&current, &z).is_empty());
    assert_eq!(tags(&current, &target), [1]);
    assert_eq!(tags(&current, &b), [3]);
    assert!(tags(&old, &target).is_empty());
    assert!(tags(&old, &z).is_empty());
    assert_eq!(serde_json::to_value(&old).unwrap(), encoded);
}
