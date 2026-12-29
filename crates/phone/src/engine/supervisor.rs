use super::connected::rpc::{connect, refusal};
use super::connected::{Connected, Handoff};
use super::settings::{Listen, Settings};
use super::shared::Shared;
use super::status::{Direction, Published, RecoveryPolicy, SessionState, Status, StatusUpdate};
use super::{Command, Request};
use crate::Identity;
use crate::audio::Audio;
use crate::failure::{Failure, cause};
use litz_core::protocol::{Message, close};
use litz_core::transport::{self, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) const OBSERVE_PERIOD: Duration = Duration::from_secs(1);

pub(super) fn retryable(error: &(dyn std::error::Error + 'static)) -> bool {
    for e in std::iter::successors(Some(error), |e| e.source()) {
        if let Some(connection) = e.downcast_ref::<quinn::ConnectionError>() {
            return match connection {
                quinn::ConnectionError::Reset | quinn::ConnectionError::TimedOut => true,
                quinn::ConnectionError::ApplicationClosed(closed) => {
                    closed.error_code == close::ENDED
                }
                // litzd refuses connections over its rate limit; the next attempt can succeed.
                quinn::ConnectionError::ConnectionClosed(closed) => {
                    closed.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED
                }
                _ => false,
            };
        }
        let transient_io = e.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::TimedOut
            )
        });
        if transient_io
            || e.is::<tokio::time::error::Elapsed>()
            || matches!(
                e.downcast_ref(),
                Some(Failure::ControlTimeout | Failure::ConnectTimeout)
            )
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Recovery {
    Automatic,
    Manual,
    PairAgain,
}
impl Recovery {
    pub(super) fn after(error: &(dyn std::error::Error + 'static), retry_anyway: bool) -> Self {
        let forgotten = match cause::<quinn::ConnectionError>(error) {
            Some(quinn::ConnectionError::ApplicationClosed(closed)) => {
                closed.error_code == close::FORGOTTEN
            }
            _ => false,
        };
        if forgotten || cause::<Failure>(error) == Some(&Failure::Revoked) {
            Self::PairAgain
        } else if retry_anyway || retryable(error) {
            Self::Automatic
        } else {
            Self::Manual
        }
    }
}

pub(super) enum Event {
    Cancelled,
    Request(Option<Request>),
    HandedOff(Result<Box<Connected>>),
    Connection(Result<()>),
    Retry,
    Observe,
}

pub(super) struct Supervisor {
    identity: Identity,
    shared: Shared,
    desired: Settings,
    connected: Option<Box<Connected>>,
    handoff: Option<(std::net::SocketAddr, Handoff)>,
    error: Option<Failure>,
    recovery: Recovery,
    retry: Option<tokio::time::Instant>,
    attempt: u32,
    retry_auto_route: bool,
    audio_recoveries: u32,
    last_recovery: Instant,
}

impl Supervisor {
    pub(super) fn new(identity: Identity, shared: Shared) -> Self {
        Self {
            identity,
            shared,
            desired: Settings::default(),
            connected: None,
            handoff: None,
            error: None,
            recovery: Recovery::Automatic,
            retry: None,
            attempt: 0,
            retry_auto_route: false,
            audio_recoveries: 0,
            last_recovery: Instant::now(),
        }
    }

    fn active(&self) -> bool {
        self.desired.microphone.enabled || self.desired.listen != Listen::Off
    }

    fn stop_wanting_audio(&mut self) {
        self.desired.microphone.enabled = false;
        self.desired.listen = Listen::Off;
        self.handoff = None;
        self.retry = None;
        self.retry_auto_route = false;
    }

    fn retry_soon(&mut self) {
        self.attempt = 0;
        self.retry = Some(tokio::time::Instant::now() + Duration::from_millis(500));
    }

    pub(super) fn connected(&mut self, connection: Box<Connected>) {
        self.connected = Some(connection);
        self.error = None;
        self.recovery = Recovery::Automatic;
        self.retry = None;
        self.retry_auto_route = false;
        self.attempt = 0;
    }

    fn lost(&mut self, error: &transport::Error, retry_anyway: bool) {
        self.recovery = Recovery::after(error.as_ref(), retry_anyway);
        self.error = Some(Failure::of(error.as_ref()));
        self.connected = None;
        if self.recovery == Recovery::Automatic && self.desired.reconnect && self.active() {
            self.retry_soon();
        }
    }

    pub(super) fn status(&self) -> Status {
        let c = self.connected.as_deref();
        let audio = c.and_then(|c| c.audio());
        let sending = c.is_some_and(|c| c.media().is_sending());
        let state = if self.retry.is_some() {
            SessionState::Reconnecting
        } else if audio.is_some() || sending {
            SessionState::Streaming
        } else if c.is_some() {
            SessionState::Authenticated
        } else {
            SessionState::Idle
        };
        let direction = |running: bool, index: usize| Direction {
            running,
            error: c.and_then(|c| c.direction_error(index)),
        };
        let listening_computer = c.is_some_and(|c| c.media().is_listening());
        Status {
            state,
            recovery: match self.recovery {
                Recovery::Automatic => RecoveryPolicy::Automatic,
                Recovery::Manual => RecoveryPolicy::Manual,
                Recovery::PairAgain => RecoveryPolicy::PairAgain,
            },
            enrolled: !self.identity.desktop.is_empty(),
            desktop: self.identity.endpoint,
            connected_endpoint: c.map(Connected::remote_address),
            desired: self.desired.clone(),
            microphone: direction(c.is_some_and(|c| c.media().microphone_running()), 0),
            listening: direction(c.is_some_and(|c| c.media().listening_running()), 1),
            owner: c.and_then(|c| c.owner().cloned()),
            ownership_generation: c.map(Connected::generation),
            owned: c.is_some_and(Connected::owned),
            desktop_routes: c.and_then(|c| c.desktop().cloned()),
            media: c
                .filter(|_| listening_computer)
                .and_then(|c| c.player().cloned()),
            error: self.error.clone(),
            audio: audio.map(Audio::info),
            callback_frames: audio.map(Audio::callback_frames),
            rtt_ms: c.map(Connected::rtt_ms),
            listening_stats: audio.filter(|_| listening_computer).map(Audio::listening),
            transport_drops: c.map(|c| c.media().transport_drops()),
        }
    }

    async fn next(
        &mut self,
        requests: &mut tokio::sync::mpsc::Receiver<Request>,
        cancel: &tokio::sync::Notify,
        observe: &mut tokio::time::Interval,
    ) -> Event {
        // The protocol has no push for ownership changes, so a phone that is
        // only watching asks the computer who owns the audio, except over a
        // connection that a handoff is replacing.
        let observing =
            self.handoff.is_none() && self.connected.as_ref().is_some_and(|c| !c.owned());
        let handoff = async {
            match &mut self.handoff {
                Some((_, connecting)) => connecting.await,
                None => std::future::pending().await,
            }
        };
        let connection = async {
            match &mut self.connected {
                Some(c) => c.event().await,
                None => std::future::pending().await,
            }
        };
        let retry = async {
            match self.retry {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.notified() => Event::Cancelled,
            request = requests.recv() => Event::Request(request),
            result = handoff => Event::HandedOff(result),
            result = connection => Event::Connection(result),
            () = retry => Event::Retry,
            _ = observe.tick(), if observing => Event::Observe,
        }
    }

    pub(super) fn cancel(&mut self) {
        self.stop_wanting_audio();
        self.connected = None;
        self.error = None;
    }

    fn shut_down(&mut self) {
        self.cancel();
        self.recovery = Recovery::Manual;
    }

    async fn command(&mut self, command: Command, cancel: &tokio::sync::Notify) {
        match command {
            Command::Status => {}
            Command::Address { endpoint } => self.address(endpoint),
            Command::RefreshRoutes => {
                if let Some(c) = self.connected.as_mut() {
                    self.error = c
                        .refresh_routes()
                        .await
                        .err()
                        .map(|e| Failure::of(e.as_ref()));
                }
            }
            Command::Connect => {
                self.error = None;
                self.recovery = Recovery::Automatic;
                if self.connected.is_none() {
                    match connect(&self.identity, &self.shared).await {
                        Ok(c) => self.connected(c),
                        Err(e) => {
                            self.recovery = Recovery::after(e.as_ref(), false);
                            self.error = Some(Failure::of(e.as_ref()));
                        }
                    }
                }
            }
            Command::Forget => {
                self.stop_wanting_audio();
                if let Some(c) = self.connected.as_mut() {
                    let _ = c.rpc(Message::Unpair {}).await;
                }
                self.connected = None;
                self.error = None;
            }
            Command::Route {
                expected_revision,
                route,
            } => {
                let result = match self.connected.as_mut() {
                    Some(c) => c.route(expected_revision, route, &self.desired).await,
                    None => Err(Failure::NotConnected.into()),
                };
                self.settle(result);
            }
            Command::Voice {
                expected_revision,
                voice,
            } => {
                self.configure(Message::ApplyVoice {
                    expected_revision,
                    voice,
                })
                .await;
            }
            Command::MediaControl { action } => {
                self.ask(Message::MediaControl { action }).await;
            }
            Command::Stop => {
                self.stop_wanting_audio();
                self.error = None;
                if let Some(c) = self.connected.as_mut()
                    && let Err(e) = c.release().await
                {
                    self.error = Some(Failure::of(e.as_ref()));
                    // A failed release must not keep ownership.
                    self.connected = None;
                }
            }
            Command::Set { settings } => self.set(settings, cancel).await,
        }
    }

    pub(super) fn address(&mut self, endpoint: std::net::SocketAddr) {
        if !crate::pairing::reachable(&endpoint) {
            return;
        }
        self.identity.endpoint = endpoint;
        if self
            .handoff
            .as_ref()
            .is_some_and(|(target, _)| *target == endpoint)
        {
            return;
        }
        self.handoff = None;
        let elsewhere = self
            .connected
            .as_ref()
            .is_some_and(|c| c.remote_address() != endpoint);
        if elsewhere {
            let (candidate, shared) = (self.identity.clone(), self.shared.clone());
            self.handoff = Some((
                endpoint,
                Box::pin(async move { connect(&candidate, &shared).await }),
            ));
        } else if self.active() && self.connected.is_none() {
            self.attempt = 0;
            self.retry = Some(tokio::time::Instant::now());
        }
    }

    pub(super) async fn configure(&mut self, message: Message) {
        let result = match self.connected.as_mut() {
            Some(c) => c.configure(message).await,
            None => Err(Failure::NotConnected.into()),
        };
        self.settle(result);
    }

    /// Sends a request about what the phone is already listening to.
    async fn ask(&mut self, message: Message) {
        let result = match self.connected.as_mut() {
            Some(c) => c.rpc(message).await.map(|response| refusal(&response)),
            None => Err(Failure::NotConnected.into()),
        };
        self.settle(result);
    }

    fn settle(&mut self, result: Result<Option<Failure>>) {
        match result {
            Ok(notice) => self.error = notice,
            Err(e) => {
                let discontinuity =
                    cause::<Failure>(e.as_ref()) == Some(&Failure::AudioDiscontinuity);
                self.lost(&e, discontinuity);
            }
        }
    }

    pub(super) async fn set(&mut self, settings: Settings, cancel: &tokio::sync::Notify) {
        let result = tokio::select! {
            biased;
            () = cancel.notified() => Err(Failure::Cancelled.into()),
            result = self.apply_settings(settings) => result,
        };
        self.desired.takeover = None;
        let Err(e) = result else {
            self.recovery = Recovery::Automatic;
            return;
        };
        match cause::<Failure>(e.as_ref()) {
            Some(Failure::Cancelled) => {
                self.shut_down();
                self.error = Some(Failure::of(e.as_ref()));
            }
            Some(Failure::Refused) => {
                self.stop_wanting_audio();
                self.recovery = Recovery::Manual;
                self.error = Some(Failure::of(e.as_ref()));
                if let Some(c) = self.connected.as_mut()
                    && c.release().await.is_err()
                {
                    self.connected = None;
                }
            }
            _ if self.connected.as_ref().is_some_and(|c| !c.owned()) => {
                self.stop_wanting_audio();
                self.recovery = Recovery::after(e.as_ref(), false);
                self.error = Some(Failure::of(e.as_ref()));
            }
            _ => self.lost(&e, false),
        }
    }

    async fn apply_settings(&mut self, settings: Settings) -> Result<()> {
        settings.validate()?;
        self.desired = settings;
        self.retry = None;
        self.retry_auto_route = false;
        self.attempt = 0;
        self.error = None;
        if !self.active() {
            self.handoff = None;
            if let Some(c) = self.connected.as_mut() {
                c.release().await?;
                c.set_desired(&self.desired);
            }
            return Ok(());
        }
        if self
            .connected
            .as_ref()
            .is_some_and(|c| c.remote_address() != self.identity.endpoint)
        {
            self.connected = None;
        }
        if self.connected.is_none() {
            self.connected = Some(connect(&self.identity, &self.shared).await?);
        }
        if let Some(c) = self.connected.as_mut() {
            c.apply(&self.desired).await?;
        }
        Ok(())
    }

    pub(super) async fn handed_off(&mut self, result: Result<Box<Connected>>) {
        let Some((target, _)) = self.handoff.take() else {
            return;
        };
        let already = self
            .connected
            .as_ref()
            .is_some_and(|c| c.remote_address() == target);
        if target != self.identity.endpoint || already {
            return;
        }
        let Ok(mut replacement) = result else {
            return;
        };
        self.connected = None;
        if !self.active() {
            replacement.set_desired(&self.desired);
            self.connected(replacement);
            return;
        }
        match replacement.apply(&self.desired).await {
            Ok(()) => self.connected(replacement),
            Err(e) => self.lost(&e, false),
        }
    }

    async fn connection_failed(&mut self, error: transport::Error) {
        if self.last_recovery.elapsed() > Duration::from_secs(10) {
            self.audio_recoveries = 0;
        }
        let discontinuity = cause::<Failure>(error.as_ref()) == Some(&Failure::AudioDiscontinuity);
        if discontinuity && self.audio_recoveries < 3 {
            self.audio_recoveries += 1;
            self.last_recovery = Instant::now();
            if let Some(c) = self.connected.as_mut() {
                c.clear_media();
                if c.apply(&self.desired).await.is_ok() {
                    self.error = None;
                    return;
                }
            }
        }
        let closed = self.connected.as_ref().and_then(|c| c.close_reason());
        let close_code = match &closed {
            Some(quinn::ConnectionError::ApplicationClosed(closed)) => Some(closed.error_code),
            _ => None,
        };
        let deliberate = close_code == Some(close::MOVED) || close_code == Some(close::FORGOTTEN);
        if deliberate {
            self.stop_wanting_audio();
        }
        let network = !deliberate
            && (discontinuity
                || retryable(error.as_ref())
                || closed.as_ref().is_some_and(|e| retryable(e)));
        self.lost(&error, network);
        if close_code == Some(close::FORGOTTEN) {
            self.recovery = Recovery::PairAgain;
        }
        if close_code == Some(close::MOVED)
            && let Ok(observer) = connect(&self.identity, &self.shared).await
        {
            self.connected = Some(observer);
            self.error = None;
        }
    }

    /// Asks who owns the audio. A reply slower than the next ask is useless, and a
    /// failure is not shown: the connection itself reports when it is lost.
    async fn observe(&mut self) {
        if let Some(c) = self.connected.as_mut()
            && !c.owned()
        {
            let _ = c.rpc_within(Message::GetOwnership {}, OBSERVE_PERIOD).await;
        }
    }

    async fn check_audio_devices(&mut self) {
        let Some(c) = self.connected.as_mut() else {
            return;
        };
        let Some(audio) = c.audio().filter(|audio| audio.fault()) else {
            return;
        };
        let faults = audio.info().error;
        if faults == 0 {
            return;
        }
        let (input, output) = (faults & 1 != 0, faults & 2 != 0);
        if input && self.desired.input != 0 {
            self.desired.microphone.enabled = false;
        }
        if output && self.desired.output != 0 {
            self.desired.listen = Listen::Off;
        }
        match c.apply(&self.desired).await {
            Ok(()) => {
                self.recovery = Recovery::Automatic;
                if input && self.desired.input != 0 {
                    c.set_direction_error(0, Failure::RouteDisconnected);
                }
                if output && self.desired.output != 0 {
                    c.set_direction_error(1, Failure::RouteDisconnected);
                }
            }
            Err(e) => {
                self.retry_auto_route =
                    (input && self.desired.microphone.enabled && self.desired.input == 0)
                        || (output && self.desired.plays() && self.desired.output == 0);
                let retry_auto_route = self.retry_auto_route;
                self.lost(&e, retry_auto_route);
            }
        }
    }

    async fn reconnect(&mut self, cancel: &tokio::sync::Notify) {
        let attempt = async {
            let mut c = connect(&self.identity, &self.shared).await?;
            c.apply(&self.desired).await?;
            Ok::<_, transport::Error>(c)
        };
        let result = tokio::select! {
            biased;
            () = cancel.notified() => Err(Failure::Cancelled.into()),
            result = attempt => result,
        };
        let e = match result {
            Ok(c) => return self.connected(c),
            Err(e) => e,
        };
        if cause::<Failure>(e.as_ref()) == Some(&Failure::Cancelled) {
            self.stop_wanting_audio();
            return;
        }
        self.error = Some(Failure::of(e.as_ref()));
        self.recovery = Recovery::after(e.as_ref(), self.retry_auto_route);
        if self.recovery != Recovery::Automatic {
            self.retry = None;
            return;
        }
        self.attempt = (self.attempt + 1).min(5);
        let mut random = [0u8; 2];
        let _ = getrandom::fill(&mut random);
        let backoff =
            (500u64 << self.attempt).min(15000) + u64::from(u16::from_ne_bytes(random)) % 250;
        self.retry = Some(tokio::time::Instant::now() + Duration::from_millis(backoff));
    }
}

pub(super) async fn run(
    mut supervisor: Supervisor,
    mut requests: tokio::sync::mpsc::Receiver<Request>,
    cancel: Arc<tokio::sync::Notify>,
    cancelled: Arc<AtomicBool>,
    published: &Published,
) {
    let mut observe = tokio::time::interval(OBSERVE_PERIOD);
    observe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    published.offer(supervisor.status());
    loop {
        match supervisor.next(&mut requests, &cancel, &mut observe).await {
            Event::Cancelled => supervisor.cancel(),
            Event::Request(None) => break,
            Event::Request(Some(request)) => {
                if matches!(request.command, Command::Set { .. })
                    && cancelled.load(Ordering::Acquire)
                {
                    supervisor.shut_down();
                } else {
                    supervisor.command(request.command, &cancel).await;
                }
                let status = supervisor.status();
                let version = published.offer(status.clone());
                let _ = request.reply.send(StatusUpdate { version, status });
            }
            Event::HandedOff(result) => supervisor.handed_off(result).await,
            Event::Connection(Ok(())) => {}
            Event::Connection(Err(error)) => supervisor.connection_failed(error).await,
            Event::Retry => supervisor.reconnect(&cancel).await,
            Event::Observe => supervisor.observe().await,
        }
        if let Some(c) = supervisor.connected.as_mut()
            && c.take_capture_lost()
            && let Err(error) = c.stop_listening().await
        {
            supervisor.connection_failed(error).await;
        }
        supervisor.check_audio_devices().await;
        published.offer(supervisor.status());
    }
}

#[cfg(test)]
impl Supervisor {
    pub(super) fn identity(&self) -> &Identity {
        &self.identity
    }

    pub(super) fn shared(&self) -> &Shared {
        &self.shared
    }

    pub(super) fn error(&self) -> Option<&Failure> {
        self.error.as_ref()
    }

    pub(super) fn has_handoff(&self) -> bool {
        self.handoff.is_some()
    }

    pub(super) fn remote_address(&self) -> Option<std::net::SocketAddr> {
        self.connected.as_ref().map(|c| c.remote_address())
    }

    pub(super) fn handoff_future(&mut self) -> Option<&mut Handoff> {
        self.handoff.as_mut().map(|handoff| &mut handoff.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn outer_connection_deadline_is_retryable() {
        let elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        assert!(retryable(&elapsed));
    }
    #[test]
    fn only_the_computer_forgetting_the_phone_requires_pairing_again() {
        let closed = |code| {
            quinn::ReadError::ConnectionLost(quinn::ConnectionError::ApplicationClosed(
                quinn::ApplicationClose {
                    error_code: quinn::VarInt::from_u32(code),
                    reason: b"".as_slice().into(),
                },
            ))
        };
        assert_eq!(
            Recovery::after(&Failure::Revoked, false),
            Recovery::PairAgain
        );
        assert_eq!(Recovery::after(&closed(0x21), true), Recovery::PairAgain);
        assert_eq!(Recovery::after(&closed(0), false), Recovery::Automatic);
        for code in [1, 0x20, 0x22] {
            assert_eq!(Recovery::after(&closed(code), false), Recovery::Manual);
        }
        let refused = Failure::Refused;
        assert_eq!(Recovery::after(&refused, false), Recovery::Manual);
        assert_eq!(
            Recovery::after(&quinn::ConnectionError::TimedOut, false),
            Recovery::Automatic
        );
    }
    #[test]
    fn handoff_or_revocation_is_never_a_transport_retry() {
        for code in [1, 0x20, 0x21, 0x22] {
            let closed = quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose {
                error_code: quinn::VarInt::from_u32(code),
                reason: b"connection timed out".as_slice().into(),
            });
            assert!(!retryable(&closed));
            assert!(!retryable(&quinn::ReadError::ConnectionLost(closed)));
        }
        assert!(retryable(&quinn::ConnectionError::TimedOut));
        assert!(retryable(&quinn::WriteError::ConnectionLost(
            quinn::ConnectionError::Reset
        )));
        assert!(!retryable(&Failure::Cancelled));
        assert!(retryable(&Failure::ControlTimeout));
        let closed = |error_code| {
            quinn::ConnectionError::ConnectionClosed(quinn::ConnectionClose {
                error_code,
                frame_type: None,
                reason: b"".as_slice().into(),
            })
        };
        assert!(retryable(&closed(
            quinn::TransportErrorCode::CONNECTION_REFUSED
        )));
        assert!(!retryable(&closed(
            quinn::TransportErrorCode::PROTOCOL_VIOLATION
        )));
    }
}
