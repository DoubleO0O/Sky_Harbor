//! Negative cases run against disposable fixtures, never interactive user paths.
use sky_harbor::fs_ops::{Control, Failure, Operation, Transfer, sha256};
use std::{
    fs,
    io::{self, BufRead},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::{tempdir, tempdir_in};

#[test]
fn permission_denied_does_not_remove_or_publish() {
    if rustix::process::getuid().is_root() {
        return;
    }
    let dir = tempdir().unwrap();
    let src = dir.path().join("origin");
    fs::write(&src, b"keep").unwrap();
    let folder = dir.path().join("restricted");
    fs::create_dir(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    let dst = folder.join("dest");
    let result = Transfer::new(&src, &dst, Operation::Move).run(&Control::default());
    fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(result,Err(Failure::Io(e)) if e.kind()==io::ErrorKind::PermissionDenied));
    assert_eq!(fs::read(&src).unwrap(), b"keep");
    assert!(!dst.exists());
}

#[test]
fn killed_worker_leaves_identifiable_stage_and_never_publishes() {
    const KEY: &str = "HARBOR_OWN_TEST_CHILD";
    if let Some(value) = std::env::var_os(KEY) {
        let d = PathBuf::from(value);
        assert!(d.starts_with(std::env::temp_dir()));
        assert_eq!(
            fs::read(d.join("marker")).unwrap(),
            b"synthetic harbor child"
        );
        let _ = Transfer::new(d.join("in"), d.join("out"), Operation::Copy).run_observed(
            &Control::default(),
            |_| {
                println!("HARBOR_PRIVATE_STAGE_STARTED");
                std::thread::sleep(Duration::from_secs(30));
            },
        );
        panic!("child should have been stopped by the parent")
    }
    let d = tempdir().unwrap();
    let src = d.path().join("in");
    let dst = d.path().join("out");
    fs::write(d.path().join("marker"), b"synthetic harbor child").unwrap();
    fs::write(&src, vec![42u8; 1024 * 1024]).unwrap();
    let c = Control::default();
    let before = sha256(&src, &c).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .env(KEY, d.path())
        .args([
            "--exact",
            "killed_worker_leaves_identifiable_stage_and_never_publishes",
            "--nocapture",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("HARBOR_PRIVATE_STAGE_STARTED") {
                let _ = tx.send(());
                break;
            }
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(10));
    let _ = child.kill();
    let status = child.wait().unwrap();
    reader.join().unwrap();
    ready.unwrap();
    assert!(!status.success());
    assert_eq!(sha256(&src, &c).unwrap(), before);
    assert!(!dst.exists());
    assert!(fs::read_dir(d.path()).unwrap().flatten().any(|e| {
        e.file_name()
            .as_encoded_bytes()
            .starts_with(b".sky-harbor-part-")
    }));
    Transfer::new(&src, &dst, Operation::Copy).run(&c).unwrap();
    assert_eq!(sha256(&dst, &c).unwrap(), before);
}

#[test]
#[ignore = "requires per-thread fsync EIO injection in the dedicated Arch test guest"]
fn failed_sync_batch_keeps_the_source_and_confirmed_destination() {
    let group = std::env::var("HARBOR_TEST_SYNC_GROUP")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!((1..=3).contains(&group));
    assert_writeback_failure(group * 32 * 1024);
    println!(
        "PASS fsync EIO group={group} staged={} retained=97+1 remnants=0",
        group * 32 * 1024
    );
}

#[test]
#[ignore = "requires first fdatasync EIO injection in the dedicated Arch test guest"]
fn first_data_writeback_failure_stops_before_the_second_file() {
    assert_writeback_failure(1024);
    println!("PASS fdatasync EIO staged=1024 retained=97+1 remnants=0");
}

fn assert_writeback_failure(expected: u64) {
    use sky_harbor::fs_ops::{Collision, Stamp};

    assert_eq!(
        fs::read_to_string("/etc/hostname").unwrap().trim(),
        "harbor-arch"
    );
    assert_eq!(
        fs::read_to_string("/sys/class/block/vda/serial")
            .unwrap()
            .trim(),
        "HarborTestDisk"
    );
    assert!(!rustix::process::getuid().is_root());
    let dir = tempdir().unwrap();
    let source = dir.path().join("incoming");
    let target = dir.path().join("previous");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("only"), b"retained").unwrap();
    for n in 0..97_u8 {
        fs::write(source.join(n.to_string()), [n; 1024]).unwrap();
    }
    let before = Stamp::read(&source).unwrap();
    let previous = Stamp::read(&target).unwrap();
    let mut staged = 0;
    // An explicitly confirmed exchange uses private staging even on the same
    // filesystem. Each thread's Nth fsync belongs to the Nth full batch.
    let result = Transfer::new(&source, &target, Operation::Move)
        .with(Collision::Replace(previous))
        .run_observed(&Control::default(), |bytes| staged = bytes);
    assert!(
        matches!(&result, Err(Failure::Io(e)) if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error())),
        "{result:?}"
    );
    assert_eq!(staged, expected);
    assert_eq!(Stamp::read(&source).unwrap(), before);
    assert_eq!(Stamp::read(&target).unwrap(), previous);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    assert_eq!(fs::read_dir(&source).unwrap().count(), 97);
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    assert_eq!(fs::read(target.join("only")).unwrap(), b"retained");
    for n in 0..97_u8 {
        assert_eq!(fs::read(source.join(n.to_string())).unwrap(), [n; 1024]);
    }
}

#[test]
#[ignore = "requires tiny disposable tmpfs mounts inside the Harbor guest"]
fn full_and_readonly_targets_retain_every_source_byte() {
    assert_eq!(
        fs::read_to_string("/etc/hostname").unwrap().trim(),
        "harbor-arch"
    );
    assert!(!rustix::process::getuid().is_root());
    let d = tempdir().unwrap();
    let src = d.path().join("input");
    fs::write(&src, vec![0xbau8; 4 * 1024 * 1024]).unwrap();
    let c = Control::default();
    let before = sha256(&src, &c).unwrap();
    for (mount, expected) in [
        ("/run/harbor-fault-full", io::ErrorKind::StorageFull),
        ("/run/harbor-fault-ro", io::ErrorKind::ReadOnlyFilesystem),
    ] {
        let output = Command::new("findmnt")
            .args(["-no", "FSTYPE", "--mountpoint", mount])
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"tmpfs\n");
        let dst = PathBuf::from(mount).join("test-copy");
        assert!(!dst.exists());
        let result = Transfer::new(&src, &dst, Operation::Move).run(&c);
        assert!(
            matches!(&result,Err(Failure::Io(e)) if e.kind()==expected),
            "{result:?}"
        );
        assert_eq!(sha256(&src, &c).unwrap(), before);
        assert!(!dst.exists());
        assert_eq!(fs::read_dir(mount).unwrap().count(), 0);
        println!("PASS {expected:?} complete source, no published destination");
    }
}

#[test]
#[ignore = "host test driver must unplug a dedicated QEMU USB image after DATA_IN_FLIGHT"]
fn abrupt_usb_loss_during_move_never_loses_the_source() {
    assert_eq!(
        fs::read_to_string("/etc/hostname").unwrap().trim(),
        "harbor-arch"
    );
    assert!(std::path::Path::new("/dev/disk/by-id/virtio-HarborTestDisk").exists());
    let media = PathBuf::from(std::env::var_os("HARBOR_TEST_USB").unwrap());
    let device =
        std::fs::canonicalize("/dev/disk/by-id/usb-QEMU_QEMU_HARDDISK_HarborVirtual01-0:0")
            .unwrap();
    let disk = Command::new("findmnt")
        .args(["-no", "SOURCE", "--mountpoint"])
        .arg(&media)
        .output()
        .unwrap();
    assert_eq!(
        PathBuf::from(String::from_utf8(disk.stdout).unwrap().trim()),
        device
    );
    let local = tempdir().unwrap();
    let src = local.path().join("survivor");
    let test = tempdir_in(&media).unwrap();
    let dst = test.path().join("not-finished");
    fs::write(&src, vec![0x9au8; 32 * 1024 * 1024]).unwrap();
    let c = Control::default();
    let hash = sha256(&src, &c).unwrap();
    let mut signalled = false;
    let result = Transfer::new(&src, &dst, Operation::Move).run_observed(&c, |n| {
        if !signalled && n >= 1_048_576 {
            signalled = true;
            println!(
                "DATA_IN_FLIGHT {n} {}",
                test.path().file_name().unwrap().to_string_lossy()
            );
            use std::io::Write;
            io::stdout().flush().unwrap();
            for _ in 0..250 {
                if !device.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40))
            }
            assert!(!device.exists(), "external device removal was not observed");
        }
    });
    assert!(signalled);
    assert!(result.is_err());
    assert!(!dst.exists());
    assert_eq!(sha256(&src, &c).unwrap(), hash);
    println!(
        "PASS loss during transfer, result={result:?} source SHA256={:x}",
        sha2::digest::Output::<sha2::Sha256>::from(hash)
    );
    // Unknown post-disconnect mount state must never trigger a recursive cleanup.
    let _ = test.keep();
}
