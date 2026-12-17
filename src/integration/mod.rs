//! Proposed Sky Mirror v1. Only opaque application card numbers and live
//! Wayland handles cross this boundary. Never send a filename, URI or command.
mod transport;
pub mod workspace;
pub use transport::{Client, Connection, Ticket};

use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io};
use thiserror::Error;

pub const MAJOR: u16 = 1;
pub const MINOR: u16 = 0;
pub const FRAME_LIMIT: usize = 64 * 1024;
pub const CARD_LIMIT: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(String);
impl Id {
    pub fn random() -> Result<Self, Error> {
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).map_err(|_| Error::Unavailable)?;
        Self::try_from(format!("{:032x}", u128::from_be_bytes(raw)))
    }
}
impl From<Id> for String {
    fn from(id: Id) -> Self {
        id.0
    }
}
impl TryFrom<String> for Id {
    type Error = Error;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && s.bytes().any(|b| b != b'0')
        {
            Ok(Self(s))
        } else {
            Err(Error::Protocol)
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Handle(String);
impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handle([private])")
    }
}
impl From<Handle> for String {
    fn from(h: Handle) -> Self {
        h.0
    }
}
impl TryFrom<String> for Handle {
    type Error = Error;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if (1..=256).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".:+_=-".contains(&b))
        {
            Ok(Self(s))
        } else {
            Err(Error::Protocol)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Locate,
    Place,
    Cycle,
    Workspace,
    Preview,
    Cleanup,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Focus {
    Preserve,
    Take,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Next,
    Previous,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    Other,
    Index(u8),
}
impl Slot {
    fn valid(self) -> bool {
        matches!(self, Self::Other | Self::Index(0..=3))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveCard {
    pub card: u64,
    pub window: Handle,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedCard {
    pub card: u64,
    pub online: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Locate {
        window: Handle,
        target: Slot,
        focus: Focus,
    },
    Place {
        window: Handle,
        target: Slot,
        focus: Focus,
    },
    Preview {
        source: Handle,
        window: Handle,
        target: Slot,
    },
    Cycle {
        window: Handle,
        direction: Direction,
    },
    Save {
        snapshot: Id,
        cards: Vec<LiveCard>,
    },
    Restore {
        snapshot: Id,
        cards: Vec<SavedCard>,
    },
    Pending {
        snapshot: Id,
    },
    Attach {
        snapshot: Id,
        card: u64,
        window: Handle,
    },
    Availability {
        snapshot: Id,
        card: u64,
        online: bool,
    },
    Close {
        window: Handle,
    },
}
fn distinct(keys: impl Iterator<Item = u64>) -> bool {
    let mut seen = BTreeSet::new();
    for k in keys {
        if k == 0 || !seen.insert(k) || seen.len() > CARD_LIMIT {
            return false;
        }
    }
    !seen.is_empty()
}
impl Action {
    pub fn capability(&self) -> Capability {
        match self {
            Self::Locate { .. } => Capability::Locate,
            Self::Place { .. } => Capability::Place,
            Self::Preview { .. } => Capability::Preview,
            Self::Cycle { .. } => Capability::Cycle,
            Self::Close { .. } => Capability::Cleanup,
            _ => Capability::Workspace,
        }
    }
    pub fn validate(&self) -> Result<(), Error> {
        let valid = match self {
            Self::Locate { target, .. } | Self::Place { target, .. } => target.valid(),
            Self::Preview {
                source,
                window,
                target,
            } => source != window && target.valid(),
            Self::Save { cards, .. } => {
                distinct(cards.iter().map(|c| c.card))
                    && !cards
                        .iter()
                        .enumerate()
                        .any(|(i, c)| cards[..i].iter().any(|p| p.window == c.window))
            }
            Self::Restore { cards, .. } => distinct(cards.iter().map(|c| c.card)),
            Self::Attach { card, .. } | Self::Availability { card, .. } => *card != 0,
            _ => true,
        };
        valid.then_some(()).ok_or(Error::Protocol)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    Hello {
        major: u16,
        minor: u16,
        nonce: Id,
        client: Id,
    },
    Welcome {
        major: u16,
        minor: u16,
        nonce: Id,
        session: Id,
        capabilities: BTreeSet<String>,
    },
    Request {
        session: Id,
        request: Id,
        deadline_ms: u64,
        action: Action,
    },
    Cancel {
        session: Id,
        request: Id,
    },
    Reply {
        session: Id,
        request: Id,
        status: Status,
        #[serde(default)]
        cards: Vec<CardResult>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Visible,
    Hidden,
    Offline,
    Missing,
    Closed,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardResult {
    pub card: u64,
    pub state: State,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Accepted,
    Completed,
    Existing,
    Unavailable,
    Denied,
    Incompatible,
    NoSlot,
    Closed,
    Changed,
    NotReady,
    Cancelled,
    Timeout,
    Partial,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: Status,
    pub cards: Vec<CardResult>,
}
impl Outcome {
    pub fn success(&self) -> bool {
        matches!(self.status, Status::Completed | Status::Existing)
            || (self.status == Status::Partial && !self.cards.is_empty())
    }
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum Error {
    #[error("本次会话未提供 Sky Mirror 联动")]
    Unavailable,
    #[error("无法核对会话或窗口身份")]
    Untrusted,
    #[error("Sky Mirror 接口版本不兼容")]
    Incompatible,
    #[error("当前会话不支持此联动")]
    Unsupported,
    #[error("Sky Mirror 没有可用的目标格")]
    NoSlot,
    #[error("会话已变化，请重新选择")]
    Changed,
    #[error("联动请求已取消")]
    Cancelled,
    #[error("等待 Sky Mirror 超时")]
    Timeout,
    #[error("Sky Mirror 已断开")]
    Disconnected,
    #[error("联动消息无效")]
    Protocol,
}
impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        match value.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Self::Unavailable,
            io::ErrorKind::PermissionDenied => Self::Untrusted,
            io::ErrorKind::TimedOut => Self::Timeout,
            _ => Self::Disconnected,
        }
    }
}
