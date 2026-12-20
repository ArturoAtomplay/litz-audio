use super::settings::Settings;
use crate::audio::{AudioInfo, ListeningStats};
use crate::failure::Failure;
use litz_core::protocol::{DesktopRoutes, MediaState};
use std::net::SocketAddr;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum SessionState {
    Idle,
    Authenticated,
    Streaming,
    Reconnecting,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Direction {
    pub running: bool,
    pub error: Option<Failure>,
}

/// Whether a dropped connection may be retried automatically, waits for the
/// person, or needs pairing again because the computer forgot this phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum RecoveryPolicy {
    Automatic,
    Manual,
    PairAgain,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Status {
    pub state: SessionState,
    pub recovery: RecoveryPolicy,
    pub enrolled: bool,
    pub desktop: SocketAddr,
    pub connected_endpoint: Option<SocketAddr>,
    pub desired: Settings,
    pub microphone: Direction,
    pub listening: Direction,
    pub owner: Option<String>,
    pub ownership_generation: Option<u64>,
    pub owned: bool,
    pub desktop_routes: Option<DesktopRoutes>,
    /// The computer's media player, while the phone listens to the computer.
    pub media: Option<MediaState>,
    pub error: Option<Failure>,
    pub audio: Option<AudioInfo>,
    pub callback_frames: Option<u64>,
    pub rtt_ms: Option<f64>,
    pub listening_stats: Option<ListeningStats>,
    pub transport_drops: Option<u64>,
}

impl Status {
    /// Without the readings that change on every packet.
    pub(super) fn settled(&self) -> Self {
        Self {
            callback_frames: None,
            rtt_ms: None,
            listening_stats: None,
            transport_drops: None,
            ..self.clone()
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct StatusUpdate {
    pub version: u64,
    pub status: Status,
}

/// The engine's latest status, versioned each time its settled part changes,
/// and the microphone level, which the engine stores with every captured frame.
#[derive(Default)]
pub(super) struct Published {
    pub(super) latest: Mutex<Latest>,
    pub(super) changed: Condvar,
    pub(super) level: Arc<AtomicU32>,
}
#[derive(Default)]
pub(super) struct Latest {
    pub(super) version: u64,
    pub(super) status: Option<Status>,
    pub(super) closed: bool,
}
impl Published {
    /// Publishes `status` if its settled part changed, and returns the version it carries.
    pub(super) fn offer(&self, status: Status) -> u64 {
        let mut latest = self.latest.lock().unwrap();
        if latest
            .status
            .as_ref()
            .is_some_and(|known| known.settled() == status.settled())
        {
            return latest.version;
        }
        latest.version += 1;
        latest.status = Some(status);
        self.changed.notify_all();
        latest.version
    }
    pub(super) fn close(&self) {
        self.latest.lock().unwrap().closed = true;
        self.changed.notify_all();
    }
}
