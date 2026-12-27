mod rows;
mod watch;
use super::{Desktop, pane::PaneUi, widgets::*};
use gtk::{
    gio,
    glib::{self, BoxedAnyObject},
    prelude::*,
};
use rows::Rows;
use sky_harbor::{
    catalog::{
        Catalog, labels,
        scan::{self, Filter, Item, Kind},
    },
    devices::Inventory,
    fs_ops::{
        Control, DirectoryId, Failure,
        trash::{Entry, Trash},
    },
    navigation::{OpenTarget, Place, Selected, Selection, Tab, Target, View},
};
use std::{
    cell::Cell,
    rc::Rc,
    sync::mpsc::{self, SyncSender, TryRecvError},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub(super) struct FileRow {
    pub item: Item,
    pub trash: Option<Entry>,
    order: String,
}
impl FileRow {
    pub(super) fn new(item: Item, trash: Option<Entry>) -> Self {
        let order = item.name.to_lowercase();
        Self { item, trash, order }
    }
}

enum ResultPart {
    Directory(DirectoryId, Option<std::os::fd::OwnedFd>),
    Labels(labels::Report),
    Items(Vec<FileRow>),
    Done(Result<usize, Failure>),
}
fn read(
    tab: Tab,
    catalog: Catalog,
    trash: Trash,
    inventory: &Inventory,
    control: &Control,
    sink: &SyncSender<ResultPart>,
) -> Result<usize, Failure> {
    let mut failures = 0;
    let send = |batch: Vec<FileRow>| {
        !control.is_cancelled() && sink.send(ResultPart::Items(batch)).is_ok()
    };
    let mut batch = Vec::new();
    match tab.place {
        Place::Directory { .. } => {
            control.check()?;
            let directory =
                scan::Directory::open_expected(&tab.place, inventory, tab.expected_directory())?;
            let watch = tab
                .query
                .is_empty()
                .then(|| watch::open(directory.file()).ok())
                .flatten();
            directory.verify()?;
            if sink
                .send(ResultPart::Directory(directory.id(), watch))
                .is_err()
            {
                return Err(Failure::Cancelled);
            }
            let filter = Filter {
                text: tab.query.clone(),
                tag: None,
                hidden: tab.show_hidden,
                recursive: !tab.query.is_empty(),
            };
            let stats = directory.scan(&filter, &catalog, control, |items| {
                send(items.into_iter().map(|i| FileRow::new(i, None)).collect())
            })?;
            directory.verify()?;
            return Ok(stats.inaccessible);
        }
        Place::Label(id) => {
            let report = labels::scan(&catalog, id, trash.root(), control, |item| {
                batch.push(FileRow::new(item, None));
                batch.len() < 128 || send(std::mem::take(&mut batch))
            })?;
            failures = report.skipped;
            sink.send(ResultPart::Labels(report))
                .map_err(|_| Failure::Cancelled)?;
        }
        Place::Trash => {
            let look = catalog.lookup();
            for entry in trash.entries()? {
                if control.is_cancelled() {
                    break;
                }
                match Item::read(entry.payload.clone(), &look) {
                    Ok(mut item) if item.id() == entry.payload_id() => {
                        item.name =
                            scan::display_name(entry.original.file_name().unwrap_or_default());
                        batch.push(FileRow::new(item, Some(entry)))
                    }
                    _ => failures += 1,
                }
                if batch.len() >= 128 && !send(std::mem::take(&mut batch)) {
                    break;
                }
            }
        }
        Place::Home => (),
    }
    if !batch.is_empty() {
        send(batch);
    }
    Ok(failures)
}
fn item_at(model: &gtk::MultiSelection, pos: u32) -> Option<FileRow> {
    let boxed = model.item(pos)?.downcast::<BoxedAnyObject>().ok()?;
    Some(boxed.borrow::<Rc<FileRow>>().as_ref().clone())
}
pub(super) fn selected(model: &gtk::MultiSelection) -> Vec<FileRow> {
    let bits = model.selection();
    (0..bits.size() as u32)
        .filter_map(|i| item_at(model, bits.nth(i)))
        .collect()
}
fn selected_entries(model: &gtk::MultiSelection) -> Selection {
    let bits = model.selection();
    (0..bits.size() as u32)
        .filter_map(|i| {
            let obj = model.item(bits.nth(i))?.downcast::<BoxedAnyObject>().ok()?;
            let row = obj.borrow::<Rc<FileRow>>();
            let observed = match &row.trash {
                Some(entry) => Selected::Recycled(Box::new(entry.clone())),
                None => Selected::File(row.item.id()),
            };
            Some((row.item.path.clone(), observed))
        })
        .collect()
}
fn size(value: &FileRow) -> String {
    match value.item.kind {
        Kind::Directory => "文件夹".to_owned(),
        Kind::Symlink => "链接".to_owned(),
        Kind::File => bytes(value.item.stamp.length),
        Kind::Other => "特殊文件".into(),
    }
}
fn modified(value: i64) -> String {
    chrono::DateTime::from_timestamp(value, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d  %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}
fn factory(
    tiles: bool,
    original: bool,
    compact: bool,
    date_header: gtk::Label,
    weak: std::rc::Weak<Desktop>,
    target: Target,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let binding_app = weak.clone();
    factory.connect_setup(move |_, obj| {
        let li = obj
            .downcast_ref::<gtk::ListItem>()
            .expect("factory supplies a list item");
        let line = if tiles { column(7) } else { row(11) };
        line.add_css_class(if tiles { "file-tile" } else { "file-row" });
        let img = icon("text-x-generic-symbolic", if tiles { 50 } else { 21 });
        line.append(&img);
        let text = column(2);
        let name = short("", "file-name");
        if tiles {
            name.set_xalign(0.5);
            name.set_max_width_chars(16);
            name.set_width_chars(13)
        }
        text.append(&name);
        if original {
            let path = short("", "small");
            path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            if tiles {
                path.set_xalign(0.5);
                path.set_max_width_chars(16)
            }
            text.append(&path)
        }
        line.append(&text);
        let tags = label("", "tags");
        tags.set_ellipsize(gtk::pango::EllipsizeMode::End);
        tags.set_max_width_chars(if tiles || compact { 12 } else { 24 });
        if tiles {
            tags.set_xalign(0.5)
        }
        line.append(&tags);
        if !tiles {
            if !compact {
                let date = label("", "file-detail");
                date.set_width_request(166);
                date_header
                    .bind_property("visible", &date, "visible")
                    .sync_create()
                    .build();
                line.append(&date);
            }
            let size = label("", "file-detail");
            size.set_width_request(88);
            size.set_xalign(1.0);
            line.append(&size);
        }
        let context = gtk::GestureClick::new();
        context.set_button(3);
        let row_ref = li.downgrade();
        let app = weak.clone();
        context.connect_pressed(move |press, _, x, y| {
            let (Some(app), Some(item), Some(anchor)) =
                (app.upgrade(), row_ref.upgrade(), press.widget())
            else {
                return;
            };
            let Some(p) = app.pane_ui(target.window, target.pane) else {
                return;
            };
            let Some(selection) = p.selection.borrow().clone() else {
                return;
            };
            let i = item.position();
            if i >= selection.n_items() {
                return;
            }
            if !selection.is_selected(i) {
                selection.select_item(i, true);
            }
            press.set_state(gtk::EventSequenceState::Claimed);
            app.context_menu(target, &anchor, x, y);
        });
        line.add_controller(context);
        if let Some(d) = weak.upgrade() {
            d.drag_item(&line, li, target)
        }
        li.set_child(Some(&line));
    });
    factory.connect_bind(move |_, obj| {
        let Some(li) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(boxed) = li.item().and_downcast::<BoxedAnyObject>() else {
            return;
        };
        let value = boxed.borrow::<Rc<FileRow>>();
        let f = &value.item;
        let Some(line) = li.child() else { return };
        let Some(img) = line.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        let Some(text) = img.next_sibling() else {
            return;
        };
        let Some(name) = text.first_child().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(tags) = text.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        name.set_text(&f.name);
        let location = value.trash.as_ref().map(|t| &t.original).unwrap_or(&f.path);
        line.set_tooltip_text(Some(&printable(location)));
        if original && let Some(path) = name.next_sibling().and_downcast::<gtk::Label>() {
            path.set_text(&location.parent().map(printable).unwrap_or_default());
        }
        let folder = f.kind == Kind::Directory;
        img.set_icon_name(Some(if f.kind == Kind::Symlink {
            "insert-link-symbolic"
        } else {
            icon_for(&f.path, folder)
        }));
        if f.kind == Kind::File
            && value.trash.is_none()
            && let Some(d) = binding_app.upgrade()
            && let Some(p) = d.pane_ui(target.window, target.pane)
        {
            d.bind_thumbnail(f, li, &boxed, &img, &p);
        }
        if folder {
            img.add_css_class("folder")
        } else {
            img.remove_css_class("folder")
        }
        tags.set_visible(!f.tags.is_empty());
        if !f.tags.is_empty() {
            let content = f
                .tags
                .iter()
                .map(|t| {
                    format!(
                        "<span foreground=\"{}\">●</span> {}",
                        t.color.hex(),
                        glib::markup_escape_text(&t.name)
                    )
                })
                .collect::<Vec<_>>()
                .join("   ");
            tags.set_markup(&content);
            tags.set_tooltip_markup(Some(&content));
        }
        if !tiles {
            if let Some(l) = line.last_child().and_downcast::<gtk::Label>() {
                l.set_text(&size(&value))
            }
            if !compact && let Some(date) = tags.next_sibling().and_downcast::<gtk::Label>() {
                date.set_text(&modified(f.modified))
            }
        }
    });
    factory
}
fn row_order(a: &FileRow, b: &FileRow) -> std::cmp::Ordering {
    (a.item.kind != Kind::Directory, &a.order, &a.item.path).cmp(&(
        b.item.kind != Kind::Directory,
        &b.order,
        &b.item.path,
    ))
}

// The scanner orders a bounded prefix. Verify actual rows as they arrive:
// a slow directory can exceed the time budget, or an entry can change type.
fn appends_in_order(store: &Rows, rows: &[FileRow]) -> bool {
    let Some(first) = rows.first() else {
        return true;
    };
    if let Some(last) = store.n_items().checked_sub(1)
        && store
            .row(last)
            .is_none_or(|row| row_order(&row, first).is_gt())
    {
        return false;
    }
    rows.is_sorted_by(|a, b| !row_order(a, b).is_gt())
}

fn append_rows(store: &Rows, sorted: &gtk::SortListModel, rows: Vec<FileRow>) {
    if sorted.sorter().is_none() && !appends_in_order(store, &rows) {
        sorted.set_sorter(Some(&sort()));
    }
    store.append_rows(rows);
}

fn sort() -> gtk::CustomSorter {
    gtk::CustomSorter::new(|left, right| {
        let a = left
            .downcast_ref::<BoxedAnyObject>()
            .unwrap()
            .borrow::<Rc<FileRow>>();
        let b = right
            .downcast_ref::<BoxedAnyObject>()
            .unwrap()
            .borrow::<Rc<FileRow>>();
        row_order(&a, &b).into()
    })
}
// A one-column grid still wraps horizontally. Follow vertical list semantics
// without moving the cursor or changing an existing range. On a focused but
// unselected row GTK normally selects that row first, using its range anchor.
fn list_arrows(view: &gtk::GridView) {
    use gtk::gdk::{Key, ModifierType as Mod};

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(|controller, key, _, state| {
        if !matches!(key, Key::Left | Key::Right | Key::KP_Left | Key::KP_Right)
            || state.intersects(Mod::ALT_MASK | Mod::SUPER_MASK | Mod::HYPER_MASK | Mod::META_MASK)
        {
            return glib::Propagation::Proceed;
        }
        let Some(row) = controller
            .widget()
            .and_then(|w| w.focus_child())
            .filter(|w| w.has_focus())
        else {
            return glib::Propagation::Proceed;
        };
        if !state.contains(Mod::CONTROL_MASK)
            && !row.state_flags().contains(gtk::StateFlags::SELECTED)
        {
            let flags = (false, state.contains(Mod::SHIFT_MASK));
            let _ = row.activate_action("listitem.select", Some(&flags.to_variant()));
        }
        glib::Propagation::Stop
    });
    view.add_controller(keys);
}
fn reveal(view: &gtk::GridView, pos: u32, focus: bool) {
    let flags = if focus {
        gtk::ListScrollFlags::FOCUS
    } else {
        gtk::ListScrollFlags::NONE
    };
    view.scroll_to(pos, flags, None)
}
fn stats(ui: &PaneUi, selection: &gtk::MultiSelection, miss: usize) {
    let count = selection.n_items();
    let chosen = selection.selection().size();
    let mut text = format!("{count} 项");
    if chosen > 0 {
        text.push_str(&format!("    ·    已选 {chosen} 项"))
    }
    if miss > 0 {
        text.push_str(&format!("    ·    {miss} 项不可访问"))
    }
    if ui.manual_refresh.get() {
        text.push_str("  ·  部分位置无法自动更新，请按 F5");
    }
    ui.status.set_text(&text);
}

// A new Wayland window can paint at its requested size before the compositor
// tiles it. Read immediately, but don't expose clickable rows at the temporary
// coordinates. Already mapped panes can replace their contents straight away.
fn initial_layout(ui: &PaneUi) -> impl Fn() -> bool + use<> {
    let ready = Rc::new(Cell::new(ui.root.is_mapped()));
    let deadline = Instant::now() + Duration::from_millis(250);
    if !ready.get() {
        let settled = ready.clone();
        let last = Cell::new(None);
        ui.root.add_tick_callback(move |widget, _| {
            let size = (widget.width(), widget.height());
            let stable = last.replace(Some(size)) == Some(size);
            if (size.0 > 0 && size.1 > 0 && stable) || Instant::now() >= deadline {
                settled.set(true);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }
    // A hidden window may not receive frame ticks. Don't strand its reader.
    move || ready.get() || Instant::now() >= deadline
}

impl Desktop {
    pub(super) fn listing(&self, target: Target, tab: Tab, ui: &Rc<PaneUi>) {
        self.list_once(target, tab, ui, true);
    }

    fn list_once(&self, target: Target, mut tab: Tab, ui: &Rc<PaneUi>, retry: bool) {
        let original = !tab.query.is_empty() || !matches!(tab.place, Place::Directory { .. });
        let compact = ui.root.has_css_class("compact");
        let tiles = tab.view == View::Icons;
        let store = Rows::new();
        // Only regular directory lists can use the order checked in append_rows.
        let sorted = gtk::SortListModel::new(Some(store.clone()), (original || tiles).then(sort));
        let selection = gtk::MultiSelection::new(Some(sorted.clone()));
        // List widgets can be reused for different files. Invalidate a pending
        // pane hit on every mutation, including changes from the live watcher.
        let pending = ui.pending_row.clone();
        selection.connect_items_changed(move |_, _, _, _| {
            pending.take();
        });
        let date_header = label("修改时间", "small");
        // A new model must not briefly force a narrow window to reserve
        // space for a date column before the viewport has been measured.
        date_header.set_visible(false);
        let fac = factory(
            tiles,
            original,
            compact,
            date_header.clone(),
            self.weak.clone(),
            target,
        );
        let weak = self.weak.clone();
        let sel = selection.downgrade();
        let activate = move |pos| {
            if let (Some(d), Some(model)) = (weak.upgrade(), sel.upgrade())
                && let Some(value) = item_at(&model, pos)
            {
                d.open_item(target, &value)
            }
        };
        // For list rows a single-column grid bounds off-screen widget setup
        // during rapid tab changes, including accessibility notifications.
        let view = gtk::GridView::new(Some(selection.clone()), Some(fac));
        view.set_min_columns(1);
        view.set_max_columns(if tiles { 12 } else { 1 });
        if !tiles {
            list_arrows(&view);
        }
        view.set_enable_rubberband(true);
        view.connect_activate(move |_, pos| activate(pos));
        view.add_css_class("directory");
        ui.view.replace(Some(view.clone()));
        ui.selection.replace(Some(selection.clone()));
        let area = column(0);
        if !tiles {
            let header = row(11);
            header.add_css_class("table-head");
            header.append(&short(
                if original {
                    "名称与原位置"
                } else {
                    "名称   ↑"
                },
                "small",
            ));
            if !compact {
                date_header.set_width_request(166);
                header.append(&date_header)
            }
            let l = label("大小", "small");
            l.set_width_request(88);
            l.set_xalign(1.0);
            header.append(&l);
            area.append(&header)
        }
        let scroller = scroll(&view);
        if !tiles && !compact {
            scroller.hadjustment().connect_changed(move |adj| {
                if adj.page_size() > 0.0 {
                    date_header.set_visible(adj.page_size() >= 675.0);
                }
            });
        }
        self.watch_viewport(&scroller);
        area.append(&scroller);
        ui.content(&placeholder(if tab.query.is_empty() {
            "正在读取…"
        } else {
            "正在搜索…"
        }));
        ui.busy.start();
        let generation = ui.serial.get();
        let changed = Rc::new(Cell::new(false));
        let scrolled = Rc::new(Cell::new(false));
        let interaction = gtk::EventControllerLegacy::new();
        interaction.set_propagation_phase(gtk::PropagationPhase::Capture);
        let input = scrolled.clone();
        interaction.connect_event(move |_, event| {
            use gtk::gdk::EventType as Event;
            if matches!(
                event.event_type(),
                Event::Scroll | Event::ButtonPress | Event::TouchBegin | Event::KeyPress
            ) {
                input.set(true);
            }
            glib::Propagation::Proceed
        });
        scroller.add_controller(interaction);
        let binding = Rc::new(Cell::new(false));
        let misses = Rc::new(Cell::new(0));
        {
            let weak = self.weak.clone();
            let panel = Rc::downgrade(ui);
            let changed = changed.clone();
            let binding = binding.clone();
            let misses = misses.clone();
            selection.connect_selection_changed(move |model, _, _| {
                let (Some(d), Some(p)) = (weak.upgrade(), panel.upgrade()) else {
                    return;
                };
                if p.serial.get() != generation || binding.get() {
                    return;
                }
                p.selection_revision
                    .set(p.selection_revision.get().wrapping_add(1));
                changed.set(true);
                stats(&p, model, misses.get());
                let selected = selected_entries(model);
                if let Some(tab) = d.browser.borrow_mut().tab_mut(target) {
                    tab.selected = selected;
                }
            });
        }
        let (tx, rx) = mpsc::sync_channel(6);
        let task = ui.task.borrow().clone();
        let catalog = self.catalog.borrow().clone();
        let inventory = self.inventory.borrow().clone();
        let trash = self.trash.clone();
        let wanted = std::mem::take(&mut tab.selected);
        let searching = !tab.query.is_empty();
        let place = tab.place.clone();
        let hidden = tab.show_hidden;
        let mut watch = None;
        let mut label_watch = None;
        let empty = match tab.place {
            Place::Trash => "回收站是空的",
            Place::Label(_) => "没有匹配此标签的项目",
            _ if searching => "没有找到匹配项",
            _ => "文件夹是空的",
        };
        self.reader.schedule(move || {
            let result = read(tab, catalog, trash, &inventory, &task, &tx);
            let _ = tx.send(ResultPart::Done(result));
        });
        let weak = self.weak.clone();
        let panel = Rc::downgrade(ui);
        let mut started = false;
        let laid_out = initial_layout(ui);
        glib::timeout_add_local(Duration::from_millis(8), move || {
            let (Some(d), Some(p)) = (weak.upgrade(), panel.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            if p.serial.get() != generation {
                return glib::ControlFlow::Break;
            }
            // Do not replace the placeholder or reorder a pressed row mid-gesture.
            if (!started && !laid_out()) || p.holding_row() {
                return glib::ControlFlow::Continue;
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(6) {
                match rx.try_recv() {
                    Ok(ResultPart::Directory(id, fd)) => {
                        if !d.browser.borrow_mut().observe_directory(target, &place, id) {
                            p.stop_reading();
                            return glib::ControlFlow::Break;
                        }
                        p.directory.set(Some(id));
                        watch = fd;
                    }
                    Ok(ResultPart::Labels(report)) => {
                        p.manual_refresh.set(report.incomplete);
                        label_watch = report.watch;
                    }
                    Ok(ResultPart::Items(rows)) => {
                        binding.set(true);
                        append_rows(&store, &sorted, rows);
                        binding.set(false);
                        if !started {
                            started = true;
                            p.content(&area);
                            if d.target(target.window) == Some(target) && p.accepts_list_focus() {
                                p.focus_files()
                            }
                        }
                        stats(&p, &selection, 0);
                    }
                    Ok(ResultPart::Done(Ok(skipped))) => {
                        p.busy.stop();
                        misses.set(skipped);
                        if !started {
                            p.content(&message(
                                "folder-open-symbolic",
                                empty,
                                if searching {
                                    "请换一个名称，或按 Esc 返回。"
                                } else {
                                    ""
                                },
                            ));
                            if d.target(target.window) == Some(target) && p.accepts_list_focus() {
                                p.focus_files()
                            }
                        }
                        if started && wanted.is_empty() && !changed.get() && !scrolled.get() {
                            // A later sorted batch can prepend entries above GTK's
                            // initial anchor. Start at the first sorted item unless
                            // the user has already interacted with this view.
                            reveal(&view, 0, false);
                        }
                        if !wanted.is_empty() && !changed.get() {
                            let mut first = None;
                            let mut actual = Selection::new();
                            binding.set(true);
                            let scan_order = sorted.sorter().is_none();
                            for i in 0..selection.n_items() {
                                // Inspect unrequested rows without creating a GTK object.
                                // A sorted selection uses display positions instead.
                                let row = if scan_order {
                                    store.row(i)
                                } else {
                                    selection
                                        .item(i)
                                        .and_downcast::<BoxedAnyObject>()
                                        .map(|obj| obj.borrow::<Rc<FileRow>>().clone())
                                };
                                if let Some(item) = row
                                    && let Some(observed) = wanted.get(&item.item.path)
                                    && observed.matches(item.item.id(), item.trash.as_ref())
                                {
                                    if first.is_none() {
                                        first = Some(i)
                                    }
                                    selection.select_item(i, false);
                                    actual.insert(item.item.path.clone(), observed.clone());
                                }
                            }
                            binding.set(false);
                            if let Some(t) = d.browser.borrow_mut().tab_mut(target) {
                                t.selected = actual;
                            }
                            if let Some(i) = first
                                && !scrolled.get()
                            {
                                reveal(
                                    &view,
                                    i,
                                    d.target(target.window) == Some(target)
                                        && p.accepts_list_focus(),
                                )
                            }
                        }
                        stats(&p, &selection, skipped);
                        if let Some(fd) = watch.take() {
                            watch::Live {
                                desktop: weak.clone(),
                                panel: panel.clone(),
                                target,
                                generation,
                                place: place.clone(),
                                hidden,
                                store: store.clone(),
                                sorted: sorted.clone(),
                                area: area.clone(),
                                skipped,
                            }
                            .start(fd)
                        } else if let Some(watch) = label_watch.take() {
                            watch::label_updates(weak.clone(), &p, target, generation, watch);
                        } else if !searching && place.path().is_some() {
                            p.status.set_text(&format!(
                                "{}  ·  无法自动更新，请按 F5",
                                p.status.text()
                            ));
                        }
                        return glib::ControlFlow::Break;
                    }
                    Ok(ResultPart::Done(Err(e))) => {
                        p.clear_listing();
                        p.busy.stop();
                        if retry && matches!(e, Failure::MountChanged) {
                            p.content(&placeholder("正在重新核对设备…"));
                            p.status.set_text("挂载发生变化，已暂停读取");
                            d.recheck_listing(target, &p, generation);
                        } else {
                            p.content(&message(
                                "dialog-warning-symbolic",
                                "无法打开此位置",
                                &e.to_string(),
                            ));
                            p.status.set_text(if matches!(e, Failure::Changed) {
                                "读取失败，请核对位置再按 F5"
                            } else {
                                "读取失败"
                            });
                        }
                        return glib::ControlFlow::Break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        p.stop_reading();
                        return glib::ControlFlow::Break;
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    }
    fn recheck_listing(&self, target: Target, ui: &Rc<PaneUi>, generation: u64) {
        let weak = self.weak.clone();
        let panel = Rc::downgrade(ui);
        glib::spawn_future_local(async move {
            let Some(d) = weak.upgrade() else { return };
            let ok = d.recheck_mounts().await;
            let Some(p) = panel.upgrade() else { return };
            // A refresh that changed availability has already rendered the
            // new state. Never replace another tab or a more recent attempt.
            if p.serial.get() != generation {
                return;
            }
            let tab = d
                .browser
                .borrow()
                .window(target.window)
                .and_then(|w| w.panes.get(target.pane))
                .map(|pane| pane.tab().clone());
            let Some(tab) = tab.filter(|tab| tab.id == target.tab) else {
                return;
            };
            if !ok || !d.inventory.borrow().online(&tab.place) {
                p.content(&message(
                    "drive-removable-media-symbolic",
                    "未能核对原卷",
                    "请核对设备并按 F5 刷新。",
                ));
                p.status.set_text("已停止读取");
                return;
            }
            p.stop();
            p.task.replace(Control::default());
            d.list_once(target, tab, &p, false);
        });
    }

    pub(super) fn open_item(&self, t: Target, row: &FileRow) {
        if row.trash.is_some() {
            self.alert(t.window, "请先从回收站恢复此项");
            return;
        }
        self.focus_pane(t.window, t.pane);
        let Some(pane) = self.pane_ui(t.window, t.pane) else {
            return;
        };
        let Some(origin) = self.pending_open(t.window) else {
            return;
        };
        let generation = pane.serial.get();
        let panel = Rc::downgrade(&pane);
        let path = row.item.path.clone();
        let expected = row.item.id();
        self.worker(
            move || OpenTarget::resolve(path, expected),
            move |d, res| {
                let Some(p) = panel.upgrade() else { return };
                if !origin.current(d)
                    || d.target(t.window) != Some(t)
                    || p.serial.get() != generation
                    || !d
                        .pane_ui(t.window, t.pane)
                        .is_some_and(|live| Rc::ptr_eq(&p, &live))
                {
                    return;
                }
                match res {
                    Ok(OpenTarget::Directory(p)) => {
                        let place = d.inventory.borrow().folder(p);
                        d.visit(t.window, place)
                    }
                    Ok(OpenTarget::File(p)) => d.launch(t.window, &gio::File::for_path(p).uri()),
                    Err(_) => d.alert(t.window, "此项已变化、不可打开或链接失效"),
                }
            },
        );
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, path::Path};

    fn row(root: &Path, name: &[u8], directory: bool) -> FileRow {
        let path = root.join(OsStr::from_bytes(name));
        if directory {
            fs::create_dir(&path).unwrap();
        } else {
            fs::write(&path, b"test").unwrap();
        }
        let item = Item::read(path, &Catalog::default().lookup()).unwrap();
        FileRow::new(item, None)
    }

    #[test]
    fn changed_rows_have_new_handles_and_removed_items_remain_readable() {
        let root = tempfile::tempdir().unwrap();
        let store = Rows::new();
        let events = Rc::new(std::cell::RefCell::new(Vec::new()));
        let captured = events.clone();
        store.connect_items_changed(move |rows, at, gone, added| {
            let n = rows.n_items();
            let same = rows
                .item(at)
                .is_some_and(|handle| rows.item(at).as_ref() == Some(&handle));
            captured
                .borrow_mut()
                .push((at, gone, added, n, same, rows.item(n).is_none()));
        });
        let file = |name: &[u8]| row(root.path(), name, false);
        store.append_rows(vec![]);
        store.append_rows(vec![file(b"a"), file(b"b"), file(b"c")]);
        let first = store.item(0).unwrap();
        let held = store.item(1).and_downcast::<BoxedAnyObject>().unwrap();
        let last = store.item(2).unwrap();
        let id = store.row(1).unwrap().item.id();
        fs::rename(root.path().join("b"), root.path().join("old")).unwrap();
        store.update(1, Some(file(b"b")));
        assert_ne!(
            store.item(1).and_downcast::<BoxedAnyObject>().unwrap(),
            held
        );
        assert_eq!(store.item(0).unwrap(), first);
        assert_ne!(store.row(1).unwrap().item.id(), id);
        assert_eq!(held.borrow::<Rc<FileRow>>().item.id(), id);
        store.update(0, None);
        assert_eq!(store.item(1).unwrap(), last);
        assert_eq!(
            *events.borrow(),
            [
                (0, 0, 3, 3, true, true),
                (1, 1, 1, 3, true, true),
                (0, 1, 0, 2, true, true)
            ]
        );
    }

    #[test]
    #[ignore = "requires a dedicated graphical GTK session"]
    fn ordered_batches_only_wrap_requested_rows_and_keep_existing_handles() {
        gtk::init().expect("test requires a graphical session");
        let root = tempfile::tempdir().unwrap();
        let store = Rows::new();
        let sorted = gtk::SortListModel::new(Some(store.clone()), None::<gtk::CustomSorter>);
        let selection = gtk::MultiSelection::new(Some(sorted.clone()));
        let file = |number| row(root.path(), format!("{number:04}").as_bytes(), false);
        append_rows(&store, &sorted, (0..64).map(file).collect());
        let held = selection.item(5).unwrap();
        assert!(selection.select_item(5, false));
        let selected = selected_entries(&selection);
        append_rows(&store, &sorted, (64..320).map(file).collect());
        assert_eq!(selection.n_items(), 320);
        assert_eq!(selection.item(5).unwrap(), held);
        assert!(selection.item(320).is_none());
        assert!(selection.item(u32::MAX).is_none());
        assert!(sorted.sorter().is_none());
        assert_eq!(selected_entries(&selection), selected);
        assert_eq!(
            item_at(&selection, 319).unwrap().item.path,
            root.path().join("0319")
        );
        assert!(
            store.materialized() < 10,
            "wrapped {} of 320 rows",
            store.materialized()
        );
    }

    #[test]
    fn row_storage_follows_the_model_and_outstanding_handles() {
        let root = tempfile::tempdir().unwrap();
        let store = Rows::new();
        let file = |name: &[u8]| row(root.path(), name, false);
        store.append_rows(vec![file(b"a"), file(b"b"), file(b"c")]);
        let first = Rc::downgrade(&store.row(0).unwrap());
        let second = Rc::downgrade(&store.row(1).unwrap());
        let third = Rc::downgrade(&store.row(2).unwrap());
        assert_eq!(store.materialized(), 0);

        let held = store.item(1).unwrap();
        let last = store.item(2).unwrap().downgrade();
        assert_eq!(store.materialized(), 2);
        store.update(0, None);
        assert!(first.upgrade().is_none());
        assert_eq!(store.item(0).unwrap(), held);

        store.update(0, Some(file(b"d")));
        assert_eq!(store.materialized(), 1);
        assert!(second.upgrade().is_some());
        assert_eq!(last.upgrade(), store.item(1));
        drop(store);
        assert!(last.upgrade().is_none());
        assert!(third.upgrade().is_none());
        assert!(second.upgrade().is_some());
        drop(held);
        assert!(second.upgrade().is_none());
    }

    #[test]
    fn streamed_rows_check_the_boundary_and_the_whole_incoming_batch() {
        let root = tempfile::tempdir().unwrap();
        let dir = row(root.path(), b"zz", true);
        let upper = row(root.path(), b"A", false);
        let lower = row(root.path(), b"a", false);
        let last = row(root.path(), b"b\xff", false);
        let store = Rows::new();
        assert!(appends_in_order(&store, &[]));
        assert!(appends_in_order(
            &store,
            &[dir.clone(), upper.clone(), lower.clone(), last.clone()]
        ));
        assert!(!appends_in_order(&store, &[lower.clone(), upper.clone()]));
        assert!(!appends_in_order(
            &store,
            &[upper.clone(), last.clone(), lower.clone()]
        ));
        store.append_rows(vec![upper]);
        assert!(appends_in_order(&store, &[lower, last]));
        assert!(!appends_in_order(&store, &[dir]));
    }

    #[test]
    #[ignore = "requires a dedicated graphical GTK session"]
    fn late_sorting_preserves_selected_objects_when_new_entries_sort_first() {
        gtk::init().expect("test requires a graphical session");
        let root = tempfile::tempdir().unwrap();
        let store = Rows::new();
        let sorted = gtk::SortListModel::new(Some(store.clone()), None::<gtk::CustomSorter>);
        let selection = gtk::MultiSelection::new(Some(sorted.clone()));
        let append = |batch| append_rows(&store, &sorted, batch);
        let file = |name: &[u8]| row(root.path(), name, false);
        append(vec![file(b"b")]);
        append(vec![file(b"c"), file(b"d\xfe")]);
        assert!(sorted.sorter().is_none());
        assert!(selection.select_item(0, false));
        assert!(selection.select_item(2, false));
        let before = selected_entries(&selection);
        let files = || {
            (0..selection.n_items())
                .map(|i| item_at(&selection, i).unwrap().item.path)
                .collect::<Vec<_>>()
        };
        append(vec![row(root.path(), b"z", true), file(b"a")]);
        assert!(sorted.sorter().is_some());
        assert_eq!(selection.selection().size(), 2);
        assert_eq!(selected_entries(&selection), before);
        append(vec![file(b"f"), file(b"A")]);
        let expected = [b"z".as_slice(), b"A", b"a", b"b", b"c", b"d\xfe", b"f"];
        assert_eq!(
            files(),
            expected.map(|n| root.path().join(OsStr::from_bytes(n)))
        );
        assert!(selection.is_selected(3) && selection.is_selected(5));
        assert_eq!(selected_entries(&selection), before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gdk::{Key, ModifierType as Mod};

    #[test]
    #[ignore = "requires a dedicated graphical GTK session"]
    fn horizontal_list_keys_keep_focus_and_use_the_selection_anchor() {
        gtk::init().expect("test requires a graphical session");
        let names = gtk::StringList::new(&["one", "two", "three", "four"]);
        let selection = gtk::MultiSelection::new(Some(names));
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, obj| {
            let item = obj.downcast_ref::<gtk::ListItem>().unwrap();
            item.set_child(Some(&gtk::Label::new(Some("row"))));
        });
        let view = gtk::GridView::new(Some(selection.clone()), Some(factory));
        view.set_min_columns(1);
        view.set_max_columns(1);
        list_arrows(&view);
        let controls = view.observe_controllers();
        let keys = (0..controls.n_items())
            .find_map(|i| controls.item(i).and_downcast::<gtk::EventControllerKey>())
            .expect("list key controller");
        assert_eq!(keys.propagation_phase(), gtk::PropagationPhase::Capture);
        let press =
            |key: Key, state: Mod| keys.emit_by_name::<bool>("key-pressed", &[&key, &0u32, &state]);
        let selected = || {
            (0..4)
                .filter(|&i| selection.is_selected(i))
                .collect::<Vec<_>>()
        };

        let window = gtk::Window::new();
        window.set_default_size(320, 320);
        window.set_child(Some(&view));
        window.present();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !window.is_active() || view.width() == 0 {
            assert!(
                Instant::now() < deadline,
                "the test window did not get focus"
            );
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        // Select the first row, move just the cursor to the third, then
        // extend using the same anchor GTK uses for vertical navigation.
        view.activate_action("list.select-item", Some(&(0u32, false, false).to_variant()))
            .unwrap();
        reveal(&view, 2, true);
        let cursor = view.focus_child().unwrap();
        assert!(cursor.has_focus());
        assert_eq!(selected(), [0]);
        for arrow in [Key::Left, Key::Right, Key::KP_Left, Key::KP_Right] {
            assert!(press(arrow, Mod::CONTROL_MASK));
            assert!(press(arrow, Mod::CONTROL_MASK | Mod::SHIFT_MASK));
            assert!(!press(arrow, Mod::ALT_MASK));
            assert!(!press(arrow, Mod::SUPER_MASK));
        }
        assert!(!press(Key::Down, Mod::empty()));
        assert_eq!(selected(), [0]);
        assert!(press(Key::Left, Mod::SHIFT_MASK));
        assert_eq!(selected(), [0, 1, 2]);
        assert!(press(Key::Right, Mod::empty()));
        assert_eq!(selected(), [0, 1, 2]);
        assert!(selection.unselect_all());
        assert!(press(Key::Right, Mod::empty()));
        assert_eq!(selected(), [2]);
        assert!(cursor.has_focus());
        window.close();
    }
}
