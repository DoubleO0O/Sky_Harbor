//! GTK may bind hundreds of off-screen rows. Use viewport geometry at dispatch
//! time and weak row identities, never a list index or a displayed filename.
use super::{Desktop, pane::PaneUi, viewer};
use gtk::{
    gdk,
    glib::{self, BoxedAnyObject},
    prelude::*,
};
use sky_harbor::{
    catalog::scan::Item,
    fs_ops::{Control, EntryId},
    preview::{self, Preview, raster::Frame},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    rc::{Rc, Weak},
    time::Duration,
};

const EDGE: u32 = 128;
const PARALLEL: usize = 2;
const MAX_CACHE: usize = 128; // <= 8 MiB of decoded RGBA, plus object overhead
const MAX_WATCHED: usize = 2048;

#[derive(Clone, Eq, PartialEq)]
struct Key(PathBuf, EntryId);

struct Slot {
    key: Key,
    owner: Weak<PaneUi>,
    generation: u64,
    row: glib::WeakRef<gtk::ListItem>,
    expected: glib::WeakRef<BoxedAnyObject>,
    icon: glib::WeakRef<gtk::Image>,
}
impl Slot {
    fn current(&self) -> bool {
        let (Some(p), Some(row), Some(item)) = (
            self.owner.upgrade(),
            self.row.upgrade(),
            self.expected.upgrade(),
        ) else {
            return false;
        };
        p.serial.get() == self.generation && row.item().as_ref() == Some(item.upcast_ref())
    }
    fn visible(&self) -> bool {
        let (Some(p), Some(img)) = (self.owner.upgrade(), self.icon.upgrade()) else {
            return false;
        };
        img.is_mapped()
            && img.compute_bounds(&p.body).is_some_and(|r| {
                r.y() < p.body.height() as f32
                    && r.y() + r.height() > 0.
                    && r.x() < p.body.width() as f32
                    && r.x() + r.width() > 0.
            })
    }
}

#[derive(Default)]
pub(super) struct Pool {
    bound: VecDeque<Slot>,
    active: Vec<(Key, Control)>,
    cache: VecDeque<(Key, Option<gdk::Texture>)>,
    scheduled: bool,
}

impl Pool {
    fn cached(&mut self, key: &Key) -> Option<Option<gdk::Texture>> {
        let i = self.cache.iter().position(|(k, _)| k == key)?;
        let found = self.cache.remove(i)?;
        let result = found.1.clone();
        self.cache.push_back(found);
        Some(result)
    }
    fn next(&mut self) -> Vec<(Key, Control)> {
        self.scheduled = false;
        self.bound.retain(Slot::current);
        let mut wanted = Vec::new();
        for slot in &self.bound {
            if slot.visible() && !wanted.contains(&slot.key) {
                wanted.push(slot.key.clone())
            }
        }
        for (key, cancel) in &self.active {
            if !wanted.contains(key) {
                cancel.cancel()
            }
        }
        let mut work = Vec::new();
        for key in wanted {
            if let Some(result) = self.cached(&key) {
                self.apply(&key, result.as_ref());
            } else if self.active.len() < PARALLEL && !self.active.iter().any(|(k, _)| *k == key) {
                let task = (key, Control::default());
                self.active.push(task.clone());
                work.push(task)
            }
        }
        work
    }
    fn apply(&mut self, key: &Key, value: Option<&gdk::Texture>) {
        self.bound.retain(|slot| {
            if slot.key != *key {
                return true;
            }
            if slot.current()
                && let Some(texture) = value
                && let Some(icon) = slot.icon.upgrade()
            {
                icon.set_paintable(Some(texture));
            }
            false
        })
    }
    fn finish(&mut self, key: Key, result: Option<Frame>, cancelled: bool) {
        self.active.retain(|(k, _)| *k != key);
        if cancelled {
            return;
        }
        let texture = result.map(viewer::texture);
        self.apply(&key, texture.as_ref());
        self.cache.push_back((key, texture));
        if self.cache.len() > MAX_CACHE {
            self.cache.pop_front();
        }
    }
}

impl Desktop {
    pub(super) fn bind_thumbnail(
        &self,
        item: &Item,
        row: &gtk::ListItem,
        object: &BoxedAnyObject,
        icon: &gtk::Image,
        pane: &Rc<PaneUi>,
    ) {
        if item.stamp.length > 32 * 1024 * 1024 || !preview::thumbnail_candidate(&item.path) {
            return;
        }
        let key = Key(item.path.clone(), item.id());
        {
            let mut pool = self.thumbnails.borrow_mut();
            if let Some(cached) = pool.cached(&key) {
                if let Some(texture) = cached {
                    icon.set_paintable(Some(&texture))
                }
                return;
            }
            if pool.bound.len() >= MAX_WATCHED {
                pool.bound.retain(Slot::current);
                if pool.bound.len() >= MAX_WATCHED {
                    pool.bound.pop_front();
                }
            }
            pool.bound.push_back(Slot {
                key,
                owner: Rc::downgrade(pane),
                generation: pane.serial.get(),
                row: row.downgrade(),
                expected: object.downgrade(),
                icon: icon.downgrade(),
            });
        }
        self.schedule_thumbnails();
    }
    pub(super) fn watch_viewport(&self, scroller: &gtk::ScrolledWindow) {
        let adj = scroller.vadjustment();
        let weak = self.weak.clone();
        adj.connect_value_changed(move |_| {
            if let Some(d) = weak.upgrade() {
                d.schedule_thumbnails()
            }
        });
        let weak = self.weak.clone();
        adj.connect_changed(move |_| {
            if let Some(d) = weak.upgrade() {
                d.schedule_thumbnails()
            }
        });
        let weak = self.weak.clone();
        scroller.connect_map(move |_| {
            if let Some(d) = weak.upgrade() {
                d.schedule_thumbnails()
            }
        });
        let weak = self.weak.clone();
        scroller.connect_unmap(move |_| {
            if let Some(d) = weak.upgrade() {
                d.schedule_thumbnails()
            }
        });
    }
    fn schedule_thumbnails(&self) {
        {
            let mut pool = self.thumbnails.borrow_mut();
            if pool.scheduled || (pool.bound.is_empty() && pool.active.is_empty()) {
                return;
            }
            pool.scheduled = true;
        }
        let weak = self.weak.clone();
        glib::timeout_add_local_once(Duration::from_millis(60), move || {
            if let Some(d) = weak.upgrade() {
                d.dispatch_thumbnails()
            }
        });
    }
    fn dispatch_thumbnails(&self) {
        let work = self.thumbnails.borrow_mut().next();
        for (key, task) in work {
            let source = key.clone();
            let token = task.clone();
            self.worker(
                move || {
                    let Preview::Image(png) =
                        preview::load(&source.0, source.1, EDGE, &token).ok()?
                    else {
                        return None;
                    };
                    let frame = Frame::decode(&png, EDGE).ok()?;
                    source.1.verify(&source.0).ok()?;
                    Some(frame)
                },
                move |d, result| {
                    d.thumbnails
                        .borrow_mut()
                        .finish(key, result, task.is_cancelled());
                    if !d.thumbnails.borrow().scheduled {
                        d.dispatch_thumbnails()
                    }
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_hard_link_in_a_replacement_parent_cannot_hit_the_thumbnail_cache() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("images");
        let other = dir.path().join("other");
        let path = parent.join("picture.png");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(&path, "bad image").unwrap();
        std::fs::hard_link(&path, other.join("picture.png")).unwrap();
        let old = EntryId::read(&path).unwrap();
        let mut pool = Pool::default();
        pool.finish(Key(path.clone(), old), None, false);
        std::fs::rename(&parent, dir.path().join("saved")).unwrap();
        std::fs::rename(other, parent).unwrap();
        let new = EntryId::read(&path).unwrap();
        assert_eq!(old.stamp, new.stamp);
        assert!(pool.cached(&Key(path, new)).is_none());
    }

    #[test]
    fn negative_cache_is_bounded_and_a_new_generation_is_not_a_hit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo");
        std::fs::write(&path, "bad").unwrap();
        let old = EntryId::read(&path).unwrap();
        let mut pool = Pool::default();
        for i in 0..MAX_CACHE + 10 {
            pool.finish(Key(dir.path().join(i.to_string()), old), None, false);
        }
        assert_eq!(pool.cache.len(), MAX_CACHE);
        assert!(pool.cached(&Key(dir.path().join("0"), old)).is_none());
        let item = Key(path.clone(), old);
        pool.finish(item.clone(), None, false);
        assert!(pool.cached(&item).is_some());
        std::fs::write(&path, "changed").unwrap();
        let current = Key(path.clone(), EntryId::read(&path).unwrap());
        assert!(pool.cached(&current).is_none());
        pool.finish(current.clone(), None, true);
        assert!(pool.cached(&current).is_none());
    }
}
