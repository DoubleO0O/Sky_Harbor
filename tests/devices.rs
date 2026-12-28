use sky_harbor::devices::{Inventory, size_text};
use sky_harbor::navigation::Place;
use std::path::Path;

fn sample(id: &str) -> Inventory {
    let text=r#"{"blockdevices":[
        {"path":"/dev/vda","type":"disk","tran":"virtio","children":[{"path":"/dev/vda1","type":"part","fstype":"ext4","mountpoints":["/"],"label":"Arch","size":9999}]},
        {"path":"/dev/sdb","type":"disk","tran":"usb","model":"Disk","serial":"xx","children":[{"path":"/dev/sdb1","type":"part","uuid":"VOLUME","label":"收藏","size":12345,"fstype":"vfat","mountpoints":["/run/media/test/收藏"]}]},
        {"path":"/dev/sr0","type":"rom","fstype":"iso9660","rm":true},
        {"path":"/dev/sda","type":"disk","fstype":"swap"}
    ]}"#.replace("VOLUME",id);
    Inventory::parse(text.as_bytes()).unwrap()
}

fn usb_with_mounts(mounts: &[&str]) -> Inventory {
    let report = serde_json::json!({"blockdevices": [{
        "path": "/dev/sdb", "type": "disk", "tran": "usb", "serial": "sample",
        "children": [{
            "path": "/dev/sdb1", "type": "part", "uuid": "abc", "fstype": "ext4",
            "mountpoints": mounts
        }]
    }]});
    Inventory::parse(&serde_json::to_vec(&report).unwrap()).unwrap()
}

#[test]
fn capacity_alone_does_not_replace_the_device_buttons() {
    let original = sample("abc");
    let mut changed = original.clone();
    changed.volumes[0].total *= 2;
    changed.volumes[1].available = Some(42);
    assert_ne!(original, changed);
    assert!(original.same_layout(&changed));
    changed.volumes[1].available = Some(0);
    assert!(changed.same_layout(&original));
    changed.volumes[1].readonly = true;
    assert!(!original.same_layout(&changed));
    assert!(!original.same_layout(&sample("xyz")));
    assert!(!Inventory::unavailable().same_layout(&Inventory::default()));
    let mut reordered = original.clone();
    reordered.volumes.reverse();
    assert!(!original.same_layout(&reordered));
}

#[test]
fn stale_drive_cards_never_open_a_changed_mount_or_medium() {
    let root = Path::new("/mnt");
    let old = usb_with_mounts(&["/mnt"]);
    let card = &old.volumes[0];
    let unmounted = usb_with_mounts(&[]);
    let mounted = Some(old.folder(root));
    assert_eq!(old.confirmed_root(card, root), mounted);
    assert_eq!(old.confirmed_root(&unmounted.volumes[0], root), mounted);
    assert!(unmounted.confirmed_root(card, root).is_none());
    let moved = usb_with_mounts(&["/new"]);
    assert!(moved.confirmed_root(card, Path::new("/new")).is_none());
    let mut replaced = old.clone();
    replaced.volumes[0].serial = Some("different".into());
    assert!(replaced.confirmed_root(card, root).is_none());
    let mut stacked = old.clone();
    stacked.volumes.push(replaced.volumes.remove(0));
    assert!(stacked.confirmed_root(card, root).is_none());
    let local = sample("other");
    assert_eq!(
        local.confirmed_root(&local.volumes[0], Path::new("/")),
        Some(Place::folder("/"))
    );
}

#[test]
fn every_mount_of_one_volume_guards_its_own_tabs() {
    let roots = ["/mnt", "/run/media/test/收藏", "/mnt/archive", "/mnt"];
    let inv = usb_with_mounts(&roots);
    assert_eq!(inv.volumes.len(), 1);
    assert_eq!(inv.volumes[0].mount.as_deref(), Some(Path::new("/mnt")));
    assert!(inv.can_manage(&inv.volumes[0]));
    let single = usb_with_mounts(&["/mnt"]);
    let reconnected = usb_with_mounts(&roots);
    for root in &roots[..3] {
        let path = Path::new(root).join("sub");
        let tab = inv.folder(&path);
        assert!(matches!(
            &tab,
            Place::Directory { volume: Some(v), .. }
                if v.uuid == "abc" && v.root == Path::new(root)
        ));
        assert!(inv.online(&tab));
        assert!(!inv.online(&Place::folder(&path)));
        assert!(!Inventory::default().online(&tab));
        assert_eq!(single.online(&tab), *root == "/mnt");
        assert!(reconnected.online(&tab));
    }
    assert!(!single.can_manage(&inv.volumes[0]));
}

#[test]
fn mount_order_does_not_change_identity_but_a_replacement_volume_does() {
    let first = usb_with_mounts(&["/second", "/first", "/second"]);
    let mut next = usb_with_mounts(&["/first", "/second"]);
    assert_eq!(first, next);
    let tab = first.folder("/second/sub");
    assert!(next.online(&tab));
    assert!(next.can_manage(&first.volumes[0]));
    next.volumes[0].uuid = Some("replacement".into());
    assert!(!next.online(&tab));
    assert!(!next.can_manage(&first.volumes[0]));
    assert!(next.online(&next.folder("/second/sub")));
}

#[test]
fn a_secondary_system_mount_blocks_management_of_the_entire_drive() {
    for root in ["/home", "/usr", "/boot/efi"] {
        let mut inv = usb_with_mounts(&["/a", root]);
        let mut other = usb_with_mounts(&[]).volumes.remove(0);
        other.device = "/dev/sdb2".into();
        other.uuid = Some("other".into());
        inv.volumes.push(other);
        assert!(!inv.can_manage(&inv.volumes[0]), "{root}");
        assert!(!inv.can_manage(&inv.volumes[1]), "{root}");
    }
}

#[test]
fn a_stacked_secondary_mount_is_ambiguous_even_with_distinct_uuids() {
    let root = "/run/media/test/收藏";
    let mut inv = usb_with_mounts(&["/mnt", root]);
    let tab = inv.folder(root);
    let mut other = usb_with_mounts(&[root]).volumes.remove(0);
    other.device = "/dev/sdc1".into();
    other.drive = "/dev/sdc".into();
    other.uuid = Some("other".into());
    inv.volumes.push(other);
    assert!(!inv.online(&tab));
    assert!(!inv.online(&inv.folder(root)));
    assert!(!inv.can_manage(&inv.volumes[0]));
    assert!(!inv.can_manage(&inv.volumes[1]));
}

#[test]
fn parent_bus_and_real_mount_identity_survive_mountpoint_reuse() {
    let list = sample("abc");
    assert_eq!(list.volumes.len(), 2);
    assert_eq!(list.volumes[0].name, "Arch");
    let usb = &list.volumes[1];
    assert!(usb.removable);
    assert_eq!(usb.drive, Path::new("/dev/sdb"));
    let folder = list.folder("/run/media/test/收藏/sub");
    assert!(list.online(&folder));
    assert!(!sample("xyz").online(&folder));
    assert!(!Inventory::default().online(&folder));
    assert_eq!(
        list.folder("/run/media/test/收藏2"),
        Place::folder("/run/media/test/收藏2")
    );
}
#[test]
fn capacities_show_units_without_fake_volumes() {
    assert_eq!(size_text(0), "0 B");
    assert_eq!(size_text(1536), "1.5 KiB");
    assert_eq!(size_text(5u64 << 30), "5.0 GiB");
}
#[test]
#[ignore = "requires Harbor USB in the isolated Arch desktop session"]
fn guest_inventory_reports_measured_free_space() {
    let list = Inventory::discover().unwrap();
    let v = list
        .volumes
        .iter()
        .find(|v| v.serial.as_deref() == Some("HarborVirtual01"))
        .unwrap();
    assert_eq!(v.name, "HarborUSB");
    assert!(v.removable);
    assert!(v.available.is_some_and(|n| n > 0 && n <= v.total));
    assert_eq!(v.fs_type, "ext4");
    assert!(v.uuid.is_some());
    let root = v.mount.as_ref().unwrap();
    let stat = rustix::fs::statvfs(root).unwrap();
    let readonly = stat.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY);
    assert_eq!(v.readonly, readonly);
    assert_eq!(v.total, stat.f_frsize * stat.f_blocks);
    assert_eq!(v.available, Some(stat.f_frsize * stat.f_bavail));
    println!(
        "PASS {} total={} free={:?} ro={readonly}",
        v.name, v.total, v.available
    )
}

#[test]
#[ignore = "interactive test for one disposable Harbor VM disk, opt in to one action"]
fn virtual_device_action() {
    use sky_harbor::devices::{Action, DeviceResult, operate};
    assert_eq!(
        std::fs::read_to_string("/etc/hostname").unwrap().trim(),
        "harbor-arch"
    );
    assert_eq!(
        std::fs::read_to_string("/sys/class/dmi/id/product_name")
            .unwrap()
            .trim(),
        "Standard PC (Q35 + ICH9, 2009)"
    );
    assert!(Path::new("/dev/disk/by-id/virtio-HarborTestDisk").exists());
    let list = Inventory::discover().unwrap();
    let v = list
        .volumes
        .iter()
        .find(|v| v.serial.as_deref() == Some("HarborVirtual01"))
        .unwrap();
    assert!(v.removable);
    assert_eq!(v.name, "HarborUSB");
    assert_eq!(v.fs_type, "ext4");
    let by_id = std::fs::canonicalize("/dev/disk/by-id/usb-QEMU_QEMU_HARDDISK_HarborVirtual01-0:0")
        .unwrap();
    assert_eq!(by_id, v.device);
    let mode = std::env::var("HARBOR_LAB_ACTION").unwrap();
    match mode.as_str() {
        "busy" => {
            let root = v.mount.as_ref().unwrap();
            let keep = tempfile::NamedTempFile::new_in(root).unwrap();
            std::fs::write(keep.path(), b"held open").unwrap();
            let response = operate(v, Action::Eject);
            assert!(response.is_err(), "busy media must remain mounted");
            let fresh = Inventory::discover().unwrap();
            assert!(
                fresh
                    .volumes
                    .iter()
                    .any(|d| d.uuid == v.uuid && d.mount == v.mount)
            );
            assert_eq!(std::fs::read(keep.path()).unwrap(), b"held open");
            println!("PASS busy refusal, mount retained and contents intact");
        }
        "eject" => {
            assert!(v.mount.is_some());
            let result = operate(v, Action::Eject).unwrap();
            assert!(matches!(
                result,
                DeviceResult::SafeToRemove | DeviceResult::UnmountedOnly
            ));
            assert!(
                Inventory::discover()
                    .unwrap()
                    .volumes
                    .iter()
                    .all(|d| d.uuid != v.uuid || d.mount.is_none())
            );
            println!("PASS after close, unmounted, response={result:?}");
        }
        "mount" => {
            assert!(v.mount.is_none());
            let DeviceResult::Mounted(mount) = operate(v, Action::Mount).unwrap() else {
                panic!()
            };
            assert!(mount.is_dir());
            assert!(
                Inventory::discover()
                    .unwrap()
                    .volumes
                    .iter()
                    .any(|d| d.uuid == v.uuid && d.mount.as_ref() == Some(&mount))
            );
            println!("PASS mounted and confirmed");
        }
        _ => panic!("explicit lab action required"),
    }
}

#[test]
fn a_local_tab_must_not_switch_to_an_overlay_or_ambiguous_media() {
    let inv = sample("abc");
    let path = Path::new("/run/media/test/收藏/sub");
    let local = Place::folder(path);
    assert!(Inventory::default().online(&local));
    assert!(!inv.online(&local));
    let original = inv.folder(path);
    assert!(inv.online(&original));
    assert!(inv.can_manage(&inv.volumes[1]));
    let mut ambiguous = inv.clone();
    let mut dup = inv.volumes[1].clone();
    dup.drive = "/dev/sdc".into();
    dup.device = "/dev/sdc1".into();
    dup.mount = Some("/run/media/test/elsewhere".into());
    ambiguous.volumes.push(dup);
    assert!(!ambiguous.online(&original));
    assert!(!ambiguous.can_manage(&ambiguous.volumes[1]));
    ambiguous.volumes[2].uuid = Some("xyz".into());
    assert!(ambiguous.online(&original));
    ambiguous.volumes[2].mount.clone_from(&inv.volumes[1].mount);
    assert!(!ambiguous.can_manage(&ambiguous.volumes[1]));
    assert!(!ambiguous.can_manage(&ambiguous.volumes[2]));
    assert!(!ambiguous.online(&original));
    assert!(!ambiguous.online(&ambiguous.folder(path)));
}

#[test]
fn a_hotplug_bus_is_not_enough_to_manage_a_system_drive() {
    let mut list = sample("external");
    list.volumes[0].removable = true;
    list.volumes[0].uuid = Some("root".into());
    assert!(!list.can_manage(&list.volumes[0]));
    list.volumes[1].drive = "/dev/vda".into();
    assert!(!list.can_manage(&list.volumes[1]));
    list.volumes[0].mount = Some("/home".into());
    assert!(!list.can_manage(&list.volumes[1]));
    list.volumes[0].mount = None;
    assert!(list.can_manage(&list.volumes[1]));
    list.volumes[1].uuid = None;
    assert!(!list.can_manage(&list.volumes[1]));
    assert!(!list.online(&list.folder("/run/media/test/收藏")));
}

#[test]
fn unknown_mounts_cannot_reactivate_a_covered_tab_or_confirm_an_eject() {
    let local = Place::folder("/mnt/note");
    let mounted = usb_with_mounts(&["/mnt"]);
    let external = mounted.folder("/mnt/note");
    let unavailable = Inventory::unavailable();
    let card = &mounted.volumes[0];
    for scan in [&mounted, &unavailable, &mounted] {
        assert!(!scan.online(&local));
        assert!(!scan.detached(card));
    }
    assert!(!unavailable.online(&external));
    assert!(unavailable.online(&Place::Home));
    assert!(usb_with_mounts(&[]).detached(card));
    assert!(!usb_with_mounts(&["/elsewhere"]).detached(card));
    let mut other_node = usb_with_mounts(&["/different"]);
    other_node.volumes[0].drive = "/dev/sdc".into();
    assert!(!other_node.detached(card));
}
