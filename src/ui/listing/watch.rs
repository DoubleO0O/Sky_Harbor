//! A single nonblocking inotify source per visible directory or label filter.
//! Watch before enumerating. Consume after enumeration, so an external move
//! between two streaming batches cannot leave a stale row behind.
use super::{FileRow, stats};
use crate::ui::{Desktop, pane::PaneUi, widgets::message};
use gtk::{
    gio,
    glib::{self, BoxedAnyObject, ControlFlow, IOCondition},
    prelude::*,
};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags as R, WatchFlags as W};
use sky_harbor::{
    catalog::{
        Catalog,
        scan::{Directory, Item},
    },
    fs_ops::DirectoryId,
    navigation::{Place, Target},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::ffi::OsStringExt,
    },
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

pub(super) fn open(directory: &std::fs::File) -> rustix::io::Result<OwnedFd> {
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(
        &fd,
        // Follow exactly our own procfs descriptor, never the public path.
        format!("/proc/self/fd/{}", directory.as_raw_fd()),
        W::ONLYDIR
            | W::CREATE
            | W::DELETE
            | W::MOVE
            | W::MOVE_SELF
            | W::DELETE_SELF
            | W::ATTRIB
            | W::CLOSE_WRITE,
    )?;
    Ok(fd)
}

#[derive(Default)]
struct Changes {
    names: BTreeSet<OsString>,
    all: bool,
    lost: bool,
}

impl Changes {
    fn record(&mut self, name: OsString) {
        if self.all {
            return;
        }
        self.names.insert(name);
        if self.names.len() > 512 {
            self.names.clear();
            self.all = true;
        }
    }

    // A press can begin while metadata is being read. Merge those names
    // back into the next batch and read them afresh after release.
    fn defer(&mut self, update: Update) {
        match update {
            Update::Gone => self.lost = true,
            Update::Rescan => self.all = true,
            Update::Partial(rows) => {
                for path in rows.into_keys() {
                    if let Some(name) = path.file_name() {
                        self.record(name.to_owned());
                    }
                }
            }
        }
    }

    // Consume one kernel buffer per dispatch so a continuously busy directory
    // cannot starve GTK. The descriptor remains readable if more follow.
    fn drain(&mut self, fd: &OwnedFd, hidden: bool) {
        let mut bytes = [MaybeUninit::uninit(); 16_384];
        let mut events = inotify::Reader::new(fd, &mut bytes);
        loop {
            match events.next() {
                Ok(event) => {
                    let mask = event.events();
                    if mask.intersects(R::MOVE_SELF | R::DELETE_SELF | R::UNMOUNT | R::IGNORED) {
                        self.lost = true;
                    }
                    if mask.contains(R::QUEUE_OVERFLOW) {
                        self.all = true;
                    }
                    if !self.all
                        && let Some(name) = event.file_name()
                    {
                        let bytes = name.to_bytes();
                        if hidden || !bytes.starts_with(b".") {
                            self.record(OsString::from_vec(bytes.to_vec()));
                        }
                    }
                }
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => break,
                Err(_) => {
                    self.lost = true;
                    break;
                }
            }
            if events.is_buffer_empty() {
                break;
            }
        }
    }
    fn dirty(&self) -> bool {
        self.lost || self.all || !self.names.is_empty()
    }

    fn resolve(self, path: &Path, id: DirectoryId, catalog: &Catalog) -> Update {
        if self.lost {
            return Update::Gone;
        }
        let Ok(directory) = Directory::reopen(path, id) else {
            return Update::Gone;
        };
        if self.all {
            return Update::Rescan;
        }
        let lookup = catalog.lookup();
        let rows = self
            .names
            .into_iter()
            .map(|name| {
                let item = directory.entry(&name, &lookup).ok();
                (path.join(name), item)
            })
            .collect();
        if directory.verify().is_err() {
            return Update::Gone;
        }
        Update::Partial(rows)
    }
}
enum Update {
    Gone,
    Rescan,
    Partial(BTreeMap<PathBuf, Option<Item>>),
}

pub(super) struct Live {
    pub desktop: Weak<Desktop>,
    pub panel: Weak<PaneUi>,
    pub generation: u64,
    pub target: Target,
    pub place: Place,
    pub hidden: bool,
    pub store: gio::ListStore,
    pub sorted: gtk::SortListModel,
    pub area: gtk::Box,
    pub skipped: usize,
}

impl Live {
    pub fn start(self, fd: OwnedFd) {
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let live = Rc::new(self);
        let pending = Rc::new(RefCell::new(Changes::default()));
        let scheduled = Rc::new(Cell::new(false));
        let source = glib::source::unix_fd_add_local(
            fd.as_raw_fd(),
            IOCondition::IN | IOCondition::ERR | IOCondition::HUP,
            move |_, condition| {
                let Some(p) = live.panel.upgrade() else {
                    return ControlFlow::Break;
                };
                if condition.intersects(IOCondition::ERR | IOCondition::HUP) {
                    pending.borrow_mut().lost = true;
                } else {
                    pending.borrow_mut().drain(&fd, live.hidden);
                }
                if pending.borrow().dirty() && !scheduled.replace(true) {
                    let live = live.clone();
                    let pending = pending.clone();
                    let scheduled = scheduled.clone();
                    glib::timeout_add_local(Duration::from_millis(155), move || {
                        let (Some(d), Some(p)) = (live.desktop.upgrade(), live.panel.upgrade())
                        else {
                            return ControlFlow::Break;
                        };
                        if p.serial.get() != live.generation {
                            return ControlFlow::Break;
                        }
                        if d.queue.borrow().busy()
                            || p.busy.is_spinning()
                            || (p.holding_row() && !pending.borrow().lost)
                        {
                            return ControlFlow::Continue;
                        }
                        if !pending.borrow().dirty() {
                            scheduled.set(false);
                            return ControlFlow::Break;
                        }
                        let (Some(id), Some(path)) = (p.directory.get(), live.place.path()) else {
                            return ControlFlow::Break;
                        };
                        let path = path.to_owned();
                        let changes = pending.take();
                        let catalog = d.catalog.borrow().clone();
                        let list = live.clone();
                        let queued = pending.clone();
                        p.busy.start();
                        d.worker(
                            move || changes.resolve(&path, id, &catalog),
                            move |d, update| {
                                let Some(p) = list.panel.upgrade() else {
                                    return;
                                };
                                if p.serial.get() != list.generation
                                    || p.directory.get() != Some(id)
                                {
                                    return;
                                }
                                p.busy.stop();
                                if queued.borrow().lost
                                    || !d.inventory.borrow().online(&list.place)
                                    || matches!(update, Update::Gone)
                                {
                                    list.apply(d, &p, Update::Gone)
                                } else if p.holding_row() {
                                    queued.borrow_mut().defer(update);
                                } else {
                                    list.apply(d, &p, update)
                                }
                            },
                        );
                        ControlFlow::Continue
                    });
                }
                if pending.borrow().lost {
                    p.watch.take();
                    ControlFlow::Break
                } else {
                    ControlFlow::Continue
                }
            },
        );
        panel.watch.replace(Some(source));
    }
    fn apply(&self, d: &Desktop, p: &PaneUi, update: Update) {
        let mut changes = match update {
            Update::Partial(changes) => changes,
            Update::Gone | Update::Rescan => {
                if let Some(tab) = d.browser.borrow_mut().tab_mut(self.target) {
                    tab.selected.clear()
                }
                if matches!(update, Update::Gone) {
                    p.stop();
                    p.selection.take();
                    p.view.take();
                    p.directory.set(None);
                    p.content(&message(
                        "dialog-warning-symbolic",
                        "文件夹已移动或断开",
                        "请核对位置，再按 F5 重新读取。",
                    ));
                    p.status.set_text("位置已变化，已停止操作");
                } else {
                    d.reload_pane(self.target.window, self.target.pane);
                }
                return;
            }
        };
        let Some(selection) = p.selection.borrow().clone() else {
            return;
        };
        // A replacement or append can break the initial scan order.
        if self.sorted.sorter().is_none() && changes.values().any(Option::is_some) {
            self.sorted.set_sorter(Some(&super::sort()));
        }
        let old_len = self.store.n_items();
        let chosen = selection.selection().copy();
        let cursor = p.view.borrow().clone().filter(|view| {
            chosen.size() == 1
                && d.ui(self.target.window)
                    .and_then(|ui| gtk::prelude::GtkWindowExt::focus(&ui.win))
                    .is_some_and(|f| f == *view || f.is_ancestor(view))
        });
        // The ListStore is unsorted. Walk backwards to keep the remaining
        // offsets valid. Unchanged BoxedAnyObjects retain selection and focus.
        for at in (0..old_len).rev() {
            let Some(obj) = self.store.item(at).and_downcast::<BoxedAnyObject>() else {
                continue;
            };
            let row = obj.borrow::<FileRow>();
            let Some(next) = changes.remove(&row.item.path) else {
                continue;
            };
            match next {
                Some(item) if item.stamp == row.item.stamp => (),
                Some(item) => {
                    self.store
                        .splice(at, 1, &[BoxedAnyObject::new(FileRow::new(item, None))])
                }
                None => self.store.remove(at),
            }
        }
        let added: Vec<_> = changes
            .into_values()
            .flatten()
            .map(|item| BoxedAnyObject::new(FileRow::new(item, None)))
            .collect();
        if !added.is_empty() {
            self.store.extend_from_slice(&added)
        }
        if self.store.n_items() == 0 {
            p.content(&message("folder-open-symbolic", "文件夹是空的", ""));
        } else if old_len == 0 {
            p.content(&self.area);
        }
        if let Some(tab) = d.browser.borrow_mut().tab_mut(self.target) {
            tab.selected = super::selected_entries(&selection);
        }
        stats(p, &selection, self.skipped);
        if selection.selection().is_empty()
            && selection.n_items() > 0
            && let Some(view) = cursor
        {
            // GTK otherwise focuses the start of the view on removal. Do not
            // select the new object or disturb the focus of an address entry.
            super::reveal(&view, chosen.minimum().min(selection.n_items() - 1), true);
        }
    }
}

// One relevant event invalidates the filtered snapshot. Coalesce until it
// is safe to hand the next scan to the listing worker. PaneUi::stop removes
// either source, and a new generation never consumes an old notification.
pub(super) fn label_updates(
    desktop: Weak<Desktop>,
    pane: &Rc<PaneUi>,
    target: Target,
    generation: u64,
    watch: sky_harbor::catalog::labels::Watch,
) {
    let panel = Rc::downgrade(pane);
    let source = glib::source::unix_fd_add_local(
        watch.as_raw_fd(),
        IOCondition::IN | IOCondition::ERR | IOCondition::HUP,
        move |_, condition| {
            let Some(p) = panel.upgrade() else {
                return ControlFlow::Break;
            };
            if p.serial.get() != generation {
                return ControlFlow::Break;
            }
            let changed = if condition.intersects(IOCondition::ERR | IOCondition::HUP) {
                None
            } else {
                watch.changed().ok()
            };
            if changed == Some(false) {
                return ControlFlow::Continue;
            }
            if changed.is_none() {
                p.watch.take();
                p.manual_refresh.set(true);
                p.status.set_text("自动更新已停止，请按 F5 重新核对");
                return ControlFlow::Break;
            }
            let panel = panel.clone();
            let desktop = desktop.clone();
            let timer = glib::timeout_add_local(Duration::from_millis(155), move || {
                let (Some(d), Some(p)) = (desktop.upgrade(), panel.upgrade()) else {
                    return ControlFlow::Break;
                };
                if p.serial.get() != generation {
                    return ControlFlow::Break;
                }
                if d.queue.borrow().busy() || p.busy.is_spinning() || p.holding_row() {
                    return ControlFlow::Continue;
                }
                p.watch.take();
                d.reload_pane(target.window, target.pane);
                ControlFlow::Break
            });
            p.watch.replace(Some(timer));
            ControlFlow::Break
        },
    );
    pane.watch.replace(Some(source));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};
    #[test]
    fn records_native_names_and_both_sides_of_renames() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = OsStr::from_bytes(b"file\xff");
        let id = DirectoryId::read(root).unwrap();
        let fd = open(Directory::reopen(root, id).unwrap().file()).unwrap();
        fs::write(root.join(first), b"hi").unwrap();
        fs::write(root.join(".hidden"), b"hi").unwrap();
        fs::rename(root.join(first), root.join("new")).unwrap();
        let mut change = Changes::default();
        change.drain(&fd, false);
        let Update::Partial(rows) = change.resolve(root, id, &Catalog::default()) else {
            panic!()
        };
        assert_eq!(rows.len(), 2);
        assert!(rows[&root.join(first)].is_none());
        assert_eq!(rows[&root.join("new")].as_ref().unwrap().stamp.length, 2);
    }
    #[test]
    fn a_press_during_lookup_rechecks_both_batches_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = DirectoryId::read(root).unwrap();
        let original = root.join(OsStr::from_bytes(b"first\xff"));
        let later = root.join("second");
        let mut pending = Changes::default();
        pending.record("second".into());
        pending.defer(Update::Partial(BTreeMap::from([(original.clone(), None)])));
        fs::write(&original, b"new contents").unwrap();
        let Update::Partial(rows) = pending.resolve(root, id, &Catalog::default()) else {
            panic!("both names must be re-read");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[&original].as_ref().unwrap().stamp.length, 12);
        assert!(rows[&later].is_none());
    }

    #[test]
    fn deferred_changes_stay_bounded_and_keep_directory_loss() {
        let mut pending = Changes::default();
        for i in 0..512 {
            pending.record(i.to_string().into());
        }
        pending.defer(Update::Partial(BTreeMap::from([("one-more".into(), None)])));
        assert!(pending.all && pending.names.is_empty());
        pending.record("after-overflow".into());
        assert!(pending.names.is_empty());
        pending.defer(Update::Gone);
        pending.defer(Update::Rescan);
        assert!(pending.lost);
    }

    #[test]
    fn watch_registration_follows_the_pin_even_after_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("here");
        fs::create_dir(&root).unwrap();
        let id = DirectoryId::read(&root).unwrap();
        let pin = Directory::reopen(&root, id).unwrap();
        let old = tmp.path().join("elsewhere");
        fs::rename(&root, &old).unwrap();
        fs::create_dir(&root).unwrap();
        let fd = open(pin.file()).unwrap();
        drop(pin);
        fs::write(root.join("substitute"), "different").unwrap();
        fs::write(old.join("original"), "expected").unwrap();
        let mut changes = Changes::default();
        changes.drain(&fd, true);
        assert_eq!(changes.names, BTreeSet::from(["original".into()]));
        assert!(matches!(
            changes.resolve(&root, id, &Catalog::default()),
            Update::Gone
        ));
    }

    #[test]
    fn never_rebinds_to_a_substitute_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("here");
        fs::create_dir(&root).unwrap();
        let id = DirectoryId::read(&root).unwrap();
        let fd = open(Directory::reopen(&root, id).unwrap().file()).unwrap();
        fs::rename(&root, dir.path().join("elsewhere")).unwrap();
        fs::create_dir(&root).unwrap();
        let mut change = Changes::default();
        change.drain(&fd, true);
        assert!(change.lost);
        assert!(matches!(
            change.resolve(&root, id, &Catalog::default()),
            Update::Gone
        ));
    }
}
