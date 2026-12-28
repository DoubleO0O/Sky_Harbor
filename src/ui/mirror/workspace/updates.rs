//! Track only the latest unsent state of each card. Once a request is sent,
//! an ambiguous failure is not a reason to replay it.
use super::{Action, Control, Error, Id};
use std::collections::{BTreeMap, VecDeque};

#[derive(Default)]
pub(super) struct DeviceUpdates {
    sent: BTreeMap<Id, bool>,
    waiting: VecDeque<(Id, bool)>,
    active: Option<(Id, Control)>,
}

impl DeviceUpdates {
    pub(super) fn from_request(request: &Action) -> Result<Self, Error> {
        let Action::Restore { cards, .. } = request else {
            return Err(Error::Protocol);
        };
        Ok(Self {
            sent: cards.iter().map(|c| (c.card, c.online)).collect(),
            ..Self::default()
        })
    }

    pub(super) fn observe(&mut self, card: Id, online: bool) {
        let Some(&sent) = self.sent.get(&card) else {
            return;
        };
        if online == sent {
            self.waiting.retain(|&(id, _)| id != card);
        } else if !self.waiting.iter().any(|&(id, _)| id == card) {
            self.waiting.push_back((card, online));
        }
    }

    pub(super) fn next(&mut self) -> Option<(Id, bool, Control)> {
        if self.active.is_some() {
            return None;
        }
        let (card, online) = self.waiting.pop_front()?;
        self.sent.insert(card, online);
        let task = Control::default();
        self.active = Some((card, task.clone()));
        Some((card, online, task))
    }

    pub(super) fn finish(&mut self) {
        self.active = None;
    }

    pub(super) fn retire(&mut self, card: Id) {
        self.sent.remove(&card);
        self.waiting.retain(|&(id, _)| id != card);
        if let Some((id, task)) = &self.active
            && *id == card
        {
            task.cancel();
        }
    }

    pub(super) fn stop(&mut self) {
        if let Some((_, task)) = self.active.take() {
            task.cancel();
        }
        self.waiting.clear();
        self.sent.clear();
    }
}

impl super::Desktop {
    pub(in crate::ui) fn workspace_devices(&self) {
        let (owner, session, first) = {
            let mut active = self.bench().active.borrow_mut();
            let Some(a) = active.as_mut() else { return };
            if a.cancel.is_cancelled() {
                return;
            }
            for action in a.plan.availability(&self.inventory.borrow()) {
                if let Action::Availability { card, online, .. } = action {
                    a.updates.observe(card, online);
                }
            }
            let Some(next) = a.next_update() else { return };
            (a.cancel.clone(), a.plan.session().clone(), next)
        };
        let Some(d) = self.weak.upgrade() else { return };
        gtk::glib::spawn_future_local(async move {
            let mut next = Some(first);
            let mut warned = false;
            while let Some((action, task)) = next {
                let result = super::action_in_session(&d, &session, action, &task).await;
                if !d.bench().current(&owner) {
                    return;
                }
                next = {
                    let mut active = d.bench().active.borrow_mut();
                    let Some(a) = active.as_mut() else { return };
                    a.updates.finish();
                    a.next_update()
                };
                if result.is_err() && !task.is_cancelled() && !warned {
                    d.alert_active("未能同步部分设备状态，目录仍按本机挂载状态显示");
                    warned = true;
                }
            }
        });
    }
}

impl super::Active {
    fn next_update(&mut self) -> Option<(Action, Control)> {
        let (card, online, task) = self.updates.next()?;
        let action = Action::Availability {
            snapshot: self.plan.snapshot_id().clone(),
            card,
            online,
        };
        Some((action, task))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sky_harbor::integration::{Id as SnapshotId, SavedCard};

    fn started() -> DeviceUpdates {
        DeviceUpdates::from_request(&Action::Restore {
            snapshot: SnapshotId::random().unwrap(),
            cards: [1, 3, 5]
                .map(|card| SavedCard { card, online: true })
                .into(),
        })
        .unwrap()
    }

    #[test]
    fn changes_since_the_restore_request_are_sent_even_if_the_first_one_fails() {
        let mut updates = started();
        for _ in 0..100 {
            updates.observe(1, true);
            updates.observe(3, false);
            updates.observe(5, false);
        }
        assert_eq!(updates.waiting.len(), 2);
        let (id, online, _) = updates.next().unwrap();
        assert_eq!((id, online), (3, false));
        assert!(updates.next().is_none());
        updates.finish();
        updates.observe(3, false);
        let (id, online, _) = updates.next().unwrap();
        assert_eq!((id, online), (5, false));
        updates.finish();
        assert!(updates.next().is_none());
    }

    #[test]
    fn replug_supersedes_queued_changes_and_follows_the_only_inflight_request() {
        let mut updates = started();
        updates.observe(3, false);
        updates.observe(5, false);
        let (id, online, _) = updates.next().unwrap();
        assert_eq!((id, online), (3, false));
        for _ in 0..100 {
            updates.observe(3, false);
            updates.observe(5, false);
            updates.observe(3, true);
            updates.observe(5, true);
            assert!(updates.next().is_none());
        }
        assert_eq!(updates.waiting.len(), 1);
        updates.finish();
        let (id, online, _) = updates.next().unwrap();
        assert_eq!((id, online), (3, true));
        updates.finish();
        assert!(updates.next().is_none());
    }

    #[test]
    fn closing_a_card_cancels_only_its_updates_and_stopping_cancels_the_plan() {
        let mut updates = started();
        for id in [1, 3, 5] {
            updates.observe(id, false);
        }
        let (_, _, first) = updates.next().unwrap();
        updates.retire(3);
        assert!(!first.is_cancelled());
        updates.retire(1);
        assert!(first.is_cancelled());
        updates.observe(1, true);
        updates.observe(3, false);
        assert!(updates.next().is_none());
        updates.finish();
        let (id, _, last) = updates.next().unwrap();
        assert_eq!(id, 5);
        updates.observe(5, true);
        updates.stop();
        assert!(last.is_cancelled());
        updates.observe(5, false);
        assert!(updates.next().is_none());
    }
}
