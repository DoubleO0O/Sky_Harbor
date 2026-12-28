use gtk::{Align, Orientation as Axis, gdk_pixbuf, glib, prelude::*};
use std::path::Path;

pub fn row(spacing: i32) -> gtk::Box {
    gtk::Box::new(Axis::Horizontal, spacing)
}
pub fn column(spacing: i32) -> gtk::Box {
    gtk::Box::new(Axis::Vertical, spacing)
}
pub fn clear(box_: &gtk::Box) {
    // GTK may keep the removed descendant as the window's focus until
    // after paint. A queued key would then bypass the window's controllers.
    // Move focus before unparenting, only if this subtree owns it.
    if let Some(root) = box_.root()
        && root.focus().is_some_and(|focus| focus.is_ancestor(box_))
    {
        let moved = box_.is_focusable() && box_.grab_focus();
        if !moved {
            root.set_focus(gtk::Widget::NONE);
        }
    }
    while let Some(c) = box_.first_child() {
        box_.remove(&c)
    }
}
pub fn label(value: &str, class: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(value));
    l.set_xalign(0.0);
    if !class.is_empty() {
        l.add_css_class(class)
    }
    l
}
pub fn short(value: &str, class: &str) -> gtk::Label {
    let l = label(value, class);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    l.set_hexpand(true);
    l
}
pub fn icon(name: &str, size: i32) -> gtk::Image {
    let image = gtk::Image::from_icon_name(name);
    image.set_pixel_size(size);
    image
}
pub fn logo(size: i32) -> gtk::Image {
    const ART: &[u8] = include_bytes!("../../assets/io.github.DoubleO0O.SkyHarbor.svg");
    let stream = gtk::gio::MemoryInputStream::from_bytes(&glib::Bytes::from_static(ART));
    if let Ok(img) = gdk_pixbuf::Pixbuf::from_stream_at_scale(
        &stream,
        size * 2,
        size * 2,
        true,
        gtk::gio::Cancellable::NONE,
    ) {
        let image = gtk::Image::from_paintable(Some(&gtk::gdk::Texture::for_pixbuf(&img)));
        image.set_pixel_size(size);
        image
    } else {
        icon("system-file-manager-symbolic", size)
    }
}
pub fn flat(tip: &str, action: impl Fn() + 'static) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("flat");
    btn.set_tooltip_text(Some(tip));
    btn.set_valign(Align::Center);
    btn.connect_clicked(move |_| action());
    btn
}
pub fn tool(name: &str, tip: &str, action: impl Fn() + 'static) -> gtk::Button {
    let btn = flat(tip, action);
    btn.set_icon_name(name);
    btn.add_css_class("tool");
    btn
}
pub fn labeled(name: &str, text: &str, action: impl Fn() + 'static) -> gtk::Button {
    let btn = flat(text, action);
    let content = row(7);
    content.append(&icon(name, 16));
    content.append(&short(text, ""));
    btn.set_child(Some(&content));
    btn
}
pub fn message(icon_name: &str, title: &str, detail: &str) -> gtk::Box {
    let box_ = column(10);
    box_.set_vexpand(true);
    box_.set_hexpand(true);
    box_.set_valign(Align::Center);
    box_.set_halign(Align::Center);
    box_.add_css_class("empty");
    let image = icon(icon_name, 42);
    image.add_css_class("muted");
    box_.append(&image);
    let l = label(title, "subhead");
    l.set_halign(Align::Center);
    box_.append(&l);
    let l = label(detail, "muted");
    l.set_wrap(true);
    l.set_max_width_chars(42);
    l.set_justify(gtk::Justification::Center);
    l.set_halign(Align::Center);
    box_.append(&l);
    box_
}
pub fn scroll(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .child(child)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .hexpand(true)
        .vexpand(true)
        .build()
}
pub fn bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB"] {
        v /= 1024.0;
        if v < 1024.0 {
            return format!("{v:.1} {unit}");
        }
    }
    format!("{v:.1} PiB")
}
pub fn printable(p: &Path) -> String {
    sky_harbor::catalog::scan::display_name(p.as_os_str())
}
pub fn icon_for(p: &Path, dir: bool) -> &'static str {
    if dir {
        return "folder-symbolic";
    }
    match p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" | "jpg" | "jpeg" | "tiff" | "tif" | "webp" | "gif" | "svg" | "bmp" => {
            "image-x-generic-symbolic"
        }
        "pdf" => "x-office-document-symbolic",
        "zip" | "gz" | "xz" | "zst" | "7z" | "tar" | "rar" => "package-x-generic-symbolic",
        "mp3" | "wav" | "ogg" | "flac" | "aac" => "audio-x-generic-symbolic",
        "mp4" | "mkv" | "avi" | "webm" => "video-x-generic-symbolic",
        "rs" | "js" | "ts" | "py" | "sh" | "c" | "h" | "cpp" | "html" | "json" | "toml" => {
            "text-x-generic-symbolic"
        }
        _ => "text-x-generic-symbolic",
    }
}
pub fn placeholder(title: &str) -> gtk::Box {
    let box_ = row(12);
    box_.set_vexpand(true);
    box_.set_halign(Align::Center);
    box_.set_valign(Align::Center);
    let spinner = gtk::Spinner::new();
    spinner.start();
    box_.append(&spinner);
    box_.append(&label(title, "muted"));
    box_
}

pub(super) use super::panels::ask;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a dedicated graphical GTK session"]
    fn clearing_a_focused_subtree_keeps_key_events_in_the_window() {
        gtk::init().expect("test requires a graphical session");
        let window = gtk::Window::new();
        let content = column(0);
        let editor = gtk::Entry::new();
        let body = column(0);
        body.set_focusable(true);
        content.append(&editor);
        content.append(&body);
        window.set_child(Some(&content));
        window.set_visible(true);
        let focus = || gtk::prelude::GtkWindowExt::focus(&window);

        // The next key can already be queued. Do not run the main loop
        // between removing the focused row and testing keyboard routing.
        let list = column(0);
        let row = gtk::Button::new();
        list.append(&row);
        body.append(&list);
        assert!(row.grab_focus());
        assert_eq!(focus().as_ref(), Some(row.upcast_ref()));
        clear(&body);
        assert_eq!(focus().as_ref(), Some(body.upcast_ref()));
        assert!(body.first_child().is_none());

        // A background reload must leave editing in the other subtree alone.
        body.append(&list);
        assert!(editor.grab_focus());
        let editing = focus().unwrap();
        assert!(editing == editor || editing.is_ancestor(&editor));
        clear(&body);
        assert_eq!(focus(), Some(editing));

        // Tab strips and the sidebar are not focusable containers.
        let tabs = super::row(0);
        tabs.append(&list);
        content.append(&tabs);
        assert!(row.grab_focus());
        clear(&tabs);
        assert!(focus().is_none());
        window.destroy();
    }
}
