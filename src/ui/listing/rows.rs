//! Own the scanned data once. Give GTK a stable object only when it actually
//! asks for a row. Dragging, selection and thumbnails depend on that identity.
use super::FileRow;
use gtk::{
    gio::{self, subclass::prelude::*},
    glib::{self, BoxedAnyObject},
    prelude::*,
};
use std::{
    cell::{OnceCell, RefCell},
    rc::Rc,
};

struct Slot {
    data: Rc<FileRow>,
    object: OnceCell<BoxedAnyObject>,
}

impl Slot {
    fn new(row: FileRow) -> Self {
        Self {
            data: Rc::new(row),
            object: OnceCell::new(),
        }
    }

    fn object(&self) -> BoxedAnyObject {
        self.object
            .get_or_init(|| BoxedAnyObject::new(self.data.clone()))
            .clone()
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Rows {
        pub(super) slots: RefCell<Vec<Slot>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Rows {
        const NAME: &'static str = "SkyHarborRows";
        type Type = super::Rows;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for Rows {}

    impl ListModelImpl for Rows {
        fn item_type(&self) -> glib::Type {
            BoxedAnyObject::static_type()
        }

        fn n_items(&self) -> u32 {
            self.slots.borrow().len() as u32
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let slots = self.slots.borrow();
            Some(slots.get(position as usize)?.object().upcast())
        }
    }
}

glib::wrapper! {
    pub struct Rows(ObjectSubclass<imp::Rows>) @implements gio::ListModel;
}

impl Rows {
    pub(super) fn new() -> Self {
        glib::Object::new()
    }

    // Positions here are in scan order, before any optional GTK sorter.
    pub(super) fn row(&self, at: u32) -> Option<Rc<FileRow>> {
        Some(self.imp().slots.borrow().get(at as usize)?.data.clone())
    }

    pub(super) fn append_rows(&self, batch: Vec<FileRow>) {
        if batch.is_empty() {
            return;
        }
        let at = self.n_items();
        let count = batch.len() as u32;
        self.imp()
            .slots
            .borrow_mut()
            .extend(batch.into_iter().map(Slot::new));
        // Observers can synchronously query the model on this signal.
        self.items_changed(at, 0, count);
    }

    pub(super) fn update(&self, at: u32, next: Option<FileRow>) {
        let index = at as usize;
        let added = u32::from(next.is_some());
        let old = {
            let mut slots = self.imp().slots.borrow_mut();
            match next {
                Some(row) => std::mem::replace(&mut slots[index], Slot::new(row)),
                None => slots.remove(index),
            }
        };
        self.items_changed(at, 1, added);
        drop(old);
    }

    #[cfg(test)]
    pub(super) fn materialized(&self) -> usize {
        self.imp()
            .slots
            .borrow()
            .iter()
            .filter(|s| s.object.get().is_some())
            .count()
    }
}
