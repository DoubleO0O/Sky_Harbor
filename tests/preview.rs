use sky_harbor::{
    fs_ops::{Control, Stamp},
    preview::{self, Error, Preview},
};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

fn load(path: &Path) -> Result<Preview, Error> {
    preview::load(path, Stamp::read(path)?, 220, &Control::default())
}

#[test]
fn read_only_text_is_literal_and_the_requested_generation_is_required() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("文件 #1\n.txt");
    let original = "<b>不能执行</b>\n你好，Sky Harbor!\n";
    fs::write(&p, original).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o400)).unwrap();
    let before = Stamp::read(&p).unwrap();
    assert!(matches!(load(&p),Ok(Preview::Text(t)) if t==original));
    assert_eq!(before, Stamp::read(&p).unwrap());
    let cancel = Control::default();
    cancel.cancel();
    assert!(matches!(
        preview::load(&p, before, 20, &cancel),
        Err(Error::Cancelled)
    ));
    fs::remove_file(&p).unwrap();
    assert!(matches!(
        preview::load(&p, before, 256, &Control::default()),
        Err(Error::Read(_))
    ));
    fs::write(&p, "replaced").unwrap();
    assert!(matches!(
        preview::load(&p, before, 256, &Control::default()),
        Err(Error::Changed)
    ));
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
        let before = Stamp::read(&p).unwrap();
        let bytes = match load(&p).unwrap() {
            Preview::Image(data) if !pdf => data,
            Preview::Pdf(data) if pdf => data,
            _ => panic!("unexpected preview type"),
        };
        assert_eq!(&bytes[0..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 220);
        assert!((123..=125).contains(&u32::from_be_bytes(bytes[20..24].try_into().unwrap())));
        assert_eq!(before, Stamp::read(&p).unwrap());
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
