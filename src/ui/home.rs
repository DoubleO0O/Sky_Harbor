mod discovery;
use super::{Desktop, Id, pane::PaneUi, widgets::*};
pub(super) use discovery::Discovery;
use gtk::{
    gio,
    glib::{self, UserDirectory as Dir},
    prelude::*,
};
use sky_harbor::{
    catalog::{Cloud, CloudTarget},
    devices::{self, Action, DeviceResult, Inventory, Volume},
    navigation::Place,
};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
};

pub(super) struct Shortcut {
    name: &'static str,
    icon: &'static str,
    style: &'static str,
    path: PathBuf,
}
pub(super) fn shortcuts(home: &Path) -> Vec<Shortcut> {
    let mut items = vec![Shortcut {
        name: "主目录",
        icon: "user-home-symbolic",
        style: "blue",
        path: home.into(),
    }];
    for (dir, default, name, icon, style) in [
        (
            Dir::Desktop,
            "Desktop",
            "桌面",
            "user-desktop-symbolic",
            "indigo",
        ),
        (
            Dir::Downloads,
            "Downloads",
            "下载",
            "folder-download-symbolic",
            "teal",
        ),
        (
            Dir::Documents,
            "Documents",
            "文档",
            "folder-documents-symbolic",
            "blue",
        ),
        (
            Dir::Pictures,
            "Pictures",
            "图片",
            "folder-pictures-symbolic",
            "amber",
        ),
        (Dir::Music, "Music", "音乐", "folder-music-symbolic", "rose"),
        (
            Dir::Videos,
            "Videos",
            "视频",
            "folder-videos-symbolic",
            "indigo",
        ),
    ] {
        let path = glib::user_special_dir(dir).unwrap_or_else(|| home.join(default));
        if path.is_dir() && !items.iter().any(|i| i.path == path) {
            items.push(Shortcut {
                name,
                icon,
                style,
                path,
            })
        }
    }
    items
}
// A window can have several shortcuts to the same place. Keep the full
// place (including its volume), never the displayed name, for each button.
pub(super) struct Sidebar {
    pub root: gtk::Box,
    press: gtk::GestureClick,
    links: RefCell<Vec<(Place, gtk::Button)>>,
}

impl Sidebar {
    pub fn new() -> Self {
        let root = column(3);
        root.add_css_class("sidebar");
        root.set_vexpand(true);
        let press = gtk::GestureClick::new();
        press.set_button(0);
        press.set_propagation_phase(gtk::PropagationPhase::Capture);
        root.add_controller(press.clone());
        Self {
            root,
            press,
            links: RefCell::default(),
        }
    }

    fn has_interaction(&self) -> bool {
        self.press.is_active()
            || self
                .root
                .root()
                .and_then(|root| root.focus())
                .is_some_and(|focus| focus.is_ancestor(&self.root))
    }

    fn highlight(&self, active: Option<&Place>) {
        for (place, button) in self.links.borrow().iter() {
            let selected = Some(place) == active;
            if selected == button.has_css_class("chosen") {
                continue;
            }
            if selected {
                button.add_css_class("chosen");
            } else {
                button.remove_css_class("chosen");
            }
        }
    }
}

fn section(name: &str) -> gtk::Label {
    label(name, "section")
}
fn flow(max: u32) -> gtk::FlowBox {
    gtk::FlowBox::builder()
        .min_children_per_line(1)
        .max_children_per_line(max)
        .selection_mode(gtk::SelectionMode::None)
        .homogeneous(true)
        .column_spacing(10)
        .row_spacing(10)
        .build()
}
fn drive_icon(v: &Volume) -> &'static str {
    if v.removable {
        "drive-removable-media-symbolic"
    } else {
        "drive-harddisk-symbolic"
    }
}
fn drive_name(v: &Volume) -> String {
    if v.mount.as_deref() == Some(Path::new("/")) {
        format!("{}  ·  /", v.name)
    } else {
        v.name.clone()
    }
}

fn drive_state(inv: &Inventory, v: &Volume) -> (Option<Place>, &'static str) {
    let Some(root) = &v.mount else {
        return (None, "未挂载");
    };
    let Some(place) = inv.confirmed_root(v, root) else {
        return (None, "挂载位置待核对");
    };
    (Some(place), if v.readonly { "只读" } else { "已挂载" })
}

// These handles belong to one rendered home page. The inventory index is
// valid only while the layout (including device order and identity) matches.
pub(super) struct DriveCapacity {
    state: &'static str,
    index: usize,
    button: gtk::Button,
    bar: gtk::ProgressBar,
    text: gtk::Label,
}

impl DriveCapacity {
    fn update(&self, v: &Volume, inventory: &Inventory) {
        let measured = v.available.is_some();
        self.bar.set_visible(measured);
        self.text.set_wrap(measured);
        self.text.set_ellipsize(if measured {
            gtk::pango::EllipsizeMode::None
        } else {
            gtk::pango::EllipsizeMode::End
        });
        let detail = if let Some(free) = v.available {
            self.bar.set_fraction(if v.total == 0 {
                0.0
            } else {
                1.0 - free.min(v.total) as f64 / v.total as f64
            });
            format!(
                "{} 可用  /  {}    ·    {}",
                bytes(free),
                bytes(v.total),
                v.fs_type
            )
        } else {
            let hint = if v.mount.is_some() {
                "可用容量未知"
            } else if inventory.can_manage(v) {
                "点击挂载"
            } else {
                "请使用系统磁盘工具"
            };
            format!("{}    ·    {}    ·    {hint}", bytes(v.total), v.fs_type)
        };
        self.text.set_text(&detail);
        self.button.set_tooltip_text(Some(&format!(
            "{} · {}\n{detail}",
            drive_name(v),
            self.state
        )));
    }
}

impl Desktop {
    pub(super) fn watch_devices(&self) {
        let monitor = gio::VolumeMonitor::get();
        let on_change = || self.action(Self::refresh_devices);
        let cb = on_change();
        monitor.connect_drive_connected(move |_, _| cb());
        let cb = on_change();
        monitor.connect_drive_disconnected(move |_, _| cb());
        let cb = on_change();
        monitor.connect_volume_added(move |_, _| cb());
        let cb = on_change();
        monitor.connect_volume_removed(move |_, _| cb());
        let cb = on_change();
        monitor.connect_mount_added(move |_, _| cb());
        let cb = on_change();
        monitor.connect_mount_removed(move |_, _| cb());
        let cb = on_change();
        monitor.connect_mount_changed(move |_, _| cb());
        self.monitor.replace(Some(monitor));
    }
    fn install_inventory(&self, inv: Inventory) {
        let before = self.inventory.replace(inv);
        if before == *self.inventory.borrow() {
            return;
        }
        let same_layout = before.same_layout(&self.inventory.borrow());
        if self.inventory.borrow().available() {
            self.workspace_devices();
        }
        let views: Vec<_> = self
            .browser
            .borrow()
            .windows
            .iter()
            .map(|w| {
                (
                    w.id,
                    w.panes
                        .iter()
                        .map(|p| {
                            let inv = self.inventory.borrow();
                            let affected = p
                                .tabs
                                .iter()
                                .any(|t| before.online(&t.place) != inv.online(&t.place));
                            (p.tab().place.clone(), affected)
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        for (id, places) in views {
            if let Some(ui) = self.ui(id)
                && let Some(viewer) = ui.preview.borrow().as_ref()
                && !self.inventory.borrow().online(&viewer.place)
            {
                viewer.invalidated()
            }
            // Replacing a pressed button cancels its click before release.
            // Capacity-only changes need neither new actions nor new panes.
            if !same_layout {
                self.refresh_sidebar(id);
            }
            for (n, (place, affected)) in places.iter().enumerate() {
                let home = matches!(place, Place::Home);
                if home
                    && same_layout
                    && let Some(pane) = self.pane_ui(id, n)
                {
                    let inv = self.inventory.borrow();
                    for card in pane.home_capacities.borrow().iter() {
                        if let (Some(old), Some(current)) =
                            (before.volumes.get(card.index), inv.volumes.get(card.index))
                            && (old.total != current.total || old.available != current.available)
                            && card.button.is_ancestor(&pane.body)
                        {
                            card.update(current, &inv);
                        }
                    }
                }
                if (home && !same_layout)
                    || before.online(place) != self.inventory.borrow().online(place)
                {
                    self.reload_pane(id, n)
                } else if *affected {
                    self.refresh_tabs(id, n)
                }
            }
        }
    }
    fn drive(&self, id: Id, v: &Volume, eject: bool) {
        let (Some(ui), Some(d)) = (self.ui(id), self.weak.upgrade()) else {
            return;
        };
        if self.discovery.operating.borrow().contains(&v.drive) {
            self.alert(id, "此设备已有操作正在进行，请稍候");
            return;
        }
        let Some(origin) = self.pending_open(id) else {
            return;
        };
        if !eject && let Some(root) = v.mount.clone() {
            let expected = v.clone();
            glib::spawn_future_local(async move {
                let verified = d.verify_devices().await;
                if !origin.current(&d) {
                    return;
                }
                let place = d.inventory.borrow().confirmed_root(&expected, &root);
                if verified && let Some(place) = place {
                    d.visit(id, place);
                } else {
                    d.alert(id, "挂载点已变化或无法核对，请刷新后重试");
                }
            });
            return;
        }
        if !v.removable {
            self.alert(id, "请使用系统磁盘工具挂载此卷");
            return;
        }
        if !self.inventory.borrow().can_manage(v) {
            self.alert(
                id,
                "无法唯一核对可移动卷，或设备含有系统挂载点。请先检查设备。",
            );
            return;
        }
        let expected = v.clone();
        self.discovery
            .operating
            .borrow_mut()
            .insert(v.drive.clone());
        self.alert(
            id,
            if eject {
                "正在请求安全移除…"
            } else {
                "正在挂载…"
            },
        );
        let owner = Rc::downgrade(&ui);
        let guard = self.app.hold();
        glib::spawn_future_local(async move {
            let op = if eject { Action::Eject } else { Action::Mount };
            let device = expected.clone();
            let result = gio::spawn_blocking(move || devices::operate(&device, op)).await;
            let confirmed = d.verify_devices().await;
            d.discovery.operating.borrow_mut().remove(&expected.drive);
            if !owner
                .upgrade()
                .is_some_and(|ui| d.ui(id).is_some_and(|w| Rc::ptr_eq(&w, &ui)))
            {
                return;
            }
            match result {
                Ok(Ok(DeviceResult::Mounted(path))) => {
                    let place = d.inventory.borrow().confirmed_root(&expected, &path);
                    if confirmed && let Some(place) = place {
                        d.alert(id, "已挂载设备");
                        if origin.current(&d) {
                            d.visit(id, place)
                        }
                    } else {
                        d.alert(id, "尚未确认挂载点，请刷新设备")
                    }
                }
                Ok(Ok(DeviceResult::SafeToRemove | DeviceResult::UnmountedOnly))
                    if !confirmed || !d.inventory.borrow().detached(&expected) =>
                {
                    d.alert(id, "无法确认设备已卸载，请核对挂载状态后再拔出");
                }
                Ok(Ok(DeviceResult::SafeToRemove)) => d.alert(id, "设备已安全移除"),
                Ok(Ok(DeviceResult::UnmountedOnly)) => d.alert(id, "卷已卸载，未确认设备已断电"),
                Ok(Err(e)) => d.alert(id, &e.to_string()),
                Err(_) => d.alert(id, "设备任务意外停止，请检查设备状态"),
            }
            drop(guard);
        });
    }
    fn eject(&self, id: Id, v: Volume) -> gtk::Button {
        tool(
            "media-eject-symbolic",
            "安全移除设备",
            self.action(move |d| d.drive(id, &v, true)),
        )
    }
    fn shortcut(&self, id: Id, name: &str, img: &str, place: Place) -> gtk::Button {
        let selected = self.active_place(id).as_ref() == Some(&place);
        let btn = labeled(img, name, self.action(move |d| d.visit(id, place.clone())));
        btn.add_css_class("side-button");
        if selected {
            btn.add_css_class("chosen")
        }
        btn
    }

    // A release after switching tabs or panes must not navigate the new
    // page. Rebuild during an interaction to cancel the old button as before.
    pub(super) fn highlight_sidebar(&self, id: Id) {
        let Some(ui) = self.ui(id) else { return };
        if ui.sidebar.has_interaction() {
            self.refresh_sidebar(id);
        } else {
            ui.sidebar.highlight(self.active_place(id).as_ref());
        }
    }

    pub(super) fn refresh_sidebars(&self) {
        let ids: Vec<_> = self.windows.borrow().keys().copied().collect();
        for id in ids {
            self.refresh_sidebar(id);
        }
    }

    pub(super) fn refresh_sidebar(&self, id: Id) {
        let Some(ui) = self.ui(id) else { return };
        let side = &ui.sidebar.root;
        ui.sidebar.links.take();
        clear(side);
        let mut links = Vec::new();
        let mut shortcut = |name: &str, img: &str, place: Place| {
            let btn = self.shortcut(id, name, img, place.clone());
            side.append(&btn);
            links.push((place, btn));
        };
        shortcut("首页", "go-home-symbolic", Place::Home);
        let inv = self.inventory.borrow();
        for s in self.common.borrow().iter().take(5) {
            shortcut(s.name, s.icon, inv.folder(&s.path));
        }
        shortcut("回收站", "user-trash-symbolic", Place::Trash);
        side.append(&section("存储设备"));
        for v in &inv.volumes {
            let line = row(1);
            let v1 = v.clone();
            let b = labeled(
                drive_icon(v),
                &v.name,
                self.action(move |d| d.drive(id, &v1, false)),
            );
            b.set_hexpand(true);
            b.add_css_class("side-button");
            let (target, state) = drive_state(&inv, v);
            let hint = if let (Some(place), Some(root)) = (target, &v.mount) {
                links.push((place, b.clone()));
                printable(root)
            } else {
                b.add_css_class("unmounted");
                state.to_owned()
            };
            b.set_tooltip_text(Some(&format!("{} · {hint}", v.name)));
            line.append(&b);
            if inv.can_manage(v) && v.mount.is_some() {
                line.append(&self.eject(id, v.clone()))
            }
            side.append(&line);
        }
        let labels = self.browser.borrow().labels_expanded;
        let head = labeled(
            if labels {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            },
            "彩色标签",
            self.action(move |d| {
                d.browser.borrow_mut().labels_expanded = !labels;
                d.schedule_checkpoint();
                d.refresh_sidebars()
            }),
        );
        head.add_css_class("fold");
        let label_head = row(3);
        head.set_hexpand(true);
        label_head.append(&head);
        let edit = tool(
            "document-edit-symbolic",
            "新建、编辑或删除标签",
            self.action(move |d| d.manage_labels(id)),
        );
        edit.add_css_class("fold");
        label_head.append(&edit);
        side.append(&label_head);
        let catalog = self.catalog.borrow();
        if labels {
            for tag in &catalog.labels {
                let k = tag.id;
                let btn = flat(
                    &tag.name,
                    self.action(move |d| d.visit(id, Place::Label(k))),
                );
                let line = row(10);
                let dot = label("", "tag-dot");
                dot.set_markup(&format!(
                    "<span foreground=\"{}\">●</span>",
                    tag.color.hex()
                ));
                line.append(&dot);
                line.append(&short(&tag.name, ""));
                btn.set_child(Some(&line));
                btn.add_css_class("side-button");
                side.append(&btn);
                links.push((Place::Label(k), btn));
            }
        }
        side.append(&section("云端位置"));
        for item in &catalog.clouds {
            let line = row(1);
            let target = item.clone();
            let b = labeled(
                cloud_icon(&target.target),
                &item.name,
                self.action(move |d| d.open_cloud(id, &target)),
            );
            b.add_css_class("side-button");
            b.set_hexpand(true);
            b.set_tooltip_text(Some(&cloud_address(item)));
            line.append(&b);
            let saved = item.clone();
            line.append(&tool(
                "list-remove-symbolic",
                "移除入口，保留文件",
                self.action(move |d| d.remove_cloud(id, saved.clone())),
            ));
            side.append(&line);
        }
        let add = labeled(
            "list-add-symbolic",
            "添加位置",
            self.action(move |d| d.add_cloud(id)),
        );
        add.add_css_class("side-button");
        side.append(&add);
        ui.sidebar.links.replace(links);
        ui.sidebar.highlight(self.active_place(id).as_ref());
    }
    pub(super) fn home_view(&self, id: Id, n: usize, ui: &Rc<PaneUi>) {
        let page = column(10);
        page.add_css_class("home");
        let head = row(10);
        head.append(&short("首页", "headline"));
        if self.previous.borrow().is_some() || self.has_workspace() {
            let resume = labeled(
                "document-open-recent-symbolic",
                if self.has_workspace() {
                    "继续上次工作台"
                } else {
                    "继续上次"
                },
                self.action(|d| {
                    if d.has_workspace() {
                        d.continue_workspace()
                    } else {
                        d.resume()
                    }
                }),
            );
            resume.add_css_class("quiet-action");
            resume.set_hexpand(false);
            resume.set_halign(gtk::Align::End);
            head.append(&resume)
        }
        page.append(&head);
        page.append(&label("常用文件夹", "subhead"));
        let folders = flow(6);
        let inv = self.inventory.borrow();
        for s in self.common.borrow().iter().skip(1) {
            let place = inv.folder(&s.path);
            let b = flat(
                &printable(&s.path),
                self.action(move |d| {
                    d.focus_pane(id, n);
                    d.visit(id, place.clone())
                }),
            );
            let inner = row(10);
            let img = icon(s.icon, 23);
            img.add_css_class("tile-icon");
            img.add_css_class(s.style);
            inner.append(&img);
            inner.append(&short(s.name, "tile-name"));
            b.set_child(Some(&inner));
            b.add_css_class("folder-tile");
            b.set_width_request(120);
            folders.append(&b)
        }
        if folders.first_child().is_none() {
            folders.append(&self.shortcut(
                id,
                "主目录",
                "user-home-symbolic",
                inv.folder(&self.home),
            ));
        }
        page.append(&folders);
        let mut capacities = Vec::with_capacity(inv.volumes.len());
        let mut mounted = 0;
        let mut pending = 0;
        for external in [false, true] {
            page.append(&label(
                if external {
                    "U 盘与移动设备"
                } else {
                    "本机存储"
                },
                "subhead",
            ));
            let drives = flow(2);
            for (index, v) in inv
                .volumes
                .iter()
                .enumerate()
                .filter(|(_, v)| v.removable == external)
            {
                let card = row(4);
                card.add_css_class("drive-card");
                let v1 = v.clone();
                let b = flat(
                    &drive_name(v),
                    self.action(move |d| {
                        d.focus_pane(id, n);
                        d.drive(id, &v1, false)
                    }),
                );
                b.set_hexpand(true);
                let content = row(14);
                let img = icon(drive_icon(v), 28);
                img.add_css_class(if external { "teal" } else { "blue" });
                img.add_css_class("tile-icon");
                content.append(&img);
                let info = column(7);
                let top = row(5);
                top.append(&short(&drive_name(v), "tile-name"));
                let (place, state) = drive_state(&inv, v);
                top.append(&label(
                    state,
                    if place.is_some() { "online" } else { "muted" },
                ));
                if place.is_some() {
                    mounted += 1;
                } else if v.mount.is_some() {
                    pending += 1;
                }
                info.append(&top);
                let capacity = DriveCapacity {
                    state,
                    index,
                    button: b.clone(),
                    bar: gtk::ProgressBar::new(),
                    text: label("", "small"),
                };
                if external {
                    capacity.bar.add_css_class("external")
                }
                capacity.text.set_hexpand(true);
                capacity.text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                capacity.text.set_max_width_chars(36);
                capacity.update(v, &inv);
                info.append(&capacity.bar);
                info.append(&capacity.text);
                capacities.push(capacity);
                content.append(&info);
                b.set_child(Some(&content));
                card.append(&b);
                if inv.can_manage(v) && v.mount.is_some() {
                    card.append(&self.eject(id, v.clone()))
                }
                card.set_width_request(
                    if ui.root.has_css_class("compact") || ui.root.has_css_class("narrow") {
                        245
                    } else {
                        285
                    },
                );
                drives.append(&card);
            }
            if drives.first_child().is_none() {
                page.append(&label(
                    if external {
                        "尚未连接移动设备"
                    } else {
                        "没有可显示的卷，请刷新设备"
                    },
                    "muted",
                ))
            } else {
                page.append(&drives)
            }
        }
        page.append(&label("云端位置", "subhead"));
        let cloud = flow(3);
        for entry in &self.catalog.borrow().clouds {
            let target = entry.clone();
            let btn = labeled(
                cloud_icon(&target.target),
                &entry.name,
                self.action(move |d| {
                    d.focus_pane(id, n);
                    d.open_cloud(id, &target)
                }),
            );
            btn.set_tooltip_text(Some(&cloud_address(entry)));
            btn.add_css_class("folder-tile");
            cloud.append(&btn)
        }
        let add = labeled(
            "list-add-symbolic",
            "添加网页或挂载目录",
            self.action(move |d| d.add_cloud(id)),
        );
        add.add_css_class("add-location");
        add.set_width_request(180);
        cloud.append(&add);
        page.append(&cloud);
        let mut status = format!("已挂载 {mounted} 个卷");
        if pending > 0 {
            status.push_str(&format!("  ·  {pending} 个位置待核对"));
        }
        ui.status.set_text(&status);
        ui.content(&scroll(&page));
        ui.home_capacities.replace(capacities);
    }
    fn open_cloud(&self, id: Id, entry: &Cloud) {
        match &entry.target {
            CloudTarget::Mounted(_) => {
                let saved = entry.clone();
                let Some(origin) = self.pending_open(id) else {
                    return;
                };
                self.worker(
                    move || saved.mounted_place(&Inventory::discover()?),
                    move |d, result| {
                        if !origin.current(d) {
                            return;
                        }
                        match result {
                            Ok(place) if d.inventory.borrow().online(&place) => d.visit(id, place),
                            Ok(_) => d.alert(id, "卷状态已变化，请刷新后重试"),
                            Err(e) => d.alert(id, &e.to_string()),
                        }
                    },
                );
            }
            CloudTarget::Website(url) => self.launch(id, url),
        }
    }
    fn remove_cloud(&self, id: Id, entry: Cloud) {
        let Some(w) = self.ui(id) else { return };
        let body = column(10);
        body.add_css_class("form");
        body.append(&label("从云端位置移除此入口？", "subhead"));
        let item = label(&format!("{}\n{}", entry.name, cloud_address(&entry)), "");
        item.set_max_width_chars(42);
        item.set_wrap(true);
        item.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        body.append(&item);
        body.append(&label("文件、目录和挂载状态都会保留。", "small"));
        let weak = self.weak.clone();
        ask(
            &w,
            "移除入口",
            &body,
            &["取消", "移除入口"],
            0,
            move |choice| {
                if choice == Some(1)
                    && let Some(d) = weak.upgrade()
                {
                    d.update_catalog(id, "已移除入口", move |c| c.remove_cloud(&entry))
                }
            },
        );
    }
    pub(super) fn launch(&self, id: Id, uri: &str) {
        let weak = self.weak.clone();
        let context = self.renderer.launch_context();
        let task = gio::AppInfo::launch_default_for_uri_future(uri, context.as_ref());
        glib::spawn_future_local(async move {
            if task.await.is_err()
                && let Some(d) = weak.upgrade()
            {
                d.alert(id, "没有可用的默认应用，或应用无法打开此项")
            }
        });
    }
    fn add_cloud(&self, id: Id) {
        let Some(w) = self.ui(id) else { return };
        let body = column(12);
        body.add_css_class("form");
        let name = gtk::Entry::builder().placeholder_text("名称").build();
        let target = gtk::Entry::builder()
            .placeholder_text("https://… 或已挂载的绝对路径")
            .build();
        body.append(&name);
        body.append(&target);
        let note = label("此处只保存入口，登录与同步由外部服务负责。", "small");
        note.set_wrap(true);
        body.append(&note);
        name.set_activates_default(true);
        target.set_activates_default(true);
        let weak = self.weak.clone();
        ask(
            &w,
            "添加云端位置",
            &body,
            &["取消", "添加"],
            1,
            move |res| {
                if res == Some(1)
                    && let Some(d) = weak.upgrade()
                {
                    let name = name.text().to_string();
                    let dest = CloudTarget::from_input(&target.text());
                    d.update_catalog(id, "已添加云端位置", move |c| {
                        c.add_cloud(&name, dest)
                    });
                }
            },
        );
    }
    pub(super) fn redraw_all(&self) {
        let ids: Vec<_> = self.windows.borrow().keys().copied().collect();
        for id in ids {
            self.show(id)
        }
    }
}
fn cloud_icon(target: &CloudTarget) -> &'static str {
    match target {
        CloudTarget::Mounted(_) => "folder-remote-symbolic",
        CloudTarget::Website(_) => "web-browser-symbolic",
    }
}
fn cloud_address(entry: &Cloud) -> String {
    match &entry.target {
        CloudTarget::Mounted(path) => printable(path),
        CloudTarget::Website(url) => url.clone(),
    }
}

#[cfg(test)]
mod sidebar_tests {
    use super::*;
    use sky_harbor::navigation::VolumeRef;

    #[test]
    fn overlapping_device_cards_have_no_sidebar_target_or_online_badge() {
        let inv = Inventory::parse(br#"{"blockdevices":[
            {"path":"/dev/sdb","type":"disk","tran":"usb","uuid":"one","fstype":"ext4","mountpoints":["/dock"]},
            {"path":"/dev/sdc","type":"disk","tran":"usb","uuid":"two","fstype":"ext4","mountpoints":["/dock"]}
        ]}"#).unwrap();
        assert_eq!(inv.volumes.len(), 2);
        for v in &inv.volumes {
            assert_eq!(drive_state(&inv, v), (None, "挂载位置待核对"));
            assert!(!inv.can_manage(v));
        }
        let mut clear = inv;
        clear.volumes.pop();
        let v = &clear.volumes[0];
        assert_eq!(
            drive_state(&clear, v),
            (Some(clear.folder("/dock")), "已挂载")
        );
        assert!(clear.can_manage(v));
    }

    #[test]
    #[ignore = "requires a dedicated graphical GTK session"]
    fn navigation_keeps_sidebar_links_bound_to_their_volume_and_window() {
        gtk::init().expect("test requires a graphical session");
        let window = gtk::Window::new();
        let sidebar = Sidebar::new();
        window.set_child(Some(&sidebar.root));
        let mounted = |uuid: &str| Place::Directory {
            path: "/synthetic/dock".into(),
            volume: Some(VolumeRef {
                uuid: uuid.into(),
                root: "/synthetic/dock".into(),
            }),
        };
        let buttons = [
            mounted("first"),
            mounted("first"),
            mounted("second"),
            Place::Label(4),
            Place::Home,
            Place::Trash,
        ]
        .map(|place| {
            let button = gtk::Button::new();
            sidebar.root.append(&button);
            (place, button)
        });
        sidebar.links.replace(buttons.to_vec());
        let selected = || {
            buttons
                .iter()
                .enumerate()
                .filter_map(|(index, (_, button))| button.has_css_class("chosen").then_some(index))
                .collect::<Vec<_>>()
        };
        sidebar.highlight(Some(&mounted("first")));
        assert_eq!(selected(), [0, 1]);
        sidebar.highlight(Some(&mounted("second")));
        assert_eq!(selected(), [2]);
        sidebar.highlight(Some(&Place::folder("/synthetic/dock")));
        assert!(selected().is_empty());
        sidebar.highlight(Some(&Place::Label(4)));
        assert_eq!(selected(), [3]);
        sidebar.highlight(Some(&Place::Home));
        assert_eq!(selected(), [4]);
        sidebar.highlight(Some(&Place::Trash));
        assert_eq!(selected(), [5]);
        sidebar.highlight(None);
        assert!(selected().is_empty());
        assert!(buttons.iter().all(|(_, b)| b.is_ancestor(&sidebar.root)));
        window.set_visible(true);
        assert!(buttons[1].1.grab_focus());
        assert!(sidebar.has_interaction());
        sidebar.root.root().unwrap().set_focus(gtk::Widget::NONE);
        assert!(!sidebar.has_interaction());
        window.destroy();
    }
}
