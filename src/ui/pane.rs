mod address;
use super::{Desktop, Id, tabs::Edit, widgets::*};
use gtk::{gdk, gio, glib, prelude::*};
use sky_harbor::{
    fs_ops::{Control, DirectoryId, EntryId},
    navigation::{Place, Selected, Target},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

pub(super) struct PaneUi {
    pub root: gtk::Box,
    tabs: gtk::Box,
    tabs_scroll: gtk::ScrolledWindow,
    back: gtk::Button,
    forward: gtk::Button,
    up: gtk::Button,
    refresh: gtk::Button,
    pub location: gtk::Entry,
    pub search: gtk::SearchEntry,
    pub body: gtk::Box,
    pub home_capacities: RefCell<Vec<super::home::DriveCapacity>>,
    press: gtk::GestureClick,
    file_drop: gtk::DropTarget,
    pub pending_row: Rc<Cell<Option<glib::WeakRef<gtk::Widget>>>>,
    pub status: gtk::Label,
    pub selection: RefCell<Option<gtk::MultiSelection>>,
    pub selection_revision: Cell<u64>,
    pub directory: Cell<Option<DirectoryId>>,
    pub watch: RefCell<Option<glib::SourceId>>,
    pub manual_refresh: Cell<bool>,
    pub task: RefCell<Control>,
    pub serial: Cell<u64>,
    pub busy: gtk::Spinner,
    pub view: RefCell<Option<gtk::GridView>>,
}
impl PaneUi {
    // A drag can outlive the click gesture and come from another window.
    // Keep the visible drop destination stable through both phases.
    pub fn holding_row(&self) -> bool {
        self.press.is_active() || self.file_drop.current_drop().is_some()
    }

    pub fn editing_location(&self) -> bool {
        self.location.has_focus()
            || self
                .location
                .root()
                .and_then(|root| root.focus())
                .is_some_and(|focus| focus.is_ancestor(&self.location))
    }

    fn show_address(&self, address: &str) {
        self.location.set_text(address);
        self.location.set_position(-1);
    }

    pub fn accepts_list_focus(&self) -> bool {
        !self.search.is_visible() && !self.editing_location()
    }

    pub fn narrow(&self, width: i32) {
        let tight = width < 435;
        self.forward.set_visible(width >= 395);
        self.refresh.set_visible(!tight);
        if tight {
            self.root.add_css_class("narrow")
        } else {
            self.root.remove_css_class("narrow")
        }
    }
    pub fn stop(&self) {
        self.home_capacities.take();
        self.pending_row.take();
        self.manual_refresh.set(false);
        if let Some(source) = self.watch.take() {
            source.remove()
        }
        self.task.borrow().cancel();
        self.serial.set(self.serial.get().wrapping_add(1));
        self.busy.stop();
    }
    pub(super) fn clear_listing(&self) {
        self.directory.set(None);
        self.selection.take();
        self.view.take();
    }

    pub(super) fn stop_reading(&self) {
        self.stop();
        // Incomplete rows have no live watcher. Leave the tab's saved
        // selection for the next identity-checked refresh, not for commands.
        self.clear_listing();
        self.content(&message(
            "process-stop-symbolic",
            "已停止读取",
            "按 F5 重新读取此位置。",
        ));
        self.status.set_text("已停止读取");
    }

    pub fn content(&self, child: &impl IsA<gtk::Widget>) {
        self.home_capacities.take();
        clear(&self.body);
        self.body.append(child)
    }
    fn leave_search(&self) {
        // A hidden GtkText can miss focus-out and keep its input method
        // active when this pane reuses the editor for a different tab.
        if self
            .search
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| focus == self.search || focus.is_ancestor(&self.search))
        {
            self.body.grab_focus();
        }
    }
    fn hide_search(&self) {
        self.leave_search();
        self.search.set_visible(false);
    }

    pub fn find(&self) {
        if self.search.is_sensitive() {
            self.search.set_visible(true);
            self.search.grab_focus();
            self.search.select_region(0, -1)
        }
    }
    pub fn focus_files(&self) {
        if !self
            .view
            .borrow()
            .as_ref()
            .is_some_and(|v| v.parent().is_some() && v.is_mapped() && v.grab_focus())
        {
            self.body.grab_focus();
        }
    }
}

fn row_under_pointer(click: &gtk::GestureClick, x: f64, y: f64) -> Option<gtk::Widget> {
    let mut widget = click.widget()?.pick(x, y, gtk::PickFlags::DEFAULT)?;
    while let Some(parent) = widget.parent() {
        if parent.is::<gtk::GridView>() {
            return Some(widget);
        }
        widget = parent;
    }
    None
}

/// GTK can still target the empty pane between replacing its child and the
/// next pointer motion. Never intercept events addressed to a real row.
fn handle_stale_hit(body: &gtk::Box) -> Rc<Cell<Option<glib::WeakRef<gtk::Widget>>>> {
    let pending = Rc::new(Cell::new(None));
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    click.set_propagation_phase(gtk::PropagationPhase::Target);
    let hit = pending.clone();
    click.connect_pressed(move |click, n, x, y| {
        hit.take();
        if n == 1
            && let Some(row) = row_under_pointer(click, x, y)
        {
            hit.set(Some(row.downgrade()));
        }
    });
    let hit = pending.clone();
    click.connect_released(move |click, _, x, y| {
        let Some(row) = hit.take().and_then(|weak| weak.upgrade()) else {
            return;
        };
        if row_under_pointer(click, x, y).as_ref() != Some(&row) {
            return;
        }
        let state = click.current_event_state();
        let flags = (
            state.contains(gdk::ModifierType::CONTROL_MASK),
            state.contains(gdk::ModifierType::SHIFT_MASK),
        );
        row.grab_focus();
        let _ = row.activate_action("listitem.select", Some(&flags.to_variant()));
    });
    body.add_controller(click);
    pending
}

impl Desktop {
    pub(super) fn pane_ui(&self, id: Id, n: usize) -> Option<Rc<PaneUi>> {
        self.ui(id)?.panes.borrow().get(n).cloned()
    }
    pub(super) fn build_pane(&self, id: Id, n: usize) -> Rc<PaneUi> {
        let root = column(0);
        root.set_hexpand(true);
        root.add_css_class("pane");
        let tabs = row(3);
        let tabs_scroll = gtk::ScrolledWindow::builder()
            .child(&tabs)
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .build();
        let strip = row(4);
        strip.add_css_class("tab-strip");
        strip.append(&tabs_scroll);
        strip.append(&tool(
            "list-add-symbolic",
            "新建标签页  Ctrl+T",
            self.action(move |app| {
                app.focus_pane(id, n);
                app.new_tab(id, Place::Home)
            }),
        ));
        root.append(&strip);
        let bar = row(3);
        bar.add_css_class("pathbar");
        let nav = |name: &str, tip: &str, direction: i32| {
            tool(
                name,
                tip,
                self.action(move |app| {
                    app.focus_pane(id, n);
                    app.navigate(id, direction)
                }),
            )
        };
        let back = nav("go-previous-symbolic", "后退  Alt+←", -1);
        let forward = nav("go-next-symbolic", "前进  Alt+→", 1);
        let up = nav("go-up-symbolic", "上一级  Alt+↑", 0);
        bar.append(&back);
        bar.append(&forward);
        bar.append(&up);
        let location = gtk::Entry::builder().hexpand(true).width_chars(6).build();
        location.add_css_class("location");
        location.set_tooltip_text(Some("输入本地路径或 file 地址  Ctrl+L"));
        address::bind(self, &location, id, n);
        bar.append(&location);
        let search = gtk::SearchEntry::builder()
            .placeholder_text("搜索当前文件夹及子目录")
            .width_chars(8)
            .hexpand(true)
            .build();
        search.set_search_delay(200);
        search.add_css_class("search");
        search.set_visible(false);
        let weak = self.weak.clone();
        search.connect_search_changed(move |search| {
            if let Some(d) = weak.upgrade() {
                d.search(id, n, search.text().as_str())
            }
        });
        let weak = self.weak.clone();
        search.connect_stop_search(move |_| {
            if let Some(d) = weak.upgrade() {
                d.escape(id, n)
            }
        });
        let refresh = tool(
            "view-refresh-symbolic",
            "刷新  F5",
            self.action(move |d| {
                d.focus_pane(id, n);
                d.refresh(id)
            }),
        );
        bar.append(&refresh);
        bar.append(&tool(
            "system-search-symbolic",
            "按名称搜索  Ctrl+F",
            self.action(move |d| {
                if let Some(p) = d.pane_ui(id, n) {
                    d.focus_pane(id, n);
                    if p.search.is_visible() {
                        d.escape(id, n)
                    } else {
                        p.find()
                    }
                }
            }),
        ));
        root.append(&bar);
        root.append(&search);
        let body = column(0);
        body.set_focusable(true);
        let pending_row = handle_stale_hit(&body);
        let file_drop = self.drop_area(&body, id, n, None);
        body.set_vexpand(true);
        root.append(&body);
        let footer = row(7);
        footer.add_css_class("statusbar");
        let status = short("", "muted");
        let busy = gtk::Spinner::new();
        footer.append(&status);
        footer.append(&busy);
        root.append(&footer);
        let press = gtk::GestureClick::new();
        press.set_button(0);
        press.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = self.weak.clone();
        press.connect_pressed(move |press, _, x, y| {
            if let Some(app) = weak.upgrade() {
                let Some(pane) = app.pane_ui(id, n) else {
                    return;
                };
                // Blank space and tab buttons need not take focus. Don't let
                // keyboard input keep going to the other pane's editor.
                if app.target(id).is_some_and(|t| t.pane != n) {
                    pane.body.grab_focus();
                }
                // A list can move relative to a stationary pointer as the
                // first sorted batches arrive. Decide at capture time where
                // the press started, before the view can start a rubberband.
                if press.current_button() == gdk::BUTTON_PRIMARY
                    && let Some(view) = pane.view.borrow().clone()
                {
                    let blank = row_under_pointer(press, x, y).is_none();
                    view.set_enable_rubberband(blank);
                }
                app.focus_pane(id, n)
            }
        });
        root.add_controller(press.clone());
        let focus = gtk::EventControllerFocus::new();
        let weak = self.weak.clone();
        focus.connect_enter(move |_| {
            if let Some(app) = weak.upgrade() {
                app.focus_pane(id, n)
            }
        });
        root.add_controller(focus);
        Rc::new(PaneUi {
            root,
            tabs,
            tabs_scroll,
            back,
            forward,
            up,
            refresh,
            location,
            search,
            body,
            home_capacities: RefCell::default(),
            press,
            file_drop,
            pending_row,
            status,
            busy,
            selection: RefCell::default(),
            selection_revision: Cell::new(0),
            directory: Cell::default(),
            watch: RefCell::default(),
            manual_refresh: Cell::new(false),
            serial: Cell::new(0),
            task: RefCell::default(),
            view: RefCell::default(),
        })
    }
    pub(super) fn render(&self, id: Id, n: usize) {
        // A close reply for the old page cannot dismiss a newly opened tab.
        if let Some(ui) = self.ui(id) {
            ui.closing.take();
            if self.target(id).is_some_and(|t| t.pane == n) {
                ui.leave_page();
            }
        }
        self.schedule_checkpoint();
        self.render_pane(id, n, false)
    }

    /// Refreshing after a job or a mount event is not a navigation command.
    /// The entry may contain unsubmitted input or a not-yet-debounced search.
    pub(super) fn reload_pane(&self, id: Id, n: usize) {
        self.render_pane(id, n, true)
    }

    fn render_pane(&self, id: Id, n: usize, background: bool) {
        if let Some(w) = self.ui(id) {
            w.binding.cancel_placement();
        }
        let Some(ui) = self.pane_ui(id, n) else {
            return;
        };
        let (tab, active) = {
            let b = self.browser.borrow();
            let Some(w) = b.window(id) else { return };
            let Some(p) = w.panes.get(n) else { return };
            (p.tab().clone(), w.active == n)
        };
        let target = Target {
            window: id,
            pane: n,
            tab: tab.id,
        };
        ui.stop();
        ui.task.replace(Control::default());
        ui.clear_listing();
        let keep_search = background && ui.search.is_visible() && tab.place.path().is_some();
        if !keep_search {
            // Two different tabs may have the same nonempty query. Don't
            // leave a live text selection focused in the incoming page.
            ui.leave_search();
            if ui.search.text().as_str() != tab.query {
                ui.search.set_text(&tab.query)
            }
            if tab.query.is_empty() {
                ui.hide_search();
            } else {
                ui.search.set_visible(true);
            }
        }
        ui.search.set_sensitive(tab.place.path().is_some());
        ui.back.set_sensitive(tab.can_back());
        ui.forward.set_sensitive(tab.can_forward());
        ui.up.set_sensitive(tab.place.parent().is_some());
        ui.location.set_icon_from_icon_name(
            gtk::EntryIconPosition::Primary,
            Some(place_icon(&tab.place)),
        );
        if !background || !ui.editing_location() {
            if active && ui.editing_location() {
                ui.body.grab_focus();
            }
            ui.show_address(&self.display_address(&tab.place));
        }
        ui.status.set_text("");
        self.refresh_tabs(id, n);
        if active {
            self.decorate(id);
            self.highlight_sidebar(id)
        }
        if !self.inventory.borrow().online(&tab.place) {
            ui.content(&message(
                "drive-removable-media-symbolic",
                "原位置离线",
                "原卷已断开，或挂载位置已变化。请核对设备，恢复原挂载状态后刷新。",
            ));
            ui.status.set_text("卷身份未匹配，未访问原路径");
            return;
        }
        match &tab.place {
            Place::Home => {
                self.home_view(id, n, &ui);
                if !background {
                    self.refresh_home_devices();
                }
            }
            _ => self.listing(target, tab, &ui),
        }
    }
    pub(super) fn refresh_tabs(&self, id: Id, n: usize) {
        let Some(ui) = self.pane_ui(id, n) else {
            return;
        };
        let (active_tab, tabs) = {
            let browser = self.browser.borrow();
            let Some(p) = browser.window(id).and_then(|w| w.panes.get(n)) else {
                return;
            };
            (
                p.tab().id,
                p.tabs
                    .iter()
                    .map(|t| (t.id, t.place.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        clear(&ui.tabs);
        for (key, place) in tabs {
            let box_ = row(2);
            box_.set_hexpand(false);
            box_.add_css_class("tab");
            if key == active_tab {
                box_.add_css_class("current")
            }
            let offline = !self.inventory.borrow().online(&place);
            let mut text = self.place_title(&place);
            if offline {
                box_.add_css_class("offline");
                text = format!("离线 · {text}");
            }
            let btn = labeled(
                if offline {
                    "dialog-warning-symbolic"
                } else {
                    place_icon(&place)
                },
                &text,
                self.action(move |d| {
                    d.focus_pane(id, n);
                    d.edit_tab(id, n, Edit::Select(key));
                }),
            );
            btn.set_focus_on_click(false);
            btn.set_width_request(104);
            btn.set_tooltip_text(Some(&self.display_address(&place)));
            if let Some(l) = btn
                .child()
                .and_then(|b| b.last_child())
                .and_downcast::<gtk::Label>()
            {
                l.set_max_width_chars(16);
            }
            box_.append(&btn);
            let x = tool(
                "window-close-symbolic",
                "关闭标签页  Ctrl+W",
                self.action(move |d| {
                    d.edit_tab(id, n, Edit::Close(key));
                }),
            );
            x.set_focus_on_click(false);
            x.add_css_class("tab-close");
            box_.append(&x);
            let middle = gtk::GestureClick::new();
            middle.set_button(2);
            let weak = self.weak.clone();
            middle.connect_pressed(move |_, _, _, _| {
                if let Some(d) = weak.upgrade() {
                    d.edit_tab(id, n, Edit::Close(key));
                }
            });
            box_.add_controller(middle);
            let drag = gtk::DragSource::new();
            drag.set_actions(gdk::DragAction::MOVE);
            drag.connect_prepare(move |_, _, _| {
                Some(gdk::ContentProvider::for_value(&key.to_value()))
            });
            box_.add_controller(drag);
            let drop = gtk::DropTarget::new(u64::static_type(), gdk::DragAction::MOVE);
            let weak = self.weak.clone();
            drop.connect_drop(move |_, v, _, _| {
                let (Some(d), Ok(from)) = (weak.upgrade(), v.get::<u64>()) else {
                    return false;
                };
                d.edit_tab(id, n, Edit::Move(from, key))
            });
            box_.add_controller(drop);
            ui.tabs.append(&box_);
            if key == active_tab {
                let scroll = ui.tabs_scroll.downgrade();
                box_.add_tick_callback(move |widget, _| {
                    if let Some(s) = scroll.upgrade() {
                        let a = s.hadjustment();
                        let x = widget
                            .parent()
                            .and_then(|p| widget.compute_bounds(&p))
                            .map_or(0.0, |bounds| f64::from(bounds.x()));
                        let end = x + widget.width() as f64;
                        if x < a.value() {
                            a.set_value(x)
                        } else if end > a.value() + a.page_size() {
                            a.set_value(end - a.page_size())
                        }
                    }
                    glib::ControlFlow::Break
                });
            }
        }
    }
    fn search(&self, id: Id, n: usize, query: &str) {
        let changed = {
            let mut b = self.browser.borrow_mut();
            let Some(p) = b.window_mut(id).and_then(|w| w.panes.get_mut(n)) else {
                return;
            };
            let t = p.tab_mut();
            if t.query == query || t.place.path().is_none() {
                false
            } else {
                t.query = query.into();
                t.selected.clear();
                true
            }
        };
        if changed {
            self.reload_pane(id, n);
        }
    }
    pub(super) fn restore_address(&self, id: Id, ui: &PaneUi) {
        if let Some(place) = self.active_place(id) {
            ui.show_address(&self.display_address(&place));
        }
    }

    pub(super) fn escape(&self, id: Id, n: usize) {
        let Some(ui) = self.pane_ui(id, n) else {
            return;
        };
        if ui.search.is_visible() {
            ui.hide_search();
            ui.search.set_text("");
            self.search(id, n, "");
        } else if ui.busy.is_spinning() {
            ui.stop_reading();
        } else {
            self.restore_address(id, &ui);
            if let Some(sel) = ui.selection.borrow().as_ref() {
                sel.unselect_all();
            }
        }
        ui.focus_files();
    }
    fn go_to(&self, id: Id, text: &str) {
        let Some(t) = self.target(id) else { return };
        let Some(place) = self.active_place(id) else {
            return;
        };
        if text == self.display_address(&place) {
            self.refresh(id);
            return;
        }
        let path = if text == "~" {
            self.home.clone()
        } else if let Some(rest) = text.strip_prefix("~/") {
            self.home.join(rest)
        } else if text.starts_with("file://") {
            let Some(p) = super::argument(text.as_ref(), None) else {
                self.alert(id, "请输入本机文件地址");
                return;
            };
            p
        } else {
            let raw = PathBuf::from(text);
            if raw.is_absolute() {
                raw
            } else {
                place.path().unwrap_or(&self.home).join(raw)
            }
        };
        let Some(origin) = self.pending_open(id) else {
            return;
        };
        let submitted = text.to_owned();
        self.worker(
            move || {
                if path.is_dir() {
                    path.canonicalize().map(|p| (p, None))
                } else {
                    let parent = path
                        .parent()
                        .ok_or_else(|| std::io::Error::other("无效路径"))?
                        .canonicalize()?;
                    let leaf = path
                        .file_name()
                        .ok_or_else(|| std::io::Error::other("无效路径"))?;
                    let selected = parent.join(leaf);
                    let id = EntryId::read(&selected)?;
                    Ok((parent, Some((selected, Selected::File(id)))))
                }
            },
            move |d, result: std::io::Result<_>| {
                if !origin.current(d)
                    || d.pane_ui(id, t.pane)
                        .is_none_or(|p| p.location.text().as_str() != submitted)
                {
                    return;
                }
                match result {
                    Ok((p, select)) => {
                        let dest = d.inventory.borrow().folder(p);
                        if let Some(tab) = d.browser.borrow_mut().tab_mut(t) {
                            tab.visit(dest);
                            tab.reveal_selection(select.into_iter().collect());
                        }
                        d.render(id, t.pane);
                    }
                    Err(e) => d.alert(id, &format!("无法打开此位置 · {e}")),
                }
            },
        );
    }
    pub(super) fn place_title(&self, place: &Place) -> String {
        match place {
            Place::Label(k) => self
                .catalog
                .borrow()
                .label(*k)
                .map(|l| l.name.clone())
                .unwrap_or_else(|| "已移除的标签".into()),
            _ => place.title(),
        }
    }
    fn display_address(&self, place: &Place) -> String {
        if let Some(path) = place.path() {
            if let Some(s) = sky_harbor::path_text::editable(path.as_os_str()) {
                return s.to_owned();
            }
            return gio::File::for_path(path).uri().into();
        }
        self.place_title(place)
    }
}
fn place_icon(place: &Place) -> &'static str {
    match place {
        Place::Home => "user-home-symbolic",
        Place::Trash => "user-trash-symbolic",
        Place::Directory { .. } => "folder-symbolic",
        Place::Label(_) => "user-bookmarks-symbolic",
    }
}
