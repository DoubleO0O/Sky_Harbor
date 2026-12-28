//! A clipboard owner or drag source may be asked for data much later.
//! Advertise MIME types, never an eager FileList that GDK could serialize
//! without checking the original entries.
use super::{COPIED, FileRow, MAX_BYTES, URIS};
use gtk::{gdk, gdk::subclass::prelude::*, gio, glib, prelude::*};
use sky_harbor::fs_ops::{Control, Operation};
use std::{
    cell::{OnceCell, RefCell},
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(8);
static CHECKS: AtomicUsize = AtomicUsize::new(0);

struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        CHECKS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn current(rows: &[FileRow], stop: &Control, start: Instant) -> bool {
    !rows.is_empty()
        && rows.iter().all(|r| {
            !stop.is_cancelled()
                && start.elapsed() < DEADLINE
                && r.trash.is_none()
                && r.item.id().verify(&r.item.path).is_ok()
        })
        && !stop.is_cancelled()
        && start.elapsed() < DEADLINE
}

pub(super) async fn verify(rows: Arc<[FileRow]>, stop: Control) -> bool {
    // Bound work even if an unresponsive mount holds a system call past the
    // timeout. Release a slot only when its worker actually exits.
    let previous = CHECKS.fetch_add(1, Ordering::Relaxed);
    let slot = Slot;
    if previous >= 4 {
        return false;
    }
    let start = Instant::now();
    let check = gio::spawn_blocking(move || {
        let _slot = slot;
        current(&rows, &stop, start)
    });
    matches!(
        glib::future_with_timeout(DEADLINE, check).await,
        Ok(Ok(true))
    )
}

struct Payload {
    rows: Arc<[FileRow]>,
    formats: gdk::ContentFormats,
    files: glib::Value,
    encoded: gdk::ContentProvider,
    rejected: RefCell<Option<Box<dyn FnOnce()>>>,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Provider {
        pub(super) payload: OnceCell<Rc<Payload>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Provider {
        const NAME: &'static str = "SkyHarborFileProvider";
        type Type = super::Provider;
        type ParentType = gdk::ContentProvider;
    }
    impl ObjectImpl for Provider {}

    impl ContentProviderImpl for Provider {
        fn formats(&self) -> gdk::ContentFormats {
            self.payload
                .get()
                .map_or_else(|| gdk::ContentFormats::new(&[]), |p| p.formats.clone())
        }

        fn storable_formats(&self) -> gdk::ContentFormats {
            self.formats()
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let data = self.payload.get().cloned();
            let mime = mime_type.to_owned();
            let out = stream.clone();
            Box::pin(async move {
                let data = data
                    .filter(|p| p.formats.contain_mime_type(&mime))
                    .ok_or_else(|| {
                        glib::Error::new(gio::IOErrorEnum::NotSupported, "不支持此文件格式")
                    })?;
                if !verify(data.rows.clone(), Control::default()).await {
                    // Receivers may try several MIME types for a single drop.
                    let notify = data.rejected.take();
                    if let Some(notify) = notify {
                        notify();
                    }
                    return Err(glib::Error::new(
                        gio::IOErrorEnum::Cancelled,
                        "文件选择已变化或无法核对",
                    ));
                }
                if matches!(mime.as_str(), COPIED | URIS) {
                    data.encoded
                        .write_mime_type_future(&mime, &out, priority)
                        .await
                } else {
                    gdk::content_serialize_future(&out, &mime, &data.files, priority).await
                }
            })
        }
    }
}

glib::wrapper! {
    pub struct Provider(ObjectSubclass<imp::Provider>) @extends gdk::ContentProvider;
}

pub(super) fn new(
    rows: Arc<[FileRow]>,
    op: Operation,
    rejected: impl FnOnce() + 'static,
) -> Option<gdk::ContentProvider> {
    let mut files = Vec::with_capacity(rows.len());
    let mut list = String::new();
    let mut action = String::from(if op == Operation::Copy { "copy" } else { "cut" });
    for row in &*rows {
        let file = gio::File::for_path(&row.item.path);
        let uri = file.uri();
        action.push('\n');
        action.push_str(&uri);
        list.push_str(&uri);
        list.push_str("\r\n");
        if uri.len() > 16384 || list.len() > MAX_BYTES || action.len() > MAX_BYTES {
            return None;
        }
        files.push(file);
    }
    let encoded = gdk::ContentProvider::new_union(&[
        gdk::ContentProvider::for_bytes(COPIED, &glib::Bytes::from_owned(action.into_bytes())),
        gdk::ContentProvider::for_bytes(URIS, &glib::Bytes::from_owned(list.into_bytes())),
    ]);
    let formats = gdk::ContentFormats::for_type(gdk::FileList::static_type())
        .union_serialize_mime_types()
        .mime_types();
    let mut mime_types = vec![COPIED, URIS];
    mime_types.extend(
        formats
            .iter()
            .map(|s| s.as_str())
            .filter(|s| *s != URIS && *s != COPIED),
    );
    let data = Payload {
        rows,
        formats: gdk::ContentFormats::new(&mime_types),
        files: gdk::FileList::from_array(&files).to_value(),
        encoded,
        rejected: RefCell::new(Some(Box::new(rejected))),
    };
    let provider: Provider = glib::Object::new();
    provider.imp().payload.set(Rc::new(data)).ok()?;
    Some(provider.upcast())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sky_harbor::catalog::{Catalog, scan::Item};
    use std::fs;

    #[test]
    fn outgoing_batches_require_all_original_entries_and_a_live_request() {
        let dir = tempfile::tempdir().unwrap();
        let stable = dir.path().join("stable");
        let folder = dir.path().join("parent");
        let other = dir.path().join("other");
        let path = folder.join("item");
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(&stable, b"first").unwrap();
        fs::write(&path, b"second").unwrap();
        fs::hard_link(&path, other.join("item")).unwrap();
        let catalog = Catalog::default();
        let rows = [stable, path.clone()]
            .map(|p| FileRow::new(Item::read(p, &catalog.lookup()).unwrap(), None));
        let check = Control::default();
        assert!(current(&rows, &check, Instant::now()));
        assert!(!current(&rows, &check, Instant::now() - DEADLINE));
        assert!(!current(&[], &check, Instant::now()));
        let cancelled = Control::default();
        cancelled.cancel();
        assert!(!current(&rows, &cancelled, Instant::now()));
        fs::rename(&folder, dir.path().join("kept")).unwrap();
        fs::rename(&other, &folder).unwrap();
        assert_eq!(
            rows[1].item.stamp,
            sky_harbor::fs_ops::Stamp::read(&path).unwrap()
        );
        assert!(current(&rows[..1], &check, Instant::now()));
        assert!(!current(&rows, &check, Instant::now()));
    }
}
