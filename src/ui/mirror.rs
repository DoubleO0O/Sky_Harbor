//! Optional compositor integration. GDK surface ownership stays on the main
//! thread. File paths and live handles never share a wire message.
use super::{Desktop, Id};
mod workspace;
use futures_channel::oneshot;
use gdk_wayland::WaylandToplevel;
use gtk::{gio, glib, prelude::*};
use sky_harbor::{
    fs_ops::Control,
    integration::{
        Action, Capability, Client, Connection, Direction, Error, Focus, Handle, Id as Session,
        Outcome, Slot, Status,
    },
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::{Rc, Weak},
    time::Duration,
};

pub(super) struct Bridge {
    workspace: workspace::Workbench,
    client: OnceCell<Result<Client, Error>>,
    warned: Cell<bool>,
}
impl Bridge {
    pub fn new() -> Self {
        Self {
            workspace: workspace::Workbench::default(),
            client: OnceCell::new(),
            warned: Cell::new(false),
        }
    }
    fn client(&self) -> Result<Client, Error> {
        self.client.get_or_init(Client::current).clone()
    }
}

/// The export stays alive until this mapping ends. Dropping it, including
/// a late callback after timeout, releases the GDK export exactly once.
struct Export {
    surface: glib::WeakRef<WaylandToplevel>,
    handle: Handle,
}
impl Drop for Export {
    fn drop(&mut self) {
        if let Some(surface) = self.surface.upgrade()
            && !surface.is_destroyed()
        {
            surface.drop_exported_handle(&String::from(self.handle.clone()))
        }
    }
}

pub(super) struct Binding {
    window: glib::WeakRef<gtk::Window>,
    export: RefCell<Option<Export>>,
    session: RefCell<Option<Session>>,
    in_flight: RefCell<Vec<Weak<Control>>>,
    placement: RefCell<Weak<Control>>,
    preview: RefCell<Weak<Control>>,
}

impl Binding {
    fn track(&self, cancel: &Rc<Control>) {
        let mut tasks = self.in_flight.borrow_mut();
        tasks.retain(|w| w.strong_count() != 0);
        tasks.push(Rc::downgrade(cancel));
    }
    fn replace(&self, slot: &RefCell<Weak<Control>>) -> Rc<Control> {
        let control = Rc::new(Control::default());
        if let Some(previous) = slot.replace(Rc::downgrade(&control)).upgrade() {
            previous.cancel()
        }
        self.track(&control);
        control
    }
    pub fn cancel_placement(&self) {
        if let Some(c) = self.placement.take().upgrade() {
            c.cancel()
        }
    }
    pub fn cancel_preview(&self) {
        if let Some(c) = self.preview.take().upgrade() {
            c.cancel()
        }
    }
    fn unmap(&self, desktop: &Desktop) {
        for c in self.in_flight.take().iter().filter_map(Weak::upgrade) {
            c.cancel()
        }
        let export = self.export.take();
        let session = self.session.take();
        if let (Some(export), Some(session), Ok(client)) = (
            export,
            session,
            desktop
                .mirror
                .client
                .get()
                .cloned()
                .unwrap_or(Err(Error::Unavailable)),
        ) {
            let window = export.handle.clone();
            // Destruction of the Wayland resource is authoritative. This
            // notice is best effort and must never bind to the next session.
            desktop.worker(
                move || {
                    let cancel = Control::default();
                    let mut conn = client.connect(&cancel)?;
                    if conn.session() != &session {
                        return Err(Error::Changed);
                    }
                    let t = conn.ticket(Action::Close { window }, Duration::from_millis(300))?;
                    conn.execute(&t, &cancel, || {})
                },
                |_, _| {},
            );
        }
    }
    async fn handle(&self, session: &Session, cancel: &Control) -> Result<Handle, Error> {
        live(cancel)?;
        let window = self
            .window
            .upgrade()
            .filter(|w| w.is_mapped())
            .ok_or(Error::Cancelled)?;
        let surface = window
            .surface()
            .and_downcast::<WaylandToplevel>()
            .ok_or(Error::Unsupported)?;
        if let Some(export) = self.export.borrow().as_ref() {
            if export.surface.upgrade().as_ref() != Some(&surface) {
                return Err(Error::Changed);
            }
            self.session.replace(Some(session.clone()));
            return Ok(export.handle.clone());
        }
        let (tx, rx) = oneshot::channel();
        let sender = RefCell::new(Some(tx));
        let started = surface.export_handle(move |surface, result| {
            let value = result.map_err(|_| Error::Unsupported).and_then(|token| {
                match Handle::try_from(token.to_owned()) {
                    Ok(handle) => Ok(Export {
                        surface: surface.downgrade(),
                        handle,
                    }),
                    Err(e) => {
                        surface.drop_exported_handle(token);
                        Err(e)
                    }
                }
            });
            if let Some(tx) = sender.take() {
                let _ = tx.send(value);
            }
        });
        if !started {
            return Err(Error::Unsupported);
        }
        let export = glib::future_with_timeout(Duration::from_millis(550), rx)
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Cancelled)??;
        live(cancel)?;
        if !window.is_mapped() || window.surface().as_ref() != Some(surface.upcast_ref()) {
            return Err(Error::Changed);
        }
        self.session.replace(Some(session.clone()));
        Ok(self
            .export
            .borrow_mut()
            .get_or_insert(export)
            .handle
            .clone())
    }
}

fn live(cancel: &Control) -> Result<(), Error> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

async fn connect(
    client: Result<Client, Error>,
    cap: Capability,
    cancel: &Control,
) -> Result<Connection, Error> {
    live(cancel)?;
    let client = client?;
    let token = cancel.clone();
    let conn = gio::spawn_blocking(move || client.connect(&token))
        .await
        .map_err(|_| Error::Unavailable)??;
    live(cancel)?;
    if !conn.supports(cap) {
        return Err(Error::Unsupported);
    }
    Ok(conn)
}

async fn send(mut conn: Connection, action: Action, cancel: &Control) -> Result<Outcome, Error> {
    live(cancel)?;
    let ticket = conn.ticket(action, Duration::from_millis(1400))?;
    let token = cancel.clone();
    let out = gio::spawn_blocking(move || conn.execute(&ticket, &token, || {}))
        .await
        .map_err(|_| Error::Unavailable)??;
    live(cancel)?;
    match out.status {
        Status::Completed | Status::Existing | Status::Partial => Ok(out),
        Status::Denied => Err(Error::Untrusted),
        Status::Incompatible => Err(Error::Incompatible),
        Status::Timeout => Err(Error::Timeout),
        Status::Closed | Status::Changed => Err(Error::Changed),
        Status::NoSlot => Err(Error::NoSlot),
        Status::NotReady | Status::Unavailable | Status::Cancelled => Err(Error::Unavailable),
        Status::Accepted => Err(Error::Protocol),
    }
}

#[derive(Clone, Copy)]
pub(super) enum Intent {
    Locate,
    Place,
    Cycle(Direction),
}
impl Intent {
    pub const MENU: [Self; 3] = [
        Self::Place,
        Self::Cycle(Direction::Previous),
        Self::Cycle(Direction::Next),
    ];
    pub fn description(self) -> (&'static str, &'static str) {
        match self {
            Self::Locate => ("find-location-symbolic", "定位到另一格"),
            Self::Place => ("go-jump-symbolic", "将本窗口移到另一格"),
            Self::Cycle(Direction::Previous) => ("go-previous-symbolic", "本格上一张卡"),
            Self::Cycle(Direction::Next) => ("go-next-symbolic", "本格下一张卡"),
        }
    }
    fn action(self, window: Handle) -> Action {
        match self {
            Self::Locate => Action::Locate {
                window,
                target: Slot::Other,
                focus: Focus::Preserve,
            },
            Self::Place => Action::Place {
                window,
                target: Slot::Other,
                focus: Focus::Take,
            },
            Self::Cycle(direction) => Action::Cycle { window, direction },
        }
    }
    fn capability(self) -> Capability {
        match self {
            Self::Locate => Capability::Locate,
            Self::Place => Capability::Place,
            Self::Cycle(_) => Capability::Cycle,
        }
    }
}

impl Desktop {
    pub(super) fn bind_window(&self, win: &impl IsA<gtk::Window>) -> Rc<Binding> {
        let win = win.upcast_ref::<gtk::Window>();
        let binding = Rc::new(Binding {
            window: win.downgrade(),
            export: RefCell::default(),
            session: RefCell::default(),
            placement: RefCell::default(),
            preview: RefCell::default(),
            in_flight: RefCell::default(),
        });
        let owner = binding.clone();
        let weak = self.weak.clone();
        win.connect_unmap(move |_| {
            if let Some(d) = weak.upgrade() {
                owner.unmap(&d)
            }
        });
        binding
    }

    pub(super) fn mirror_switch(&self, list: &gtk::Box, pop: &gtk::Popover) {
        let switch = gtk::CheckButton::with_label("外部定位到另一格，保留原焦点");
        let weak = self.weak.clone();
        let btn = switch.downgrade();
        pop.connect_show(move |_| {
            if let (Some(d), Some(btn)) = (weak.upgrade(), btn.upgrade()) {
                let enabled = d.browser.borrow().mirror_locate;
                btn.set_active(enabled);
            }
        });
        let weak = self.weak.clone();
        switch.connect_toggled(move |btn| {
            let Some(d) = weak.upgrade() else { return };
            if d.browser.borrow().mirror_locate == btn.is_active() {
                return;
            }
            d.browser.borrow_mut().mirror_locate = btn.is_active();
            d.mirror.warned.set(false);
            if !btn.is_active() {
                for w in d.windows.borrow().values() {
                    w.binding.cancel_placement()
                }
            }
            d.save(d.browser.borrow().session_snapshot())
        });
        list.append(&switch);
    }

    fn fallback(&self, id: Id, error: Error, message: &str, automatic: bool) {
        if error != Error::Cancelled && !(automatic && self.mirror.warned.replace(true)) {
            self.alert(id, &format!("{error}，{message}"))
        }
    }

    pub(super) fn mirror_window(&self, id: Id, intent: Intent) {
        let Some(w) = self.ui(id) else { return };
        let binding = w.binding.clone();
        let cancel = binding.replace(&binding.placement);
        let weak = self.weak.clone();
        let client = self.mirror.client();
        glib::spawn_future_local(async move {
            let result = async {
                let conn = connect(client, intent.capability(), &cancel).await?;
                let handle = binding.handle(conn.session(), &cancel).await?;
                send(conn, intent.action(handle), &cancel).await
            }
            .await;
            if let Some(d) = weak.upgrade()
                && !cancel.is_cancelled()
            {
                if let Err(e) = result {
                    let locate = matches!(intent, Intent::Locate);
                    d.fallback(
                        id,
                        e,
                        if locate {
                            "已在普通标签页中定位"
                        } else {
                            "保留当前窗口"
                        },
                        locate,
                    );
                } else {
                    d.mirror.warned.set(false)
                }
            }
        });
    }
}

pub(super) struct PreparedPreview {
    connection: Connection,
    source: Handle,
    cancel: Rc<Control>,
}

impl PreparedPreview {
    pub(super) fn control(&self) -> Control {
        self.cancel.as_ref().clone()
    }
}

impl Desktop {
    pub(super) fn preview_other(&self, id: Id) {
        let Some(ui) = self.ui(id) else { return };
        let Some(file) = self.preview_file(id) else {
            return;
        };
        let Some(original) = self.target(id) else {
            return;
        };
        let Some(pane) = self.pane_ui(id, original.pane) else {
            return;
        };
        let generation = pane.serial.get();
        let selection = pane.selection_revision.get();
        let panel = Rc::downgrade(&pane);
        let binding = ui.binding.clone();
        let cancel = binding.replace(&binding.preview);
        let client = self.mirror.client();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let prepared = async {
                let connection = connect(client, Capability::Preview, &cancel).await?;
                let source = binding.handle(connection.session(), &cancel).await?;
                Ok(PreparedPreview {
                    connection,
                    source,
                    cancel: cancel.clone(),
                })
            }
            .await;
            let Some(d) = weak.upgrade() else { return };
            let Some(pane) = panel.upgrade() else { return };
            if cancel.is_cancelled()
                || d.target(id) != Some(original)
                || !d
                    .pane_ui(id, original.pane)
                    .is_some_and(|p| Rc::ptr_eq(&pane, &p))
                || generation != pane.serial.get()
                || selection != pane.selection_revision.get()
            {
                return;
            }
            let selected = d.selected(id);
            if selected.len() != 1
                || selected[0].item.path != file.path
                || selected[0].item.id() != file.id()
            {
                return;
            }
            let intent = match prepared {
                Ok(plan) => Some(plan),
                Err(e) => {
                    d.fallback(id, e, "已在本地预览", false);
                    None
                }
            };
            d.display_preview(id, file, intent)
        });
    }

    pub(super) fn place_preview(&self, id: Id, win: &gtk::Window, plan: PreparedPreview) {
        let PreparedPreview {
            connection,
            source,
            cancel,
        } = plan;
        let binding = self.bind_window(win);
        binding.track(&cancel);
        let weak = self.weak.clone();
        let preview = win.downgrade();
        glib::spawn_future_local(async move {
            let result = async {
                let window = binding.handle(connection.session(), &cancel).await?;
                send(
                    connection,
                    Action::Preview {
                        source,
                        window,
                        target: Slot::Other,
                    },
                    &cancel,
                )
                .await
            }
            .await;
            if let Err(e) = result
                && !cancel.is_cancelled()
                && let (Some(d), Some(win)) = (weak.upgrade(), preview.upgrade())
                && let Some(ui) = d.ui(id)
                && win.is_mapped()
            {
                // Change this very same surface to a local transient. Do not
                // present a second window or activate it on a late response.
                win.set_transient_for(Some(&ui.win));
                win.set_destroy_with_parent(true);
                d.fallback(id, e, "已保留本地预览", false);
            }
        });
    }
}
