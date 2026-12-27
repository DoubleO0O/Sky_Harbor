//! Local labels bind to an observed object, never to its name alone.
pub mod labels;
pub mod scan;
use crate::{
    devices::Inventory,
    fs_ops::{EntryId, Receipt, Stamp},
    navigation::{Place, VolumeRef},
    storage,
};
use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Color {
    Red,
    Orange,
    Gold,
    Green,
    Teal,
    Blue,
    Violet,
    Slate,
}
impl Color {
    pub const ALL: [Self; 8] = [
        Self::Red,
        Self::Orange,
        Self::Gold,
        Self::Green,
        Self::Teal,
        Self::Blue,
        Self::Violet,
        Self::Slate,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Red => "红色",
            Self::Orange => "橙色",
            Self::Gold => "黄色",
            Self::Green => "绿色",
            Self::Teal => "青色",
            Self::Blue => "蓝色",
            Self::Violet => "紫色",
            Self::Slate => "灰色",
        }
    }
    pub fn hex(self) -> &'static str {
        match self {
            Self::Red => "#d4474d",
            Self::Orange => "#d16b32",
            Self::Gold => "#c58e19",
            Self::Green => "#33855a",
            Self::Teal => "#158880",
            Self::Blue => "#3672c6",
            Self::Violet => "#8154bd",
            Self::Slate => "#67788b",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Label {
    pub id: u64,
    pub name: String,
    pub color: Color,
}

/// Birth time protects against rapid inode reuse. On filesystems without it,
/// require the exact change time instead and prefer an offline label to a guess.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Identity {
    device: (u32, u32),
    inode: u64,
    born: bool,
    epoch: (i64, u32),
}
impl Identity {
    fn read(path: &Path) -> io::Result<Self> {
        let s = statx(
            CWD,
            path,
            AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
            StatxFlags::BASIC_STATS | StatxFlags::BTIME,
        )?;
        let mask = StatxFlags::from_bits_retain(s.stx_mask);
        if !mask.contains(StatxFlags::INO | StatxFlags::CTIME) {
            return Err(io::Error::other("缺少可靠的本地文件标识"));
        }
        let born = mask.contains(StatxFlags::BTIME);
        let ts = if born { s.stx_btime } else { s.stx_ctime };
        Ok(Self {
            device: (s.stx_dev_major, s.stx_dev_minor),
            inode: s.stx_ino,
            born,
            epoch: (ts.tv_sec, ts.tv_nsec),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Binding {
    #[serde(with = "storage::path_bytes")]
    path: PathBuf,
    identity: Identity,
    tags: BTreeSet<u64>,
}
impl Binding {
    fn matches(&self) -> bool {
        Identity::read(&self.path).is_ok_and(|value| value == self.identity)
    }
}

#[derive(Debug, Default, Clone)]
struct Bindings {
    rows: Vec<Binding>,
    // Sort positions once per snapshot. Keep the original entry order for
    // label filters and persisted catalogs, and never cache filesystem identity checks.
    order: OnceLock<Vec<usize>>,
}

impl Bindings {
    fn order(&self) -> &[usize] {
        self.order.get_or_init(|| {
            let mut order: Vec<_> = (0..self.rows.len()).collect();
            order.sort_unstable_by(|&a, &b| self.rows[a].path.cmp(&self.rows[b].path));
            order
        })
    }

    fn get(&self, path: &Path) -> Option<&Binding> {
        let order = self.order();
        let i = order
            .binary_search_by(|&i| self.rows[i].path.as_path().cmp(path))
            .ok()?;
        Some(&self.rows[order[i]])
    }
}

// Keep version 1's plain array. Neither the index nor the sharing is persistent.
mod binding_rows {
    use super::{Arc, Binding, Bindings};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(data: &Bindings, s: S) -> Result<S::Ok, S::Error> {
        data.rows.serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<Bindings>, D::Error> {
        Ok(Arc::new(Bindings {
            rows: Vec::<Binding>::deserialize(d)?,
            ..Bindings::default()
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloudTarget {
    Website(String),
    Mounted(#[serde(with = "storage::path_bytes")] PathBuf),
}
impl CloudTarget {
    /// The form accepts absolute local paths or web addresses. A trailing
    /// space can distinguish two directories, so trim only web input.
    pub fn from_input(value: &str) -> Self {
        if value.starts_with('/') {
            Self::Mounted(value.into())
        } else {
            Self::Website(value.trim().to_owned())
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cloud {
    pub name: String,
    pub target: CloudTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<VolumeRef>,
}
impl Cloud {
    fn valid(&self) -> bool {
        valid_name(&self.name)
            && valid_cloud(&self.target)
            && match &self.target {
                CloudTarget::Website(_) => self.identity.is_none() && self.volume.is_none(),
                CloudTarget::Mounted(path) => self.volume.as_ref().is_none_or(|v| {
                    v.root.is_absolute()
                        && path.starts_with(&v.root)
                        && !v.uuid.is_empty()
                        && v.uuid.len() <= 256
                }),
            }
    }
    /// Legacy path-only bookmarks remain removable but are never rebound
    /// automatically to whatever happens to occupy that path today.
    pub fn mounted_place(&self, inventory: &Inventory) -> io::Result<Place> {
        let CloudTarget::Mounted(path) = &self.target else {
            return Err(io::Error::other("此入口不是已挂载目录"));
        };
        let saved = self
            .identity
            .ok_or_else(|| io::Error::other("旧入口缺少目录身份，请核对并重新添加"))?;
        let place = Place::Directory {
            path: path.clone(),
            volume: self.volume.clone(),
        };
        if !inventory.online(&place) || inventory.folder(path) != place {
            return Err(io::Error::other("原卷未挂载或身份已改变，未打开同名位置"));
        }
        let current = Identity::read(path).ok();
        if !path.is_dir()
            || path.canonicalize().ok().as_ref() != Some(path)
            || current != Some(saved)
        {
            return Err(io::Error::other("目录不可用或已被替换，请重新确认位置"));
        }
        Ok(place)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    version: u16,
    next: u64,
    pub labels: Vec<Label>,
    #[serde(with = "binding_rows")]
    entries: Arc<Bindings>,
    #[serde(default)]
    pub clouds: Vec<Cloud>,
}
impl Default for Catalog {
    fn default() -> Self {
        let labels = [
            ("重要", Color::Red),
            ("进行中", Color::Blue),
            ("已完成", Color::Green),
        ]
        .into_iter()
        .enumerate()
        .map(|(n, (name, color))| Label {
            id: n as u64 + 1,
            name: name.into(),
            color,
        })
        .collect();
        Self {
            version: 1,
            next: 4,
            labels,
            entries: Arc::default(),
            clouds: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Relocation {
    source: PathBuf,
    bindings: Vec<(Binding, Stamp)>,
}
impl Relocation {
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= 64
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}
fn valid_cloud(target: &CloudTarget) -> bool {
    match target {
        CloudTarget::Mounted(p) => {
            p.is_absolute()
                && !p
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
        }
        CloudTarget::Website(url) => {
            let Some(after) = url
                .strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"))
            else {
                return false;
            };
            let host = after.split(['/', '?', '#']).next().unwrap_or_default();
            !host.is_empty()
                && !host.contains('@')
                && url.len() <= 2048
                && !url.contains('\\')
                && !url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        }
    }
}

impl Catalog {
    fn entries_mut(&mut self) -> &mut Vec<Binding> {
        let bindings = Arc::make_mut(&mut self.entries);
        bindings.order.take();
        &mut bindings.rows
    }
    pub fn load(path: &Path) -> io::Result<Self> {
        let c: Self = storage::load(path)?.unwrap_or_default();
        c.validate()?;
        Ok(c)
    }
    pub fn change<R>(
        path: &Path,
        edit: impl FnOnce(&mut Catalog) -> io::Result<R>,
    ) -> io::Result<(Self, R)> {
        storage::transaction(path, |c: &mut Self| {
            c.validate()?;
            let output = edit(c)?;
            c.validate()?;
            Ok((c.clone(), output))
        })
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.version != 1
            || self.next == 0
            || self.next == u64::MAX
            || self.labels.len() > 512
            || self.clouds.len() > 128
        {
            return Err(storage::invalid());
        }
        let mut keys = BTreeSet::new();
        if self
            .labels
            .iter()
            .any(|l| l.id == 0 || l.id >= self.next || !valid_name(&l.name) || !keys.insert(l.id))
            || self
                .entries
                .rows
                .iter()
                .any(|e| !e.path.is_absolute() || !e.tags.is_subset(&keys))
            || self
                .entries
                .order()
                .windows(2)
                .any(|pair| self.entries.rows[pair[0]].path == self.entries.rows[pair[1]].path)
            || self.clouds.iter().any(|c| !c.valid())
        {
            return Err(storage::invalid());
        }
        Ok(())
    }
    pub fn add_cloud(&mut self, name: &str, target: CloudTarget) -> io::Result<()> {
        let inventory = match &target {
            CloudTarget::Website(_) => Inventory::default(),
            CloudTarget::Mounted(_) => Inventory::discover()?,
        };
        self.add_cloud_in(name, target, &inventory)
    }
    pub fn add_cloud_in(
        &mut self,
        name: &str,
        mut target: CloudTarget,
        inventory: &Inventory,
    ) -> io::Result<()> {
        if !valid_name(name) || !valid_cloud(&target) || self.clouds.len() >= 128 {
            return Err(io::Error::other("请填写未添加过的网页地址或已挂载目录"));
        }
        let mut identity = None;
        let mut volume = None;
        if let CloudTarget::Mounted(p) = &mut target {
            if !p.is_dir() {
                return Err(io::Error::other("请先挂载并选择有效的目录"));
            }
            *p = p.canonicalize()?;
            let place = inventory.folder(&*p);
            if !inventory.online(&place) {
                return Err(io::Error::other("无法核对卷身份，未添加位置"));
            }
            if let Place::Directory { volume: saved, .. } = place {
                volume = saved;
            }
            identity = Some(Identity::read(p)?);
        }
        if self
            .clouds
            .iter()
            .any(|c| c.target == target || c.name.eq_ignore_ascii_case(name.trim()))
        {
            return Err(io::Error::other("已有同名入口或相同位置"));
        }
        self.clouds.push(Cloud {
            name: name.trim().into(),
            target,
            identity,
            volume,
        });
        Ok(())
    }
    pub fn remove_cloud(&mut self, expected: &Cloud) -> io::Result<()> {
        let index = self
            .clouds
            .iter()
            .position(|c| c == expected)
            .ok_or_else(|| io::Error::other("此入口已经变化，请重新选择"))?;
        self.clouds.remove(index);
        Ok(())
    }
    pub fn label(&self, id: u64) -> Option<&Label> {
        self.labels.iter().find(|l| l.id == id)
    }
    pub fn add_label(&mut self, name: &str, color: Color) -> io::Result<u64> {
        let name = name.trim();
        if !valid_name(name)
            || self
                .labels
                .iter()
                .any(|l| l.name.eq_ignore_ascii_case(name))
            || self.labels.len() >= 512
        {
            return Err(io::Error::other("标签名称为空、过长或已存在"));
        }
        let id = self.next;
        self.next = self.next.checked_add(1).ok_or_else(storage::invalid)?;
        self.labels.push(Label {
            id,
            name: name.into(),
            color,
        });
        Ok(id)
    }
    pub fn delete_label(&mut self, id: u64) {
        self.labels.retain(|l| l.id != id);
        self.entries_mut().retain_mut(|e| {
            e.tags.remove(&id);
            !e.tags.is_empty()
        });
    }
    pub fn edit_label(&mut self, id: u64, name: &str, color: Color) -> io::Result<()> {
        let name = name.trim();
        if !valid_name(name)
            || self
                .labels
                .iter()
                .any(|l| l.id != id && l.name.eq_ignore_ascii_case(name))
        {
            return Err(io::Error::other("标签名称为空、过长或已存在"));
        }
        let label = self
            .labels
            .iter_mut()
            .find(|l| l.id == id)
            .ok_or_else(|| io::Error::other("标签已被移除"))?;
        label.name = name.into();
        label.color = color;
        Ok(())
    }
    pub fn set_many(&mut self, paths: &[PathBuf], id: u64, present: bool) -> io::Result<()> {
        let items = paths
            .iter()
            .map(|path| Ok((path.clone(), EntryId::read(path)?)))
            .collect::<io::Result<Vec<_>>>()?;
        self.edit_many(&items, &BTreeMap::from([(id, present)]))
    }
    /// Changes only explicitly edited labels. Validate the whole observed
    /// selection before mutating a binding, including when a dialog was open.
    pub fn edit_many(
        &mut self,
        items: &[(PathBuf, EntryId)],
        edits: &BTreeMap<u64, bool>,
    ) -> io::Result<()> {
        if edits.keys().any(|id| self.label(*id).is_none()) {
            return Err(io::Error::other("标签已被移除"));
        }
        if edits.is_empty() {
            return Ok(());
        }
        let mut checked = BTreeMap::new();
        for (p, expected) in items {
            if !p.is_absolute() {
                return Err(storage::invalid());
            }
            let identity = expected
                .inspect(p, Identity::read)
                .map_err(|_| io::Error::other("选中的项目已变化，请刷新后重新选择"))?;
            checked.insert(p.clone(), identity);
        }
        self.entries_mut().retain_mut(|e| {
            if let Some(identity) = checked.remove(&e.path) {
                if e.identity != identity {
                    e.tags.clear();
                    e.identity = identity;
                }
                for (&id, &present) in edits {
                    if present {
                        e.tags.insert(id);
                    } else {
                        e.tags.remove(&id);
                    }
                }
            }
            !e.tags.is_empty()
        });
        let added: BTreeSet<_> = edits
            .iter()
            .filter_map(|(&id, &present)| present.then_some(id))
            .collect();
        if !added.is_empty() {
            self.entries_mut()
                .extend(checked.into_iter().map(|(path, identity)| Binding {
                    path,
                    identity,
                    tags: added.clone(),
                }));
        }
        Ok(())
    }
    pub fn tags(&self, path: &Path) -> Vec<Label> {
        self.entries
            .rows
            .iter()
            .find(|e| e.path == path && e.matches())
            .map(|e| {
                self.labels
                    .iter()
                    .filter(|tag| e.tags.contains(&tag.id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn paths(&self, id: u64) -> impl Iterator<Item = &Path> {
        self.entries
            .rows
            .iter()
            .filter(move |e| e.tags.contains(&id) && e.matches())
            .map(|e| e.path.as_path())
    }
    pub fn plan(&self, source: &Path) -> Relocation {
        Relocation {
            source: source.to_path_buf(),
            bindings: self
                .entries
                .rows
                .iter()
                .filter(|e| e.path.starts_with(source))
                .filter_map(|e| {
                    let stamp = Stamp::read(&e.path).ok()?;
                    e.matches().then(|| (e.clone(), stamp))
                })
                .collect(),
        }
    }
    /// Called only with a successfully published receipt. Descendant labels of
    /// a moved directory undergo the same identity checks as the directory.
    pub fn published(
        &mut self,
        plan: &Relocation,
        receipt: &Receipt,
        copy_tags: bool,
    ) -> io::Result<()> {
        if plan.is_empty() || (!receipt.source_removed && !copy_tags) {
            return Ok(());
        }
        let destination = &receipt.path;
        let published = EntryId {
            parent: receipt.published_in,
            stamp: receipt.published,
        };
        let verify_destination = || {
            published
                .verify(destination)
                .map_err(|_| io::Error::other("传输目标已变化，未重新绑定彩色标签"))
        };
        verify_destination()?;
        let mut changes = Vec::new();
        let before = self.lookup();
        let mut moved = BTreeSet::new();
        for (prior, original) in &plan.bindings {
            let Some(still) = before
                .bindings
                .get(prior.path.as_path())
                .filter(|e| e.identity == prior.identity)
            else {
                continue;
            };
            let tail = prior
                .path
                .strip_prefix(&plan.source)
                .map_err(|_| storage::invalid())?;
            let path = if tail.as_os_str().is_empty() {
                destination.to_owned()
            } else {
                destination.join(tail)
            };
            let identity = Identity::read(&path)?;
            if !receipt.confirms(tail, *original, Stamp::read(&path)?)
                || identity != Identity::read(&path)?
            {
                return Err(io::Error::other("传输目标已变化，未重新绑定彩色标签"));
            }
            changes.push(Binding {
                path,
                identity,
                tags: still.tags.clone(),
            });
            if receipt.source_removed {
                moved.insert(prior.path.as_path());
            }
        }
        verify_destination()?;
        let targets: BTreeSet<_> = changes.iter().map(|e| &e.path).collect();
        let entries = self.entries_mut();
        entries.retain(|e| !targets.contains(&e.path) && !moved.contains(e.path.as_path()));
        entries.extend(changes);
        Ok(())
    }
    pub fn lookup(&self) -> Lookup<'_> {
        Lookup {
            bindings: &self.entries,
            labels: &self.labels,
        }
    }
}
pub struct Lookup<'a> {
    bindings: &'a Bindings,
    labels: &'a [Label],
}
impl Lookup<'_> {
    pub fn tags(&self, path: &Path) -> Vec<Label> {
        self.tags_at(path, path)
    }
    fn tags_at(&self, path: &Path, pinned: &Path) -> Vec<Label> {
        let Some(e) = self
            .bindings
            .get(path)
            .filter(|e| Identity::read(pinned).is_ok_and(|actual| actual == e.identity))
        else {
            return vec![];
        };
        self.labels
            .iter()
            .filter(|l| e.tags.contains(&l.id))
            .cloned()
            .collect()
    }
}
