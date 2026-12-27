use sky_harbor::{
    fs_ops::{Control, EntryId},
    preview::{self, Error, Preview},
};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

fn load(path: &Path) -> Result<Preview, Error> {
    preview::load(path, EntryId::read(path)?, 220, &Control::default())
}

#[test]
fn read_only_text_is_literal_and_the_requested_generation_is_required() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("文件 #1\n.txt");
    let original = "<b>不能执行</b>\n你好，Sky Harbor!\n";
    fs::write(&p, original).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o400)).unwrap();
    let before = EntryId::read(&p).unwrap();
    assert!(matches!(load(&p),Ok(Preview::Text(t)) if t==original));
    assert_eq!(before, EntryId::read(&p).unwrap());
    let cancel = Control::default();
    cancel.cancel();
    assert!(matches!(
        preview::load(&p, before, 20, &cancel),
        Err(Error::Cancelled)
    ));
    fs::remove_file(&p).unwrap();
    assert!(matches!(
        preview::load(&p, before, 256, &Control::default()),
        Err(Error::Changed)
    ));
    fs::write(&p, "replaced").unwrap();
    assert!(matches!(
        preview::load(&p, before, 256, &Control::default()),
        Err(Error::Changed)
    ));
}

#[test]
fn another_parent_with_the_same_hard_link_is_not_the_selected_entry() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("selected");
    let spare = root.path().join("other");
    let saved = root.path().join("saved");
    let path = parent.join("item");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&spare).unwrap();
    fs::write(&path, b"selected").unwrap();
    fs::hard_link(&path, spare.join("item")).unwrap();
    let before = EntryId::read(&path).unwrap();
    fs::rename(&parent, &saved).unwrap();
    fs::rename(&spare, &parent).unwrap();
    let after = EntryId::read(&path).unwrap();
    assert_eq!(before.stamp, after.stamp);
    assert_ne!(before.parent, after.parent);
    assert!(matches!(
        preview::load(&path, before, 256, &Control::default()),
        Err(Error::Changed)
    ));
    assert!(matches!(
        preview::load_watched(&path, before, 256, &Control::default()),
        Err(Error::Changed)
    ));
    assert!(matches!(load(&path), Ok(Preview::Text(s)) if s == "selected"));
    fs::rename(&parent, &spare).unwrap();
    symlink(&saved, &parent).unwrap();
    assert!(matches!(
        preview::load(&path, before, 256, &Control::default()),
        Err(Error::Changed)
    ));
}

#[test]
fn a_replacement_is_rejected_before_a_readable_open() {
    use rustix::{
        event::{PollFd, PollFlags, poll},
        fs::inotify::{self, CreateFlags, WatchFlags},
    };
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("item");
    fs::write(&path, b"first").unwrap();
    let before = EntryId::read(&path).unwrap();
    fs::rename(&path, root.path().join("saved")).unwrap();
    fs::write(&path, b"other").unwrap();
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).unwrap();
    inotify::add_watch(&fd, &path, WatchFlags::OPEN | WatchFlags::ACCESS).unwrap();
    let pending = || {
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        poll(&mut fds, Some(&Default::default())).unwrap()
    };
    assert!(matches!(
        preview::load_watched(&path, before, 256, &Control::default()),
        Err(Error::Changed)
    ));
    assert_eq!(pending(), 0);
    assert!(matches!(load(&path), Ok(Preview::Text(s)) if s == "other"));
    assert_eq!(pending(), 1);
}

#[test]
fn monitor_distinguishes_siblings_from_a_moved_ancestor_or_a_changed_file() {
    for change in ["file", "parent", "ancestor"] {
        let root = tempfile::tempdir().unwrap();
        let top = root.path().join("outer");
        let parent = top.join("selected");
        let path = parent.join("item");
        fs::create_dir_all(&parent).unwrap();
        fs::write(&path, "original").unwrap();
        let id = EntryId::read(&path).unwrap();
        let (page, monitor) = preview::load_watched(&path, id, 256, &Control::default()).unwrap();
        assert!(matches!(page, Preview::Text(s) if s == "original"));
        let monitor = monitor.unwrap();
        let sibling = parent.join("sibling");
        fs::write(&sibling, b"another").unwrap();
        fs::rename(sibling, parent.join("renamed")).unwrap();
        assert!(!monitor.changed());
        match change {
            "file" => fs::write(&path, "modified").unwrap(),
            "parent" => fs::rename(&parent, root.path().join("moved")).unwrap(),
            _ => fs::rename(&top, root.path().join("moved")).unwrap(),
        }
        assert!(monitor.changed(), "missed a change to {change}");
    }
}

#[test]
fn text_preview_rejects_binary_controls_without_changing_layout_or_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.txt");
    for bytes in [
        vec![0x17; 713],
        b"before\x1b[31mred\x1b[0m".to_vec(),
        b"tail\x7f".to_vec(),
        "mixed\u{009b}31m".as_bytes().to_vec(),
        b"truncated\xc3".to_vec(),
        b"nul\0inside".to_vec(),
    ] {
        fs::write(&path, &bytes).unwrap();
        let id = EntryId::read(&path).unwrap();
        assert!(matches!(load(&path), Err(Error::Unsupported)));
        assert!(matches!(
            preview::load_watched(&path, id, 256, &Control::default()),
            Err(Error::Unsupported)
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(EntryId::read(&path).unwrap(), id);
    }

    for text in ["", "\t\r\n", "\u{feff}中文\t🎨\r\n第二行\n", "a\u{2028}b"] {
        fs::write(&path, text).unwrap();
        assert!(matches!(load(&path), Ok(Preview::Text(s)) if s == text));
    }
}

#[test]
fn rejects_special_paths_binary_and_oversize_content() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("binary");
    fs::write(&p, b"\x7fELF\0\0").unwrap();
    assert!(matches!(load(&p), Err(Error::Unsupported)));
    let link = dir.path().join("photo.png");
    symlink(&p, &link).unwrap();
    assert!(matches!(load(&link), Err(Error::Unsupported)));
    assert!(matches!(load(dir.path()), Err(Error::Unsupported)));
    fs::write(&p, vec![b'x'; 256 * 1024 + 1]).unwrap();
    assert!(matches!(load(&p), Err(Error::TooLarge)));
    let large = fs::File::create(&p).unwrap();
    large.set_len(33 * 1024 * 1024).unwrap();
    assert!(matches!(load(&p), Err(Error::TooLarge)));
}

#[test]
fn malformed_media_never_becomes_text_or_a_partial_picture() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("broken");
    for bytes in [b"\x89PNG\r\n\x1a\njunk".as_slice(), b"%PDF-1.4\ntruncated"] {
        fs::write(&p, bytes).unwrap();
        assert!(matches!(load(&p), Err(Error::Decode)));
        assert_eq!(fs::read(&p).unwrap(), bytes);
    }
}

#[test]
#[ignore = "requires Arch glycin, Poppler and working user namespaces"]
fn real_helpers_render_a_bounded_first_frame_and_leave_the_source_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    for (pdf, source) in [
        (false, include_bytes!("fixtures/harbor.png").as_slice()),
        (true, include_bytes!("fixtures/harbor.pdf").as_slice()),
    ] {
        let p = dir.path().join(if pdf {
            "题目 # ?.pdf"
        } else {
            "图像 ;\n.png"
        });
        fs::write(&p, source).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o400)).unwrap();
        let before = EntryId::read(&p).unwrap();
        let bytes = match load(&p).unwrap() {
            Preview::Image(data) if !pdf => data,
            Preview::Pdf(data) if pdf => data,
            _ => panic!("unexpected preview type"),
        };
        assert_eq!(&bytes[0..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 220);
        assert!((123..=125).contains(&u32::from_be_bytes(bytes[20..24].try_into().unwrap())));
        assert_eq!(before, EntryId::read(&p).unwrap());
        assert_eq!(fs::read(&p).unwrap(), source);
    }
}

#[cfg(feature = "desktop")]
#[test]
fn unpacks_verified_pixels_and_rejects_oversize_or_incomplete_png() {
    use sky_harbor::preview::raster::Frame;
    let png = include_bytes!("fixtures/harbor.png");
    let frame = Frame::decode(png, 1600).unwrap();
    assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
    assert!(Frame::decode(png, frame.width - 1).is_err());
    assert!(Frame::decode(&png[..png.len() / 2], 1600).is_err());
    assert!(Frame::decode(&png[..png.len() - 9], 1600).is_err());
    assert!(Frame::decode(b"plain text", 1600).is_err());
}
