//! Coordinate the entry's activation with an asynchronous Wayland paste.
use super::{Desktop, Id};
use crate::ui::clipboard::read_bytes;
use gtk::{glib, prelude::*};
use std::{cell::RefCell, rc::Rc, time::Duration};

const PLAIN: &[&str] = &["text/plain;charset=utf-8", "text/plain"];
const MAX: usize = 16 * 1024;

struct Pending {
    job: glib::JoinHandle<()>,
    submit: bool,
}

#[derive(Default)]
struct Paste(RefCell<Option<Pending>>);

impl Paste {
    fn cancel(&self) {
        if let Some(request) = self.0.take() {
            request.job.abort();
        }
    }
}

fn address_text(data: &[u8]) -> Option<&str> {
    let data = data.strip_suffix(&[0]).unwrap_or(data);
    if data.is_empty() || data.len() > MAX {
        return None;
    }
    // Don't silently truncate a multiline filename to another real path.
    sky_harbor::path_text::editable(std::ffi::OsStr::new(std::str::from_utf8(data).ok()?))
}

pub(super) fn bind(d: &Desktop, entry: &gtk::Entry, id: Id, pane: usize) {
    let state = Rc::new(Paste::default());
    let request = state.clone();
    let desktop = d.weak.clone();
    entry.connect_activate(move |entry| {
        if let Some(pending) = request.0.borrow_mut().as_mut() {
            pending.submit = true;
            return;
        }
        if let Some(app) = desktop.upgrade() {
            app.focus_pane(id, pane);
            app.go_to(id, &entry.text());
        }
    });

    let Some(input) = entry.delegate().and_downcast::<gtk::Text>() else {
        return;
    };
    let request = state.clone();
    input.connect_changed(move |_| request.cancel());
    let request = state.clone();
    input.connect_cursor_position_notify(move |_| request.cancel());
    let request = state.clone();
    input.connect_selection_bound_notify(move |_| request.cancel());
    let request = state.clone();
    input.connect_has_focus_notify(move |text| {
        if !text.has_focus() {
            request.cancel();
        }
    });

    let desktop = d.weak.clone();
    let entry = entry.downgrade();
    input.connect_paste_clipboard(move |text| {
        text.stop_signal_emission_by_name("paste-clipboard");
        state.cancel();
        if !text.has_focus() || !text.is_editable() {
            return;
        }
        let request = Rc::downgrade(&state);
        let desktop = desktop.clone();
        let entry = entry.clone();
        let clipboard = text.clipboard();
        let input = text.downgrade();
        let job = glib::spawn_future_local(async move {
            let data = glib::future_with_timeout(
                Duration::from_secs(4),
                read_bytes(&clipboard, PLAIN, MAX + 1),
            )
            .await;
            // All requests and cancellations run on the same main context.
            // Complete this one before emitting any editable change signal.
            let Some(pending) = request.upgrade().and_then(|s| s.0.take()) else {
                return;
            };
            let (Some(app), Some(entry), Some(input)) =
                (desktop.upgrade(), entry.upgrade(), input.upgrade())
            else {
                return;
            };
            if !input.has_focus() || !input.is_editable() {
                return;
            }
            let selected = input
                .selection_bounds()
                .map_or(0, |(from, to)| input.chars(from, to).len());
            let Some(value) = data.ok().flatten() else {
                app.alert(id, "无法读取地址或粘贴超时，请重试");
                return;
            };
            let Some(path) =
                address_text(&value.1).filter(|s| input.text().len() - selected + s.len() <= MAX)
            else {
                app.alert(id, "请输入单行本地路径或 file 地址，最长 16 KiB");
                return;
            };
            input.delete_selection();
            let mut at = input.position();
            input.insert_text(path, &mut at);
            input.set_position(at);
            if pending.submit {
                entry.emit_activate();
            }
        });
        state.0.replace(Some(Pending { job, submit: false }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_text_without_ambiguously_trimming_a_path() {
        for path in ["  filename  ", "file:///tmp/%FF%0A", "中文/文件", "~/"] {
            assert_eq!(address_text(path.as_bytes()), Some(path));
        }
        assert_eq!(address_text(b"a\0"), Some("a"));
        assert!(address_text(&vec![b'x'; MAX]).is_some());
        assert!(address_text(&vec![b'x'; MAX + 1]).is_none());
        for invalid in [
            b"".as_slice(),
            b"\xff",
            b"a\0b",
            b"name\n",
            b"a\r\nb",
            b"a\0\0",
        ] {
            assert_eq!(address_text(invalid), None);
        }
    }
}
