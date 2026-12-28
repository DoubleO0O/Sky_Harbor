use super::{Desktop, Place, Target};
use gdk_wayland::WaylandDisplay;
use gtk::{glib, prelude::*};
use std::time::{Duration, Instant};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::wl_callback::{Event, WlCallback},
};

// GTK owns the socket and is its only reader. This private queue receives
// just our sync reply. Never perform a blocking roundtrip on the GTK thread.
#[derive(Default)]
struct Confirmation(bool);

impl Dispatch<WlCallback, ()> for Confirmation {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, Event::Done { .. }) {
            state.0 = true;
        }
    }
}

/// Mirror sends close to every toplevel *after* stopping its dispatch loop
/// during DRM logout. Only a live compositor can acknowledge a later sync.
/// A missing reply must never retire a card or publish a smaller session.
pub(super) async fn still_serving(display: &WaylandDisplay) -> bool {
    let Some(proxy) = display.wl_display() else {
        return false;
    };
    let Some(backend) = proxy.backend().upgrade() else {
        return false;
    };
    let mut queue = Connection::from_backend(backend).new_event_queue::<Confirmation>();
    let _callback = proxy.sync(&queue.handle(), ());
    display.flush();
    let mut reply = Confirmation::default();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !display.is_closed() {
        if queue.dispatch_pending(&mut reply).is_err() {
            return false;
        }
        if reply.0 {
            return true;
        }
        glib::timeout_future(Duration::from_millis(8)).await;
    }
    false
}

impl Desktop {
    /// A draft and a dialog exist only in the live UI. Neither can be
    /// recovered from the browser model after destroying the window.
    pub(super) fn disposable_home(&self) -> Option<Target> {
        let target = self.browser.borrow().replaceable_home()?;
        let ui = self.ui(target.window)?;
        let pane = self.pane_ui(target.window, target.pane)?;
        if ui.panels.active()
            || ui.preview.borrow().is_some()
            || ui.closing.borrow().is_some()
            || pane.editing_location()
            || pane.location.text().as_str() != Place::Home.title()
            || pane.search.is_visible()
            || pane.holding_row()
        {
            return None;
        }
        Some(target)
    }

    pub(super) fn cancel_checkpoint(&self) {
        if let Some(pending) = self.checkpoint.take() {
            pending.remove()
        }
    }

    /// Coalesce navigation bursts. Explicit closes and preferences save
    /// immediately. Refreshing a directory does not schedule another write.
    pub(super) fn schedule_checkpoint(&self) {
        self.cancel_checkpoint();
        let weak = self.weak.clone();
        let timer = glib::timeout_add_local_once(Duration::from_millis(650), move || {
            let Some(d) = weak.upgrade() else { return };
            d.checkpoint.take();
            let browser = d.browser.borrow();
            if !browser.windows.is_empty() && !browser.only_home() {
                d.save(browser.session_snapshot());
            }
        });
        self.checkpoint.set(Some(timer));
    }
}
