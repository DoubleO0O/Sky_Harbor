//! Browser operations are independent of GTK. One frontmost window is the
//! preferred recipient, but an existing directory in either pane wins.
use crate::{
    fs_ops::{DirectoryId, EntryId, trash::Entry},
    storage,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    path::{Path, PathBuf},
};

pub type WindowId = u64;
pub type TabId = u64;
/// A transient selection belongs to the objects that were actually observed.
/// The same pathname may refer to a different object when the tab is redrawn.
pub type Selection = BTreeMap<PathBuf, Selected>;

#[derive(Debug, PartialEq, Eq)]
pub enum OpenTarget {
    Directory(PathBuf),
    File(PathBuf),
}

impl OpenTarget {
    /// Resolve relative links inside the directory observed by the listing.
    /// The public file name is needed by the desktop URI handler.
    pub fn resolve(path: PathBuf, expected: EntryId) -> io::Result<Self> {
        let directory = expected.inspect(&path, |pinned| {
            let target = pinned.metadata()?;
            if target.is_dir() {
                pinned.canonicalize().map(Some)
            } else if target.is_file() {
                Ok(None)
            } else {
                Err(io::Error::other("不能打开特殊项目"))
            }
        })?;
        Ok(match directory {
            Some(dir) => Self::Directory(dir),
            None => Self::File(path),
        })
    }
}

/// A recycle-bin action also depends on the original directory and the
/// metadata record. Keep that extra state only for selected trash rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selected {
    File(EntryId),
    Recycled(Box<Entry>),
}

impl Selected {
    pub fn entry(&self) -> EntryId {
        match self {
            Self::File(id) => *id,
            Self::Recycled(item) => item.payload_id(),
        }
    }

    pub fn matches(&self, id: EntryId, trash: Option<&Entry>) -> bool {
        match (self, trash) {
            (Self::File(expected), None) => *expected == id,
            (Self::Recycled(expected), Some(current)) => {
                current.payload_id() == id && expected.as_ref() == current
            }
            _ => false,
        }
    }
}
const HISTORY: usize = 80;
const CLOSED: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRef {
    pub uuid: String,
    #[serde(with = "storage::path_bytes")]
    pub root: PathBuf,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Place {
    Home,
    Trash,
    Label(u64),
    Directory {
        #[serde(with = "storage::path_bytes")]
        path: PathBuf,
        #[serde(default)]
        volume: Option<VolumeRef>,
    },
}

impl Place {
    pub fn folder(path: impl Into<PathBuf>) -> Self {
        Self::Directory {
            path: path.into(),
            volume: None,
        }
    }
    pub fn path(&self) -> Option<&Path> {
        if let Self::Directory { path, .. } = self {
            Some(path)
        } else {
            None
        }
    }
    pub fn title(&self) -> String {
        match self {
            Self::Home => "首页".into(),
            Self::Trash => "回收站".into(),
            Self::Label(_) => "标签筛选".into(),
            Self::Directory { path, .. } => path
                .file_name()
                .map(crate::path_text::display_name)
                .unwrap_or_else(|| "/".into()),
        }
    }
    pub fn parent(&self) -> Option<Self> {
        let Self::Directory { path, volume } = self else {
            return None;
        };
        let p = path.parent()?;
        Some(Self::Directory {
            path: p.to_path_buf(),
            volume: volume.clone().filter(|v| p.starts_with(&v.root)),
        })
    }
    fn valid(&self) -> bool {
        match self {
            Self::Directory { path, volume } => {
                path.is_absolute()
                    && !path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    && volume.as_ref().is_none_or(|v| {
                        v.root.is_absolute() && path.starts_with(&v.root) && !v.uuid.is_empty()
                    })
            }
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum View {
    #[default]
    List,
    Icons,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    pub place: Place,
    pub view: View,
    pub show_hidden: bool,
    #[serde(skip)]
    pub selected: Selection,
    #[serde(skip)]
    pub query: String,
    // A guard for rereads, never an authority for file operations. Keep it
    // with the tab across pane rebuilds, but not across login sessions.
    #[serde(skip)]
    observed_directory: Option<DirectoryId>,
    #[serde(skip)]
    back: VecDeque<Place>,
    #[serde(skip)]
    forward: Vec<Place>,
}
impl Tab {
    fn new(id: TabId, place: Place) -> Self {
        Self {
            id,
            place,
            view: View::List,
            show_hidden: false,
            selected: Selection::new(),
            query: String::new(),
            observed_directory: None,
            back: VecDeque::new(),
            forward: Vec::new(),
        }
    }
    pub fn expected_directory(&self) -> Option<DirectoryId> {
        self.observed_directory
    }
    /// Start fresh after a deliberate navigation, refresh or published move.
    pub fn forget_directory(&mut self) {
        self.observed_directory = None;
    }
    fn replace(&mut self, next: Place) -> Place {
        self.forget_directory();
        self.selected.clear();
        self.query.clear();
        std::mem::replace(&mut self.place, next)
    }
    pub fn visit(&mut self, next: Place) {
        if next != self.place {
            let old = self.replace(next);
            self.back.push_back(old);
            if self.back.len() > HISTORY {
                self.back.pop_front();
            }
            self.forward.clear();
        } else {
            self.forget_directory();
            self.query.clear()
        }
    }
    /// Explicit file locations must be visible in the receiving tab.
    /// A hidden parent does not make a visible leaf hidden. Do not call
    /// this for refreshed selections after Ctrl+H.
    pub fn reveal_selection(&mut self, selection: Selection) {
        self.query.clear();
        if selection.keys().any(|path| {
            path.file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
        }) {
            self.show_hidden = true;
        }
        self.selected = selection;
    }
    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }
    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }
    pub fn go_back(&mut self) -> bool {
        if let Some(place) = self.back.pop_back() {
            let old = self.replace(place);
            self.forward.push(old);
            true
        } else {
            false
        }
    }
    pub fn go_forward(&mut self) -> bool {
        if let Some(place) = self.forward.pop() {
            let old = self.replace(place);
            self.back.push_back(old);
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pane {
    pub tabs: Vec<Tab>,
    pub current: usize,
    #[serde(skip)]
    closed: VecDeque<(usize, Tab)>,
}

impl Pane {
    fn new(tab: Tab) -> Self {
        Self {
            tabs: vec![tab],
            current: 0,
            closed: VecDeque::new(),
        }
    }
    pub fn tab(&self) -> &Tab {
        &self.tabs[self.current]
    }
    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.current]
    }
    pub fn activate(&mut self, id: TabId) -> bool {
        if let Some(index) = self.tabs.iter().position(|t| t.id == id) {
            self.current = index;
            true
        } else {
            false
        }
    }
    pub fn reorder(&mut self, id: TabId, to: usize) -> bool {
        let Some(from) = self.tabs.iter().position(|t| t.id == id) else {
            return false;
        };
        if to >= self.tabs.len() {
            return false;
        }
        let active = self.tab().id;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.activate(active)
    }
    pub fn close(&mut self, id: TabId) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let Some(index) = self.tabs.iter().position(|t| t.id == id) else {
            return false;
        };
        let tab = self.tabs.remove(index);
        self.remember_closed([(index, tab)]);
        if self.current > index || self.current >= self.tabs.len() {
            self.current -= 1
        }
        true
    }
    fn remember_closed(&mut self, tabs: impl IntoIterator<Item = (usize, Tab)>) {
        self.closed.extend(tabs);
        self.closed
            .drain(..self.closed.len().saturating_sub(CLOSED));
    }
    pub fn reopen(&mut self) -> bool {
        let Some((at, tab)) = self.closed.pop_back() else {
            return false;
        };
        self.current = at.min(self.tabs.len());
        self.tabs.insert(self.current, tab);
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseTab {
    Closed,
    LastInWindow,
    Missing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    pub id: WindowId,
    pub panes: Vec<Pane>,
    pub active: usize,
}
impl Window {
    pub fn pane(&self) -> &Pane {
        &self.panes[self.active]
    }
    pub fn pane_mut(&mut self) -> &mut Pane {
        &mut self.panes[self.active]
    }
    /// Closing the last tab of a split pane must not discard that pane's
    /// history. The last tab of the window still goes through close-request.
    pub fn close_tab(&mut self, index: usize, id: TabId) -> CloseTab {
        let Some(pane) = self.panes.get_mut(index) else {
            return CloseTab::Missing;
        };
        if pane.close(id) {
            return CloseTab::Closed;
        }
        if pane.tabs.len() != 1 || pane.tab().id != id {
            return CloseTab::Missing;
        }
        if self.panes.len() == 1 {
            return CloseTab::LastInWindow;
        }
        let removed = self.panes.remove(index);
        self.active = 0;
        let survivor = self.pane_mut();
        let after = survivor.current + 1;
        survivor.remember_closed(
            removed
                .closed
                .into_iter()
                .chain(removed.tabs.into_iter().map(|tab| (after, tab))),
        );
        CloseTab::Closed
    }
    pub fn focus(&mut self, index: usize) -> bool {
        if index >= self.panes.len() {
            return false;
        }
        self.active = index;
        true
    }
}

const MAX_SESSION_WINDOWS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Browser {
    version: u16,
    next_id: u64,
    pub windows: Vec<Window>,
    pub active: Option<WindowId>,
    pub resume_on_launch: bool,
    #[serde(default)]
    pub mirror_locate: bool,
    pub labels_expanded: bool,
}

impl Default for Browser {
    fn default() -> Self {
        Self {
            version: 1,
            next_id: 1,
            windows: vec![],
            active: None,
            resume_on_launch: false,
            mirror_locate: false,
            labels_expanded: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub window: WindowId,
    pub pane: usize,
    pub tab: TabId,
}
#[derive(Debug, Default)]
pub struct Locations {
    pub groups: Vec<(PathBuf, Selection)>,
    pub missing: Vec<PathBuf>,
}
impl Locations {
    /// Filesystem checks are performed by the request worker. A missing input is
    /// not an instruction to manufacture a tab, a selection or a new window.
    pub fn inspect(paths: impl IntoIterator<Item = PathBuf>, show_folders: bool) -> Self {
        let mut missing = vec![];
        let mut dirs: BTreeMap<PathBuf, Selection> = BTreeMap::new();
        for p in paths {
            if !p.is_absolute() {
                missing.push(p);
                continue;
            }
            if show_folders && p.is_dir() {
                dirs.entry(p).or_default();
            } else if !show_folders
                && let Some(parent) = p.parent()
                && let Ok(id) = EntryId::read(&p)
            {
                dirs.entry(parent.to_path_buf())
                    .or_default()
                    .insert(p, Selected::File(id));
            } else {
                missing.push(p)
            }
        }
        Self {
            groups: dirs.into_iter().collect(),
            missing,
        }
    }
}

impl Browser {
    /// Capture only persisted navigation. A selection can contain every item
    /// in a very large folder. Copying it on the UI thread is unnecessary.
    pub fn session_snapshot(&self) -> Self {
        let pane = |p: &Pane| Pane {
            current: p.current,
            closed: VecDeque::new(),
            tabs: p
                .tabs
                .iter()
                .map(|t| Tab {
                    view: t.view,
                    show_hidden: t.show_hidden,
                    ..Tab::new(t.id, t.place.clone())
                })
                .collect(),
        };
        Self {
            version: self.version,
            next_id: self.next_id,
            active: self.active,
            resume_on_launch: self.resume_on_launch,
            mirror_locate: self.mirror_locate,
            labels_expanded: self.labels_expanded,
            windows: self
                .windows
                .iter()
                .map(|w| Window {
                    id: w.id,
                    active: w.active,
                    panes: w.panes.iter().map(pane).collect(),
                })
                .collect(),
        }
    }

    /// A newly opened home page must leave the previous session available
    /// while the user decides whether to continue it.
    pub fn only_home(&self) -> bool {
        matches!(self.windows.as_slice(), [w] if w.panes.len() == 1
            && w.pane().tabs.len() == 1 && w.pane().tab().place == Place::Home)
    }

    /// A restore may discard a startup page only if doing so loses no
    /// navigation state. The session checkpoint has a different rule: even
    /// a home page with back history should leave the previous session intact.
    pub fn replaceable_home(&self) -> Option<Target> {
        if !self.only_home() {
            return None;
        }
        let window = &self.windows[0];
        let pane = window.pane();
        let tab = pane.tab();
        if !pane.closed.is_empty()
            || tab.can_back()
            || tab.can_forward()
            || tab.view != View::default()
            || tab.show_hidden
            || !tab.query.is_empty()
            || !tab.selected.is_empty()
        {
            return None;
        }
        self.resolve(window.id)
    }

    /// Import a local session without replacing the live home page. Saved
    /// IDs belong to another run. Allocate beyond even the closed tabs that
    /// the user can still reopen, and publish the whole set or none of it.
    pub fn resume_beside_home(&mut self, previous: &Self) -> io::Result<Vec<WindowId>> {
        self.validate()?;
        previous.validate()?;
        if !self.only_home()
            || previous.windows.is_empty()
            || previous.windows.len() >= MAX_SESSION_WINDOWS
        {
            return Err(storage::invalid());
        }
        let mut incoming = previous.session_snapshot();
        let mut ids = Vec::with_capacity(incoming.windows.len());
        let mut next = self.next_id;
        for window in &mut incoming.windows {
            if Some(window.id) == previous.active {
                incoming.active = Some(next);
            }
            window.id = next;
            ids.push(next);
            next += 1;
            for tab in window.panes.iter_mut().flat_map(|p| &mut p.tabs) {
                tab.id = next;
                next += 1;
            }
        }
        incoming.next_id = next;
        incoming.validate()?;
        self.next_id = next;
        self.active = incoming.active;
        self.windows.extend(incoming.windows);
        Ok(ids)
    }

    /// Apply only completed relocations to tabs, selection and browser history.
    /// Match complete path components and preserve descriptions of offline volumes.
    pub fn moved(&mut self, changes: &BTreeMap<PathBuf, PathBuf>, folder: impl Fn(&Path) -> Place) {
        if changes.is_empty() {
            return;
        }
        let mapped = |path: &Path| {
            path.ancestors().find_map(|old| {
                let dest = changes.get(old)?;
                let tail = path.strip_prefix(old).ok()?;
                Some(if tail.as_os_str().is_empty() {
                    dest.clone()
                } else {
                    dest.join(tail)
                })
            })
        };
        let rebase = |place: &mut Place| {
            if let Some(path) = place.path()
                && folder(path) == *place
                && let Some(to) = mapped(path)
            {
                *place = folder(&to);
                true
            } else {
                false
            }
        };
        for window in &mut self.windows {
            for pane in &mut window.panes {
                for tab in pane
                    .tabs
                    .iter_mut()
                    .chain(pane.closed.iter_mut().map(|(_, t)| t))
                {
                    if tab.place.path().is_none_or(|p| folder(p) == tab.place) {
                        tab.selected = std::mem::take(&mut tab.selected)
                            .into_iter()
                            .map(|(p, selection)| (mapped(&p).unwrap_or(p), selection))
                            .collect();
                    }
                    if rebase(&mut tab.place) {
                        tab.forget_directory();
                    }
                    for place in tab.back.iter_mut().chain(&mut tab.forward) {
                        rebase(place);
                    }
                }
            }
        }
    }
    fn allocate(&mut self) -> u64 {
        let v = self.next_id;
        self.next_id += 1;
        v
    }
    pub fn new_window(&mut self, place: Place) -> Target {
        let window = self.allocate();
        let tab = self.allocate();
        self.windows.push(Window {
            id: window,
            panes: vec![Pane::new(Tab::new(tab, place))],
            active: 0,
        });
        self.active = Some(window);
        Target {
            window,
            pane: 0,
            tab,
        }
    }
    pub fn window(&self, id: WindowId) -> Option<&Window> {
        self.windows.iter().find(|w| w.id == id)
    }
    pub fn window_mut(&mut self, id: WindowId) -> Option<&mut Window> {
        self.windows.iter_mut().find(|w| w.id == id)
    }
    pub fn close_window(&mut self, id: WindowId) {
        self.windows.retain(|w| w.id != id);
        if self.active == Some(id) {
            self.active = self.windows.last().map(|w| w.id)
        }
    }
    pub fn new_tab(&mut self, window: WindowId, place: Place) -> Option<Target> {
        let tab = self.allocate();
        let w = self.window_mut(window)?;
        let pane = w.active;
        let p = w.pane_mut();
        p.current += 1;
        p.tabs.insert(p.current, Tab::new(tab, place));
        self.active = Some(window);
        Some(Target { window, pane, tab })
    }
    pub fn toggle_split(&mut self, window: WindowId) -> Option<usize> {
        let tab = self.allocate();
        let w = self.window_mut(window)?;
        if w.panes.len() == 1 {
            let mut second = w.pane().tab().clone();
            second.id = tab;
            second.selected.clear();
            w.panes.push(Pane::new(second));
            w.active = 1;
        } else {
            let other = w.panes.remove(1 - w.active);
            w.active = 0;
            let pane = w.pane_mut();
            for tab in other.tabs {
                pane.tabs.push(tab)
            }
            pane.remember_closed(other.closed);
        }
        Some(w.active)
    }
    pub fn resolve(&self, window: WindowId) -> Option<Target> {
        self.window(window).map(|w| Target {
            window,
            pane: w.active,
            tab: w.pane().tab().id,
        })
    }
    pub fn tab_mut(&mut self, target: Target) -> Option<&mut Tab> {
        self.window_mut(target.window)?
            .panes
            .get_mut(target.pane)?
            .tabs
            .iter_mut()
            .find(|t| t.id == target.tab)
    }
    /// Accept only a reply for the tab still visible in that pane. Reject
    /// old reads after a tab switch, split, relocation or directory change.
    pub fn observe_directory(&mut self, target: Target, place: &Place, id: DirectoryId) -> bool {
        let Some(pane) = self
            .window_mut(target.window)
            .and_then(|window| window.panes.get_mut(target.pane))
        else {
            return false;
        };
        let tab = pane.tab_mut();
        if tab.id != target.tab
            || &tab.place != place
            || place.path().is_none()
            || tab
                .observed_directory
                .is_some_and(|previous| previous != id)
        {
            return false;
        }
        tab.observed_directory = Some(id);
        true
    }
    pub fn find_place(&self, place: &Place) -> Option<Target> {
        let priority = self.active.and_then(|id| self.window(id));
        for w in priority
            .into_iter()
            .chain(self.windows.iter().filter(|w| Some(w.id) != self.active))
        {
            for index in
                std::iter::once(w.active).chain((0..w.panes.len()).filter(|i| *i != w.active))
            {
                let p = &w.panes[index];
                if let Some(t) = std::iter::once(p.tab())
                    .chain(p.tabs.iter())
                    .find(|t| &t.place == place)
                {
                    return Some(Target {
                        window: w.id,
                        pane: index,
                        tab: t.id,
                    });
                }
            }
        }
        None
    }
    /// Reuses an existing tab across both panes and all open windows.
    pub fn locate(&mut self, place: Place, selection: Selection) -> Target {
        let existing = self.find_place(&place);
        let target = existing
            .or_else(|| self.active.and_then(|w| self.new_tab(w, place.clone())))
            .unwrap_or_else(|| self.new_window(place.clone()));
        self.active = Some(target.window);
        if let Some(w) = self.window_mut(target.window) {
            w.focus(target.pane);
            w.pane_mut().activate(target.tab);
            let tab = w.pane_mut().tab_mut();
            tab.place = place;
            tab.reveal_selection(selection);
            tab.forget_directory();
        }
        target
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.version != 1
            || self.windows.len() > MAX_SESSION_WINDOWS
            || self.next_id == 0
            || self.next_id > u64::MAX / 2
            || self.active.is_some() == self.windows.is_empty()
            || self.active.is_some_and(|id| self.window(id).is_none())
        {
            return Err(storage::invalid());
        }
        let mut seen = BTreeSet::new();
        let mut accepts = |id| id > 0 && id < self.next_id && seen.insert(id);
        for w in &self.windows {
            if w.active >= w.panes.len() || w.panes.len() > 2 || !accepts(w.id) {
                return Err(storage::invalid());
            }
            for p in &w.panes {
                if p.current >= p.tabs.len()
                    || p.tabs.len() > 512
                    || p.tabs.iter().any(|t| !t.place.valid() || !accepts(t.id))
                {
                    return Err(storage::invalid());
                }
            }
        }
        Ok(())
    }
    pub fn restore(path: &Path) -> io::Result<Self> {
        let value: Self = storage::load(path)?.unwrap_or_default();
        value.validate()?;
        Ok(value)
    }
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.validate()?;
        if path.try_exists()? {
            Self::restore(path)?;
        }
        storage::write(path, self)
    }
}
