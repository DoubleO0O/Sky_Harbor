use super::{Desktop, Id, home::Sidebar, pane::PaneUi, tabs::Edit, widgets::*};
use gtk::{
    gdk::{Key, ModifierType as Mod},
    glib,
    prelude::*,
};
use sky_harbor::navigation::{Place, Target, View};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

/// Save the actual editor until a pointer-opened menu closes. Do not copy
/// its text or selection into a later tab, pane or window.
struct MenuEdit {
    target: Target,
    editor: glib::WeakRef<gtk::Text>,
}

impl MenuEdit {
    fn capture(desktop: &Desktop, id: Id) -> Option<Self> {
        let target = desktop.target(id)?;
        let pane = desktop.pane_ui(id, target.pane)?;
        let text = gtk::prelude::GtkWindowExt::focus(&desktop.ui(id)?.win)?
            .downcast::<gtk::Text>()
            .ok()?;
        (text.is_ancestor(&pane.search) || text.is_ancestor(&pane.location)).then(|| Self {
            target,
            editor: text.downgrade(),
        })
    }

    fn restore(self, win: &gtk::Window, menu: &gtk::MenuButton, current: Option<Target>) {
        if current == Some(self.target)
            && gtk::prelude::GtkWindowExt::focus(win)
                .is_some_and(|w| w == *menu || w.is_ancestor(menu))
            && let Some(text) = self.editor.upgrade()
            && text.is_ancestor(win)
            && text.is_sensitive()
            && text.is_mapped()
            && text.is_editable()
        {
            text.grab_focus_without_selecting();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Notice {
    General,
    Clipboard,
    WindowBusy,
    QueueBusy,
}

impl Notice {
    fn queue_blocker_expired(self, queue: &super::activity::Queue, id: Id) -> bool {
        match self {
            Self::WindowBusy => !queue.uses(id),
            Self::QueueBusy => !queue.busy(),
            Self::General | Self::Clipboard => false,
        }
    }
}

pub(super) struct WindowUi {
    pub win: gtk::ApplicationWindow,
    pub panels: super::panels::Panels,
    pub binding: Rc<super::mirror::Binding>,
    pub sidebar: Sidebar,
    pub sidebar_scroll: gtk::ScrolledWindow,
    pub panes: RefCell<Vec<Rc<PaneUi>>>,
    brand: gtk::Box,
    brand_name: gtk::Label,
    brand_icon: gtk::Image,
    new_window: gtk::Button,
    host: gtk::Box,
    sidebar_wanted: Cell<bool>,
    drawer: Cell<bool>,
    drawer_open: Cell<bool>,
    width: Cell<i32>,
    pub notice: gtk::Label,
    pub activity: super::activity::Activity,
    pub preview: RefCell<Option<Rc<super::viewer::Viewer>>>,
    pub(super) closing: RefCell<Option<Rc<()>>>,
    rebuilding: Cell<bool>,
    view: gtk::Button,
    split: gtk::Button,
    serial: Cell<u64>,
    navigation: Cell<u64>,
    notice_kind: Cell<Notice>,
}
// One outstanding navigation per window. A closed tab can be reopened
// with the same Target and Place, but an old reply must stay obsolete.
pub(super) struct PendingOpen {
    window: std::rc::Weak<WindowUi>,
    ticket: u64,
    target: Target,
    place: Place,
}

impl PendingOpen {
    pub(super) fn current(&self, desktop: &Desktop) -> bool {
        let id = self.target.window;
        self.window.upgrade().is_some_and(|ui| {
            ui.navigation.get() == self.ticket
                && desktop.ui(id).is_some_and(|live| Rc::ptr_eq(&live, &ui))
                && desktop.target(id) == Some(self.target)
                && desktop.active_place(id).as_ref() == Some(&self.place)
        })
    }
}

impl WindowUi {
    pub(super) fn navigation_revision(&self) -> u64 {
        self.navigation.get()
    }

    fn advance_navigation(&self) -> u64 {
        let next = self.navigation.get().wrapping_add(1);
        self.navigation.set(next);
        next
    }

    pub(super) fn leave_page(&self) {
        self.advance_navigation();
        self.binding.cancel_preview();
        self.binding.cancel_placement();
    }

    fn adapt(&self, width: i32) {
        if width > 0 {
            self.width.set(width)
        }
        let width = self.width.get();
        let slim = width < 555;
        self.brand_name.set_visible(!slim);
        self.brand_icon.set_visible(width >= 365);
        self.new_window.set_visible(width >= 412);
        if slim {
            self.brand.add_css_class("slim");
        } else {
            self.brand.remove_css_class("slim");
        }
        let split = self.panes.borrow().len() > 1;
        let drawer = width < if split { 960 } else { 610 };
        if self.drawer.replace(drawer) != drawer {
            self.drawer_open.set(false)
        }
        let visible = if drawer {
            self.drawer_open.get()
        } else {
            self.sidebar_wanted.get()
        };
        let inset = if visible && !drawer { 204 } else { 0 };
        self.host.set_margin_start(inset);
        self.sidebar_scroll.set_visible(visible);
        let vertical = split && width < 605;
        self.host.set_orientation(if vertical {
            gtk::Orientation::Vertical
        } else {
            gtk::Orientation::Horizontal
        });
        let available = (width - inset) / if split && !vertical { 2 } else { 1 };
        for pane in self.panes.borrow().iter() {
            pane.narrow(available)
        }
    }
    fn hide_drawer(&self) -> bool {
        if self.drawer_open.replace(false) {
            self.adapt(0);
            true
        } else {
            false
        }
    }
    pub fn stop(&self) {
        if let Some(viewer) = self.preview.take() {
            viewer.close(&self.panels)
        }
        for p in self.panes.borrow().iter() {
            p.stop()
        }
    }
}

impl Desktop {
    pub(super) fn pending_open(&self, id: Id) -> Option<PendingOpen> {
        let ui = self.ui(id)?;
        Some(PendingOpen {
            window: Rc::downgrade(&ui),
            target: self.target(id)?,
            place: self.active_place(id)?,
            ticket: ui.advance_navigation(),
        })
    }

    pub(super) fn show(&self, id: Id) {
        self.show_window(id, true)
    }
    pub(super) fn show_window(&self, id: Id, activate: bool) {
        let ui = self.ui(id).unwrap_or_else(|| self.build_window(id));
        ui.rebuilding.set(true);
        self.arrange(id, &ui);
        self.refresh_sidebar(id);
        self.decorate(id);
        let count = ui.panes.borrow().len();
        for pane in 0..count {
            self.render(id, pane)
        }
        if !ui.win.is_visible() {
            if activate {
                ui.win.present()
            } else {
                ui.win.set_visible(true)
            }
        }
        if let Some(t) = self.target(id)
            && let Some(p) = self.pane_ui(id, t.pane)
        {
            p.body.grab_focus();
        }
        ui.rebuilding.set(false);
    }
    fn arrange(&self, id: Id, ui: &WindowUi) {
        let Some(n) = self.browser.borrow().window(id).map(|w| w.panes.len()) else {
            return;
        };
        if ui.panes.borrow().len() == n {
            return;
        }
        ui.stop();
        clear(&ui.host);
        let panes: Vec<_> = (0..n).map(|i| self.build_pane(id, i)).collect();
        for p in &panes {
            ui.host.append(&p.root)
        }
        ui.panes.replace(panes);
        ui.adapt(0);
    }
    fn build_window(&self, id: Id) -> Rc<WindowUi> {
        let win = gtk::ApplicationWindow::builder()
            .application(&self.app)
            .title("Sky Harbor")
            .default_width(1120)
            .default_height(720)
            .build();
        win.add_css_class("harbor");
        let title = row(4);
        title.add_css_class("title-strip");
        let brand = row(8);
        brand.add_css_class("brand");
        let brand_icon = logo(31);
        let brand_name = label("Sky Harbor", "brand-name");
        brand.append(&brand_icon);
        brand.append(&brand_name);
        brand.append(&tool(
            "sidebar-show-symbolic",
            "显示或收起侧栏  F9",
            self.action(move |d| d.sidebar_toggle(id)),
        ));
        title.append(&brand);
        title.append(&self.file_menu(id));
        let new_window = tool(
            "window-new-symbolic",
            "新建窗口  Ctrl+N",
            self.action(move |d| d.new_window(Place::Home)),
        );
        title.append(&new_window);
        let space = gtk::WindowHandle::new();
        space.set_hexpand(true);
        title.append(&space);
        let view = tool(
            "view-grid-symbolic",
            "切换列表与图标视图",
            self.action(move |d| d.toggle_view(id)),
        );
        title.append(&view);
        let split = tool(
            "view-dual-symbolic",
            "开启或合并双栏  F3",
            self.action(move |d| d.split(id)),
        );
        title.append(&split);
        title.append(&self.window_menu(id));
        title.append(&gtk::WindowControls::new(gtk::PackType::End));
        // Controls may be hidden on the next layout. Their current minimum
        // must not force GDK to allocate a buffer wider than a tiled slot.
        let header = gtk::ScrolledWindow::builder()
            .child(&title)
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .build();
        win.set_titlebar(Some(&header));
        let root = column(0);
        let content = gtk::Overlay::new();
        content.set_vexpand(true);
        let sidebar = Sidebar::new();
        let sidebar_scroll = scroll(&sidebar.root);
        sidebar_scroll.add_css_class("sidebar-host");
        sidebar_scroll.set_width_request(204);
        sidebar_scroll.set_hexpand(false);
        sidebar_scroll.set_halign(gtk::Align::Start);
        let host = row(1);
        host.add_css_class("pane-group");
        host.set_hexpand(true);
        host.set_homogeneous(true);
        content.set_child(Some(&host));
        content.add_overlay(&sidebar_scroll);
        root.append(&content);
        let activity = self.activity(id);
        root.append(&activity.bar);
        let notice = short("", "notice");
        notice.set_visible(false);
        root.append(&notice);
        let viewport = gtk::ScrolledWindow::builder()
            .child(&root)
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let panels = super::panels::Panels::new(&win, &header, &viewport);
        let weak = self.weak.clone();
        win.connect_is_active_notify(move |w| {
            if w.is_active()
                && let Some(app) = weak.upgrade()
            {
                let mut b = app.browser.borrow_mut();
                if b.window(id).is_some() && b.active != Some(id) {
                    b.active = Some(id);
                    app.schedule_checkpoint()
                }
            }
        });
        let weak = self.weak.clone();
        win.connect_close_request(move |window| {
            let Some(d) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let Some(ui) = d.ui(id).filter(|ui| ui.win == *window) else {
                return glib::Propagation::Proceed;
            };
            if ui.panels.dismiss() || !d.can_close(id) {
                return glib::Propagation::Stop;
            }
            let display = gtk::prelude::WidgetExt::display(window);
            if let Ok(wayland) = display.downcast::<gdk_wayland::WaylandDisplay>() {
                d.confirm_close(id, &ui, wayland);
                return glib::Propagation::Stop;
            }
            d.close_window(id);
            glib::Propagation::Proceed
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = self.weak.clone();
        keys.connect_key_pressed(move |_, key, _, mods| {
            if weak.upgrade().is_some_and(|d| d.key(id, key, mods)) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(keys);
        let ui = Rc::new(WindowUi {
            binding: self.bind_window(&win),
            panels,
            win,
            brand,
            brand_name,
            brand_icon,
            new_window,
            sidebar,
            sidebar_scroll,
            host,
            sidebar_wanted: Cell::new(true),
            drawer: Cell::new(false),
            drawer_open: Cell::new(false),
            width: Cell::new(1120),
            panes: RefCell::default(),
            notice,
            activity,
            preview: RefCell::default(),
            closing: RefCell::default(),
            rebuilding: Cell::new(false),
            view,
            split,
            serial: Cell::new(0),
            navigation: Cell::new(0),
            notice_kind: Cell::new(Notice::General),
        });
        let weak = Rc::downgrade(&ui);
        ui.win.connect_realize(move |w| {
            if let Some(surface) = w.surface() {
                let weak = weak.clone();
                surface.connect_layout(move |_, width, _| {
                    if let Some(ui) = weak.upgrade() {
                        ui.adapt(width)
                    }
                });
            }
        });
        let outside = gtk::GestureClick::new();
        outside.set_button(0);
        outside.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&ui);
        outside.connect_pressed(move |_, _, _, _| {
            if let Some(ui) = weak.upgrade() {
                ui.hide_drawer();
            }
        });
        ui.host.add_controller(outside);
        self.windows.borrow_mut().insert(id, ui.clone());
        ui
    }
    fn window_menu(&self, id: Id) -> gtk::MenuButton {
        let menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("主菜单")
            .build();
        menu.add_css_class("flat");
        menu.add_css_class("tool");
        let pop = gtk::Popover::new();
        let list = column(2);
        list.set_width_request(254);
        let item = |img: &str, text: &str, action: Box<dyn Fn()>| {
            let weak = pop.downgrade();
            list.append(&labeled(img, text, move || {
                if let Some(p) = weak.upgrade() {
                    p.popdown()
                }
                action()
            }))
        };
        item(
            "tab-new-symbolic",
            "新建标签页     Ctrl+T",
            Box::new(self.action(move |d| d.new_tab(id, Place::Home))),
        );
        item(
            "window-new-symbolic",
            "新建窗口        Ctrl+N",
            Box::new(self.action(move |d| d.new_window(Place::Home))),
        );
        item(
            "edit-undo-symbolic",
            "恢复关闭标签   Ctrl+Shift+T",
            Box::new(self.action(move |d| d.reopen(id))),
        );
        item(
            "view-refresh-symbolic",
            "刷新             F5",
            Box::new(self.action(move |d| d.refresh(id))),
        );
        item(
            "view-reveal-symbolic",
            "切换隐藏文件   Ctrl+H",
            Box::new(self.action(move |d| d.toggle_hidden(id))),
        );
        list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        item(
            "document-open-recent-symbolic",
            "继续上次本地会话",
            Box::new(self.action(|d| d.resume())),
        );
        let auto = gtk::CheckButton::with_label("启动时恢复上次会话");
        auto.set_tooltip_text(Some("主动保存过工作台时优先恢复工作台，否则继续本地会话"));
        auto.set_active(self.browser.borrow().resume_on_launch);
        let weak = self.weak.clone();
        auto.connect_toggled(move |btn| {
            if let Some(d) = weak.upgrade() {
                if d.browser.borrow().resume_on_launch == btn.is_active() {
                    return;
                }
                d.browser.borrow_mut().resume_on_launch = btn.is_active();
                let state = d.browser.borrow().session_snapshot();
                d.save(state)
            }
        });
        list.append(&auto);
        list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        list.append(&label("Sky Mirror", "section"));
        self.mirror_switch(&list, &pop);
        item(
            "document-save-symbolic",
            "保存当前工作台",
            Box::new(self.action(|d| d.save_workspace())),
        );
        item(
            "document-open-recent-symbolic",
            "继续上次工作台",
            Box::new(self.action(|d| d.continue_workspace())),
        );
        // The menu button takes focus on pointer press. Keep only an editor
        // from this pane, and only until this popover closes. A keyboard-opened
        // menu keeps GTK's normal focus order.
        let editor = Rc::new(Cell::new(None));
        let remember = editor.clone();
        let weak = self.weak.clone();
        let visible = pop.downgrade();
        let press = gtk::GestureClick::new();
        press.set_button(gtk::gdk::BUTTON_PRIMARY);
        press.set_propagation_phase(gtk::PropagationPhase::Capture);
        press.connect_pressed(move |_, _, _, _| {
            if visible.upgrade().is_some_and(|p| !p.is_visible()) {
                remember.set(weak.upgrade().and_then(|d| MenuEdit::capture(&d, id)));
            }
        });
        menu.add_controller(press);
        let clear = editor.clone();
        pop.connect_closed(move |_| clear.set(None));
        for intent in super::mirror::Intent::MENU {
            let (icon, title) = intent.description();
            let previous = editor.clone();
            let weak_pop = pop.downgrade();
            let button = menu.downgrade();
            list.append(&labeled(
                icon,
                title,
                self.action(move |d| {
                    let saved = previous.take();
                    if let Some(p) = weak_pop.upgrade() {
                        p.popdown();
                    }
                    // Restore before dispatch. An asynchronous reply cannot
                    // take focus from a later click, tab switch or dialog.
                    if let Some(edit) = saved
                        && let (Some(ui), Some(menu)) = (d.ui(id), button.upgrade())
                        && ui.win.is_active()
                        && !ui.panels.active()
                    {
                        edit.restore(ui.win.upcast_ref(), &menu, d.target(id));
                    }
                    d.mirror_window(id, intent)
                }),
            ));
        }
        list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        item(
            "application-exit-symbolic",
            "退出             Ctrl+Q",
            Box::new(self.action(|d| d.exit_all())),
        );
        let scroller = scroll(&list);
        scroller.set_propagate_natural_width(true);
        scroller.set_propagate_natural_height(true);
        let weak = self.weak.clone();
        let weak_scroll = scroller.downgrade();
        let weak_auto = auto.downgrade();
        pop.connect_show(move |_| {
            if let Some(d) = weak.upgrade()
                && let Some(w) = d.ui(id)
            {
                if let Some(s) = weak_scroll.upgrade() {
                    s.set_max_content_height((w.win.height() - 100).clamp(160, 700));
                }
                if let Some(a) = weak_auto.upgrade() {
                    let setting = d.browser.borrow().resume_on_launch;
                    a.set_active(setting);
                }
            }
        });
        pop.set_child(Some(&scroller));
        menu.set_popover(Some(&pop));
        menu
    }
    fn exit_all(&self) {
        if self.publishing_workspace() {
            self.alert_active("正在写入工作台，请稍后再退出");
            return;
        }
        if self.queue.borrow().busy() {
            self.alert_busy_queue("文件任务进行中，请先完成或取消再退出");
            return;
        }
        let state = self.browser.borrow().session_snapshot();
        self.save(state);
        self.stop_workspace();
        let old = std::mem::take(&mut *self.windows.borrow_mut());
        self.browser.borrow_mut().windows.clear();
        self.browser.borrow_mut().active = None;
        for ui in old.values() {
            ui.stop();
            ui.win.destroy()
        }
    }
    fn can_close(&self, id: Id) -> bool {
        if self.publishing_workspace() {
            self.alert(id, "正在写入工作台，请稍后再关闭窗口");
            return false;
        }
        if self.queue.borrow().uses(id) {
            self.alert_busy_window(id, "文件任务进行中，请先完成或取消再关闭窗口");
            return false;
        }
        true
    }

    fn confirm_close(&self, id: Id, ui: &Rc<WindowUi>, display: gdk_wayland::WaylandDisplay) {
        if ui.closing.borrow().is_some() {
            return;
        }
        let request = Rc::new(());
        ui.closing.replace(Some(request.clone()));
        let window = Rc::downgrade(ui);
        let desktop = self.weak.clone();
        glib::spawn_future_local(async move {
            let live = super::session::still_serving(&display).await;
            let (Some(d), Some(ui)) = (desktop.upgrade(), window.upgrade()) else {
                return;
            };
            if !ui
                .closing
                .borrow()
                .as_ref()
                .is_some_and(|r| Rc::ptr_eq(r, &request))
                || d.ui(id).is_none_or(|w| !Rc::ptr_eq(&w, &ui))
            {
                return;
            }
            ui.closing.take();
            if !live {
                d.alert(id, "桌面未确认响应，窗口仍保留，请稍后重试");
                return;
            }
            if !ui.panels.active() && d.can_close(id) {
                d.close_window(id);
                ui.win.destroy();
            }
        });
    }

    fn close_window(&self, id: Id) {
        self.retire_window(id);
        let Some(ui) = self.windows.borrow_mut().remove(&id) else {
            return;
        };
        ui.stop();
        let snapshot = {
            let mut b = self.browser.borrow_mut();
            let last = (b.windows.len() == 1).then(|| b.session_snapshot());
            b.close_window(id);
            last.unwrap_or_else(|| b.session_snapshot())
        };
        self.save(snapshot);
    }
    pub(super) fn alert(&self, id: Id, text: &str) {
        self.show_notice(id, text, Notice::General);
    }
    pub(super) fn alert_busy_window(&self, id: Id, text: &str) {
        self.show_notice(id, text, Notice::WindowBusy);
    }
    pub(super) fn alert_busy_queue(&self, text: &str) {
        if let Some(id) = self.browser.borrow().active {
            self.show_notice(id, text, Notice::QueueBusy);
        }
    }
    pub(super) fn dismiss_finished_blockers(&self) {
        let finished: Vec<_> = {
            let queue = self.queue.borrow();
            self.windows
                .borrow()
                .iter()
                .filter(|(id, ui)| ui.notice_kind.get().queue_blocker_expired(&queue, **id))
                .map(|(_, ui)| (ui.clone(), ui.serial.get()))
                .collect()
        };
        for (ui, serial) in finished {
            if ui.serial.get() == serial {
                ui.notice_kind.set(Notice::General);
                ui.notice.set_visible(false);
            }
        }
    }
    pub(super) fn clipboard_hint(&self, id: Id, text: &str) {
        self.show_notice(id, text, Notice::Clipboard);
    }
    pub(super) fn dismiss_clipboard_hints(&self) {
        for ui in self.windows.borrow().values() {
            if ui.notice_kind.get() == Notice::Clipboard {
                ui.notice_kind.set(Notice::General);
                ui.notice.set_visible(false);
            }
        }
    }
    fn show_notice(&self, id: Id, text: &str, kind: Notice) {
        let Some(ui) = self.ui(id) else { return };
        ui.notice_kind.set(kind);
        ui.notice.set_text(text);
        ui.notice.set_tooltip_text(Some(text));
        ui.notice.set_visible(true);
        let seq = ui.serial.get().wrapping_add(1);
        ui.serial.set(seq);
        let weak = Rc::downgrade(&ui);
        glib::timeout_add_local_once(Duration::from_secs(7), move || {
            if let Some(ui) = weak.upgrade()
                && ui.serial.get() == seq
            {
                ui.notice_kind.set(Notice::General);
                ui.notice.set_visible(false)
            }
        });
    }
    fn sidebar_toggle(&self, id: Id) {
        if let Some(w) = self.ui(id) {
            let flag = if w.drawer.get() {
                &w.drawer_open
            } else {
                &w.sidebar_wanted
            };
            flag.set(!flag.get());
            w.adapt(0);
        }
    }
    pub(super) fn decorate(&self, id: Id) {
        let Some(w) = self.ui(id) else { return };
        let (active, view, title, split) = {
            let b = self.browser.borrow();
            let Some(w) = b.window(id) else { return };
            (
                w.active,
                w.pane().tab().view,
                w.pane().tab().place.title(),
                w.panes.len() > 1,
            )
        };
        w.panels.title(&format!("{title} — Sky Harbor"));
        for (n, p) in w.panes.borrow().iter().enumerate() {
            if n == active && split {
                p.root.add_css_class("focused-pane")
            } else {
                p.root.remove_css_class("focused-pane")
            }
            if split {
                p.root.add_css_class("compact")
            } else {
                p.root.remove_css_class("compact")
            }
        }
        if split {
            w.split.add_css_class("chosen")
        } else {
            w.split.remove_css_class("chosen")
        }
        w.view.set_icon_name(if view == View::List {
            "view-grid-symbolic"
        } else {
            "view-list-symbolic"
        });
    }
    pub(super) fn focus_pane(&self, id: Id, index: usize) {
        if self.ui(id).is_none_or(|ui| ui.rebuilding.get()) {
            return;
        }
        let changed = {
            let mut b = self.browser.borrow_mut();
            let Some(win) = b.window_mut(id) else { return };
            if win.active == index {
                return;
            }
            win.focus(index)
        };
        if changed {
            if let Some(ui) = self.ui(id) {
                ui.leave_page();
            }
            self.schedule_checkpoint();
            self.decorate(id);
            self.highlight_sidebar(id)
        }
    }
    pub(super) fn new_window(&self, place: Place) {
        let id = self.browser.borrow_mut().new_window(place).window;
        self.show(id);
    }
    pub(super) fn new_tab(&self, id: Id, place: Place) {
        let target = self.browser.borrow_mut().new_tab(id, place);
        if let Some(target) = target {
            self.render(id, target.pane)
        }
    }
    pub(super) fn visit(&self, id: Id, place: Place) {
        if let Some(w) = self.ui(id) {
            w.hide_drawer();
        }
        let Some(t) = self.target(id) else { return };
        if let Some(tab) = self.browser.borrow_mut().tab_mut(t) {
            tab.visit(place)
        }
        self.render(id, t.pane);
    }
    pub(super) fn refresh(&self, id: Id) {
        self.refresh_devices();
        if let Some(t) = self.target(id) {
            if let Some(tab) = self.browser.borrow_mut().tab_mut(t) {
                tab.forget_directory();
            }
            self.render(id, t.pane)
        }
    }
    pub(super) fn navigate(&self, id: Id, dir: i32) {
        let Some(t) = self.target(id) else { return };
        let changed = {
            let mut b = self.browser.borrow_mut();
            let Some(tab) = b.tab_mut(t) else { return };
            match dir {
                -1 => tab.go_back(),
                1 => tab.go_forward(),
                _ => {
                    if let Some(parent) = tab.place.parent() {
                        tab.visit(parent);
                        true
                    } else {
                        false
                    }
                }
            }
        };
        if changed {
            self.render(id, t.pane)
        }
    }
    fn reopen(&self, id: Id) {
        let reopened = self
            .browser
            .borrow_mut()
            .window_mut(id)
            .is_some_and(|w| w.pane_mut().reopen());
        if reopened {
            if let Some(t) = self.target(id) {
                self.render(id, t.pane)
            }
        } else {
            self.alert(id, "没有最近关闭的标签页")
        }
    }
    fn split(&self, id: Id) {
        self.browser.borrow_mut().toggle_split(id);
        self.show(id);
    }
    fn toggle_view(&self, id: Id) {
        let Some(t) = self.target(id) else { return };
        if let Some(tab) = self.browser.borrow_mut().tab_mut(t) {
            tab.view = if tab.view == View::List {
                View::Icons
            } else {
                View::List
            };
        }
        self.render(id, t.pane)
    }
    fn toggle_hidden(&self, id: Id) {
        let Some(t) = self.target(id) else { return };
        if let Some(tab) = self.browser.borrow_mut().tab_mut(t) {
            tab.show_hidden = !tab.show_hidden
        }
        self.render(id, t.pane)
    }
    fn key(&self, id: Id, k: Key, m: Mod) -> bool {
        if let Some(handled) = self.ui(id).and_then(|ui| ui.panels.key(k, m)) {
            return handled;
        }
        let ctrl = m.contains(Mod::CONTROL_MASK);
        let alt = m.contains(Mod::ALT_MASK);
        let shift = m.contains(Mod::SHIFT_MASK);
        let Some(t) = self.target(id) else {
            return false;
        };
        let Some(p) = self.pane_ui(id, t.pane) else {
            return false;
        };
        let editing = self
            .ui(id)
            .and_then(|w| gtk::prelude::GtkWindowExt::focus(&w.win))
            .is_some_and(|w| {
                w.is::<gtk::Text>() || w.is::<gtk::Entry>() || w.is::<gtk::SearchEntry>()
            });
        match (ctrl, alt, k.to_lower()) {
            (true, false, Key::q) => self.exit_all(),
            (true, false, Key::t) if shift => self.reopen(id),
            (true, false, Key::t) => self.new_tab(id, Place::Home),
            (true, false, Key::n) if shift => self.create_item(id, true),
            (true, false, Key::n) => self.new_window(Place::Home),
            (true, false, Key::w) => {
                self.edit_tab(id, t.pane, Edit::Close(t.tab));
            }
            (true, false, Key::h) => self.toggle_hidden(id),
            (true, false, Key::r) | (false, false, Key::F5) => self.refresh(id),
            (true, false, Key::l) => {
                p.location.grab_focus();
                p.location.select_region(0, -1);
            }
            (true, false, Key::f) => p.find(),
            (true, false, Key::Tab | Key::ISO_Left_Tab) => {
                self.edit_tab(
                    id,
                    t.pane,
                    Edit::Step {
                        previous: shift,
                        reorder: false,
                    },
                );
            }
            (true, false, Key::Page_Up | Key::Page_Down) => {
                self.edit_tab(
                    id,
                    t.pane,
                    Edit::Step {
                        previous: k == Key::Page_Up,
                        reorder: shift,
                    },
                );
            }
            (false, true, Key::Left) => self.navigate(id, -1),
            (false, true, Key::Right) => self.navigate(id, 1),
            (false, true, Key::Up) => self.navigate(id, 0),
            (false, true, Key::Home) => {
                let place = self.inventory.borrow().folder(&self.home);
                self.visit(id, place);
            }
            (false, false, Key::F3) => self.split(id),
            (false, false, Key::F6) => {
                if let Some(other) = self.pane_ui(id, 1 - t.pane) {
                    self.focus_pane(id, 1 - t.pane);
                    other.focus_files();
                }
            }
            (false, false, Key::F9) => self.sidebar_toggle(id),
            (false, false, Key::Escape) if self.ui(id).is_some_and(|ui| ui.hide_drawer()) => (),
            // Only the key in the address editor cancels its pending paste
            // or edit. Search buttons still act on the search itself.
            (false, false, Key::Escape) if p.editing_location() => {
                self.restore_address(id, &p);
                p.focus_files();
            }
            (false, false, Key::Escape) => self.escape(id, t.pane),
            _ if editing => return false,
            (true, false, Key::c) => self.copy(id, false),
            (true, false, Key::x) => self.copy(id, true),
            (true, false, Key::v) => self.paste(id, shift),
            (false, false, Key::F2) => self.rename_item(id),
            (false, false, Key::space) if !shift => self.preview(id),
            (false, false, Key::space) => self.preview_other(id),
            (false, false, Key::Delete) => self.recycle(id),
            (false, true, Key::Return) => self.selected_properties(id),
            (true, false, Key::j) => self.history(id),
            (true, false, Key::m) => self.tag_selection(id),
            (false, false, Key::BackSpace) => self.navigate(id, 0),
            (true, false, Key::a) => {
                if let Some(sel) = p.selection.borrow().as_ref() {
                    sel.select_all();
                }
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releasing_the_queue_never_dismisses_a_newer_notice() {
        let queue = super::super::activity::Queue::default();
        assert!(Notice::WindowBusy.queue_blocker_expired(&queue, 1));
        assert!(Notice::QueueBusy.queue_blocker_expired(&queue, 1));
        assert!(!Notice::General.queue_blocker_expired(&queue, 1));
        assert!(!Notice::Clipboard.queue_blocker_expired(&queue, 1));
    }

    #[test]
    #[ignore = "requires a dedicated graphical GTK session"]
    fn menu_return_respects_the_live_editor_selection_and_target() {
        gtk::init().expect("test requires a graphical session");
        let win = gtk::Window::new();
        let content = column(0);
        let search = gtk::SearchEntry::new();
        let other = gtk::Entry::new();
        let menu = gtk::MenuButton::builder().label("Menu").build();
        menu.set_popover(Some(&gtk::Popover::new()));
        content.append(&search);
        content.append(&other);
        content.append(&menu);
        win.set_child(Some(&content));
        win.set_visible(true);
        let focus = || gtk::prelude::GtkWindowExt::focus(&win).unwrap();
        let target = Target {
            window: 1,
            pane: 0,
            tab: 2,
        };
        search.set_text("a目录bc");
        assert!(search.grab_focus());
        let editor = focus().downcast::<gtk::Text>().unwrap();
        let saved = || MenuEdit {
            target,
            editor: editor.downgrade(),
        };

        // The SearchEntry delegate exposes sorted bounds. GtkText owns the
        // directed selection that determines how the next keystroke edits it.
        let endpoints = || (editor.selection_bound(), editor.position());
        for (anchor, cursor) in [(3, 1), (1, 3)] {
            search.select_region(anchor, cursor);
            assert_eq!(endpoints(), (anchor, cursor));
            assert!(menu.grab_focus());
            saved().restore(&win, &menu, Some(target));
            assert_eq!(focus(), editor);
            assert_eq!(search.selection_bounds(), Some((1, 3)));
            assert_eq!(endpoints(), (anchor, cursor));
        }

        assert!(menu.grab_focus());
        let toggle = focus();
        for current in [
            None,
            Some(Target { tab: 3, ..target }),
            Some(Target { pane: 1, ..target }),
            Some(Target {
                window: 4,
                ..target
            }),
        ] {
            saved().restore(&win, &menu, current);
            assert_eq!(focus(), toggle);
        }
        search.set_sensitive(false);
        saved().restore(&win, &menu, Some(target));
        assert_eq!(focus(), toggle);
        search.set_sensitive(true);
        search.set_visible(false);
        saved().restore(&win, &menu, Some(target));
        assert_eq!(focus(), toggle);
        search.set_visible(true);
        assert!(other.grab_focus());
        let active = focus();
        saved().restore(&win, &menu, Some(target));
        assert_eq!(focus(), active);
        win.destroy();
    }
}
