use sky_harbor::fs_ops::*;
use std::{
    fs,
    io::{Seek, SeekFrom, Write},
    os::unix::ffi::OsStringExt,
    os::unix::fs::{MetadataExt, symlink},
};
use tempfile::tempdir;

#[test]
fn no_implicit_overwrite_and_only_confirmed_generation_can_be_replaced() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("source");
    let b = dir.path().join("target");
    fs::write(&a, b"new").unwrap();
    fs::write(&b, b"previous").unwrap();
    let task = Transfer::new(&a, &b, Operation::Copy);
    let Err(Failure::Conflict(old)) = task.run(&Control::default()) else {
        panic!("expected conflict")
    };
    assert_eq!(fs::read(&b).unwrap(), b"previous");
    fs::write(&b, b"someone edited the target").unwrap();
    assert!(
        task.clone()
            .with(Collision::Replace(old))
            .run(&Control::default())
            .is_err()
    );
    assert_eq!(fs::read(&b).unwrap(), b"someone edited the target");
    assert!(matches!(
        task.clone().with(Collision::Skip).run(&Control::default()),
        Ok(Outcome::Skipped)
    ));
    let Outcome::Done(both) = task
        .clone()
        .with(Collision::KeepBoth)
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    assert_ne!(both.path, b);
    assert_eq!(fs::read(both.path).unwrap(), b"new");
    let now = Stamp::read(&b).unwrap();
    let Outcome::Done(replaced) = task
        .with(Collision::Replace(now))
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(fs::read(b).unwrap(), b"new");
    assert_eq!(
        fs::read(replaced.backup.unwrap()).unwrap(),
        b"someone edited the target"
    );
}

#[test]
fn same_object_via_link_and_descendant_are_refused() {
    let d = tempdir().unwrap();
    let a = d.path().join("a");
    fs::create_dir(&a).unwrap();
    fs::write(a.join("x"), b"keep me").unwrap();
    fs::hard_link(a.join("x"), a.join("h")).unwrap();
    symlink(&a, d.path().join("alias")).unwrap();
    symlink("x", a.join("s")).unwrap();
    for (src, dst) in [
        ("a", "a/child"),
        ("a", "alias/sub"),
        ("a/x", "a/h"),
        ("a/x", "a/s"),
        ("a/x", "alias/x"),
    ] {
        assert!(
            Transfer::new(d.path().join(src), d.path().join(dst), Operation::Move)
                .run(&Control::default())
                .is_err()
        );
    }
    assert_eq!(fs::read(a.join("x")).unwrap(), b"keep me");
}

#[test]
fn a_tree_preserves_raw_names_and_links_without_recursing_through_them() {
    let d = tempdir().unwrap();
    let a = d.path().join("中文 空格");
    let b = d.path().join("copy");
    fs::create_dir(&a).unwrap();
    let name = std::ffi::OsString::from_vec(vec![0xff, 10, 32, 65]);
    fs::write(a.join(&name), b"\0harbor").unwrap();
    symlink(".", a.join("cycle")).unwrap();
    symlink("missing", a.join("dangling")).unwrap();
    Transfer::new(&a, &b, Operation::Copy)
        .run(&Control::default())
        .unwrap();
    assert_eq!(fs::read(b.join(name)).unwrap(), b"\0harbor");
    assert_eq!(fs::read_link(b.join("cycle")).unwrap().as_os_str(), ".");
    assert_eq!(
        fs::read_link(b.join("dangling")).unwrap().as_os_str(),
        "missing"
    );
}

#[test]
fn interruption_does_not_publish_and_a_change_is_detected() {
    let d = tempdir().unwrap();
    let a = d.path().join("src");
    let b = d.path().join("dst");
    let initial = vec![3u8; 1024 * 1024];
    fs::write(&a, &initial).unwrap();
    let task = Transfer::new(&a, &b, Operation::Copy);
    let stop = Control::default();
    let result = task.run_observed(&stop, |n| {
        if n > 0 {
            stop.cancel()
        }
    });
    assert!(matches!(result, Err(Failure::Cancelled)));
    assert_eq!(fs::read(&a).unwrap(), initial);
    assert!(!b.exists());
    let mut edited = false;
    let result = task.run_observed(&Control::default(), |n| {
        if !edited && n > 0 {
            let mut f = fs::OpenOptions::new().write(true).open(&a).unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(&[7]).unwrap();
            edited = true;
        }
    });
    assert!(matches!(result, Err(Failure::Changed)));
    assert!(!b.exists());
    assert_eq!(fs::read(&a).unwrap()[0], 7);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
}

#[test]
fn concurrent_creation_cannot_be_clobbered_after_the_early_check() {
    let d = tempdir().unwrap();
    let a = d.path().join("a");
    let b = d.path().join("b");
    fs::write(&a, "incoming").unwrap();
    let outcome = Transfer::new(&a, &b, Operation::Copy).run_observed(&Control::default(), |_| {
        if !b.exists() {
            fs::write(&b, "concurrent").unwrap();
        }
    });
    assert!(matches!(outcome, Err(Failure::Conflict(_))));
    assert_eq!(fs::read(&b).unwrap(), b"concurrent");
    assert_eq!(fs::read(&a).unwrap(), b"incoming");
}

#[test]
fn same_device_rename_does_not_rewrite_the_file() {
    let d = tempdir().unwrap();
    let a = d.path().join("a");
    let b = d.path().join("b");
    fs::write(&a, "move").unwrap();
    let ino = fs::metadata(&a).unwrap().ino();
    let Outcome::Done(report) = Transfer::new(&a, &b, Operation::Move)
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    assert!(report.source_removed);
    assert!(!a.exists());
    assert_eq!(fs::metadata(b).unwrap().ino(), ino);
}

#[test]
fn source_path_change_before_a_queued_job_is_not_authorized() {
    let d = tempdir().unwrap();
    let a = d.path().join("a");
    let b = d.path().join("b");
    fs::write(&a, "original").unwrap();
    let task = Transfer::new(&a, &b, Operation::Move).expect_source(Stamp::read(&a).unwrap());
    fs::rename(&a, d.path().join("elsewhere")).unwrap();
    fs::write(&a, "other").unwrap();
    assert!(matches!(
        task.run(&Control::default()),
        Err(Failure::Changed)
    ));
    assert!(!b.exists());
    assert_eq!(fs::read(a).unwrap(), b"other");
}

fn stage_in(root: &std::path::Path) -> std::path::PathBuf {
    fs::read_dir(root)
        .unwrap()
        .flatten()
        .find(|v| {
            v.file_name()
                .as_encoded_bytes()
                .starts_with(b".sky-harbor-part-")
        })
        .unwrap()
        .path()
}

#[test]
fn cleanup_never_recurses_into_a_replacement_directory() {
    let d = tempdir().unwrap();
    let src = d.path().join("source");
    let dst = d.path().join("destination");
    fs::write(&src, vec![3; 300_000]).unwrap();
    let mut new = None;
    let cancel = Control::default();
    let outcome = Transfer::new(&src, &dst, Operation::Copy).run_observed(&cancel, |_| {
        let original = stage_in(d.path());
        fs::rename(&original, d.path().join("renamed-stage")).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("payload"), "new owner").unwrap();
        new = Some(original);
        cancel.cancel();
    });
    assert!(matches!(outcome, Err(Failure::Cancelled)));
    assert_eq!(
        fs::read(new.unwrap().join("payload")).unwrap(),
        b"new owner"
    );
    assert_eq!(fs::read(&src).unwrap().len(), 300_000);
    assert!(!dst.exists());
}

#[test]
fn foreign_children_in_the_stage_are_never_published_or_deleted() {
    let d = tempdir().unwrap();
    let src = d.path().join("source");
    let dst = d.path().join("destination");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("file"), "trusted").unwrap();
    let result =
        Transfer::new(&src, &dst, Operation::Copy).run_observed(&Control::default(), |_| {
            fs::write(
                stage_in(d.path()).join("payload/extra"),
                "not owned by the transaction",
            )
            .unwrap()
        });
    assert!(matches!(result, Err(Failure::Changed)));
    assert_eq!(
        fs::read(stage_in(d.path()).join("payload/extra")).unwrap(),
        b"not owned by the transaction"
    );
    assert!(!dst.exists());
    assert_eq!(fs::read(src.join("file")).unwrap(), b"trusted");
}

#[test]
fn a_replaced_destination_folder_cannot_receive_queued_or_inflight_writes() {
    for during in [false, true] {
        let d = tempdir().unwrap();
        let src = d.path().join("source");
        let folder = d.path().join("selected");
        let dst = folder.join("file");
        fs::create_dir(&folder).unwrap();
        fs::write(&src, b"kept").unwrap();
        let id = DirectoryId::read(&folder).unwrap();
        let swap = || {
            fs::rename(&folder, d.path().join("old-dir")).unwrap();
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("other"), "new owner").unwrap();
        };
        if !during {
            swap()
        }
        let result = Transfer::new(&src, &dst, Operation::Copy)
            .expect_destination(id)
            .run_observed(&Control::default(), |_| {
                if during {
                    swap()
                }
            });
        assert!(matches!(result, Err(Failure::Changed)));
        assert_eq!(fs::read(&src).unwrap(), b"kept");
        assert_eq!(fs::read(folder.join("other")).unwrap(), b"new owner");
        assert!(!dst.exists());
        assert!(!d.path().join("old-dir/file").exists());
    }
}

#[test]
fn source_parent_rename_aborts_a_confirmed_move_before_exchange() {
    let d = tempdir().unwrap();
    let folder = d.path().join("source");
    let old = d.path().join("old");
    let src = folder.join("file");
    let dst = d.path().join("occupied");
    fs::create_dir(&folder).unwrap();
    fs::write(&src, "original").unwrap();
    fs::write(&dst, "previous").unwrap();
    let result = Transfer::new(&src, &dst, Operation::Move)
        .with(Collision::Replace(Stamp::read(&dst).unwrap()))
        .run_observed(&Control::default(), |_| {
            fs::rename(&folder, &old).unwrap();
            fs::create_dir(&folder).unwrap();
            fs::write(&src, "new owner").unwrap();
        });
    assert!(matches!(result, Err(Failure::Changed)));
    assert_eq!(fs::read(&src).unwrap(), b"new owner");
    assert_eq!(fs::read(old.join("file")).unwrap(), b"original");
    assert_eq!(fs::read(&dst).unwrap(), b"previous");
}
#[test]
fn replacement_move_retires_the_verified_tree_as_a_unit_and_retains_previous() {
    let d = tempdir().unwrap();
    let tree = d.path().join("tree");
    let out = d.path().join("out");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("one"), "linked").unwrap();
    fs::hard_link(tree.join("one"), tree.join("two")).unwrap();
    fs::create_dir(&out).unwrap();
    fs::write(out.join("previous"), "do not overwrite").unwrap();
    let Outcome::Done(r) = Transfer::new(&tree, &out, Operation::Move)
        .with(Collision::Replace(Stamp::read(&out).unwrap()))
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    assert!(r.source_removed && !tree.exists());
    assert_eq!(r.path, out);
    for leaf in ["one", "two"] {
        assert_eq!(fs::read(out.join(leaf)).unwrap(), b"linked")
    }
    assert_eq!(
        fs::read(r.backup.unwrap().join("previous")).unwrap(),
        b"do not overwrite"
    );
}

#[test]
fn copy_preserves_aliases_and_binary_user_attributes() {
    use rustix::fs::{XattrFlags, getxattr, getxattr_query, setxattr};
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    let to = dir.path().join("copy");
    fs::create_dir_all(src.join("nested")).unwrap();
    fs::write(src.join("a"), b"data").unwrap();
    fs::hard_link(src.join("a"), src.join("nested/b")).unwrap();
    for entry in [&src, &src.join("a")] {
        setxattr(entry, "user.harbor", b"\0\xffbinary", XattrFlags::empty()).unwrap();
        setxattr(entry, "user.empty", b"", XattrFlags::empty()).unwrap();
    }
    Transfer::new(&src, &to, Operation::Copy)
        .run(&Control::default())
        .unwrap();
    let item = to.join("a");
    let st = fs::metadata(&item).unwrap();
    assert_eq!(st.nlink(), 2);
    assert_ne!(st.ino(), fs::metadata(src.join("a")).unwrap().ino());
    assert_eq!(st.ino(), fs::metadata(to.join("nested/b")).unwrap().ino());
    for entry in [&to, &item, &to.join("nested/b")] {
        let mut buf = [0u8; 64];
        let n = getxattr(entry, "user.harbor", &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], b"\0\xffbinary");
        assert_eq!(getxattr_query(entry, "user.empty").unwrap(), 0);
    }
}

#[test]
fn staged_move_refuses_to_split_an_external_link_or_discard_special_bits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    for mode in ["external", "special"] {
        let src = dir.path().join(mode);
        let to = src.with_extension("existing");
        fs::write(&src, b"original").unwrap();
        fs::write(&to, b"previous").unwrap();
        if mode == "external" {
            fs::hard_link(&src, dir.path().join("outside")).unwrap();
        } else {
            fs::set_permissions(&src, fs::Permissions::from_mode(0o4750)).unwrap();
            assert_ne!(fs::metadata(&src).unwrap().mode() & 0o4000, 0);
        }
        let old = Stamp::read(&src).unwrap();
        let target = Stamp::read(&to).unwrap();
        let out = Transfer::new(&src, &to, Operation::Move)
            .with(Collision::Replace(target))
            .run(&Control::default());
        assert!(matches!(out, Err(Failure::Metadata)), "{out:?}");
        assert_eq!(Stamp::read(&src).unwrap(), old);
        assert_eq!(Stamp::read(&to).unwrap(), target);
        assert_eq!(fs::read(&src).unwrap(), b"original");
        assert_eq!(fs::read(&to).unwrap(), b"previous");
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 5);
}

#[test]
fn switching_an_in_progress_subtree_to_a_link_never_reads_the_new_target() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("source");
    let inner = root.join("inner");
    let parked = tmp.path().join("old-inner");
    let outside = tmp.path().join("elsewhere");
    let dest = tmp.path().join("destination");
    fs::create_dir_all(&inner).unwrap();
    fs::create_dir(&outside).unwrap();
    for i in 0..12 {
        fs::write(inner.join(i.to_string()), b"x").unwrap();
        fs::write(outside.join(i.to_string()), vec![42; 8192]).unwrap();
    }
    let mut max = 0;
    let result =
        Transfer::new(&root, &dest, Operation::Copy).run_observed(&Control::default(), |n| {
            if max == 0 {
                fs::rename(&inner, &parked).unwrap();
                symlink(&outside, &inner).unwrap();
            }
            max = n;
        });
    assert!(matches!(result, Err(Failure::Changed)));
    assert!((1..=12).contains(&max));
    assert!(!dest.exists());
    assert_eq!(fs::read_dir(&parked).unwrap().count(), 12);
    assert_eq!(fs::read(outside.join("1")).unwrap(), vec![42; 8192]);
}

#[test]
fn verified_batches_preserve_read_only_and_empty_files_through_a_tree_move() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let src = dir.path().join("to-move");
    let dst = dir.path().join("older");
    fs::create_dir_all(src.join("inner")).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(dst.join("before"), "keep me").unwrap();
    for i in 0..99 {
        let p = src.join(format!("p{i}"));
        fs::write(&p, vec![i; i as usize]).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o400)).unwrap();
    }
    fs::hard_link(src.join("p4"), src.join("inner/alias")).unwrap();
    let result = Transfer::new(&src, &dst, Operation::Move)
        .with(Collision::Replace(Stamp::read(&dst).unwrap()))
        .run(&Control::default())
        .unwrap();
    let Outcome::Done(receipt) = result else {
        panic!("move was skipped")
    };
    assert!(receipt.source_removed && !src.exists());
    assert_eq!(
        fs::read(receipt.backup.unwrap().join("before")).unwrap(),
        b"keep me"
    );
    assert_eq!(
        fs::metadata(dst.join("p4")).unwrap().ino(),
        fs::metadata(dst.join("inner/alias")).unwrap().ino()
    );
    for i in 0..99 {
        let p = dst.join(format!("p{i}"));
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o400);
        assert_eq!(fs::read(p).unwrap(), vec![i; i as usize]);
    }
}

#[test]
fn earlier_staged_content_is_read_back_even_when_other_files_have_been_written() {
    let d = tempdir().unwrap();
    let src = d.path().join("source");
    let dst = d.path().join("target");
    fs::create_dir(&src).unwrap();
    for n in 0..40 {
        fs::write(src.join(n.to_string()), b"safe").unwrap();
    }
    fs::write(&dst, "old destination").unwrap();
    let existing = Stamp::read(&dst).unwrap();
    let mut first = None;
    let result = Transfer::new(&src, &dst, Operation::Move)
        .with(Collision::Replace(existing))
        .run_observed(&Control::default(), |n| {
            if n == 4 {
                first = Some(
                    fs::read_dir(stage_in(d.path()).join("payload"))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path(),
                );
            } else if n == 8 {
                fs::write(first.take().unwrap(), b"bad!").unwrap();
            }
        });
    assert!(matches!(result, Err(Failure::Verification)), "{result:?}");
    assert_eq!(Stamp::read(&dst).unwrap(), existing);
    assert_eq!(fs::read(&dst).unwrap(), b"old destination");
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2);
    for n in 0..40 {
        assert_eq!(fs::read(src.join(n.to_string())).unwrap(), b"safe");
    }
}

#[test]
fn cancellation_crossing_a_verification_batch_leaves_no_final_or_partial_copy() {
    let d = tempdir().unwrap();
    let source = d.path().join("source");
    fs::create_dir(&source).unwrap();
    for i in 0..80 {
        fs::write(source.join(i.to_string()), [i]).unwrap();
    }
    for stop in [1, 31, 32, 33, 64, 80] {
        let cancel = Control::default();
        let dst = d.path().join("copy");
        let outcome = Transfer::new(&source, &dst, Operation::Copy).run_observed(&cancel, |n| {
            if n == stop {
                cancel.cancel();
            }
        });
        assert!(
            matches!(outcome, Err(Failure::Cancelled)),
            "stop={stop}: {outcome:?}"
        );
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
        assert!(!dst.exists());
    }
    for i in 0..80 {
        assert_eq!(fs::read(source.join(i.to_string())).unwrap(), [i]);
    }
}

// Both inputs have multiple names. The first distinct file has already
// passed readback when the progress callback sees the second one's bytes.
// Directory iteration order does not matter.
fn changed_staged_link(operation: Operation, external: bool) {
    let d = tempdir().unwrap();
    let src = d.path().join("source");
    let dst = d.path().join("target");
    fs::create_dir(&src).unwrap();
    for name in ["a", "b"] {
        fs::write(src.join(name), b"safe").unwrap();
        let parent = if external { d.path() } else { src.as_path() };
        fs::hard_link(src.join(name), parent.join(format!("{name}-link"))).unwrap();
    }
    let mut request = Transfer::new(&src, &dst, operation);
    if operation == Operation::Move {
        fs::write(&dst, b"previous").unwrap();
        request = request.with(Collision::Replace(Stamp::read(&dst).unwrap()));
    }
    let mut original = None;
    let mut changed = false;
    let result = request.run_observed(&Control::default(), |count| match count {
        4 => {
            let items: Vec<_> = fs::read_dir(stage_in(d.path()).join("payload"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(items.len(), 1);
            original = Some(items[0].clone());
        }
        8 => {
            let name = original.take().unwrap();
            let before = fs::symlink_metadata(&name).unwrap();
            let mut w = fs::OpenOptions::new().write(true).open(&name).unwrap();
            w.write_all(b"edit").unwrap();
            w.set_modified(before.modified().unwrap()).unwrap();
            let after = w.metadata().unwrap();
            assert_eq!(before.ino(), after.ino());
            assert_eq!(before.len(), after.len());
            assert_eq!(before.modified().unwrap(), after.modified().unwrap());
            assert_eq!(fs::read(name).unwrap(), b"edit");
            changed = true;
        }
        _ => panic!("unexpected copy position"),
    });
    assert!(changed);
    for name in ["a", "b"] {
        assert_eq!(fs::read(src.join(name)).unwrap(), b"safe");
        assert_eq!(fs::metadata(src.join(name)).unwrap().nlink(), 2);
    }
    assert!(
        matches!(result, Err(Failure::Verification | Failure::Changed)),
        "accepted or published a changed staged file: {result:?}"
    );
    assert!(!fs::read_dir(d.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".sky-harbor-part-")
    }));
    if operation == Operation::Move {
        assert_eq!(fs::read(&dst).unwrap(), b"previous");
    } else {
        assert!(!dst.exists());
    }
}

#[test]
fn staged_link_edit_cannot_be_accepted_as_an_alias_update() {
    changed_staged_link(Operation::Copy, false);
}

#[test]
fn staged_link_edit_cannot_replace_a_confirmed_target() {
    changed_staged_link(Operation::Move, false);
}

#[test]
fn staged_link_edit_is_checked_even_with_no_copied_alias() {
    changed_staged_link(Operation::Copy, true);
}

#[test]
fn copying_one_name_of_an_unchanged_file_keeps_the_original_links() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    let alias = root.path().join("other");
    let output = root.path().join("copy");
    fs::write(&source, b"same bytes").unwrap();
    fs::hard_link(&source, &alias).unwrap();
    let before = Stamp::read(&source).unwrap();
    let result = Transfer::new(&source, &output, Operation::Copy)
        .run(&Control::default())
        .unwrap();
    assert!(matches!(result, Outcome::Done(_)));
    assert_eq!(Stamp::read(&source).unwrap(), before);
    assert_eq!(Stamp::read(&alias).unwrap(), before);
    assert_eq!(fs::read(&output).unwrap(), b"same bytes");
    assert_eq!(fs::metadata(&output).unwrap().nlink(), 1);
    assert_ne!(fs::metadata(&output).unwrap().ino(), before.inode);
}

#[test]
fn a_growing_staged_file_preserves_an_approved_destination_and_source() {
    for edit_at in [4, 8] {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("existing");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("one"), b"safe").unwrap();
        fs::write(source.join("two"), b"safe").unwrap();
        fs::write(&destination, b"old").unwrap();
        let before = Stamp::read(&destination).unwrap();
        let mut first = None;
        let mut changed = false;
        let outcome = Transfer::new(&source, &destination, Operation::Move)
            .with(Collision::Replace(before))
            .run_observed(&Control::default(), |n| {
                if n == 4 {
                    let mut items = fs::read_dir(stage_in(dir.path()).join("payload")).unwrap();
                    first = Some(items.next().unwrap().unwrap().path());
                    assert!(items.next().is_none());
                }
                if n == edit_at {
                    let file = fs::OpenOptions::new()
                        .write(true)
                        .open(first.as_ref().unwrap())
                        .unwrap();
                    file.set_len(1024 * 1024).unwrap();
                    changed = true;
                }
            });
        assert!(changed);
        assert!(matches!(outcome, Err(Failure::Verification)), "{outcome:?}");
        assert_eq!(Stamp::read(&destination).unwrap(), before);
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        assert_eq!(fs::read(source.join("one")).unwrap(), b"safe");
        assert_eq!(fs::read(source.join("two")).unwrap(), b"safe");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}

#[test]
fn a_changed_staging_directory_cannot_redirect_later_writes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = root.join("source");
    let dst = root.join("copy");
    let other = root.join("other");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir(&other).unwrap();
    for name in ["one", "two"] {
        fs::write(src.join("sub").join(name), name).unwrap();
    }
    let mut first = None;
    let result =
        Transfer::new(&src, &dst, Operation::Copy).run_observed(&Control::default(), |_| {
            if first.is_some() {
                return;
            }
            let inner = stage_in(root).join("payload/sub");
            let entry = fs::read_dir(&inner).unwrap().next().unwrap().unwrap();
            let name = entry.file_name();
            fs::rename(entry.path(), other.join(&name)).unwrap();
            fs::rename(&inner, root.join("moved")).unwrap();
            symlink(&other, &inner).unwrap();
            first = Some(name);
        });
    assert!(result.is_err());
    assert!(!dst.exists());
    let only = first.unwrap();
    assert_eq!(
        fs::read(other.join(&only)).unwrap(),
        only.as_encoded_bytes()
    );
    assert_eq!(fs::read_dir(&other).unwrap().count(), 1);
    for name in ["one", "two"] {
        assert_eq!(
            fs::read(src.join("sub").join(name)).unwrap(),
            name.as_bytes()
        );
    }
}

#[test]
fn moving_a_stage_or_an_ancestor_stops_further_creation() {
    for suffix in ["payload/sub/nested", "payload/sub", "payload", ""] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("source");
        let dst = root.join("copy");
        let moved = root.join("moved");
        let names = ["first", "second", "third"];
        fs::create_dir_all(src.join("sub/nested")).unwrap();
        for name in names {
            fs::write(src.join("sub/nested").join(name), name).unwrap();
        }
        let mut first = None;
        let result =
            Transfer::new(&src, &dst, Operation::Copy).run_observed(&Control::default(), |_| {
                if first.is_some() {
                    return;
                }
                let stage = stage_in(root);
                let original = if suffix.is_empty() {
                    stage.clone()
                } else {
                    stage.join(suffix)
                };
                let nested = stage.join("payload/sub/nested");
                let entry = fs::read_dir(&nested).unwrap().next().unwrap().unwrap();
                let tail = nested.strip_prefix(&original).unwrap();
                fs::rename(&original, &moved).unwrap();
                fs::create_dir_all(&nested).unwrap();
                fs::write(nested.join("other"), "untouched").unwrap();
                first = Some((nested.clone(), moved.join(tail), entry.file_name()));
            });
        assert!(result.is_err(), "{suffix}");
        assert!(!dst.exists());
        let (substitute, saved, name) = first.unwrap();
        assert_eq!(fs::read(substitute.join("other")).unwrap(), b"untouched");
        assert_eq!(fs::read_dir(&substitute).unwrap().count(), 1);
        assert_eq!(
            fs::read(saved.join(&name)).unwrap(),
            name.as_encoded_bytes()
        );
        assert_eq!(fs::read_dir(&saved).unwrap().count(), 1, "{suffix}");
        for name in names {
            assert_eq!(
                fs::read(src.join("sub/nested").join(name)).unwrap(),
                name.as_bytes()
            );
        }
    }
}

#[test]
fn hard_links_survive_a_staged_move_across_nested_directories() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("source");
    let dst = tmp.path().join("copy");
    fs::create_dir_all(src.join("one/deep")).unwrap();
    fs::create_dir_all(src.join("two/deep")).unwrap();
    fs::write(src.join("one/deep/text"), b"preserve both names").unwrap();
    fs::hard_link(src.join("one/deep/text"), src.join("two/deep/alias")).unwrap();
    fs::write(&dst, "keep this").unwrap();
    let Outcome::Done(receipt) = Transfer::new(&src, &dst, Operation::Move)
        .with(Collision::Replace(Stamp::read(&dst).unwrap()))
        .run(&Control::default())
        .unwrap()
    else {
        panic!()
    };
    assert!(receipt.source_removed && !src.exists());
    assert_eq!(fs::read(receipt.backup.unwrap()).unwrap(), b"keep this");
    let a = dst.join("one/deep/text");
    let b = dst.join("two/deep/alias");
    assert_eq!(fs::read(&a).unwrap(), b"preserve both names");
    assert_eq!(Stamp::read(&a).unwrap(), Stamp::read(&b).unwrap());
    assert_eq!(fs::metadata(&b).unwrap().nlink(), 2);
}

#[test]
fn an_interrupted_stage_does_not_keep_extending_a_file_at_a_new_location() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("source");
    let dst = tmp.path().join("copy");
    let moved = tmp.path().join("moved");
    let bytes = vec![0xa5; 1024 * 1024];
    fs::write(&src, &bytes).unwrap();
    let mut observed = None;
    let result =
        Transfer::new(&src, &dst, Operation::Copy).run_observed(&Control::default(), |n| {
            if observed.is_none() {
                let file = stage_in(tmp.path()).join("payload");
                fs::rename(&file, &moved).unwrap();
                fs::write(&file, b"unrelated").unwrap();
                observed = Some((file, n as usize));
            }
        });
    assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
    let (file, n) = observed.unwrap();
    assert!(n > 0 && n < bytes.len());
    assert_eq!(fs::read(file).unwrap(), b"unrelated");
    assert_eq!(fs::read(&moved).unwrap(), &bytes[..n]);
    assert_eq!(fs::read(&src).unwrap(), bytes);
    assert!(!dst.exists());
}

#[test]
fn a_brief_move_of_any_active_staging_directory_prevents_publication() {
    for suffix in ["payload/inner/deep", "payload/inner", "payload", ""] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("source");
        let dst = root.join("copy");
        let moved = root.join("away");
        fs::create_dir_all(src.join("inner/deep")).unwrap();
        for name in ["one", "two"] {
            fs::write(src.join("inner/deep").join(name), name).unwrap();
        }
        let mut writes = 0;
        let result =
            Transfer::new(&src, &dst, Operation::Copy).run_observed(&Control::default(), |_| {
                writes += 1;
                if writes == 1 {
                    let stage = stage_in(root);
                    let here = if suffix.is_empty() {
                        stage
                    } else {
                        stage.join(suffix)
                    };
                    fs::rename(&here, &moved).unwrap();
                    fs::rename(&moved, &here).unwrap();
                }
            });
        assert_eq!(writes, 1, "{suffix}");
        assert!(
            matches!(result, Err(Failure::Changed)),
            "{suffix}: {result:?}"
        );
        assert!(!dst.exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        for name in ["one", "two"] {
            assert_eq!(
                fs::read(src.join("inner/deep").join(name)).unwrap(),
                name.as_bytes()
            );
        }
    }
}

#[test]
fn unrelated_siblings_and_completed_directory_watches_do_not_cancel_a_copy() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let input = root.join("source");
    let output = root.join("copy");
    fs::create_dir(&input).unwrap();
    for i in 0..96 {
        let dir = input.join(i.to_string());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("entry"), [i]).unwrap();
    }
    let mut writes = 0;
    let result =
        Transfer::new(&input, &output, Operation::Copy).run_observed(&Control::default(), |_| {
            writes += 1;
            let sibling = root.join("sibling");
            fs::create_dir(&sibling).unwrap();
            fs::rename(sibling, root.join(format!("unrelated-{writes}"))).unwrap();
        });
    assert!(matches!(result, Ok(Outcome::Done(_))), "{result:?}");
    assert_eq!(writes, 96);
    for i in 0..96 {
        assert_eq!(
            fs::read(output.join(i.to_string()).join("entry")).unwrap(),
            [i]
        );
    }
}

#[test]
fn an_incomplete_child_is_never_named_in_a_tree_that_moves_away() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = root.join("source");
    let dst = root.join("copy");
    let moved = root.join("away");
    let bytes = vec![0x9a; 1024 * 1024];
    fs::create_dir_all(src.join("inner")).unwrap();
    fs::write(src.join("inner/large"), &bytes).unwrap();
    let mut marks = Vec::new();
    let result =
        Transfer::new(&src, &dst, Operation::Copy).run_observed(&Control::default(), |n| {
            marks.push(n);
            if marks.len() == 1 {
                let inner = stage_in(root).join("payload/inner");
                fs::rename(&inner, &moved).unwrap();
                fs::create_dir(&inner).unwrap();
                fs::write(inner.join("large"), b"different").unwrap();
            }
        });
    assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
    assert_eq!(marks.len(), 1);
    assert!(marks[0] > 0 && marks[0] < bytes.len() as u64);
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);
    assert_eq!(
        fs::read(stage_in(root).join("payload/inner/large")).unwrap(),
        b"different"
    );
    assert_eq!(fs::read(src.join("inner/large")).unwrap(), bytes);
    assert!(!dst.exists());
}

#[test]
fn a_child_in_progress_never_takes_over_a_new_name_or_a_replaced_scratch_file() {
    for replace_writing in [false, true] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("source");
        let dst = root.join("target");
        let moved = root.join("away");
        fs::create_dir(&src).unwrap();
        let bytes = vec![0x37; 768 * 1024];
        fs::write(src.join("writing"), &bytes).unwrap();
        fs::write(&dst, b"approved previous target").unwrap();
        let before = Stamp::read(&dst).unwrap();
        let mut first = None;
        let result = Transfer::new(&src, &dst, Operation::Move)
            .with(Collision::Replace(before))
            .run_observed(&Control::default(), |n| {
                if first.is_some() {
                    return;
                }
                let stage = stage_in(root);
                let pending = stage.join("writing");
                let child = stage.join("payload/writing");
                assert!(!child.exists());
                assert_eq!(fs::read(&pending).unwrap(), &bytes[..n as usize]);
                let other = if replace_writing {
                    fs::rename(&pending, &moved).unwrap();
                    pending
                } else {
                    child
                };
                fs::write(&other, b"different").unwrap();
                first = Some((other, n as usize));
            });
        let (substitute, position) = first.unwrap();
        assert!(position > 0 && position < bytes.len());
        if replace_writing {
            assert!(matches!(result, Err(Failure::Changed)), "{result:?}");
            assert_eq!(fs::read(moved).unwrap(), &bytes[..position]);
        } else {
            assert!(
                matches!(result,Err(Failure::Io(ref e)) if e.kind()==std::io::ErrorKind::AlreadyExists),
                "{result:?}"
            );
            assert!(!stage_in(root).join("writing").exists());
        }
        assert_eq!(fs::read(substitute).unwrap(), b"different");
        assert_eq!(fs::read(src.join("writing")).unwrap(), bytes);
        assert_eq!(Stamp::read(&dst).unwrap(), before);
        assert_eq!(fs::read(dst).unwrap(), b"approved previous target");
    }
}
