//! A workspace is split across two owners. Only this application knows paths.
//! Mirror chooses which cards to expose. Hidden cards do no directory I/O.
use super::{Action, CardResult, Error, Id, LiveCard, Outcome, SavedCard, State, Status};
use crate::{
    devices::Inventory,
    navigation::{Browser, Window},
    storage,
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    version: u16,
    pub id: Id,
    pub browser: Browser,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    retired: BTreeSet<u64>,
}
impl Snapshot {
    /// Keep the live snapshot equivalent to a reload. Selections, search text
    /// and history belong to live tabs and can be much larger than the layout.
    pub fn capture(browser: impl Borrow<Browser>) -> Result<Self, Error> {
        let browser = browser.borrow();
        browser.validate().map_err(|_| Error::Protocol)?;
        if browser.windows.is_empty() {
            return Err(Error::Protocol);
        }
        Ok(Self {
            version: 1,
            id: Id::random()?,
            browser: browser.session_snapshot(),
            retired: BTreeSet::new(),
        })
    }
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        let s: Option<Self> = storage::load(path)?;
        if let Some(value) = &s {
            value.validate()?;
        }
        Ok(s)
    }
    fn validate(&self) -> io::Result<()> {
        if self.version != 1
            || self.browser.windows.is_empty()
            || self
                .retired
                .iter()
                .any(|id| self.browser.window(*id).is_none())
        {
            return Err(storage::invalid());
        }
        self.browser.validate()
    }
    pub fn persist(&self, path: &Path) -> io::Result<()> {
        self.validate()?;
        let _lock = storage::state_lock(path)?;
        if let Some(previous) = Self::load(path)?
            && previous.id == self.id
            && !previous.retired.is_subset(&self.retired)
        {
            return Err(storage::invalid());
        }
        storage::write(path, self)
    }
    pub fn has_cards(&self) -> bool {
        self.retired.len() < self.browser.windows.len()
    }
    pub fn retire(&mut self, card: u64) -> bool {
        self.browser.window(card).is_some() && self.retired.insert(card)
    }
    /// Merge per-window close events under the same lock as publication. A
    /// stale close must not overwrite a newer save or undo another close.
    pub fn retire_saved(path: &Path, expected: &Id, card: u64) -> io::Result<()> {
        let _lock = storage::state_lock(path)?;
        let Some(mut saved) = Self::load(path)? else {
            return Ok(());
        };
        if &saved.id == expected && saved.retire(card) {
            storage::write(path, &saved)?;
        }
        Ok(())
    }
    /// Retain the entire allocator range including IDs of deferred windows.
    /// Do not read a directory just to recover its tab description.
    pub fn shell(&self, settings: &Browser) -> Browser {
        let mut browser = self.browser.clone();
        browser.windows.clear();
        browser.active = None;
        browser.mirror_locate = settings.mirror_locate;
        browser.labels_expanded = settings.labels_expanded;
        browser.resume_on_launch = settings.resume_on_launch;
        browser
    }
    pub fn save_action(&self, cards: Vec<LiveCard>) -> Result<Action, Error> {
        if !self.retired.is_empty()
            || cards.len() != self.browser.windows.len()
            || cards.iter().any(|c| self.browser.window(c.card).is_none())
        {
            return Err(Error::Protocol);
        }
        let action = Action::Save {
            snapshot: self.id.clone(),
            cards,
        };
        action.validate()?;
        Ok(action)
    }
    pub fn restore_action(&self, inventory: &Inventory) -> Action {
        let cards = self
            .browser
            .windows
            .iter()
            .filter(|w| !self.retired.contains(&w.id))
            .map(|w| SavedCard {
                card: w.id,
                online: online(w, inventory),
            })
            .collect();
        Action::Restore {
            snapshot: self.id.clone(),
            cards,
        }
    }
}

fn online(w: &Window, inventory: &Inventory) -> bool {
    w.panes.iter().all(|p| inventory.online(&p.tab().place))
}

pub struct Restore {
    snapshot: Snapshot,
    session: Id,
    pending: BTreeMap<u64, State>,
    loaded: BTreeSet<u64>,
    closed: BTreeSet<u64>,
}
#[derive(Debug, Default)]
pub struct Changes {
    pub open: Vec<Window>,
    pub missing: Vec<u64>,
    pub offline: Vec<u64>,
    pub close: Vec<u64>,
}

/// A fully validated reply. Terminal states are applied immediately,
/// while opening visible cards can wait for an asynchronous device check.
pub struct Staged {
    session: Id,
    snapshot: Id,
    changes: Changes,
    visible: Vec<u64>,
}

impl Staged {
    pub fn retired(&self) -> &[u64] {
        &self.changes.close
    }

    pub fn needs_mount_check(&self, plan: &Restore, inventory: &Inventory) -> bool {
        self.visible.iter().any(|id| {
            !plan.closed.contains(id)
                && !plan.loaded.contains(id)
                && plan.snapshot.browser.window(*id).is_some_and(|window| {
                    window.panes.iter().any(|p| p.tab().place.path().is_some())
                        && (plan.pending.get(id) != Some(&State::Offline)
                            || online(window, inventory))
                })
        })
    }

    pub fn finish(self, plan: &mut Restore, inv: &Inventory) -> Result<Changes, Error> {
        if self.session != plan.session || self.snapshot != plan.snapshot.id {
            return Err(Error::Changed);
        }
        let mut result = self.changes;
        for card in self.visible {
            if plan.closed.contains(&card) {
                continue;
            }
            let w = plan.snapshot.browser.window(card).ok_or(Error::Protocol)?;
            if !online(w, inv) {
                if plan.pending.insert(card, State::Offline) != Some(State::Offline) {
                    result.offline.push(card);
                }
            } else {
                plan.pending.insert(card, State::Visible);
                if plan.loaded.insert(card) {
                    result.open.push(w.clone());
                }
            }
        }
        Ok(result)
    }
}

impl Restore {
    pub fn new(snapshot: Snapshot, session: Id) -> Self {
        let closed = snapshot.retired.clone();
        Self {
            snapshot,
            session,
            pending: BTreeMap::new(),
            loaded: BTreeSet::new(),
            closed,
        }
    }
    pub fn snapshot_id(&self) -> &Id {
        &self.snapshot.id
    }
    pub fn session(&self) -> &Id {
        &self.session
    }
    pub fn pending_action(&self) -> Action {
        Action::Pending {
            snapshot: self.snapshot.id.clone(),
        }
    }
    fn unloaded(&self) -> impl Iterator<Item = u64> + '_ {
        self.snapshot
            .browser
            .windows
            .iter()
            .map(|w| w.id)
            .filter(|id| !self.closed.contains(id) && !self.loaded.contains(id))
    }
    /// Missing cards no longer need polling, but still belong to the snapshot.
    /// Only opening or explicitly retiring a card makes it safe to replace.
    pub fn has_unloaded(&self) -> bool {
        self.unloaded().next().is_some()
    }
    pub fn expects_updates(&self) -> bool {
        self.unloaded()
            .any(|id| self.pending.get(&id) != Some(&State::Missing))
    }
    pub fn is_live(&self, card: u64) -> bool {
        self.loaded.contains(&card)
    }
    /// Caller must prove ownership with the current live GDK binding.
    pub fn reuse_live(&mut self, card: u64) -> Result<(), Error> {
        if self.snapshot.browser.window(card).is_none() || self.closed.contains(&card) {
            return Err(Error::Protocol);
        }
        self.loaded.insert(card);
        Ok(())
    }
    pub fn begin(
        &mut self,
        session: &Id,
        out: &Outcome,
        inv: &Inventory,
    ) -> Result<Changes, Error> {
        self.stage_begin(session, out)?.finish(self, inv)
    }
    /// Initial replies must account for all requested cards. Only an explicit
    /// partial result can omit some, which become missing, never visible.
    pub fn stage_begin(&mut self, session: &Id, out: &Outcome) -> Result<Staged, Error> {
        if !self.pending.is_empty()
            || out.cards.is_empty()
            || out.cards.iter().any(|r| self.closed.contains(&r.card))
        {
            return Err(Error::Protocol);
        }
        let mut checked = out.clone();
        for w in &self.snapshot.browser.windows {
            if !self.closed.contains(&w.id) && !out.cards.iter().any(|r| r.card == w.id) {
                if out.status != Status::Partial {
                    return Err(Error::Protocol);
                }
                checked.cards.push(CardResult {
                    card: w.id,
                    state: State::Missing,
                });
            }
        }
        self.stage_update(session, &checked)
    }
    pub fn closed(&mut self, card: u64) {
        self.pending.remove(&card);
        self.loaded.remove(&card);
        self.closed.insert(card);
    }
    pub fn update(
        &mut self,
        session: &Id,
        out: &Outcome,
        inv: &Inventory,
    ) -> Result<Changes, Error> {
        self.stage_update(session, out)?.finish(self, inv)
    }
    pub fn stage_update(&mut self, session: &Id, out: &Outcome) -> Result<Staged, Error> {
        if session != &self.session {
            return Err(Error::Changed);
        }
        if !out.success() {
            return Err(Error::Unavailable);
        }
        // Validate the entire reply before committing any transition.
        let mut seen = BTreeSet::new();
        if out
            .cards
            .iter()
            .any(|r| self.snapshot.browser.window(r.card).is_none() || !seen.insert(r.card))
        {
            return Err(Error::Protocol);
        }
        let mut result = Changes::default();
        let mut visible = vec![];
        for &CardResult { card, state } in &out.cards {
            if self.closed.contains(&card) {
                continue;
            }
            let before = self.pending.get(&card).copied();
            match state {
                State::Visible => {
                    visible.push(card);
                    continue;
                }
                State::Closed => {
                    result.close.push(card);
                    self.closed(card);
                    continue;
                }
                State::Offline if before != Some(state) => result.offline.push(card),
                State::Missing if before != Some(state) => result.missing.push(card),
                State::Offline | State::Missing => (),
                State::Hidden => (),
            }
            self.pending.insert(card, state);
        }
        Ok(Staged {
            session: self.session.clone(),
            snapshot: self.snapshot.id.clone(),
            changes: result,
            visible,
        })
    }
    pub fn availability(&self, inv: &Inventory) -> Vec<Action> {
        self.snapshot
            .browser
            .windows
            .iter()
            .filter(|w| !self.closed.contains(&w.id))
            .map(|w| Action::Availability {
                snapshot: self.snapshot.id.clone(),
                card: w.id,
                online: online(w, inv),
            })
            .collect()
    }
}
