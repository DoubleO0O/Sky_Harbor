//! GTK is the sole owner of widgets and the in-memory browser. Workers only
//! receive owned inputs and must not borrow a GTK object across a thread.
mod accent;
mod activity;
mod clipboard;
mod commands;
mod file_manager;
mod home;
mod labels;
mod listing;
mod mirror;
mod pane;
mod panels;
mod reader;
mod renderer;
mod session;
mod tabs;
mod thumbnails;
mod viewer;
mod widgets;
mod window;

use gtk::{gio, glib, prelude::*};
use sky_harbor::{
    catalog::Catalog,
    devices::Inventory,
    fs_ops::trash::Trash,
    integration::workspace::Snapshot,
    navigation::{Browser, Locations, Place, Target, WindowId},
    storage,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    ffi::OsStr,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
};
use window::WindowUi;

const APP_ID: &str = "io.github.DoubleO0O.SkyHarbor";
type Id = WindowId;

#[derive(Default)]
struct Request {
    paths: Vec<PathBuf>,
    new_window: bool,
    mode: Mode,
    invalid: usize,
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Mode {
    #[default]
    Open,
    Select,
    Folders,
    Properties,
}

struct Desktop {
    weak: Weak<Self>,
    reader: reader::Reader,
    renderer: renderer::Renderer,
    app: gtk::Application,
    browser: RefCell<Browser>,
    windows: RefCell<BTreeMap<Id, Rc<WindowUi>>>,
    previous: RefCell<Option<Browser>>,
    catalog: RefCell<Catalog>,
    editing_catalog: Cell<bool>,
    inventory: RefCell<Inventory>,
    catalog_path: PathBuf,
    session_path: PathBuf,
    home: PathBuf,
    common: RefCell<Vec<home::Shortcut>>,
    monitor: RefCell<Option<gio::VolumeMonitor>>,
    manager: RefCell<Option<file_manager::Service>>,
    mirror: mirror::Bridge,
    activation: RefCell<Option<gio::ApplicationHoldGuard>>,
    discovery: home::Discovery,
    trash: Trash,
    queue: RefCell<activity::Queue>,
    clipboard: RefCell<Option<clipboard::Offer>>,
    clipboard_requests: clipboard::Requests,
    drag: RefCell<Option<clipboard::Offer>>,
    thumbnails: RefCell<thumbnails::Pool>,
    ready: Cell<bool>,
    requests: RefCell<VecDeque<Request>>,
    routing: Cell<bool>,
    boot_notice: RefCell<Option<String>>,
    checkpoint: Cell<Option<glib::SourceId>>,
    saving: Cell<bool>,
    next_save: RefCell<Option<Browser>>,
}
pub fn run() -> glib::ExitCode {
    let renderer = renderer::Renderer::prepare();
    let (Ok(home), Ok(data)) = (storage::home(), storage::data_dir()) else {
        eprintln!("Sky Harbor 需要有效的当前用户主目录");
        return glib::ExitCode::FAILURE;
    };
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    let desktop = Rc::new_cyclic(|weak| Desktop {
        weak: weak.clone(),
        reader: reader::Reader::default(),
        renderer,
        app: app.clone(),
        browser: RefCell::default(),
        previous: RefCell::default(),
        windows: RefCell::default(),
        catalog: RefCell::default(),
        editing_catalog: Cell::new(false),
        inventory: RefCell::default(),
        catalog_path: data.join("sky-harbor/catalog.json"),
        session_path: data.join("sky-harbor/session.json"),
        home,
        common: RefCell::default(),
        monitor: RefCell::default(),
        manager: RefCell::default(),
        mirror: mirror::Bridge::new(),
        activation: RefCell::default(),
        discovery: home::Discovery::default(),
        trash: Trash::in_data_dir(&data),
        queue: RefCell::default(),
        clipboard: RefCell::default(),
        clipboard_requests: clipboard::Requests::default(),
        drag: RefCell::default(),
        thumbnails: RefCell::default(),
        ready: Cell::new(false),
        requests: RefCell::default(),
        routing: Cell::new(false),
        boot_notice: RefCell::default(),
        checkpoint: Cell::new(None),
        saving: Cell::new(false),
        next_save: RefCell::default(),
    });
    let weak = desktop.weak.clone();
    app.connect_startup(move |_| {
        if let Some(d) = weak.upgrade() {
            d.start()
        }
    });
    let weak = desktop.weak.clone();
    app.connect_command_line(move |_, cmd| {
        let mut req = Request::default();
        let mut serve = false;
        let mut parse = true;
        for arg in cmd.arguments().into_iter().skip(1) {
            if parse && arg == "--" {
                parse = false;
                continue;
            }
            if parse && arg == "--new-window" {
                req.new_window = true;
                continue;
            }
            if parse && arg == "--file-manager" {
                serve = true;
                continue;
            }
            if parse && arg == "--select" {
                req.mode = Mode::Select;
                continue;
            }
            if parse && arg == "--folders" {
                req.mode = Mode::Folders;
                continue;
            }
            if parse && arg.as_encoded_bytes().starts_with(b"-") {
                eprintln!(
                    "用法：sky-harbor [--file-manager] [--new-window] [--select | --folders] [--] [文件或目录…]"
                );
                return glib::ExitCode::from(if arg == "--help" { 0 } else { 2 });
            }
            if req.paths.len() >= 512 {
                req.invalid += 1;
                continue;
            }
            if let Some(path) = argument(&arg, cmd.cwd().as_deref()) {
                req.paths.push(path)
            } else {
                req.invalid += 1
            }
        }
        if let Some(d) = weak.upgrade() {
            if serve {
                if d.enable_service().is_err() {
                    eprintln!("无法注册本用户会话中的文件定位接口");
                    return glib::ExitCode::FAILURE;
                }
                if req.paths.is_empty() && !req.new_window {
                    return glib::ExitCode::SUCCESS;
                }
            }
            d.enqueue(req)
        }
        glib::ExitCode::SUCCESS
    });
    let weak = desktop.weak.clone();
    app.connect_activate(move |_| {
        if let Some(d) = weak.upgrade() {
            d.enqueue(Request::default())
        }
    });
    let args: Vec<_> = std::env::args_os()
        .map(|arg| {
            arg.into_string()
                .unwrap_or_else(|raw| gio::File::for_path(PathBuf::from(raw)).uri().into())
        })
        .collect();
    let result = app.run_with_args(&args);
    desktop.manager.take();
    drop(desktop);
    result
}
fn argument(value: &OsStr, cwd: Option<&Path>) -> Option<PathBuf> {
    if let Some(uri) = value.to_str().filter(|s| s.contains("://")) {
        let (path, host) = glib::filename_from_uri(uri).ok()?;
        if host.is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("localhost")) {
            return None;
        }
        return Some(path);
    }
    if Path::new(value).is_absolute() {
        Some(value.into())
    } else {
        Some(cwd?.join(value))
    }
}
impl Desktop {
    fn action<F: Fn(&Self) + 'static>(&self, f: F) -> impl Fn() + 'static + use<F> {
        let weak = self.weak.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                f(&app)
            }
        }
    }
    fn worker<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&Self, T) + 'static,
    ) {
        self.worker_result(work, move |app, result| match result {
            Ok(x) => done(app, x),
            Err(_) => app.alert_active("后台任务意外停止，请检查结果后再试"),
        });
    }
    fn worker_result<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&Self, std::thread::Result<T>) + 'static,
    ) {
        let guard = self.app.hold();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(work).await;
            if let Some(app) = weak.upgrade() {
                done(&app, result);
            }
            drop(guard);
        });
    }
    fn start(&self) {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(include_str!("style.css"));
        if let Some(display) = gtk::gdk::Display::default() {
            accent::install(&display);
            let weak = self.weak.clone();
            display.clipboard().connect_changed(move |clipboard| {
                if let Some(d) = weak.upgrade() {
                    d.clipboard_requests.invalidate();
                    d.clipboard.borrow_mut().take_if(|offer| {
                        !clipboard.is_local()
                            || clipboard.content().as_ref() != Some(&offer.content)
                    });
                    d.dismiss_clipboard_hints();
                }
            });
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        gtk::Window::set_default_icon_name(APP_ID);
        let path = self.catalog_path.clone();
        let session = self.session_path.clone();
        let workspace = self.workspace_path();
        let home = self.home.clone();
        // Load saved state independently of removable device discovery.
        self.watch_devices();
        self.refresh_devices();
        self.worker(
            move || {
                (
                    Browser::restore(&session),
                    Catalog::load(&path),
                    home::shortcuts(&home),
                    Snapshot::load(&workspace),
                )
            },
            |app, (browser, catalog, common, workspace)| {
                app.common.replace(common);
                if browser.is_err() || catalog.is_err() || workspace.is_err() {
                    app.boot_notice.replace(Some(
                        "本地状态损坏或版本不符，已保留原副本。请检查应用数据目录。".into(),
                    ));
                }
                if let Ok(Some(saved)) = workspace {
                    app.set_workspace(saved);
                }
                if let Ok(previous) = browser {
                    let mut current = app.browser.borrow_mut();
                    current.resume_on_launch = previous.resume_on_launch;
                    current.mirror_locate = previous.mirror_locate;
                    current.labels_expanded = previous.labels_expanded;
                    if !previous.windows.is_empty() {
                        app.previous.replace(Some(previous));
                    }
                }
                if let Ok(c) = catalog {
                    app.catalog.replace(c);
                }
                app.device_startup();
            },
        );
    }
    fn enqueue(&self, r: Request) {
        self.activation.take();
        self.requests.borrow_mut().push_back(r);
        self.route()
    }
    fn route(&self) {
        if !self.ready.get() || self.routing.get() {
            return;
        }
        let req = self.requests.borrow_mut().pop_front();
        let Some(req) = req else { return };
        self.routing.set(true);
        if req.paths.is_empty() {
            self.deliver(req, Locations::default());
            return;
        }
        self.worker(
            move || {
                let mut folders = vec![];
                let mut files = vec![];
                let mut bad = vec![];
                for p in &req.paths {
                    if req.mode == Mode::Folders || (req.mode == Mode::Open && p.is_dir()) {
                        match p.canonicalize() {
                            Ok(v) => folders.push(v),
                            Err(_) => bad.push(p.clone()),
                        }
                    } else if let (Some(parent), Some(leaf)) = (p.parent(), p.file_name()) {
                        match parent.canonicalize() {
                            Ok(v) => files.push(v.join(leaf)),
                            Err(_) => bad.push(p.clone()),
                        }
                    } else {
                        bad.push(p.clone())
                    }
                }
                let mut loc = Locations::inspect(folders, true);
                let mut selected = Locations::inspect(files, false);
                loc.groups.append(&mut selected.groups);
                loc.missing.append(&mut selected.missing);
                loc.missing.append(&mut bad);
                (req, loc)
            },
            |d, (req, loc)| d.deliver(req, loc),
        );
    }
    fn deliver(&self, req: Request, loc: Locations) {
        let missing = loc.missing.len() + req.invalid;
        let other_slot = !loc.groups.is_empty()
            && !req.new_window
            && matches!(req.mode, Mode::Select | Mode::Folders)
            && self.browser.borrow().mirror_locate;
        let first = self.browser.borrow().windows.is_empty();
        let automatic = first
            && !req.new_window
            && self.browser.borrow().resume_on_launch
            && self.inventory.borrow().available();
        let restore_workspace =
            automatic && loc.groups.is_empty() && missing == 0 && self.has_workspace();
        let mut changed = std::collections::BTreeSet::new();
        let mut properties = Vec::new();
        if loc.groups.is_empty() {
            if automatic && missing == 0 && self.previous.borrow().is_some() && !restore_workspace {
                self.resume()
            } else if (first && missing == 0) || (req.new_window && req.paths.is_empty()) {
                let id = self.browser.borrow_mut().new_window(Place::Home).window;
                changed.insert(id);
            }
        } else {
            let mut browser = self.browser.borrow_mut();
            let mut explicit = None;
            for (path, selection) in loc.groups {
                if req.mode == Mode::Properties {
                    properties.extend(selection.iter().map(|(p, s)| (p.clone(), s.entry())));
                }
                let place = self.inventory.borrow().folder(path);
                let target = if req.new_window {
                    let t = if let Some(id) = explicit {
                        browser.new_tab(id, place).expect("request owns the window")
                    } else {
                        browser.new_window(place)
                    };
                    explicit = Some(t.window);
                    if let Some(tab) = browser.tab_mut(t) {
                        tab.reveal_selection(selection);
                    }
                    t
                } else {
                    browser.locate(place, selection)
                };
                changed.insert(target.window);
            }
        }
        for id in changed {
            self.show_window(id, !other_slot)
        }
        let active = self.browser.borrow().active;
        if let Some(id) = active
            && let Some(w) = self.ui(id)
        {
            if other_slot {
                self.mirror_window(id, mirror::Intent::Locate);
            } else {
                w.win.present();
            }
            if let Some(n) = self.boot_notice.take() {
                self.alert(id, &n)
            }
            if missing > 0 {
                self.alert(
                    id,
                    &format!("{missing} 个位置不存在、不可访问或不是本地文件"),
                )
            }
            if !properties.is_empty() {
                self.properties(id, properties);
            }
        } else if missing > 0 {
            eprintln!("Sky Harbor：{missing} 个位置不存在、不可访问或不是本地文件");
        }
        if restore_workspace {
            self.continue_workspace()
        }
        self.routing.set(false);
        self.route();
    }
    fn resume(&self) {
        if self.workspace_busy() {
            self.alert_active("请等待当前工作台操作完成");
            return;
        }
        if self.queue.borrow().busy() {
            self.alert_busy_queue("请先完成或取消当前文件任务");
            return;
        }
        let Some(mut previous) = self.previous.take() else {
            self.alert_active("没有上一次本地会话");
            return;
        };
        let home = {
            let b = self.browser.borrow();
            if !b.windows.is_empty() && !b.only_home() {
                self.previous.replace(Some(previous));
                self.alert_active("为保留当前标签页，请在仅打开首页时继续上次会话");
                return;
            }
            previous.resume_on_launch = b.resume_on_launch;
            previous.mirror_locate = b.mirror_locate;
            previous.labels_expanded = b.labels_expanded;
            b.windows.first().map(|w| w.id)
        };
        let ids = if let Some(id) = home
            && self.disposable_home().is_none()
        {
            let imported = self.browser.borrow_mut().resume_beside_home(&previous);
            let Ok(ids) = imported else {
                self.previous.replace(Some(previous));
                self.alert(id, "无法同时保留首页和上次会话，当前窗口未改动");
                return;
            };
            self.stop_workspace();
            // Remove the old resume button without resetting the address bar.
            if let Some(pane) = self.pane_ui(id, 0) {
                self.home_view(id, 0, &pane);
            }
            ids
        } else {
            self.stop_workspace();
            let old = std::mem::take(&mut *self.windows.borrow_mut());
            for w in old.values() {
                w.stop();
                w.win.destroy()
            }
            let ids = previous.windows.iter().map(|w| w.id).collect();
            self.browser.replace(previous);
            ids
        };
        let active = self.browser.borrow().active;
        for id in ids {
            self.show(id)
        }
        if let Some(w) = active.and_then(|id| self.ui(id)) {
            w.win.present()
        }
    }
    fn ui(&self, id: Id) -> Option<Rc<WindowUi>> {
        self.windows.borrow().get(&id).cloned()
    }
    fn target(&self, id: Id) -> Option<Target> {
        self.browser.borrow().resolve(id)
    }
    fn active_place(&self, id: Id) -> Option<Place> {
        self.browser
            .borrow()
            .window(id)
            .map(|w| w.pane().tab().place.clone())
    }
    fn alert_active(&self, text: &str) {
        if let Some(id) = self.browser.borrow().active {
            self.alert(id, text)
        }
    }
    fn save(&self, b: Browser) {
        self.cancel_checkpoint();
        self.queue_save(b)
    }
    fn queue_save(&self, b: Browser) {
        if self.saving.replace(true) {
            self.next_save.replace(Some(b));
            return;
        }
        let path = self.session_path.clone();
        self.worker(
            move || b.save(&path),
            |d, result| {
                if result.is_err() {
                    d.alert_active("会话未能保存，已保留原有快照")
                }
                d.saving.set(false);
                if let Some(b) = d.next_save.take() {
                    d.queue_save(b)
                }
            },
        );
    }
}
