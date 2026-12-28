//! Read-only, bounded previews. Files are read through a non-following fd.
//! Helpers receive a private input copy, never the original file or a shell.
#[cfg(feature = "desktop")]
pub mod raster;
mod watch;
use crate::{
    fs_ops::{Control, EntryId, Failure, Stamp},
    process,
};
use rustix::fs::OFlags;
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::Path,
    process::Command,
    time::Duration,
};
pub use watch::Watch;
const SOURCE_LIMIT: u64 = 32 * 1024 * 1024;
const TEXT_LIMIT: u64 = 256 * 1024;
const RENDER_LIMIT: u64 = 16 * 1024 * 1024;

/// A first page or still image is a bounded PNG, regardless of source codec.
#[derive(Debug)]
pub enum Preview {
    Text(String),
    Image(Vec<u8>),
    Pdf(Vec<u8>),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("仅支持普通文件中的图片、PDF 和 UTF-8 纯文本")]
    Unsupported,
    #[error("文件太大，已停止预览")]
    TooLarge,
    #[error("文件已变化或设备已断开，已停止预览")]
    Changed,
    #[error("预览已取消")]
    Cancelled,
    #[error("无法安全解析文件，请检查文件格式和预览组件")]
    Decode,
    #[error("读取失败：{0}")]
    Read(#[from] io::Error),
}

fn check(control: &Control) -> Result<(), Error> {
    control.check().map_err(|_: Failure| Error::Cancelled)
}

fn picture(header: &[u8]) -> bool {
    header.starts_with(b"\x89PNG\r\n\x1a\n")
        || header.starts_with(b"\xff\xd8\xff")
        || header.starts_with(b"GIF89a")
        || header.starts_with(b"GIF87a")
        || (header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP"))
        || header.starts_with(b"II*\0")
        || header.starts_with(b"MM\0*")
}

pub fn thumbnail_candidate(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|v| v.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "tif" | "tiff"
    )
}

/// Load a thumbnail from the original row. The cache keys must include the
/// same parent and generation used here.
pub fn load(
    path: &Path,
    expected: EntryId,
    pixels: u32,
    control: &Control,
) -> Result<Preview, Error> {
    read_entry(path, expected, pixels, control, false).map(|(page, _)| page)
}

/// Load a full preview while retaining a notification source, when supported.
pub fn load_watched(
    path: &Path,
    expected: EntryId,
    pixels: u32,
    control: &Control,
) -> Result<(Preview, Option<Watch>), Error> {
    read_entry(path, expected, pixels, control, true)
}

fn read_entry(
    path: &Path,
    expected: EntryId,
    pixels: u32,
    control: &Control,
    monitor: bool,
) -> Result<(Preview, Option<Watch>), Error> {
    check(control)?;
    let length = expected
        .stamp
        .regular_file_size()
        .ok_or(Error::Unsupported)?;
    if length > SOURCE_LIMIT {
        return Err(Error::TooLarge);
    }
    let mut file = expected.open_regular(path).map_err(|error| {
        if error.get_ref().is_some_and(|e| e.is::<Failure>()) {
            Error::Changed
        } else {
            Error::Read(error)
        }
    })?;
    let watch = if monitor {
        let watch = Watch::new(path, &file);
        expected.verify(path).map_err(|_| Error::Changed)?;
        watch
    } else {
        None
    };
    let mut data = Vec::with_capacity(length.min(1 << 20) as usize);
    let mut block = [0u8; 32 * 1024];
    loop {
        check(control)?;
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&block[..n]);
        if data.len() as u64 > SOURCE_LIMIT {
            return Err(Error::TooLarge);
        }
        if data.len() as u64 > TEXT_LIMIT && !data.starts_with(b"%PDF-") && !picture(&data) {
            return Err(Error::TooLarge);
        }
    }
    if data.len() as u64 != length || Stamp::from_metadata(&file.metadata()?) != expected.stamp {
        return Err(Error::Changed);
    }
    // The decoder operates only on private bytes. Do not keep removable
    // storage busy during rendering.
    drop(file);
    let pdf = data.starts_with(b"%PDF-");
    let result = if pdf || picture(&data) {
        let rendered = render(&data, pdf, pixels.clamp(32, 1600), control)?;
        if pdf {
            Preview::Pdf(rendered)
        } else {
            Preview::Image(rendered)
        }
    } else {
        let value = String::from_utf8(data).map_err(|_| Error::Unsupported)?;
        // Some binary payloads are valid UTF-8. Keep ordinary text layout
        // literal, but never hand NUL or terminal controls to the text view.
        if value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
        {
            return Err(Error::Unsupported);
        }
        Preview::Text(value)
    };
    check(control)?;
    expected.verify(path).map_err(|_| Error::Changed)?;
    if watch.as_ref().is_some_and(Watch::changed) {
        return Err(Error::Changed);
    }
    Ok((result, watch))
}

fn file_uri(path: &Path) -> String {
    use std::fmt::Write as _;
    let mut uri = String::from("file://");
    for &c in path.as_os_str().as_bytes() {
        if c.is_ascii_alphanumeric() || b"-._~/".contains(&c) {
            uri.push(char::from(c))
        } else {
            let _ = write!(uri, "%{c:02X}");
        }
    }
    uri
}

fn render(data: &[u8], pdf: bool, pixels: u32, control: &Control) -> Result<Vec<u8>, Error> {
    let temp = tempfile::Builder::new()
        .prefix("sky-harbor-preview-")
        .tempdir()?;
    let source = temp.path().join("input");
    let output = temp.path().join("render.png");
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&source)?;
        f.write_all(data)?;
    }
    check(control)?;
    let size = pixels.to_string();
    let mut cmd = Command::new("/usr/bin/prlimit");
    cmd.args(["--cpu=10", "--fsize=16777216", "--as=2147483648", "--"])
        .env_remove("LD_PRELOAD");
    if pdf {
        // A mount and network namespace expose the PDF, fonts and temporary output
        // only. A missing sandbox is a preview failure, never an unsandboxed retry.
        cmd.args([
            "/usr/bin/bwrap",
            "--die-with-parent",
            "--unshare-all",
            "--new-session",
            "--clearenv",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib",
            "/lib64",
            "--ro-bind",
            "/etc/fonts",
            "/etc/fonts",
            "--ro-bind-try",
            "/var/cache/fontconfig",
            "/var/cache/fontconfig",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--bind",
        ])
        .arg(temp.path())
        .args([
            "/work",
            "--chdir",
            "/work",
            "--",
            "/usr/bin/pdftoppm",
            "-q",
            "-f",
            "1",
            "-l",
            "1",
            "-singlefile",
            "-scale-to",
            &size,
            "-png",
            "/work/input",
            "/work/render",
        ]);
    } else {
        cmd.args(["/usr/bin/glycin-thumbnailer", "--input"])
            .arg(file_uri(&source))
            .arg("--output")
            .arg(&output)
            .args(["--size", &size]);
    }
    if process::run(&mut cmd, control, Duration::from_secs(12), 4096).is_err() {
        check(control)?;
        return Err(Error::Decode);
    }
    let mut bytes = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(output)
        .map_err(|_| Error::Decode)?
        .take(RENDER_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() < 24
        || bytes.len() as u64 > RENDER_LIMIT
        || !bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || &bytes[12..16] != b"IHDR"
    {
        return Err(Error::Decode);
    }
    for dim in bytes[16..24].as_chunks::<4>().0 {
        let n = u32::from_be_bytes(*dim);
        if n == 0 || n > pixels {
            return Err(Error::Decode);
        }
    }
    Ok(bytes)
}
