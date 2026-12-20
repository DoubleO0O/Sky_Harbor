//! Reordering tabs or closing an unrelated one must not restart a directory
//! scan, discard an address being edited, or disturb the other pane.
use super::{Desktop, Id};
use gtk::prelude::*;
use sky_harbor::navigation::{CloseTab, TabId, Window};

pub(super) enum Edit {
    Select(TabId),
    Move(TabId, TabId),
    Step { previous: bool, reorder: bool },
    Close(TabId),
}

#[derive(Debug, PartialEq, Eq)]
enum Update {
    Unchanged,
    Strip,
    Page,
    Layout,
    CloseWindow,
}

impl Edit {
    fn apply(self, window: &mut Window, index: usize) -> Option<Update> {
        let pane = window.panes.get_mut(index)?;
        let current = pane.tab().id;
        match self {
            Self::Step { previous, reorder } => {
                let len = pane.tabs.len();
                let to = (pane.current + if previous { len - 1 } else { 1 }) % len;
                if to == pane.current {
                    Some(Update::Unchanged)
                } else if reorder {
                    pane.reorder(current, to).then_some(Update::Strip)
                } else {
                    pane.current = to;
                    Some(Update::Page)
                }
            }
            Self::Select(key) => {
                if key == current {
                    Some(Update::Unchanged)
                } else {
                    pane.activate(key).then_some(Update::Page)
                }
            }
            Self::Move(key, target) => {
                // A drag may outlive a shortcut that changes the order.
                let to = pane.tabs.iter().position(|tab| tab.id == target)?;
                if key == target {
                    Some(Update::Unchanged)
                } else {
                    pane.reorder(key, to).then_some(Update::Strip)
                }
            }
            Self::Close(key) => {
                let count = window.panes.len();
                match window.close_tab(index, key) {
                    CloseTab::Missing => None,
                    CloseTab::LastInWindow => Some(Update::CloseWindow),
                    CloseTab::Closed if window.panes.len() != count => Some(Update::Layout),
                    CloseTab::Closed if key == current => Some(Update::Page),
                    CloseTab::Closed => Some(Update::Strip),
                }
            }
        }
    }
}

impl Desktop {
    pub(super) fn edit_tab(&self, id: Id, pane: usize, edit: Edit) -> bool {
        let result = self
            .browser
            .borrow_mut()
            .window_mut(id)
            .and_then(|window| edit.apply(window, pane));
        match result {
            None => return false,
            Some(Update::Unchanged) => (),
            Some(Update::Strip) => {
                if let Some(ui) = self.ui(id) {
                    ui.closing.take();
                }
                self.schedule_checkpoint();
                self.refresh_tabs(id, pane);
            }
            Some(Update::Page) => self.render(id, pane),
            Some(Update::Layout) => self.show(id),
            Some(Update::CloseWindow) => {
                if let Some(ui) = self.ui(id) {
                    ui.win.close()
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sky_harbor::navigation::{Browser, Place};

    #[test]
    fn cycling_or_clicking_the_only_tab_keeps_the_live_page() {
        let mut browser = Browser::default();
        let t = browser.new_window(Place::Home);
        let w = browser.window_mut(t.window).unwrap();
        for previous in [true, false] {
            for reorder in [true, false] {
                assert_eq!(
                    Edit::Step { previous, reorder }.apply(w, 0),
                    Some(Update::Unchanged)
                );
            }
        }
        assert_eq!(Edit::Select(t.tab).apply(w, 0), Some(Update::Unchanged));
        assert_eq!(
            Edit::Move(t.tab, t.tab).apply(w, 0),
            Some(Update::Unchanged)
        );
        assert_eq!(Edit::Close(t.tab).apply(w, 0), Some(Update::CloseWindow));
        assert_eq!(w.pane().tab().id, t.tab);
    }

    #[test]
    fn moving_and_closing_background_tabs_refreshes_only_the_strip() {
        let mut browser = Browser::default();
        let a = browser.new_window(Place::Home);
        let b = browser.new_tab(a.window, Place::Trash).unwrap();
        let c = browser.new_tab(a.window, Place::folder("/items")).unwrap();
        let w = browser.window_mut(a.window).unwrap();
        assert_eq!(Edit::Move(a.tab, c.tab).apply(w, 0), Some(Update::Strip));
        assert_eq!(w.pane().current, 1);
        assert_eq!(
            Edit::Step {
                previous: true,
                reorder: true
            }
            .apply(w, 0),
            Some(Update::Strip)
        );
        assert_eq!(w.pane().current, 0);
        assert_eq!(Edit::Close(b.tab).apply(w, 0), Some(Update::Strip));
        assert_eq!(w.pane().tab().id, c.tab);
        assert_eq!(Edit::Select(b.tab).apply(w, 0), None);
        assert_eq!(Edit::Move(b.tab, a.tab).apply(w, 0), None);
        assert_eq!(Edit::Move(a.tab, b.tab).apply(w, 0), None);
        assert_eq!(Edit::Close(b.tab).apply(w, 0), None);
        assert_eq!(
            Edit::Step {
                previous: true,
                reorder: false
            }
            .apply(w, 0),
            Some(Update::Page)
        );
        assert_eq!(w.pane().tab().id, a.tab);
        assert_eq!(Edit::Close(a.tab).apply(w, 0), Some(Update::Page));
        assert_eq!(w.pane().tab().id, c.tab);
        assert!(w.pane_mut().reopen());
        assert_eq!(w.pane().tab().id, a.tab);
    }

    #[test]
    fn closing_a_page_only_rebuilds_the_layout_when_a_split_disappears() {
        let mut browser = Browser::default();
        let a = browser.new_window(Place::Home);
        let b = browser.new_tab(a.window, Place::Trash).unwrap();
        browser.toggle_split(a.window).unwrap();
        let other = browser.resolve(a.window).unwrap();
        let w = browser.window_mut(a.window).unwrap();
        assert_eq!(Edit::Move(a.tab, other.tab).apply(w, 0), None);
        assert_eq!(Edit::Move(other.tab, a.tab).apply(w, 0), None);
        assert_eq!(Edit::Close(other.tab).apply(w, 0), None);
        assert_eq!(Edit::Close(b.tab).apply(w, 0), Some(Update::Page));
        assert_eq!(w.pane().tab().id, other.tab);
        assert_eq!(Edit::Close(a.tab).apply(w, 0), Some(Update::Layout));
        assert_eq!(w.pane().tab().id, other.tab);
        assert_eq!(Edit::Select(other.tab).apply(w, 1), None);
    }
}
