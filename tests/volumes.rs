//! Explicit lab tests only. The normal test run never looks for removable media.
use sky_harbor::fs_ops::{trash::Trash, *};
use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::PathBuf,
    process::Command,
};
use tempfile::{tempdir, tempdir_in};

fn lab_disk() -> PathBuf {
    let root = PathBuf::from(
        std::env::var_os("HARBOR_TEST_USB").expect("dedicated virtual USB mount required"),
    );
    assert_eq!(
        fs::read_to_string("/etc/hostname").unwrap().trim(),
        "harbor-arch"
    );
    let name = Command::new("findmnt")
        .args(["-n", "-o", "SOURCE", "--mountpoint"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(name.status.success());
    let source = String::from_utf8(name.stdout).unwrap();
    let props = Command::new("lsblk")
        .args(["-bdno", "TRAN,SERIAL,SIZE,RM,LABEL", source.trim()])
        .output()
        .unwrap();
    assert!(props.status.success());
    assert_eq!(
        String::from_utf8(props.stdout)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["usb", "HarborVirtual01", "536870912", "1", "HarborUSB"]
    );
    root
}

#[test]
#[ignore = "needs an explicitly mounted Harbor QEMU lab device"]
fn two_way_transfer_verifies_raw_bytes_and_source_disposition() {
    let root = lab_disk();
    let local = tempdir().unwrap();
    let usb = tempdir_in(root).unwrap();
    assert_ne!(
        fs::metadata(local.path()).unwrap().dev(),
        fs::metadata(usb.path()).unwrap().dev()
    );
    let ctl = Control::default();
    let source = local.path().join("a b 中文");
    let on_device = usb.path().join("incoming");
    let returned = local.path().join("returned");
    let payload = (0..8_388_627).map(|i| (i % 199) as u8).collect::<Vec<_>>();
    fs::write(&source, &payload).unwrap();
    let initial = sha256(&source, &ctl).unwrap();
    let Outcome::Done(r) = Transfer::new(&source, &on_device, Operation::Copy)
        .run(&ctl)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(r.digest, Some(initial));
    assert!(!r.source_removed);
    assert_eq!(sha256(&source, &ctl).unwrap(), initial);
    assert_eq!(sha256(&on_device, &ctl).unwrap(), initial);
    assert!(matches!(
        Trash::in_data_dir(local.path()).put(&on_device, Stamp::read(&on_device).unwrap()),
        Err(Failure::TrashUnavailable)
    ));
    let Outcome::Done(r) = Transfer::new(&on_device, &returned, Operation::Move)
        .run(&ctl)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(r.digest, Some(initial));
    assert!(r.source_removed);
    assert!(!on_device.exists());
    assert_eq!(fs::read(&returned).unwrap(), payload);
    let back = usb.path().join("back");
    Transfer::new(&returned, &back, Operation::Move)
        .run(&ctl)
        .unwrap();
    assert!(!returned.exists());
    assert_eq!(sha256(&back, &ctl).unwrap(), initial);
    println!(
        "PASS verified both directions bytes={} sha256={:x}",
        r.bytes,
        sha2::digest::Output::<sha2::Sha256>::from(initial)
    );
}

#[test]
#[ignore = "needs an explicitly mounted Harbor QEMU lab device"]
fn cancelled_move_and_source_change_keep_the_source() {
    let local = tempdir().unwrap();
    let usb = tempdir_in(lab_disk()).unwrap();
    let source = local.path().join("src");
    let dest = usb.path().join("dst");
    fs::write(&source, vec![9u8; 2 * 1024 * 1024]).unwrap();
    let c = Control::default();
    let initial = sha256(&source, &c).unwrap();
    let job = Transfer::new(&source, &dest, Operation::Move);
    let result = job.run_observed(&c, |_| c.cancel());
    assert!(matches!(result, Err(Failure::Cancelled)));
    assert!(!dest.exists());
    let c = Control::default();
    assert_eq!(sha256(&source, &c).unwrap(), initial);
    let mut changed = false;
    let result = job.run_observed(&c, |_| {
        if !changed {
            fs::write(&source, b"new data").unwrap();
            changed = true
        }
    });
    assert!(matches!(result, Err(Failure::Changed)));
    assert_eq!(fs::read(&source).unwrap(), b"new data");
    assert!(!dest.exists());
    assert_eq!(fs::read_dir(usb.path()).unwrap().count(), 0);
}

#[test]
#[ignore = "needs an explicitly mounted Harbor QEMU lab device"]
fn cross_volume_tree_keeps_a_symbolic_link_and_does_not_touch_external_content() {
    let local = tempdir().unwrap();
    let usb = tempdir_in(lab_disk()).unwrap();
    let source = local.path().join("tree");
    let dest = usb.path().join("moved");
    let outside = local.path().join("external");
    fs::write(&outside, b"outside").unwrap();
    fs::create_dir_all(source.join("child")).unwrap();
    symlink(&outside, source.join("child/link")).unwrap();
    fs::write(source.join("child/data"), b"tree").unwrap();
    let outcome = Transfer::new(&source, &dest, Operation::Move)
        .run(&Control::default())
        .unwrap();
    assert!(matches!(outcome, Outcome::Done(_)));
    assert!(!source.exists());
    assert_eq!(fs::read(dest.join("child/data")).unwrap(), b"tree");
    assert_eq!(fs::read_link(dest.join("child/link")).unwrap(), outside);
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
}

#[test]
#[ignore = "needs an explicitly mounted Harbor QEMU lab device and acl utilities"]
fn virtual_usb_roundtrips_acls_xattrs_and_hardlinks_or_refuses_a_lossy_move() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    let root = lab_disk();
    let regular = tempdir().unwrap();
    let other = tempdir_in(root).unwrap();
    let src = regular.path().join("source");
    let dst = other.path().join("copy");
    let back = regular.path().join("returned");
    let ctl = Control::default();
    let set = |p: &std::path::Path, spec: &str| {
        assert!(
            Command::new("setfacl")
                .args(["-m", spec])
                .arg(p)
                .status()
                .unwrap()
                .success()
        );
    };
    let acl = |p: &std::path::Path| {
        let out = Command::new("getfacl")
            .args(["-cn"])
            .arg(p)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    };
    fs::create_dir(&src).unwrap();
    fs::write(src.join("one"), b"stored bytes").unwrap();
    fs::hard_link(src.join("one"), src.join("second")).unwrap();
    fs::write(src.join("unlisted"), "private").unwrap();
    set(&src, "u:65534:r-x,d:u:65534:r-x");
    set(&src.join("one"), "u:65534:r--");
    set(other.path(), "d:u:65533:rwx");
    setxattr(
        src.join("one"),
        "user.note",
        b"\0\xffmeta",
        XattrFlags::empty(),
    )
    .unwrap();
    let expected = [acl(&src), acl(&src.join("one")), acl(&src.join("unlisted"))];
    let hash = sha256(&src.join("one"), &ctl).unwrap();
    for (origin, target) in [(&src, &dst), (&dst, &back)] {
        let result = Transfer::new(origin, target, Operation::Move)
            .run(&ctl)
            .unwrap();
        assert!(matches!(result,Outcome::Done(ref r) if r.source_removed));
        assert!(!origin.exists());
        assert_eq!(
            [
                acl(target),
                acl(&target.join("one")),
                acl(&target.join("unlisted"))
            ],
            expected
        );
        let a = target.join("one");
        let b = target.join("second");
        assert_eq!(
            fs::metadata(&a).unwrap().ino(),
            fs::metadata(&b).unwrap().ino()
        );
        assert_eq!(fs::metadata(&a).unwrap().nlink(), 2);
        assert_eq!(sha256(&b, &ctl).unwrap(), hash);
        let mut data = [0; 6];
        assert_eq!(getxattr(&b, "user.note", &mut data[..]).unwrap(), 6);
        assert_eq!(&data, b"\0\xffmeta");
    }
    let alone = back.join("one");
    let result = Transfer::new(&alone, &dst, Operation::Move).run(&ctl);
    assert!(matches!(result, Err(Failure::Metadata)));
    assert_eq!(sha256(&alone, &ctl).unwrap(), hash);
    assert_eq!(fs::metadata(&alone).unwrap().nlink(), 2);
    assert!(!dst.exists());
    println!(
        "PASS POSIX access/default ACLs, user xattr, two links, rejected incomplete group, sha256={:x}",
        sha2::digest::Output::<sha2::Sha256>::from(hash)
    );
}

#[test]
#[ignore = "needs an explicitly mounted Harbor QEMU lab device"]
fn verified_groups_cross_usb_in_both_directions_and_cancel_safely() {
    let local = tempdir().unwrap();
    let usb = tempdir_in(lab_disk()).unwrap();
    let source = local.path().join("batch");
    let on_usb = usb.path().join("batch");
    let back = local.path().join("returned");
    fs::create_dir(&source).unwrap();
    let ctl = Control::default();
    let hashes = (0..105)
        .map(|i| {
            let path = source.join(format!("item-{i}"));
            fs::write(&path, vec![i as u8; i * 31]).unwrap();
            sha256(&path, &ctl).unwrap()
        })
        .collect::<Vec<_>>();
    let check = |root: &std::path::Path| {
        assert_eq!(fs::read_dir(root).unwrap().count(), hashes.len());
        for (i, hash) in hashes.iter().enumerate() {
            let path = root.join(format!("item-{i}"));
            assert_eq!(&sha256(&path, &ctl).unwrap(), hash);
        }
    };
    for (from, to) in [(&source, &on_usb), (&on_usb, &back)] {
        let job = Transfer::new(from, to, Operation::Move);
        let canceled = Control::default();
        let mut written = 0;
        let result = job.run_observed(&canceled, |_| {
            written += 1;
            if written == 77 {
                canceled.cancel();
            }
        });
        assert!(matches!(result, Err(Failure::Cancelled)));
        check(from);
        assert!(!to.exists());
        assert_eq!(fs::read_dir(to.parent().unwrap()).unwrap().count(), 0);
        let Outcome::Done(receipt) = job.run(&ctl).unwrap() else {
            panic!("a verified move was required");
        };
        assert!(receipt.source_removed);
        assert!(!from.exists());
        check(to);
    }
    println!("PASS 105 files, both directions, canceled after 77 writes then moved and rehashed");
}
