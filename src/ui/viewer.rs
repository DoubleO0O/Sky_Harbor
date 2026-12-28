//! A preview owns neither the underlying file nor the browser's selection.
//! Only a checked RGBA buffer or plain UTF-8 text reaches a GTK widget.
use super::{Desktop, Id, widgets::*};
use gtk::{gdk, glib, prelude::*};
use sky_harbor::{
    catalog::scan::{Item, Kind},
    fs_ops::Control,
    navigation::Place,
    preview::{self, Error, Preview, Watch, raster::Frame},
};
use std::{cell::RefCell, os::fd::AsRawFd, rc::Rc};

const PIXELS: u32 = 1440;
enum Page {
    Text(String),
    Picture(Frame, bool),
}

// WordChar may measure an entire unbroken word before wrapping. On a
// long enough line the layout coordinates can overflow, hiding its middle.
// Limit that work per paragraph, without inserting bytes into copied text.
const CHAR_WRAP_BYTES: usize = 16 * 1024;

fn long_paragraphs(text: &str) -> Vec<std::ops::Range<i32>> {
    let mut ranges = Vec::new();
    if text.len() < CHAR_WRAP_BYTES {
        return ranges;
    }
    // GtkTextBuffer counts characters, including both halves of CRLF.
    // The preview loader limits the entire input to 256 KiB.
    let mut start = 0;
    for paragraph in text.split(['\n', '\r', '\u{2029}']) {
        let end = start + paragraph.chars().count() as i32;
        if paragraph.len() >= CHAR_WRAP_BYTES {
            ranges.push(start..end);
        }
        start = end + 1;
    }
    ranges
}

fn show_text(view: &gtk::TextView, text: &str) {
    let buffer = view.buffer();
    buffer.set_text(text);
    let ranges = long_paragraphs(text);
    if ranges.is_empty() {
        return;
    }
    let tag = gtk::TextTag::builder()
        .wrap_mode(gtk::WrapMode::Char)
        .build();
    if !buffer.tag_table().add(&tag) {
        view.set_wrap_mode(gtk::WrapMode::Char);
        return;
    }
    for range in ranges {
        let start = buffer.iter_at_offset(range.start);
        let end = buffer.iter_at_offset(range.end);
        buffer.apply_tag(&tag, &start, &end);
    }
}

// Some Wayland clients ask for unqualified text/plain even when a UTF-8
// flavor is available. Offer the same bytes for both instead of relying on
// locale conversion. The string value serves in-process GTK consumers.
fn selected_text(buffer: &gtk::TextBuffer) -> Option<gdk::ContentProvider> {
    let (start, end) = buffer.selection_bounds()?;
    let text = buffer.text(&start, &end, false);
    let bytes = glib::Bytes::from_owned(text.as_bytes().to_vec());
    Some(gdk::ContentProvider::new_union(&[
        gdk::ContentProvider::for_bytes("text/plain;charset=utf-8", &bytes),
        gdk::ContentProvider::for_bytes("text/plain", &bytes),
        gdk::ContentProvider::for_value(&text.as_str().to_value()),
    ]))
}

fn preview_size(length: u64) -> String {
    let size = bytes(length);
    if length < 1024 {
        size
    } else {
        format!("{size}（{length} B）")
    }
}

pub(super) fn texture(frame: Frame) -> gdk::Texture {
    gdk::MemoryTexture::new(
        frame.width as i32,
        frame.height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(frame.rgba),
        frame.width as usize * 4,
    )
    .upcast()
}

pub(super) struct Viewer {
    window: Option<gtk::Window>,
    pub place: Place,
    content: gtk::Box,
    status: gtk::Label,
    work: Control,
    placement: Option<Control>,
    watch: RefCell<Option<glib::SourceId>>,
}
impl Drop for Viewer {
    fn drop(&mut self) {
        self.cancel()
    }
}
impl Viewer {
    pub fn close(&self, panels: &super::panels::Panels) {
        if let Some(win) = self.window.as_ref() {
            win.destroy();
        } else {
            panels.dismiss();
        }
    }
    fn cancel(&self) {
        self.work.cancel();
        if let Some(request) = &self.placement {
            request.cancel();
        }
        if let Some(source) = self.watch.take() {
            source.remove()
        }
    }
    pub fn invalidated(&self) {
        if !self.work.is_cancelled() {
            self.failed(&Error::Changed)
        }
    }
    fn failed(&self, error: &Error) {
        self.cancel();
        clear(&self.content);
        self.status.set_text("已停止预览");
        self.content.append(&message(
            "dialog-warning-symbolic",
            "无法预览",
            &error.to_string(),
        ));
    }
    fn observe(self: &Rc<Self>, fd: Watch) {
        let weak = Rc::downgrade(self);
        let source = glib::source::unix_fd_add_local(
            fd.as_raw_fd(),
            glib::IOCondition::IN | glib::IOCondition::ERR | glib::IOCondition::HUP,
            move |_, _| {
                let _keep_alive = &fd;
                if let Some(v) = weak.upgrade() {
                    v.watch.take();
                    v.invalidated();
                }
                glib::ControlFlow::Break
            },
        );
        self.watch.replace(Some(source));
    }
    fn display(&self, page: Page, monitored: bool) {
        clear(&self.content);
        let detail = match page {
            Page::Picture(frame, pdf) => {
                let image = gtk::Picture::for_paintable(&texture(frame));
                image.set_content_fit(gtk::ContentFit::Contain);
                image.set_hexpand(true);
                image.set_vexpand(true);
                image.set_can_shrink(true);
                image.add_css_class("preview-media");
                self.content.append(&image);
                if pdf {
                    "PDF  ·  第 1 页"
                } else {
                    "图片  ·  静态画面"
                }
            }
            Page::Text(text) => {
                let view = gtk::TextView::builder()
                    .editable(false)
                    .cursor_visible(false)
                    .monospace(true)
                    .wrap_mode(gtk::WrapMode::WordChar)
                    .top_margin(26)
                    .bottom_margin(26)
                    .left_margin(30)
                    .right_margin(30)
                    .pixels_below_lines(3)
                    .build();
                view.connect_copy_clipboard(|view| {
                    view.stop_signal_emission_by_name("copy-clipboard");
                    if let Some(content) = selected_text(&view.buffer())
                        && view.clipboard().set_content(Some(&content)).is_err()
                    {
                        view.error_bell();
                    }
                });
                show_text(&view, &text);
                self.content.append(&scroll(&view));
                "UTF-8  ·  纯文本"
            }
        };
        self.status.set_text(&format!(
            "{}   ·   {}",
            detail,
            if monitored {
                "只读"
            } else {
                "只读快照，无法监听更新"
            }
        ));
    }
}

impl Desktop {
    pub(super) fn preview(&self, id: Id) {
        if let Some(ui) = self.ui(id) {
            ui.binding.cancel_preview();
        }
        if let Some(item) = self.preview_file(id) {
            self.display_preview(id, item, None)
        }
    }
    pub(super) fn preview_file(&self, id: Id) -> Option<Item> {
        let rows = self.require_selection(id);
        if rows.is_empty() {
            return None;
        }
        if rows.len() != 1 || rows[0].item.kind != Kind::File || rows[0].trash.is_some() {
            self.alert(id, "请选择一个普通文件进行预览");
            return None;
        }
        rows.into_iter().next().map(|r| r.item)
    }
    pub(super) fn display_preview(
        &self,
        id: Id,
        item: Item,
        plan: Option<super::mirror::PreparedPreview>,
    ) {
        let Some(ui) = self.ui(id) else { return };
        if ui.panels.active() {
            return;
        }
        let place = self.inventory.borrow().folder(&item.path);
        if !self.inventory.borrow().online(&place) {
            self.alert(id, "原设备不可用，未打开文件");
            return;
        }
        if let Some(previous) = ui.preview.take() {
            previous.close(&ui.panels);
        }
        // A second surface is useful only after the peer has confirmed the
        // capability and GDK has exported this source window.
        let window = plan.as_ref().map(|_| {
            let win = gtk::Window::builder()
                .application(&self.app)
                .title("只读预览 — Sky Harbor")
                .default_width(780)
                .default_height(555)
                .build();
            win.add_css_class("harbor");
            win
        });
        let bar = row(8);
        bar.add_css_class("preview-bar");
        let title = short(&item.name, "preview-title");
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        title.set_tooltip_text(Some(&item.name));
        bar.append(&icon("view-reveal-symbolic", 19));
        if window.is_some() {
            let drag = gtk::WindowHandle::new();
            drag.set_child(Some(&title));
            drag.set_hexpand(true);
            bar.append(&drag);
        } else {
            bar.append(&title);
            bar.append(&label("本地预览", "small"));
        }
        bar.append(&label(&preview_size(item.stamp.length), "small"));
        let root = column(0);
        if let Some(win) = window.as_ref() {
            let viewer = win.downgrade();
            bar.append(&tool(
                "window-close-symbolic",
                "关闭预览  Esc",
                move || {
                    if let Some(w) = viewer.upgrade() {
                        w.close();
                    }
                },
            ));
            win.set_titlebar(Some(&bar));
        } else {
            let weak = Rc::downgrade(&ui);
            bar.append(&tool(
                "window-close-symbolic",
                "关闭预览  Esc",
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.panels.dismiss();
                    }
                },
            ));
            root.append(&bar);
        }
        let content = column(0);
        content.add_css_class("preview-content");
        content.set_vexpand(true);
        content.append(&placeholder("正在读取只读预览…"));
        let footer = row(8);
        footer.add_css_class("statusbar");
        let status = short("读取中", "muted");
        footer.append(&status);
        footer.append(&label("空格或 Esc 关闭", "small"));
        root.append(&content);
        root.append(&footer);
        let view = Rc::new(Viewer {
            window: window.clone(),
            content,
            status,
            place,
            work: Control::default(),
            placement: plan.as_ref().map(super::mirror::PreparedPreview::control),
            watch: RefCell::default(),
        });
        let weak = Rc::downgrade(&ui);
        let owner = Rc::downgrade(&view);
        let release = move || {
            if let (Some(ui), Some(viewer)) = (weak.upgrade(), owner.upgrade())
                && ui
                    .preview
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| Rc::ptr_eq(&viewer, p))
            {
                ui.preview.take();
            }
        };
        ui.preview.replace(Some(view.clone()));
        if let (Some(plan), Some(win)) = (plan, window) {
            win.set_child(Some(&root));
            win.connect_close_request(move |_| {
                release();
                glib::Propagation::Proceed
            });
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let window = win.downgrade();
            keys.connect_key_pressed(move |_, key, _, mods| {
                if matches!(key, gdk::Key::Escape | gdk::Key::space)
                    || (mods.contains(gdk::ModifierType::CONTROL_MASK)
                        && key.to_lower() == gdk::Key::w)
                {
                    if let Some(w) = window.upgrade() {
                        w.close()
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            win.add_controller(keys);
            self.place_preview(id, &win, plan);
            win.set_visible(true);
        } else {
            ui.panels.preview(&root, release);
        }
        let task = view.work.clone();
        let weak = Rc::downgrade(&view);
        let (path, entry) = item.into_entry();
        self.worker(
            move || {
                let (preview, fd) = preview::load_watched(&path, entry, PIXELS, &task)?;
                let page = match preview {
                    Preview::Text(s) => Page::Text(s),
                    Preview::Image(data) => Page::Picture(Frame::decode(&data, PIXELS)?, false),
                    Preview::Pdf(data) => Page::Picture(Frame::decode(&data, PIXELS)?, true),
                };
                entry.verify(&path).map_err(|_| Error::Changed)?;
                Ok::<_, Error>((page, fd))
            },
            move |d, result| {
                let Some(viewer) = weak.upgrade() else { return };
                if viewer.work.is_cancelled() {
                    return;
                }
                if !d.inventory.borrow().online(&viewer.place) {
                    viewer.invalidated();
                    return;
                }
                match result {
                    Err(e) => viewer.failed(&e),
                    Ok((page, fd)) => {
                        if fd.as_ref().is_some_and(Watch::changed) {
                            viewer.invalidated();
                            return;
                        }
                        viewer.display(page, fd.as_ref().is_some_and(Watch::complete));
                        if let Some(fd) = fd {
                            viewer.observe(fd)
                        }
                    }
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_only_long_paragraphs_even_in_a_large_document() {
        let short = "x".repeat(CHAR_WRAP_BYTES - 1);
        assert!(long_paragraphs(&short).is_empty());
        assert!(long_paragraphs(&format!("{short}\r\n{short}")).is_empty());
        let ranges = long_paragraphs(&format!("{short}x"));
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0], 0..CHAR_WRAP_BYTES as i32);
    }

    #[test]
    fn tag_offsets_follow_characters_across_empty_and_multibyte_lines() {
        let first = "船".repeat(6000);
        let second = "🚢".repeat(4096);
        let text = format!("あ🚢\r\n\n港\u{2029}{first}\r\n{second}\n尾");
        assert_eq!(long_paragraphs(&text), [7..6007, 6009..10105]);
    }

    #[test]
    #[ignore = "requires an isolated graphical GTK session"]
    fn selected_text_preserves_utf8_for_both_mime_types() {
        gtk::init().expect("test requires a graphical session");
        let buffer = gtk::TextBuffer::new(None);
        let expected = "港口\t🚢\r\n第二行\u{2029}";
        buffer.set_text(&format!("x{expected}y"));
        assert!(selected_text(&buffer).is_none());
        let end = buffer.iter_at_offset(buffer.char_count() - 1);
        buffer.select_range(&end, &buffer.iter_at_offset(1));
        let provider = selected_text(&buffer).unwrap();
        buffer.set_text("different preview");

        let value = provider.value(String::static_type()).unwrap();
        assert_eq!(value.get::<String>().unwrap(), expected);
        for mime in ["text/plain", "text/plain;charset=utf-8"] {
            let out = gtk::gio::MemoryOutputStream::new_resizable();
            glib::MainContext::default()
                .block_on(provider.write_mime_type_future(mime, &out, glib::Priority::DEFAULT))
                .unwrap();
            out.close(gtk::gio::Cancellable::NONE).unwrap();
            assert_eq!(out.steal_as_bytes().as_ref(), expected.as_bytes());
        }
    }

    #[test]
    fn display_exact_lengths_when_rounded_limits_look_identical() {
        assert_eq!(preview_size(0), "0 B");
        assert_eq!(preview_size(1023), "1023 B");
        assert_eq!(preview_size(1024), "1.0 KiB（1024 B）");
        for limit in [256 * 1024, 32 * 1024 * 1024] {
            assert_eq!(bytes(limit), bytes(limit + 1));
            assert_ne!(preview_size(limit), preview_size(limit + 1));
            assert!(preview_size(limit + 1).contains(&format!("{} B", limit + 1)));
        }
    }
}
