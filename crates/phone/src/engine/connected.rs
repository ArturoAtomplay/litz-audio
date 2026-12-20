use super::media::Media;
use super::settings::Settings;
use crate::audio::Audio;
use crate::failure::Failure;
use litz_core::protocol::{Config, DesktopRoutes, MediaState, close};
use litz_core::transport::{Control, Result};
use std::net::SocketAddr;

mod audio;
pub(super) mod rpc;

mod session;

pub(super) struct Connected {
    _endpoint: quinn::Endpoint,
    control: Control,
    media: Box<Media>,
    request: u32,
    /// Requests that timed out. The computer answers in order, so their late
    /// replies come before any newer one and are dropped.
    unanswered: u32,
    epoch: u32,
    revision: u64,
    running: [Option<Config>; 2],
    direction_errors: [Option<Failure>; 2],
    desktop: Option<DesktopRoutes>,
    owner: Option<String>,
    generation: u64,
    owned: bool,
    capture_lost: bool,
    /// The computer's media player, as it last pushed it.
    player: Option<MediaState>,
}
pub(super) type Handoff =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Box<Connected>>>>>;
impl Drop for Connected {
    fn drop(&mut self) {
        self.media.clear();
        self.media.connection.close(close::ENDED, b"phone stopped");
    }
}
impl Connected {
    /// Cancelled whenever the supervisor has anything else to do, so it never
    pub(super) fn media(&self) -> &Media {
        &self.media
    }

    pub(super) fn remote_address(&self) -> SocketAddr {
        self.media.connection.remote_address()
    }

    pub(super) fn rtt_ms(&self) -> f64 {
        self.media.connection.rtt().as_secs_f64() * 1000.0
    }

    pub(super) fn close_reason(&self) -> Option<quinn::ConnectionError> {
        self.media.connection.close_reason()
    }

    pub(super) fn audio(&self) -> Option<&Audio> {
        self.media.audio()
    }

    pub(super) fn direction_error(&self, index: usize) -> Option<Failure> {
        self.direction_errors[index].clone()
    }

    pub(super) fn set_direction_error(&mut self, index: usize, error: Failure) {
        self.direction_errors[index] = Some(error);
    }

    pub(super) fn take_capture_lost(&mut self) -> bool {
        std::mem::take(&mut self.capture_lost)
    }

    pub(super) fn set_desired(&mut self, settings: &Settings) {
        self.media.set_settings(settings);
    }

    pub(super) fn clear_media(&mut self) {
        self.media.clear();
    }

    pub(super) fn owner(&self) -> Option<&String> {
        self.owner.as_ref()
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn owned(&self) -> bool {
        self.owned
    }

    pub(super) fn desktop(&self) -> Option<&DesktopRoutes> {
        self.desktop.as_ref()
    }

    pub(super) fn player(&self) -> Option<&MediaState> {
        self.player.as_ref()
    }
}

#[cfg(test)]
impl Connected {
    pub(super) fn media_mut(&mut self) -> &mut Media {
        &mut self.media
    }

    pub(super) fn capture_lost(&self) -> bool {
        self.capture_lost
    }

    pub(super) fn unanswered(&self) -> u32 {
        self.unanswered
    }
}
