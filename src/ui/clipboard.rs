//! Copy-only DnD and URI-based clipboard interop. External applications
//! cannot instruct Harbor to delete arbitrary source files silently.
mod provider;
use super::{Desktop, Id, argument, commands::Folder, listing::FileRow, widgets::*};
use gtk::{
    gdk::{self, ContentProvider},
    glib,
    prelude::*,
};
use sky_harbor::{
    catalog::scan::{Item, Kind},
    fs_ops::{Control, EntryId, Operation},
    navigation::Target,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    ffi::OsStr,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const COPIED: &str = "x-special/gnome-copied-files";
const URIS: &str = "text/uri-list";
const MAX_ITEMS: usize = 20_000;
const MAX_BYTES: usize = 4 * 1024 * 1024;

// GtkDragSource measures distance relative to its widget. A sorted insertion
// can move that widget past the drag threshold under a stationary pointer.
// Require motion on the original surface *and* the original model object.
struct DragOrigin {
    event: gdk::Event,
    item: glib::Object,
}

fn crossed_threshold((x, y): (f64, f64), (u, v): (f64, f64), threshold: i32) -> bool {
    let (dx, dy) = ((u - x).abs(), (v - y).abs());
    threshold >= 0 && dx.is_finite() && dy.is_finite() && dx.max(dy) > f64::from(threshold)
}

impl DragOrigin {
    fn moved(&self, source: &gtk::DragSource) -> Option<()> {
        use gdk::EventType::{ButtonPress, MotionNotify, TouchBegin, TouchUpdate};
        let current = source.current_event()?;
        if !matches!(
            (self.event.event_type(), current.event_type()),
            (ButtonPress, MotionNotify) | (TouchBegin, TouchUpdate)
        ) || self.event.surface()? != current.surface()?
            || self.event.device()? != current.device()?
        {
            return None;
        }
        crossed_threshold(
            self.event.position()?,
            current.position()?,
            source.widget()?.settings().gtk_dnd_drag_threshold(),
        )
        .then_some(())
    }
}

// Internal drags carry the same source stamps as a clipboard copy, including
// when the target is a folder row. Only an external offer starts with URIs.
enum Incoming {
    Local(Vec<FileRow>),
    Paths(Vec<PathBuf>),
}

pub(super) struct Offer {
    pub(super) content: ContentProvider,
    rows: Arc<[FileRow]>,
    operation: Operation,
}

impl Offer {
    fn new(
        rows: Arc<[FileRow]>,
        operation: Operation,
        rejected: impl FnOnce() + 'static,
    ) -> Option<Self> {
        if rows.is_empty() || rows.len() > MAX_ITEMS || rows.iter().any(|r| r.trash.is_some()) {
            return None;
        }
        let content = provider::new(rows.clone(), operation, rejected)?;
        Some(Self {
            content,
            rows,
            operation,
        })
    }
}

/// A later user request or change of clipboard owner supersedes any pending
/// work, even when it comes from a different Harbor window.
#[derive(Default)]
pub(super) struct Requests {
    generation: Cell<u64>,
    checking: RefCell<Option<Control>>,
}

impl Requests {
    pub(super) fn invalidate(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(task) = self.checking.take() {
            task.cancel();
        }
    }

    fn start(&self) -> Control {
        self.invalidate();
        let task = Control::default();
        self.checking.replace(Some(task.clone()));
        task
    }
}

fn parse(mime: &str, bytes: &[u8]) -> Option<(Operation, Vec<PathBuf>)> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let mut lines = std::str::from_utf8(bytes)
        .ok()?
        .trim_end_matches('\0')
        .lines();
    let operation = match mime {
        COPIED => match lines.next()? {
            "copy" => Operation::Copy,
            "cut" => Operation::Move,
            _ => return None,
        },
        URIS => Operation::Copy,
        _ => return None,
    };
    let mut paths = vec![];
    let mut unique = BTreeSet::new();
    for uri in lines.filter(|s| !s.is_empty() && !s.starts_with('#')) {
        if !uri.starts_with("file://")
            || uri.len() > 16384
            || uri.contains('\0')
            || paths.len() >= MAX_ITEMS
        {
            return None;
        }
        let path = argument(OsStr::new(uri), None)?;
        if !path.is_absolute() || path.file_name().is_none() {
            return None;
        }
        if unique.insert(path.clone()) {
            paths.push(path)
        }
    }
    (!paths.is_empty()).then_some((operation, paths))
}
pub(super) async fn read_bytes(
    clipboard: &gdk::Clipboard,
    types: &[&str],
    limit: usize,
) -> Option<(glib::GString, Vec<u8>)> {
    let (stream, mime) = clipboard
        .read_future(types, glib::Priority::DEFAULT)
        .await
        .ok()?;
    let mut data = vec![];
    loop {
        let bytes = stream
            .read_bytes_future(32768, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if bytes.is_empty() {
            break;
        }
        if data.len() + bytes.len() > limit {
            return None;
        }
        data.extend_from_slice(bytes.as_ref());
    }
    Some((mime, data))
}

async fn read(clipboard: &gdk::Clipboard) -> Option<(Operation, Vec<PathBuf>)> {
    let (mime, data) = read_bytes(clipboard, &[COPIED, URIS], MAX_BYTES).await?;
    parse(&mime, &data)
}

impl Desktop {
    pub(super) fn copy(&self, id: Id, cut: bool) {
        let Some(target) = self.target(id) else {
            return;
        };
        let Some(pane) = self.pane_ui(id, target.pane) else {
            return;
        };
        let Some(model) = pane.selection.borrow().clone() else {
            return;
        };
        let count = model.selection().size();
        if count == 0 {
            self.alert(id, "请先选择文件或文件夹");
            return;
        }
        if count > MAX_ITEMS as u64 {
            self.alert(id, "选中项过多，请分批复制");
            return;
        }
        let rows: Arc<[FileRow]> = super::listing::selected(&model).into();
        if rows.len() as u64 != count || rows.iter().any(|r| r.trash.is_some()) {
            self.alert(id, "无法复制此选择，请先恢复回收站内容或重新选择");
            return;
        }
        let generation = pane.serial.get();
        let revision = pane.selection_revision.get();
        let panel = Rc::downgrade(&pane);
        let selection = model.downgrade();
        let task = self.clipboard_requests.start();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let valid = provider::verify(rows.clone(), task.clone()).await;
            let Some(d) = weak.upgrade() else { return };
            if task.is_cancelled() {
                return;
            }
            d.clipboard_requests.checking.take();
            let Some(w) = d.ui(id) else { return };
            let same_list = panel.upgrade().is_some_and(|p| {
                p.serial.get() == generation
                    && p.selection_revision.get() == revision
                    && d.pane_ui(id, target.pane)
                        .is_some_and(|live| Rc::ptr_eq(&live, &p))
                    && selection
                        .upgrade()
                        .is_some_and(|m| p.selection.borrow().as_ref() == Some(&m))
            });
            if !valid || !same_list || d.target(id) != Some(target) {
                d.alert(
                    id,
                    "选中项已变化或无法核对，剪贴板保持原样。请刷新后重新选择",
                );
                return;
            }
            let op = if cut {
                Operation::Move
            } else {
                Operation::Copy
            };
            let rejected = d.action(move |d| {
                d.alert(
                    id,
                    "剪贴板中的文件已变化或无法核对，未交出路径。请重新选择并复制",
                )
            });
            let Some(offer) = Offer::new(rows, op, rejected) else {
                d.alert(id, "文件列表过长，请分批复制");
                return;
            };
            if w.win.clipboard().set_content(Some(&offer.content)).is_err() {
                d.alert(id, "未能写入系统剪贴板");
                return;
            }
            d.clipboard.replace(Some(offer));
            let action = if cut { "移动" } else { "复制" };
            d.clipboard_hint(
                id,
                &format!("剪贴板中有 {count} 项，按 Ctrl+V {action}到目标文件夹"),
            )
        });
    }
    pub(super) fn paste(&self, id: Id, copy_labels: bool) {
        let (Some(ui), Some(dest)) = (self.ui(id), self.folder(id)) else {
            return;
        };
        if self.clipboard_requests.checking.borrow().is_some() {
            self.alert(id, "正在核对所选文件，请稍后再粘贴");
            return;
        }
        self.clipboard_requests.invalidate();
        let request = self.clipboard_requests.generation.get();
        self.dismiss_clipboard_hints();
        let clipboard = ui.win.clipboard();
        let local = self
            .clipboard
            .borrow()
            .as_ref()
            .filter(|offer| {
                clipboard.is_local() && clipboard.content().as_ref() == Some(&offer.content)
            })
            .map(|o| (o.operation, o.rows.to_vec(), o.content.clone()));
        if let Some((operation, rows, provider)) = local {
            // A rejected paste leaves the original cut available. Dispatch
            // can re-enter GTK, so also re-check ownership before clearing.
            if self.send_files(rows, dest, operation, copy_labels)
                && operation == Operation::Move
                && self.clipboard_requests.generation.get() == request
                && clipboard.is_local()
                && clipboard.content().as_ref() == Some(&provider)
                && self
                    .clipboard
                    .borrow()
                    .as_ref()
                    .is_some_and(|o| o.content == provider)
                && clipboard.set_content(None::<&ContentProvider>).is_ok()
            {
                self.clipboard
                    .borrow_mut()
                    .take_if(|o| o.content == provider);
            }
            return;
        }
        self.clipboard.take();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let result = glib::future_with_timeout(Duration::from_secs(4), read(&clipboard)).await;
            let Some(d) = weak.upgrade() else { return };
            if d.clipboard_requests.generation.get() != request || d.ui(id).is_none() {
                return;
            }
            match result {
                Ok(Some((op, paths))) => {
                    d.receive(dest, Incoming::Paths(paths), op, copy_labels, None)
                }
                _ => d.alert(id, "剪贴板中没有可用的本地文件，或读取已超时"),
            }
        });
    }
    fn receive(
        &self,
        mut dest: Folder,
        incoming: Incoming,
        op: Operation,
        copy_labels: bool,
        child: Option<(PathBuf, EntryId)>,
    ) {
        let id = dest.target.window;
        let count = match &incoming {
            Incoming::Local(rows) => rows.len(),
            Incoming::Paths(paths) => paths.len(),
        };
        if count == 0 || count > MAX_ITEMS {
            self.alert(id, "文件选择过大或为空");
            return;
        }
        let catalog = self.catalog.borrow().clone();
        let trash = self.trash.root().to_path_buf();
        self.worker(
            move || {
                dest.id.verify(&dest.path).map_err(|e| e.to_string())?;
                if let Some((path, expected)) = child {
                    dest.id = expected
                        .directory(&path)
                        .map_err(|_| "拖放目标已变化或无法核对，未开始复制".to_owned())?;
                    dest.path = path;
                }
                let paths = match incoming {
                    Incoming::Local(rows) => return Ok((dest, rows)),
                    Incoming::Paths(paths) => paths,
                };
                let lookup = catalog.lookup();
                let mut rows = vec![];
                for p in paths {
                    let Some(leaf) = p.file_name() else {
                        return Err("只接受本地文件和文件夹".to_owned());
                    };
                    let parent = p
                        .parent()
                        .and_then(|p| p.canonicalize().ok())
                        .ok_or_else(|| "来源目录不可用".to_owned())?;
                    let path = parent.join(leaf);
                    if path.starts_with(&trash) {
                        return Err("请先恢复回收站中的项目".into());
                    }
                    let item = Item::read(path, &lookup)
                        .map_err(|_| "有来源项目无法读取，未开始传输".to_owned())?;
                    rows.push(FileRow::new(item, None));
                }
                Ok((dest, rows))
            },
            move |d, result| {
                let (dest, rows) = match result {
                    Ok(v) => v,
                    Err(text) => {
                        d.alert(id, &text);
                        return;
                    }
                };
                if op == Operation::Move {
                    let Some(ui) = d.ui(id) else { return };
                    let body = column(8);
                    body.add_css_class("form");
                    body.append(&label(
                        &format!("移动来自其他应用的 {} 项？", rows.len()),
                        "subhead",
                    ));
                    let dest_text = label(&format!("目标  {}", printable(&dest.path)), "small");
                    dest_text.set_max_width_chars(48);
                    dest_text.set_wrap(true);
                    dest_text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                    body.append(&dest_text);
                    let names = rows
                        .iter()
                        .map(|r| printable(&r.item.path))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let l = label(&names, "");
                    l.set_max_width_chars(48);
                    l.set_wrap(true);
                    l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                    let list = scroll(&l);
                    list.set_min_content_height(92);
                    list.set_max_content_height(240);
                    body.append(&list);
                    let weak = d.weak.clone();
                    ask(
                        &ui,
                        "确认移动",
                        &body,
                        &["取消", "仅复制", "移动"],
                        1,
                        move |decision| {
                            if let Some(app) = weak.upgrade()
                                && let Some(choice @ 1..=2) = decision
                            {
                                app.send_files(
                                    rows,
                                    dest,
                                    if choice == 2 {
                                        Operation::Move
                                    } else {
                                        Operation::Copy
                                    },
                                    copy_labels,
                                );
                            }
                        },
                    );
                } else {
                    d.send_files(rows, dest, op, copy_labels);
                }
            },
        )
    }
    pub(super) fn drag_item(&self, anchor: &gtk::Box, item: &gtk::ListItem, t: Target) {
        let source = gtk::DragSource::new();
        source.set_actions(gdk::DragAction::COPY);
        let origin = Rc::new(RefCell::new(None));
        let start = origin.clone();
        let row = item.downgrade();
        source.connect_begin(move |gesture, _| {
            let event = gesture.current_event();
            let object = row.upgrade().and_then(|row| row.item());
            start.replace(
                event
                    .zip(object)
                    .map(|(event, item)| DragOrigin { event, item }),
            );
        });
        let end = origin.clone();
        source.connect_end(move |_, _| {
            end.take();
        });
        let cancel = origin.clone();
        source.connect_cancel(move |_, _| {
            cancel.take();
        });
        let weak = self.weak.clone();
        let row = item.downgrade();
        source.connect_prepare(move |source, _, _| {
            let app = weak.upgrade()?;
            let li = row.upgrade()?;
            let p = app.pane_ui(t.window, t.pane)?;
            let sel = p.selection.borrow().clone()?;
            {
                let start = origin.borrow();
                let press = start.as_ref()?;
                press.moved(source)?;
                if li.item()? != press.item || sel.item(li.position())? != press.item {
                    return None;
                }
            }
            if !sel.is_selected(li.position()) {
                sel.select_item(li.position(), true);
            }
            let rejected = app.action(move |d| {
                d.alert(
                    t.window,
                    "拖动的文件已变化或无法核对，未交出路径。请刷新后重新拖放",
                )
            });
            let offer = Offer::new(
                super::listing::selected(&sel).into(),
                Operation::Copy,
                rejected,
            )?;
            // Claim only a real file drag. Otherwise the view's rubberband can
            // intercept the drop over a folder and route it to the parent.
            if !source.set_state(gtk::EventSequenceState::Claimed) {
                return None;
            }
            let content = offer.content.clone();
            app.dismiss_clipboard_hints();
            app.drag.replace(Some(offer));
            Some(content)
        });
        let weak = self.weak.clone();
        source.connect_drag_end(move |_, _, _| {
            if let Some(d) = weak.upgrade() {
                d.drag.take();
            }
        });
        anchor.add_controller(source);
        self.drop_area(anchor, t.window, t.pane, Some(item.downgrade()));
    }
    pub(super) fn drop_area(
        &self,
        anchor: &gtk::Box,
        id: Id,
        n: usize,
        row: Option<glib::WeakRef<gtk::ListItem>>,
    ) -> gtk::DropTarget {
        let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = self.weak.clone();
        target.connect_drop(move |target, value, _, _| {
            let (Some(app), Ok(files)) = (weak.upgrade(), value.get::<gdk::FileList>()) else {
                return false;
            };
            let Some(dest) = app.folder_at(id, n) else {
                return false;
            };
            app.dismiss_clipboard_hints();
            let folder = if let Some(row) = &row {
                let Some(obj) = row
                    .upgrade()
                    .and_then(|i| i.item())
                    .and_downcast::<glib::BoxedAnyObject>()
                else {
                    app.alert(id, "拖放目标已变化");
                    return false;
                };
                let r = obj.borrow::<Rc<FileRow>>();
                (r.item.kind == Kind::Directory).then(|| (r.item.path.clone(), r.item.id()))
            } else {
                None
            };
            let incoming = if let Some(drag) = target.current_drop().and_then(|d| d.drag()) {
                let Some(rows) = app
                    .drag
                    .borrow()
                    .as_ref()
                    .filter(|o| o.content == drag.content())
                    .map(|o| o.rows.to_vec())
                else {
                    app.alert(id, "拖放来源已变化");
                    return false;
                };
                Incoming::Local(rows)
            } else {
                let Some(paths) = files
                    .files()
                    .into_iter()
                    .map(|f| f.path())
                    .collect::<Option<Vec<_>>>()
                else {
                    app.alert(id, "仅接受本地文件");
                    return false;
                };
                if paths.is_empty() || paths.len() > MAX_ITEMS {
                    return false;
                }
                Incoming::Paths(paths)
            };
            app.receive(dest, incoming, Operation::Copy, false, folder);
            true
        });
        anchor.add_controller(target.clone());
        target
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn both_a_later_copy_and_an_owner_change_supersede_pending_work() {
        let requests = Requests::default();
        let copy = requests.start();
        let first = requests.generation.get();
        let cut = requests.start();
        assert_ne!(requests.generation.get(), first);
        assert!(copy.is_cancelled());
        assert!(!cut.is_cancelled());
        requests.invalidate();
        assert!(cut.is_cancelled());
        assert!(requests.checking.borrow().is_none());
    }
    #[test]
    fn a_moving_row_or_small_pointer_jitter_cannot_start_a_file_drag() {
        let origin = (316.25, 210.5);
        for point in [origin, (317.25, 210.5), (324.25, 202.5)] {
            assert!(!crossed_threshold(origin, point, 8));
        }
        assert!(crossed_threshold(origin, (324.5, 210.5), 8));
        assert!(crossed_threshold(origin, (316.25, 201.5), 8));
        assert!(!crossed_threshold(origin, (f64::NAN, 100.0), 8));
        assert!(!crossed_threshold(origin, (500.0, f64::INFINITY), 8));
    }

    #[test]
    fn clipboard_rejects_network_urls_root_and_ambiguous_commands() {
        for input in [
            "https://example.org/abc",
            "file://other/test",
            "file:///",
            "relative/path",
            "file:///a%00b",
        ] {
            assert!(parse(URIS, input.as_bytes()).is_none())
        }
        assert!(parse(COPIED, b"delete\nfile:///tmp/a").is_none());
        assert!(parse(URIS, &vec![b'x'; MAX_BYTES + 1]).is_none());
    }
    #[test]
    fn clipboard_round_trips_local_uris_and_discards_duplicates() {
        let (op, paths) = parse(
            COPIED,
            b"cut\nfile:///tmp/a%20b%FF%0A\nfile:///tmp/a%20b%FF%0A\0",
        )
        .unwrap();
        assert_eq!(op, Operation::Move);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].as_os_str().as_bytes(), b"/tmp/a b\xff\n");
        assert_eq!(
            parse(URIS, b"# test\r\nfile:///x\r\n").unwrap(),
            (Operation::Copy, vec![PathBuf::from("/x")])
        );
    }
}
