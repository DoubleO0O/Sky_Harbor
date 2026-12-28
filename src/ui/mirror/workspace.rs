//! The compositor owns placement. The application owns only its own window
//! descriptions. No saved numeric identifier is treated as proof of a live
//! window, even when a newly started browser happens to allocate the same ID.
mod updates;
use super::{Binding, Desktop, Id, Session, connect, live, send};
use gtk::{gio, glib, prelude::*};
use sky_harbor::{
    fs_ops::Control,
    integration::{
        Action, Capability, Error, LiveCard, Outcome, Status,
        workspace::{Changes, Restore, Snapshot},
    },
    navigation::{Place, Target},
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    path::PathBuf,
    rc::{Rc, Weak},
    time::Duration,
};
use updates::DeviceUpdates;

#[derive(Default)]
pub(super) struct Workbench {
    saved: RefCell<Option<Rc<Snapshot>>>,
    links: RefCell<BTreeMap<Id, Weak<Binding>>>,
    active: RefCell<Option<Active>>,
    operation: RefCell<Option<Rc<Control>>>,
    committing: Cell<bool>,
}
struct StartupPage {
    target: Target,
    binding: Weak<Binding>,
    navigation: u64,
}

struct Active {
    plan: Restore,
    cancel: Rc<Control>,
    placeholder: Option<StartupPage>,
    updates: DeviceUpdates,
    attaching: BTreeMap<Id, Weak<Control>>,
}
impl Active {
    fn stop(&mut self) {
        self.cancel.cancel();
        self.updates.stop();
        for task in self.attaching.values().filter_map(Weak::upgrade) {
            task.cancel();
        }
        self.attaching.clear();
    }
    fn retire(&mut self, id: Id) {
        self.plan.closed(id);
        self.updates.retire(id);
        if let Some(task) = self.attaching.remove(&id).and_then(|t| t.upgrade()) {
            task.cancel();
        }
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        self.stop()
    }
}

impl Workbench {
    fn has_unloaded(&self) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|a| a.plan.has_unloaded())
    }

    // A pending-card poll can complete during a new restore. Retiring a
    // hidden card keeps the on-disk snapshot ID, but changes the local copy.
    // Opening a card can change only the set of live bindings.
    fn matches_restore(&self, saved: &Rc<Snapshot>, known: &BTreeMap<Id, Weak<Binding>>) -> bool {
        let links = self.links.borrow();
        self.saved
            .borrow()
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, saved))
            && links.len() == known.len()
            && known
                .iter()
                .all(|(id, binding)| links.get(id).is_some_and(|current| current.ptr_eq(binding)))
    }
    fn retire(&self, id: Id) -> Option<Session> {
        self.links.borrow_mut().remove(&id);
        if let Some(active) = self.active.borrow_mut().as_mut() {
            active.retire(id);
        }
        let mut saved = self.saved.borrow_mut();
        let current = Rc::make_mut(saved.as_mut()?);
        current.retire(id).then(|| current.id.clone())
    }
    fn begin(&self) -> Option<Rc<Control>> {
        let mut op = self.operation.borrow_mut();
        if op.is_some() {
            return None;
        }
        let run = Rc::new(Control::default());
        *op = Some(run.clone());
        Some(run)
    }
    fn current(&self, cancel: &Rc<Control>) -> bool {
        !cancel.is_cancelled()
            && self
                .active
                .borrow()
                .as_ref()
                .is_some_and(|a| Rc::ptr_eq(cancel, &a.cancel))
    }
}

async fn action_in_session(
    d: &Desktop,
    session: &Session,
    action: Action,
    cancel: &Control,
) -> Result<Outcome, Error> {
    let conn = connect(d.mirror.client(), Capability::Workspace, cancel).await?;
    if conn.session() != session {
        return Err(Error::Changed);
    }
    send(conn, action, cancel).await
}

impl Desktop {
    fn bench(&self) -> &Workbench {
        &self.mirror.workspace
    }
    pub(in crate::ui) fn workspace_path(&self) -> PathBuf {
        self.session_path.with_file_name("workspace.json")
    }
    pub(in crate::ui) fn set_workspace(&self, saved: Snapshot) {
        self.bench().saved.replace(Some(Rc::new(saved)));
    }
    pub(in crate::ui) fn has_workspace(&self) -> bool {
        self.bench()
            .saved
            .borrow()
            .as_ref()
            .is_some_and(|s| s.has_cards())
    }
    pub(in crate::ui) fn workspace_busy(&self) -> bool {
        self.bench().operation.borrow().is_some()
    }
    pub(in crate::ui) fn publishing_workspace(&self) -> bool {
        self.bench().committing.get()
    }
    pub(in crate::ui) fn stop_workspace(&self) {
        if let Some(op) = self.bench().operation.take() {
            op.cancel();
        }
        self.bench().active.take();
        self.bench().links.borrow_mut().clear();
    }
    fn live_link(&self, id: Id) -> bool {
        let link = self.bench().links.borrow().get(&id).and_then(Weak::upgrade);
        link.is_some_and(|link| self.ui(id).is_some_and(|ui| Rc::ptr_eq(&ui.binding, &link)))
    }
    fn retire_card(&self, id: Id) {
        let Some(snapshot) = self.bench().retire(id) else {
            return;
        };
        let path = self.workspace_path();
        self.worker(
            move || Snapshot::retire_saved(&path, &snapshot, id),
            |d, result| {
                if result.is_err() {
                    d.alert_active("关闭记录未能写入，下次恢复前请检查工作台")
                }
            },
        );
    }
    pub(in crate::ui) fn retire_window(&self, id: Id) {
        if self.live_link(id) {
            self.retire_card(id)
        }
        if self.windows.borrow().len() == 1 {
            self.stop_workspace()
        }
    }
    fn vacant_home(&self) -> Option<StartupPage> {
        let target = self.browser.borrow().replaceable_home()?;
        let ui = self.ui(target.window)?;
        let pane = self.pane_ui(target.window, target.pane)?;
        // An address draft and a dialog exist only in the live UI. Neither
        // can be recovered from the saved browser after destroying the window.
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
        Some(StartupPage {
            target,
            binding: Rc::downgrade(&ui.binding),
            navigation: ui.navigation_revision(),
        })
    }
    fn unchanged_home(&self, candidate: &StartupPage) -> bool {
        !self.queue.borrow().busy()
            && self.vacant_home().is_some_and(|now| {
                now.target == candidate.target
                    && now.binding.ptr_eq(&candidate.binding)
                    && now.navigation == candidate.navigation
            })
    }
    fn discard_home(&self, id: Id) {
        let ui = self.windows.borrow_mut().remove(&id);
        self.browser.borrow_mut().close_window(id);
        if let Some(ui) = ui {
            ui.stop();
            ui.win.destroy();
        }
    }
    fn refresh_resume_links(&self) {
        let pages = self
            .browser
            .borrow()
            .windows
            .iter()
            .flat_map(|w| {
                w.panes
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| p.tab().place == Place::Home)
                    .map(move |(i, _)| (w.id, i))
            })
            .collect::<Vec<_>>();
        for (id, n) in pages {
            self.reload_pane(id, n)
        }
    }
    pub(in crate::ui) fn save_workspace(&self) {
        if self.queue.borrow().busy() {
            self.alert_busy_queue("文件任务完成后再保存工作台");
            return;
        }
        if self.bench().has_unloaded() {
            self.alert_active("还有未加载的卡，已保留上次工作台。请先继续恢复");
            return;
        }
        let Ok(saved) = Snapshot::capture(&*self.browser.borrow()) else {
            self.alert_active("当前窗口状态无法保存");
            return;
        };
        let Some(run) = self.bench().begin() else {
            self.alert_active("已有工作台操作正在进行");
            return;
        };
        let links = self
            .windows
            .borrow()
            .iter()
            .map(|(&id, w)| {
                w.binding.track(&run);
                (id, w.binding.clone())
            })
            .collect::<Vec<_>>();
        let Some(d) = self.weak.upgrade() else { return };
        glib::spawn_future_local(async move {
            let outcome = async {
                let conn = connect(d.mirror.client(), Capability::Workspace, &run).await?;
                let mut cards = Vec::with_capacity(links.len());
                for (card, link) in &links {
                    cards.push(LiveCard {
                        card: *card,
                        window: link.handle(conn.session(), &run).await?,
                    });
                }
                let out = send(conn, saved.save_action(cards)?, &run).await?;
                if out.status == Status::Partial || !out.cards.is_empty() {
                    return Err(Error::Protocol);
                }
                live(&run)?;
                Ok(())
            }
            .await;
            if !d
                .bench()
                .operation
                .borrow()
                .as_ref()
                .is_some_and(|c| Rc::ptr_eq(c, &run))
            {
                return;
            }
            if let Err(error) = outcome {
                d.bench().operation.take();
                d.alert_active(&format!("{error}，未覆盖上次工作台"));
                return;
            }
            // Publish locally only after the compositor has acknowledged the
            // new immutable ID. A failed write leaves the old pair available.
            let path = d.workspace_path();
            let copy = saved.clone();
            d.bench().committing.set(true);
            let guard = d.app.hold();
            let result = gio::spawn_blocking(move || copy.persist(&path)).await;
            d.bench().committing.set(false);
            d.bench().operation.take();
            if matches!(result, Ok(Ok(()))) {
                d.bench().active.take();
                let count = links.len();
                d.bench().links.replace(
                    links
                        .into_iter()
                        .map(|(id, link)| (id, Rc::downgrade(&link)))
                        .collect(),
                );
                d.set_workspace(saved);
                d.refresh_resume_links();
                d.alert_active(&format!("已保存工作台中的 {count} 个文件窗口"));
            } else {
                d.alert_active("无法写入本地工作台，请检查空间和原有快照");
            }
            drop(guard);
        });
    }
}

impl Desktop {
    pub(in crate::ui) fn continue_workspace(&self) {
        if self.queue.borrow().busy() {
            self.alert_busy_queue("请等待文件任务结束再继续工作台");
            return;
        }
        let Some(saved) = self
            .bench()
            .saved
            .borrow()
            .clone()
            .filter(|s| s.has_cards())
        else {
            self.alert_active("没有可继续的已保存工作台");
            return;
        };
        let known = self.bench().links.borrow().clone();
        let vacant = if known.is_empty() {
            self.vacant_home()
        } else {
            None
        };
        if known.is_empty() && vacant.is_none() {
            self.alert_active("已保留当前内容。请在只打开一个全新首页时继续工作台");
            return;
        }
        let Some(run) = self.bench().begin() else {
            self.alert_active("已有工作台操作正在进行");
            return;
        };
        let Some(d) = self.weak.upgrade() else { return };
        let action = saved.restore_action(&self.inventory.borrow());
        let guard = self.app.hold();
        glib::spawn_future_local(async move {
            let start = async {
                let conn = connect(d.mirror.client(), Capability::Workspace, &run).await?;
                let session = conn.session().clone();
                let updates = DeviceUpdates::from_request(&action)?;
                let out = send(conn, action, &run).await?;
                live(&run)?;
                if !d.bench().matches_restore(&saved, &known) {
                    return Err(Error::Changed);
                }
                let mut plan = Restore::new((*saved).clone(), session.clone());
                for card in known.into_keys() {
                    if !d.live_link(card) {
                        return Err(Error::Changed);
                    }
                    plan.reuse_live(card)?;
                }
                // Persist authoritative closes before waiting on the device
                // check. Only a fully validated frame can retire a descriptor.
                let staged = plan.stage_begin(&session, &out)?;
                for &card in staged.retired() {
                    d.retire_card(card);
                }
                let expected = d.bench().saved.borrow().clone().ok_or(Error::Changed)?;
                let links = d.bench().links.borrow().clone();
                if !d.verify_devices().await {
                    return Err(Error::Changed);
                }
                live(&run)?;
                if d.queue.borrow().busy()
                    || vacant.as_ref().is_some_and(|home| !d.unchanged_home(home))
                    || !d.bench().matches_restore(&expected, &links)
                    || links.keys().any(|card| !d.live_link(*card))
                {
                    return Err(Error::Changed);
                }
                let changes = staged.finish(&mut plan, &d.inventory.borrow())?;
                Ok((plan, changes, updates))
            }
            .await;
            if !d
                .bench()
                .operation
                .borrow()
                .as_ref()
                .is_some_and(|c| Rc::ptr_eq(c, &run))
            {
                return;
            }
            d.bench().operation.take();
            match start {
                Err(e) => d.alert_active(&format!("{e}，已保留当前页面，可从菜单继续本地会话")),
                Ok((plan, changes, updates)) => {
                    let mut placeholder = None;
                    if let Some(home) = vacant {
                        let mut shell = saved.shell(&d.browser.borrow());
                        d.discard_home(home.target.window);
                        if changes.open.is_empty() {
                            let home = shell.new_window(Place::Home).window;
                            d.browser.replace(shell);
                            d.show_window(home, false);
                            placeholder = d.vacant_home();
                        } else {
                            d.browser.replace(shell);
                        }
                    }
                    let cancel = Rc::new(Control::default());
                    d.bench().active.replace(Some(Active {
                        plan,
                        cancel: cancel.clone(),
                        placeholder,
                        updates,
                        attaching: BTreeMap::new(),
                    }));
                    d.apply_workspace(changes, &cancel, true);
                    d.workspace_devices();
                    d.poll_workspace(cancel);
                }
            }
            drop(guard);
        });
    }

    fn apply_workspace(&self, changes: Changes, cancel: &Rc<Control>, initial: bool) {
        if !self.bench().current(cancel) {
            return;
        }
        let closed = changes.close.len();
        if !changes.open.is_empty() {
            let home = self
                .bench()
                .active
                .borrow_mut()
                .as_mut()
                .and_then(|a| a.placeholder.take());
            if let Some(ref point) = home
                && self.unchanged_home(point)
            {
                self.discard_home(point.target.window);
            }
        }
        let opened = changes.open.len();
        for window in changes.open {
            let id = window.id;
            if self.ui(id).is_some() || self.browser.borrow().window(id).is_some() {
                self.alert_active("窗口标识冲突，已保留当前标签");
                continue;
            }
            {
                let mut browser = self.browser.borrow_mut();
                browser.windows.push(window);
                if browser.active.is_none() {
                    browser.active = Some(id)
                }
            }
            self.show_window(id, false);
            self.adopt_card(id, cancel);
        }
        if !changes.missing.is_empty() || !changes.offline.is_empty() || closed > 0 {
            self.alert_active(&format!(
                "工作台有 {} 张离线卡、{} 张缺失卡、{} 张已关闭卡，其余内容已保留",
                changes.offline.len(),
                changes.missing.len(),
                closed
            ));
        } else if initial {
            self.alert_active(if opened == 0 {
                "已复用现有窗口，隐藏卡将在翻到时加载"
            } else {
                "已恢复可见窗口，隐藏卡将在翻到时加载"
            });
        }
    }

    fn adopt_card(&self, id: Id, cancel: &Rc<Control>) {
        let Some(ui) = self.ui(id) else { return };
        let task = Rc::new(Control::default());
        let (session, snapshot) = {
            let mut active = self.bench().active.borrow_mut();
            let Some(a) = active.as_mut() else { return };
            a.attaching.insert(id, Rc::downgrade(&task));
            (a.plan.session().clone(), a.plan.snapshot_id().clone())
        };
        let link = ui.binding.clone();
        self.bench()
            .links
            .borrow_mut()
            .insert(id, Rc::downgrade(&link));
        link.track(&task);
        let owner = cancel.clone();
        let Some(d) = self.weak.upgrade() else { return };
        glib::spawn_future_local(async move {
            let result = async {
                let window = link.handle(&session, &task).await?;
                if !d.bench().current(&owner) || !d.live_link(id) {
                    return Err(Error::Cancelled);
                }
                let action = Action::Attach {
                    snapshot,
                    card: id,
                    window,
                };
                let out = action_in_session(&d, &session, action, &task).await?;
                if out.status == Status::Partial || !out.cards.is_empty() {
                    return Err(Error::Protocol);
                }
                Ok(())
            }
            .await;
            if let Err(e) = result
                && d.bench().current(&owner)
                && d.live_link(id)
            {
                d.fallback(id, e, "窗口已按本地方式打开", false);
            }
        });
    }
    fn poll_workspace(&self, cancel: Rc<Control>) {
        if !self.bench().current(&cancel)
            || !self
                .bench()
                .active
                .borrow()
                .as_ref()
                .is_some_and(|a| a.plan.expects_updates())
        {
            return;
        }
        let weak = self.weak.clone();
        glib::timeout_add_local_once(Duration::from_millis(650), move || {
            let Some(d) = weak.upgrade() else { return };
            if !d.bench().current(&cancel) {
                return;
            }
            let (session, action) = {
                let active = d.bench().active.borrow();
                let Some(a) = active.as_ref() else { return };
                (a.plan.session().clone(), a.plan.pending_action())
            };
            glib::spawn_future_local(async move {
                let result = async {
                    let out = action_in_session(&d, &session, action, &cancel).await?;
                    if !d.bench().current(&cancel) {
                        return Err(Error::Cancelled);
                    }
                    let (staged, check_mounts) = {
                        let mut active = d.bench().active.borrow_mut();
                        let a = active.as_mut().ok_or(Error::Cancelled)?;
                        let staged = a.plan.stage_update(&session, &out)?;
                        let check = staged.needs_mount_check(&a.plan, &d.inventory.borrow());
                        (staged, check)
                    };
                    // Retiring a descriptor cancels its requests, never the
                    // user's local window or any file operations in it.
                    for &card in staged.retired() {
                        d.retire_card(card);
                    }
                    if check_mounts && !d.verify_devices().await {
                        return Err(Error::Changed);
                    }
                    if !d.bench().current(&cancel) {
                        return Err(Error::Cancelled);
                    }
                    let mut active = d.bench().active.borrow_mut();
                    let a = active.as_mut().ok_or(Error::Cancelled)?;
                    staged.finish(&mut a.plan, &d.inventory.borrow())
                }
                .await;
                if !d.bench().current(&cancel) {
                    return;
                }
                match result {
                    Ok(delta) => {
                        d.apply_workspace(delta, &cancel, false);
                        d.poll_workspace(cancel);
                    }
                    Err(e) => {
                        // Stop this session's traffic, but keep the unloaded
                        // descriptors protected until the next restore.
                        if let Some(a) = d.bench().active.borrow_mut().as_mut() {
                            a.stop();
                        }
                        d.alert_active(&format!("{e}，已停止等待隐藏卡，可再次继续工作台"));
                    }
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sky_harbor::{devices::Inventory, navigation::Browser};

    fn pair() -> (Workbench, Id, Id) {
        let mut browser = Browser::default();
        let first = browser.new_window(Place::Home).window;
        let second = browser.new_window(Place::Trash).window;
        let work = Workbench::default();
        work.saved
            .replace(Some(Rc::new(Snapshot::capture(browser).unwrap())));
        work.links.borrow_mut().insert(first, Weak::new());
        (work, first, second)
    }

    #[test]
    fn stopping_a_poll_keeps_the_save_guard_but_an_unrequested_snapshot_does_not() {
        let (work, first, second) = pair();
        assert!(!work.has_unloaded());
        let saved = work.saved.borrow().as_deref().unwrap().clone();
        let mut plan = Restore::new(saved, Session::random().unwrap());
        plan.reuse_live(first).unwrap();
        let cancel = Rc::new(Control::default());
        work.active.replace(Some(Active {
            plan,
            cancel: cancel.clone(),
            placeholder: None,
            updates: DeviceUpdates::default(),
            attaching: BTreeMap::new(),
        }));
        assert!(work.current(&cancel) && work.has_unloaded());
        work.active.borrow_mut().as_mut().unwrap().stop();
        assert!(!work.current(&cancel));
        assert!(work.has_unloaded());
        assert!(work.retire(second).is_some());
        assert!(!work.has_unloaded());
    }

    #[test]
    fn retiring_or_replacing_a_plan_cancels_its_pending_bindings() {
        let (work, first, second) = pair();
        let saved = work.saved.borrow().as_deref().unwrap().clone();
        let one = Rc::new(Control::default());
        let two = Rc::new(Control::default());
        let owner = Rc::new(Control::default());
        work.active.replace(Some(Active {
            plan: Restore::new(saved, Session::random().unwrap()),
            cancel: owner.clone(),
            placeholder: None,
            updates: DeviceUpdates::default(),
            attaching: [(first, Rc::downgrade(&one)), (second, Rc::downgrade(&two))].into(),
        }));
        work.retire(first);
        assert!(one.is_cancelled());
        assert!(!two.is_cancelled() && work.current(&owner));
        work.active.take();
        assert!(two.is_cancelled() && owner.is_cancelled());
    }

    #[test]
    fn closing_an_unloaded_card_invalidates_the_inflight_restore() {
        let (work, first, second) = pair();
        let saved = work.saved.borrow().clone().unwrap();
        let known = work.links.borrow().clone();
        assert!(work.matches_restore(&saved, &known));
        assert_eq!(work.retire(second), Some(saved.id.clone()));
        assert!(work.links.borrow().keys().copied().eq([first]));
        assert!(!work.matches_restore(&saved, &known));
        assert_eq!(work.retire(second), None);
        let next = work.saved.borrow().clone().unwrap();
        assert_eq!(next.id, saved.id);
        assert!(work.matches_restore(&next, &known));
        let Action::Restore { cards, .. } = next.restore_action(&Inventory::default()) else {
            panic!()
        };
        assert!(cards.iter().map(|c| c.card).eq([first]));
    }

    #[test]
    fn a_newly_loaded_card_prevents_installing_an_older_plan() {
        let (work, first, second) = pair();
        let saved = work.saved.borrow().clone().unwrap();
        let known = work.links.borrow().clone();
        work.links.borrow_mut().insert(second, Weak::new());
        assert!(!work.matches_restore(&saved, &known));
        let retry = work.links.borrow().clone();
        assert!(work.matches_restore(&saved, &retry));
        work.links.borrow_mut().remove(&first);
        assert!(!work.matches_restore(&saved, &retry));
        assert!(!work.matches_restore(&saved, &known));
    }
}
