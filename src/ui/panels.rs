//! Local dialogs belong to the file surface. A Wayland compositor can tile
//! even transient toplevels into a slot outside the current layout.
use super::{WindowUi, widgets::*};
use gtk::{gdk, glib, prelude::*};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

/// Don't replace a question while the user is typing. An asynchronously
/// arriving conflict waits behind it, along with its decision channel.
pub(super) struct Panels {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    overlay: gtk::Overlay,
    header: gtk::Widget,
    pending: RefCell<VecDeque<Panel>>,
    return_to: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
    base_title: RefCell<String>,
}

struct Panel {
    title: String,
    surface: gtk::Box,
    body: gtk::Widget,
    default: Option<gtk::Button>,
    done: Box<dyn FnOnce(Option<usize>)>,
}

impl Panels {
    pub fn new(
        window: &gtk::ApplicationWindow,
        header: &impl IsA<gtk::Widget>,
        child: &impl IsA<gtk::Widget>,
    ) -> Self {
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(child));
        window.set_child(Some(&overlay));
        Self {
            window: window.downgrade(),
            overlay,
            header: header.as_ref().clone(),
            pending: RefCell::default(),
            return_to: RefCell::default(),
            base_title: RefCell::default(),
        }
    }

    pub fn title(&self, title: &str) {
        self.base_title.replace(title.to_owned());
        if !self.active()
            && let Some(window) = self.window.upgrade()
        {
            window.set_title(Some(title));
        }
    }

    pub fn active(&self) -> bool {
        !self.pending.borrow().is_empty()
    }

    fn enable_browser(&self, enabled: bool) {
        self.header.set_sensitive(enabled);
        if let Some(view) = self.overlay.child() {
            view.set_sensitive(enabled);
        }
    }

    fn show_next(&self, win: &gtk::ApplicationWindow) {
        let (surface, title, body, default) = {
            let q = self.pending.borrow();
            let Some(next) = q.front() else { return };
            (
                next.surface.clone(),
                next.title.clone(),
                next.body.clone(),
                next.default.clone(),
            )
        };
        self.overlay.add_overlay(&surface);
        win.set_title(Some(&format!("{title} — Sky Harbor")));
        win.set_default_widget(default.as_ref());
        if !body.child_focus(gtk::DirectionType::TabForward) {
            if let Some(button) = default {
                button.grab_focus();
            } else {
                surface.grab_focus();
            }
        }
    }

    fn push(&self, panel: Panel) {
        let Some(win) = self.window.upgrade() else {
            (panel.done)(None);
            return;
        };
        // Bound repeated external properties requests. A rejected prompt can
        // never authorize a transfer, replacement or deletion.
        if self.pending.borrow().len() >= 8 {
            (panel.done)(None);
            return;
        }
        self.pending.borrow_mut().push_back(panel);
        if self.pending.borrow().len() != 1 {
            return;
        }
        self.return_to
            .replace(gtk::prelude::GtkWindowExt::focus(&win).map(|w| w.downgrade()));
        self.enable_browser(false);
        self.show_next(&win);
    }

    fn finish(&self, answer: Option<usize>) -> bool {
        let Some(panel) = self.pending.borrow_mut().pop_front() else {
            return false;
        };
        if let Some(win) = self.window.upgrade() {
            win.set_default_widget(gtk::Widget::NONE);
            self.overlay.remove_overlay(&panel.surface);
            if self.active() {
                self.show_next(&win);
            } else {
                self.enable_browser(true);
                win.set_title(Some(&self.base_title.borrow()));
                let previous = self.return_to.take().and_then(|w| w.upgrade());
                if let Some(widget) = previous
                    && widget.is_ancestor(&win)
                    && widget.is_sensitive()
                    && widget.is_mapped()
                {
                    widget.grab_focus();
                }
            }
        }
        // The callback can synchronously open another panel.
        (panel.done)(answer);
        true
    }

    pub fn dismiss(&self) -> bool {
        self.finish(None)
    }

    /// Returning Some bypasses the browser accelerator map. Let GTK handle
    /// normal text editing, tab navigation and explicit button activation.
    pub fn key(&self, key: gdk::Key, modifiers: gdk::ModifierType) -> Option<bool> {
        let is_preview = self.pending.borrow().front()?.default.is_none();
        let close = key == gdk::Key::Escape
            || (is_preview && key == gdk::Key::space)
            || (modifiers.contains(gdk::ModifierType::CONTROL_MASK)
                && key.to_lower() == gdk::Key::w);
        Some(close && self.dismiss())
    }

    pub fn preview(&self, content: &gtk::Box, done: impl FnOnce() + 'static) {
        let surface = backdrop("只读预览");
        content.add_css_class("panel-paper");
        content.add_css_class("local-preview");
        content.set_vexpand(true);
        surface.append(content);
        self.push(Panel {
            title: "只读预览".into(),
            surface,
            body: content.clone().upcast(),
            default: None,
            done: Box::new(move |_| done()),
        })
    }
}

fn backdrop(title: &str) -> gtk::Box {
    use gtk::accessible::Property;
    let surface = column(0);
    surface.add_css_class("modal-shade");
    surface.set_accessible_role(gtk::AccessibleRole::Dialog);
    surface.update_property(&[Property::Label(title), Property::Modal(true)]);
    surface.set_focusable(true);
    surface
}

pub(super) fn ask(
    ui: &Rc<WindowUi>,
    title: &str,
    body: &impl IsA<gtk::Widget>,
    choices: &[&str],
    default: usize,
    done: impl FnOnce(Option<usize>) + 'static,
) {
    ui.binding.cancel_preview();
    let surface = backdrop(title);
    let content = column(0);
    content.add_css_class("panel-paper");
    content.add_css_class("panel-frame");
    content.set_hexpand(true);
    content.set_vexpand(true);
    content.set_halign(gtk::Align::Center);
    content.set_valign(gtk::Align::Center);
    // The body can be taller than a tile. Keep decisions on screen even
    // while scrolling a long history, file list or label editor.
    body.add_css_class("question-body");
    let form = gtk::ScrolledWindow::builder()
        .child(body)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .max_content_width(590)
        .vexpand(true)
        .build();
    content.append(&form);
    let buttons = row(8);
    buttons.set_halign(gtk::Align::End);
    buttons.add_css_class("question-actions");
    let mut primary = None;
    for (i, text) in choices.iter().enumerate() {
        let button = gtk::Button::with_label(text);
        let weak = Rc::downgrade(ui);
        let shade = surface.downgrade();
        button.connect_clicked(move |_| {
            // Ignore delayed activation from a panel which has closed.
            if let Some(ui) = weak.upgrade()
                && let Some(shade) = shade.upgrade()
                && shade.parent().is_some()
            {
                ui.panels.finish(Some(i));
            }
        });
        if i == default {
            if i != 0 {
                button.add_css_class("suggested-action");
            }
            primary = Some(button.clone());
        }
        buttons.append(&button);
    }
    let actions = gtk::ScrolledWindow::builder()
        .child(&buttons)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .build();
    content.append(&actions);
    surface.append(&content);
    ui.panels.push(Panel {
        title: title.to_owned(),
        surface,
        body: body.as_ref().clone(),
        default: primary,
        done: Box::new(done),
    });
}
