use crate::Identity;
use crate::audio::{Audio, AudioInfo, GainLimiter, ListeningStats};
use crate::failure::{Failure, cause};
use litz_core::media::codec::Encoder;
use litz_core::media::receiver::Receiver;
use litz_core::protocol::{
    Code, Config, DesktopRoutes, FRAME, MAX_DATAGRAM, MediaAction, MediaState, Message, Record,
    Route, Stream, VoiceSettings, close,
};
use litz_core::transport::{self, Control, MediaSender, Result};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Which way listening carries audio, if any. One type, so the phone never
/// asks for both directions at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum Listen {
    #[default]
    Off,
    /// The phone plays the computer's output.
    Computer,
    /// The computer plays the phone's own playback.
    Phone,
}

impl Listen {
    /// The session stream that carries it.
    fn stream(self) -> Option<Stream> {
        match self {
            Self::Off => None,
            Self::Computer => Some(Stream::Playback),
            Self::Phone => Some(Stream::Phone),
        }
    }
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Settings {
    #[uniffi(default)]
    pub mic: bool,
    pub listen: Listen,
    #[uniffi(default)]
    pub muted: bool,
    /// Mutes the computer while the phone listens to it; Litz unmutes it
    /// when listening ends.
    #[uniffi(default)]
    pub mute_computer: bool,
    /// Keeps the phone silent while the computer plays its sound. The app's
    /// capture applies it; the engine only carries it.
    #[uniffi(default)]
    pub mute_phone: bool,
    #[uniffi(default = 1.0)]
    pub playback_gain: f32,
    #[uniffi(default)]
    pub input: i32,
    #[uniffi(default)]
    pub source: i32,
    #[uniffi(default)]
    pub output: i32,
    #[uniffi(default = true)]
    pub reconnect: bool,
    #[uniffi(default)]
    pub takeover: Option<u64>,
    #[uniffi(default)]
    pub raw_supported: bool,
    #[uniffi(default)]
    pub headset_ids: Vec<i32>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            mic: false,
            listen: Listen::Off,
            muted: false,
            mute_computer: false,
            mute_phone: false,
            playback_gain: 1.0,
            input: 0,
            source: 0,
            output: 0,
            reconnect: true,
            takeover: None,
            raw_supported: false,
            headset_ids: Vec::new(),
        }
    }
}
/// Whether `source` is a recording mode the engine accepts; 0 lets it choose.
/// Modes keep the numbers of Android's `MediaRecorder.AudioSource`.
#[uniffi::export]
pub fn is_capture_source(source: i32) -> bool {
    [0, 1, 5, 6, 7, 9, 10].contains(&source)
}

/// Whether applying `next` opens, closes or restarts the phone's audio.
/// Muting keeps the open audio and only stops or starts the mic stream.
#[uniffi::export]
pub fn changes_audio_path(current: Settings, next: Settings) -> bool {
    current.mic != next.mic
        || current.listen != next.listen
        || current.source != next.source
        || current.input != next.input
        || current.output != next.output
}

impl Settings {
    fn validate(&self) -> Result<()> {
        if !self.playback_gain.is_finite()
            || !(0.0..=2.0).contains(&self.playback_gain)
            || !is_capture_source(self.source)
            || self.headset_ids.len() > 64
            || self.input < 0
            || self.output < 0
        {
            return Err("invalid gain/device".into());
        }
        Ok(())
    }

    /// The phone's speaker or headset plays the computer.
    fn plays(&self) -> bool {
        self.listen == Listen::Computer
    }
}
fn capture_source(settings: &Settings) -> i32 {
    if settings.source == 0 {
        if settings.raw_supported { 9 } else { 6 }
    } else {
        settings.source
    }
}
fn capture_sources(settings: &Settings) -> Vec<i32> {
    let source = capture_source(settings);
    let mut sources = vec![source];
    if settings.source == 0 {
        if source == 9 {
            sources.push(6);
        }
        sources.push(1);
    }
    sources.dedup();
    sources
}

fn stream_restarts(old: &Settings, desired: &Settings, missing_codec: [bool; 2]) -> [bool; 2] {
    let source_changed = old.mic && capture_source(old) != capture_source(desired);
    [
        desired.mic
            && !desired.muted
            && (old.mic != desired.mic
                || old.muted != desired.muted
                || old.input != desired.input
                || source_changed
                || missing_codec[0]),
        desired.listen != Listen::Off
            && (old.listen != desired.listen
                || (desired.plays() && old.output != desired.output)
                || missing_codec[1]),
    ]
}
fn can_reuse_audio(
    old: &Settings,
    desired: &Settings,
    encoder_present: bool,
    listening_present: bool,
) -> bool {
    old.mic == desired.mic
        && old.listen == desired.listen
        && (!old.mic || capture_source(old) == capture_source(desired))
        && old.input == desired.input
        && old.output == desired.output
        && (!desired.mic || desired.muted || encoder_present || old.muted)
        && (desired.listen == Listen::Off || listening_present)
}
enum Command {
    Status,
    Connect,
    RefreshRoutes,
    Forget,
    Address {
        endpoint: SocketAddr,
    },
    Route {
        expected_revision: u64,
        route: Route,
    },
    Voice {
        expected_revision: u64,
        voice: VoiceSettings,
    },
    MediaControl {
        action: MediaAction,
    },
    Set {
        settings: Settings,
    },
    Stop,
}
struct Request {
    command: Command,
    reply: mpsc::SyncSender<StatusUpdate>,
}

#[derive(Clone, Copy, Debug, PartialEq, uniffi::Enum)]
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

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Status {
    pub state: SessionState,
    pub reconnect_allowed: bool,
    pub revoked: bool,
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
    fn settled(&self) -> Self {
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
struct Published {
    latest: Mutex<Latest>,
    changed: Condvar,
    level: Arc<AtomicU32>,
}
#[derive(Default)]
struct Latest {
    version: u64,
    status: Option<Status>,
    closed: bool,
}
impl Published {
    /// Publishes `status` if its settled part changed, and returns the version it carries.
    fn offer(&self, status: Status) -> u64 {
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
    fn close(&self) {
        self.latest.lock().unwrap().closed = true;
        self.changed.notify_all();
    }
}

/// The phone's own playback, captured by the app, on its way to the
/// computer. The app's capture thread writes; the engine reads.
struct Feed {
    producer: Mutex<rtrb::Producer<f32>>,
    consumer: Mutex<rtrb::Consumer<f32>>,
    ready: tokio::sync::Notify,
}

/// Interleaved stereo samples the feed holds: 200 ms.
const FEED_SAMPLES: usize = litz_core::pcm::RATE as usize * 2 / 5;

impl Default for Feed {
    fn default() -> Self {
        let (producer, consumer) = rtrb::RingBuffer::new(FEED_SAMPLES);
        Self {
            producer: Mutex::new(producer),
            consumer: Mutex::new(consumer),
            ready: tokio::sync::Notify::new(),
        }
    }
}

impl Feed {
    fn clear(&self) {
        let mut consumer = self.consumer.lock().unwrap();
        let queued = consumer.slots();
        if let Ok(chunk) = consumer.read_chunk(queued) {
            chunk.commit_all();
        }
    }
}

/// What every connection shares with the app's threads.
#[derive(Clone, Default)]
struct Shared {
    rms: Arc<AtomicU32>,
    feed: Arc<Feed>,
}

#[derive(uniffi::Object)]
pub struct Engine {
    tx: Option<tokio::sync::mpsc::Sender<Request>>,
    worker: Option<std::thread::JoinHandle<()>>,
    cancel: Arc<tokio::sync::Notify>,
    cancelled: Arc<AtomicBool>,
    published: Arc<Published>,
    feed: Arc<Feed>,
}
#[uniffi::export]
impl Engine {
    #[uniffi::constructor]
    pub fn new(identity: Identity) -> std::result::Result<Arc<Self>, Failure> {
        Self::start(identity)
            .map(Arc::new)
            .map_err(|error| Failure::of(error.as_ref()))
    }

    /// Stops pending work at once, from any thread, even mid-command.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel.notify_one();
    }

    pub fn status(&self) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Status)
    }

    /// Blocks until the status is newer than version `seen`, or the engine closes.
    pub fn changes(&self, seen: u64) -> std::result::Result<StatusUpdate, Failure> {
        let mut latest = self.published.latest.lock().unwrap();
        loop {
            if latest.closed {
                return Err(Failure::Internal {
                    detail: "engine closed".into(),
                });
            }
            if latest.version > seen
                && let Some(status) = &latest.status
            {
                return Ok(StatusUpdate {
                    version: latest.version,
                    status: status.clone(),
                });
            }
            latest = self.published.changed.wait(latest).unwrap();
        }
    }

    /// The microphone's RMS level over its last frame, or zero while it is off.
    pub fn microphone_level(&self) -> f32 {
        f32::from_bits(self.published.level.load(Ordering::Relaxed))
    }

    /// Ends the engine's work and releases anyone waiting in `changes`.
    pub fn shutdown(&self) {
        self.cancel();
        self.published.close();
    }

    pub fn connect(&self) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Connect)
    }

    pub fn refresh_routes(&self) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::RefreshRoutes)
    }

    pub fn forget(&self) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Forget)
    }

    pub fn address(&self, endpoint: SocketAddr) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Address { endpoint })
    }

    pub fn route(
        &self,
        expected_revision: u64,
        route: Route,
    ) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Route {
            expected_revision,
            route,
        })
    }

    pub fn voice(
        &self,
        expected_revision: u64,
        voice: VoiceSettings,
    ) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Voice {
            expected_revision,
            voice,
        })
    }

    pub fn media_control(&self, action: MediaAction) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::MediaControl { action })
    }

    /// Queues the phone's own playback, 16-bit little-endian stereo at 48 kHz,
    /// while listening sends it to the computer. What does not fit is dropped;
    /// called from the app's capture thread, it never waits for the engine.
    pub fn phone_audio(&self, pcm: Vec<u8>) {
        {
            let mut producer = self.feed.producer.lock().unwrap();
            let samples = pcm.as_chunks::<2>().0;
            let count = samples.len().min(producer.slots()) / 2 * 2;
            if let Ok(chunk) = producer.write_chunk_uninit(count) {
                chunk.fill_from_iter(
                    samples
                        .iter()
                        .map(|sample| f32::from(i16::from_le_bytes(*sample)) / 32768.0),
                );
            }
        }
        self.feed.ready.notify_one();
    }

    pub fn set(&self, settings: Settings) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Set { settings })
    }

    pub fn stop(&self) -> std::result::Result<StatusUpdate, Failure> {
        self.request(Command::Stop)
    }
}

impl Engine {
    fn start(identity: Identity) -> Result<Self> {
        crate::platform::log_panics();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let cancel = Arc::new(tokio::sync::Notify::new());
        let stopped = cancel.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let published = Arc::new(Published::default());
        let worker_published = published.clone();
        let feed = Arc::new(Feed::default());
        let shared = Shared {
            rms: published.level.clone(),
            feed: feed.clone(),
        };
        let worker = std::thread::Builder::new()
            .name("litz-engine".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                crate::platform::raise_thread_priority();
                let supervisor = Supervisor::new(identity, shared);
                runtime.block_on(Box::pin(run(
                    supervisor,
                    rx,
                    stopped,
                    worker_cancelled,
                    &worker_published,
                )));
                worker_published.close();
            })?;
        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            cancel,
            cancelled,
            published,
            feed,
        })
    }
    fn request(&self, command: Command) -> std::result::Result<StatusUpdate, Failure> {
        let closed = || Failure::Internal {
            detail: "engine closed".into(),
        };
        let (reply, result) = mpsc::sync_channel(1);
        self.tx
            .as_ref()
            .ok_or_else(closed)?
            .blocking_send(Request { command, reply })
            .map_err(|_| closed())?;
        result
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| Failure::ControlTimeout)
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.cancel();
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Media {
    connection: quinn::Connection,
    audio: Option<Audio>,
    listening: Option<Config>,
    encoder: Option<Encoder>,
    outbox: Outbox,
    settings: Settings,
    captured: [f32; FRAME],
    rms: Arc<AtomicU32>,
    last_capture_at: Instant,
    captured_len: usize,
    capture_block: Option<crate::audio::Captured>,
    capture_offset: usize,
    microphone_level: GainLimiter,
    feed: Arc<Feed>,
    sending: Option<Sending>,
}
/// The phone's own playback on its way to the computer.
struct Sending {
    encoder: Encoder,
    outbox: Outbox,
    frame: [f32; FRAME * 2],
    len: usize,
}
impl Sending {
    fn new(encoder: Encoder) -> Self {
        Self {
            encoder,
            outbox: Outbox::new(),
            frame: [0.0; FRAME * 2],
            len: 0,
        }
    }
}
impl Media {
    fn new(connection: quinn::Connection, shared: Shared) -> Self {
        Self {
            connection,
            audio: None,
            encoder: None,
            listening: None,
            outbox: Outbox::new(),
            settings: Settings::default(),
            captured: [0.0; FRAME],
            rms: shared.rms,
            last_capture_at: Instant::now(),
            captured_len: 0,
            capture_block: None,
            capture_offset: 0,
            microphone_level: GainLimiter::new(1.0),
            feed: shared.feed,
            sending: None,
        }
    }
    /// Plays the computer, or sends the phone's playback from what the app
    /// captures next, as the started `config` says.
    fn begin_listening(&mut self, config: Config) -> Result<()> {
        match config.stream {
            Stream::Playback => self.listen(Some(config)),
            Stream::Phone => {
                self.feed.clear();
                self.sending = Some(Sending::new(Encoder::try_new(config)?));
                Ok(())
            }
            Stream::Mic => Err("the microphone is not a listening stream".into()),
        }
    }
    fn end_listening(&mut self) -> Result<()> {
        self.sending = None;
        self.listen(None)
    }
    fn clear(&mut self) {
        self.audio.take();
        self.listening = None;
        self.sending = None;
        self.encoder = None;
        self.captured_len = 0;
        self.rms.store(0, Ordering::Relaxed);
        self.last_capture_at = Instant::now();
        self.capture_block = None;
        self.capture_offset = 0;
        self.outbox.pending = None;
        self.outbox.sender = MediaSender::default();
    }
    fn listen(&mut self, config: Option<Config>) -> Result<()> {
        self.listening = config;
        if let Some(audio) = &mut self.audio {
            let receiver = config.map(Receiver::try_new).transpose()?.map(Box::new);
            audio.listen(receiver)?;
        }
        Ok(())
    }
    async fn event(&mut self) -> Result<()> {
        tokio::select! {
            packet = self.connection.read_datagram() => {
                let packet = packet?;
                if self.listening.is_some() && let Some(audio) = &mut self.audio {
                    audio.push_packet(&packet);
                }
                self.handoffs().await?;
            }
            ready = litz_core::optional(self.audio.as_ref().map(|audio| audio.wake.wait())) => {
                ready?;
                self.handoffs().await?;
            }
            () = self.feed.ready.notified(), if self.sending.is_some() => {
                self.send_phone().await?;
            }
        }
        Ok(())
    }
    /// Encodes and sends whole frames of the phone's playback. Cancellation
    /// keeps both the partial frame and the pending packet.
    async fn send_phone(&mut self) -> Result<()> {
        let Some(sending) = &mut self.sending else {
            return Ok(());
        };
        for _ in 0..32 {
            sending.outbox.flush(&self.connection).await?;
            {
                let mut consumer = self.feed.consumer.lock().unwrap();
                let take = (sending.frame.len() - sending.len).min(consumer.slots());
                if let Ok(queued) = consumer.read_chunk(take) {
                    let (first, second) = queued.as_slices();
                    let target = &mut sending.frame[sending.len..sending.len + take];
                    target[..first.len()].copy_from_slice(first);
                    target[first.len()..].copy_from_slice(second);
                    queued.commit_all();
                    sending.len += take;
                }
            }
            if sending.len < sending.frame.len() {
                return Ok(());
            }
            sending.len = 0;
            let limit = self.connection.max_datagram_size().unwrap_or(0);
            let len = sending
                .encoder
                .encode(&sending.frame, &mut sending.outbox.packet, limit)?;
            sending.outbox.pending = Some(len);
            sending
                .encoder
                .adapt(sending.outbox.flush(&self.connection).await?)?;
        }
        // More is queued than one turn sends; the next turn picks it up.
        self.feed.ready.notify_one();
        Ok(())
    }
    async fn handoffs(&mut self) -> Result<()> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };
        if audio.fault() {
            audio.silence();
            return Ok(());
        }
        audio.collect();
        audio.set_playback_gain(self.settings.playback_gain);
        if self.last_capture_at.elapsed() > Duration::from_millis(40) {
            self.outbox.pending = None;
        }
        for _ in 0..32 {
            // event() is cancelled whenever a control/status request wins select!.
            // Keep both the encoded packet and the unread callback samples in
            // Media until the transport has actually accepted them.
            self.outbox.flush(&self.connection).await?;
            if self.capture_block.is_none() {
                self.capture_block = audio.capture();
                self.capture_offset = 0;
                if self.capture_block.as_ref().is_some_and(|block| block.gap) {
                    self.captured_len = 0;
                }
            }
            let Some(block) = &self.capture_block else {
                break;
            };
            if block.at.elapsed() > Duration::from_millis(40) {
                self.capture_block = None;
                self.captured_len = 0;
                self.outbox.pending = None;
                continue;
            }
            let Some(e) = &mut self.encoder else {
                self.capture_block = None;
                continue;
            };
            while self.capture_offset < block.len {
                let s = block.samples[self.capture_offset];
                self.capture_offset += 1;
                self.captured[self.captured_len] = sanitize(s);
                self.captured_len += 1;
                if self.captured_len < FRAME {
                    continue;
                }
                if audio.fault() {
                    audio.silence();
                    return Err(Failure::AudioDiscontinuity.into());
                }
                self.microphone_level.process::<1>(&mut self.captured, 1.0);
                let rms = (self.captured.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
                self.rms.store(rms.to_bits(), Ordering::Relaxed);
                self.last_capture_at = Instant::now();
                let limit = self.connection.max_datagram_size().unwrap_or(0);
                let len = e.encode(&self.captured, &mut self.outbox.packet, limit)?;
                if audio.fault() {
                    audio.silence();
                    return Err(Failure::AudioDiscontinuity.into());
                }
                self.captured_len = 0;
                self.outbox.pending = Some(len);
                e.adapt(self.outbox.flush(&self.connection).await?)?;
            }
            self.capture_block = None;
        }
        Ok(())
    }
}

/// The encoded microphone packet on its way out. It stays pending until the
/// transport takes it, because `Media::event` can be cancelled mid-send.
struct Outbox {
    sender: MediaSender,
    packet: [u8; MAX_DATAGRAM],
    pending: Option<usize>,
    dropped: u64,
}

impl Outbox {
    fn new() -> Self {
        Self {
            sender: MediaSender::default(),
            packet: [0; MAX_DATAGRAM],
            pending: None,
            dropped: 0,
        }
    }

    /// Sends the pending packet, if any; false when the transport dropped it.
    async fn flush(&mut self, connection: &quinn::Connection) -> Result<bool> {
        let Some(len) = self.pending else {
            return Ok(true);
        };
        let sent = self.sender.send(connection, &self.packet[..len]).await?;
        if !sent {
            self.dropped += 1;
        }
        self.pending = None;
        Ok(sent)
    }
}

fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}
/// How often a phone that does not own the audio asks who does.
const OBSERVE_PERIOD: Duration = Duration::from_secs(1);

struct Connected {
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
type Handoff = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Box<Connected>>>>>;
impl Drop for Connected {
    fn drop(&mut self) {
        self.media.clear();
        self.media.connection.close(close::ENDED, b"phone stopped");
    }
}
impl Connected {
    /// Cancelled whenever the supervisor has anything else to do, so it never
    /// waits on a reply; the supervisor acts on pushes after it.
    async fn event(&mut self) -> Result<()> {
        let capture_deadline =
            tokio::time::Instant::from_std(self.media.last_capture_at + Duration::from_secs(3));
        let watching_capture = self.media.encoder.is_some() && self.media.audio.is_some();
        tokio::select! {
            result = self.media.event() => result,
            _ = tokio::time::sleep_until(capture_deadline), if watching_capture => {
                Err(Failure::AudioDiscontinuity.into())
            }
            record = self.control.read() => match record? {
                Record { request_id: 0, message, .. } => self.pushed(message),
                _ if self.unanswered > 0 => {
                    self.unanswered -= 1;
                    Ok(())
                }
                _ => Err(Failure::UnexpectedReply.into()),
            }
        }
    }
    async fn stop_listening(&mut self) -> Result<()> {
        let mut remaining = self.media.settings.clone();
        remaining.listen = Listen::Off;
        self.apply(&remaining).await?;
        self.direction_errors[1] = Some(Failure::ComputerRefused {
            reason: Code::RouteConflict,
        });
        self.refresh_routes().await
    }
    fn pushed(&mut self, message: Message) -> Result<()> {
        match message {
            Message::Capabilities {
                desktop: Some(desktop),
                ..
            } => {
                self.revision = desktop.revision;
                self.desktop = Some(desktop);
            }
            Message::Error {
                code: Code::RouteConflict,
            } => self.capture_lost = true,
            Message::Media { media } => self.player = media,
            _ => return Err(Failure::UnexpectedReply.into()),
        }
        Ok(())
    }
    async fn rpc(&mut self, message: Message) -> Result<Message> {
        self.rpc_within(message, Duration::from_secs(5)).await
    }
    async fn rpc_within(&mut self, message: Message, limit: Duration) -> Result<Message> {
        self.request = self.request.wrapping_add(1).max(1);
        self.control
            .write(&Record::new(self.request, message))
            .await?;
        let deadline = tokio::time::sleep(limit);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    self.unanswered += 1;
                    return Err(Failure::ControlTimeout.into());
                }
                record = self.control.read() => {
                    let record = record?;
                    if record.request_id == 0 {
                        self.pushed(record.message)?;
                        continue;
                    }
                    if record.request_id != self.request && self.unanswered > 0 {
                        self.unanswered -= 1;
                        continue;
                    }
                    if record.request_id != self.request {
                        return Err(Failure::UnexpectedReply.into());
                    }
                    if let Message::Status { revision, running } = &record.message {
                        self.revision = *revision;
                        self.running = *running;
                    }
                    if let Message::Ownership { generation, owner, owned } = &record.message {
                        self.generation = *generation;
                        self.owner = owner.clone();
                        self.owned = *owned;
                    }
                    return Ok(record.message);
                }
                result = self.media.event() => { result?; }
            }
        }
    }
    async fn refresh_routes(&mut self) -> Result<()> {
        match self.rpc(Message::Capabilities { desktop: None }).await? {
            Message::Capabilities { desktop } => {
                if let Some(d) = &desktop {
                    self.revision = d.revision;
                }
                self.desktop = desktop;
                Ok(())
            }
            _ => Err(Failure::UnexpectedReply.into()),
        }
    }
    async fn route(
        &mut self,
        expected_revision: u64,
        route: Route,
        desired: &Settings,
    ) -> Result<Option<Failure>> {
        self.acquire(None).await?;
        self.refresh_routes().await?;
        if expected_revision != self.revision {
            return Ok(Some(Failure::OutputsChanged));
        }
        if let Some(running) = self.running[1] {
            let _ = self
                .rpc(Message::Stop {
                    stream: running.stream,
                })
                .await?;
        }
        self.media.end_listening()?;
        let response = self
            .rpc(Message::ApplySettings {
                expected_revision,
                route,
            })
            .await?;
        self.refresh_routes().await?;
        let old = &self.media.settings;
        let can_preserve_audio = self.media.audio.is_some()
            && old.mic == desired.mic
            && old.muted == desired.muted
            && old.source == desired.source
            && old.input == desired.input
            && old.output == desired.output;
        if can_preserve_audio {
            self.media.settings = desired.clone();
            self.media.settings.listen = Listen::Off;
            if let Some(stream) = desired.listen.stream() {
                match self.start_stream(stream).await? {
                    Ok(config) => {
                        self.media.begin_listening(config)?;
                        self.media.settings.listen = desired.listen;
                        self.direction_errors[1] = None;
                    }
                    Err(code) => {
                        self.direction_errors[1] = Some(Failure::ComputerRefused { reason: code });
                    }
                }
            }
        } else {
            self.media.settings.listen = Listen::Off;
            self.apply(desired).await?;
        }
        Ok(refusal(response))
    }
    /// Applies a computer-wide setting, holding the audio only while needed.
    async fn configure(&mut self, message: Message) -> Result<Option<Failure>> {
        self.acquire(None).await?;
        let response = self.rpc(message).await?;
        self.refresh_routes().await?;
        if self.media.settings.listen == Listen::Off && !self.media.settings.mic {
            self.release().await?;
        }
        Ok(refusal(response))
    }
    async fn stop_streams(&mut self) -> Result<()> {
        self.media.clear(); // immediate local mute before any reliable RPC
        for running in self.running.into_iter().flatten() {
            if !matches!(
                self.rpc(Message::Stop {
                    stream: running.stream
                })
                .await?,
                Message::Status { .. }
            ) {
                return Err(Failure::UnexpectedReply.into());
            }
        }
        self.media.settings.mic = false;
        self.media.settings.listen = Listen::Off;
        Ok(())
    }
    async fn release(&mut self) -> Result<()> {
        self.stop_streams().await?;
        if self.owned {
            self.rpc(Message::Release {}).await?;
        }
        Ok(())
    }
    async fn acquire(&mut self, expected: Option<u64>) -> Result<()> {
        if !self.owned {
            self.rpc(Message::Acquire {
                expected_generation: expected,
            })
            .await?;
            if !self.owned && expected.is_some_and(|g| g != self.generation) {
                self.rpc(Message::Acquire {
                    expected_generation: Some(self.generation),
                })
                .await?;
            }
            if !self.owned {
                return Err(Failure::InUse {
                    owner: self.owner.clone(),
                }
                .into());
            }
            self.refresh_routes().await?;
        }
        Ok(())
    }
    async fn apply(&mut self, desired: &Settings) -> Result<()> {
        let mute_changed = self.media.settings.mute_computer != desired.mute_computer;
        self.apply_audio(desired).await?;
        // A listening start already asked; this covers a change while listening.
        if mute_changed && self.running[1].is_some_and(|running| running.stream == Stream::Playback)
        {
            self.mute_computer(desired.mute_computer).await?;
        }
        Ok(())
    }

    /// Asks the computer to mute or unmute its output; a computer that
    /// cannot keep listening while muted refuses, which changes nothing.
    async fn mute_computer(&mut self, muted: bool) -> Result<()> {
        self.rpc(Message::MuteOutput { muted }).await?;
        Ok(())
    }

    async fn apply_audio(&mut self, desired: &Settings) -> Result<()> {
        if !desired.mic && desired.listen == Listen::Off {
            return self.release().await;
        }
        self.acquire(desired.takeover).await?;
        let listening_present = match desired.listen {
            Listen::Off => true,
            Listen::Computer => self.media.listening.is_some(),
            Listen::Phone => self.media.sending.is_some(),
        };
        let reusable = self
            .media
            .audio
            .as_ref()
            .is_some_and(|audio| !audio.fault())
            && can_reuse_audio(
                &self.media.settings,
                desired,
                self.media.encoder.is_some(),
                listening_present,
            );
        if reusable {
            if desired.mic && self.media.settings.muted != desired.muted {
                if desired.muted {
                    self.mute().await?;
                } else {
                    self.unmute().await?;
                }
            }
            self.media.settings = desired.clone();
            return Ok(());
        }
        let wanted = [desired.mic && !desired.muted, desired.listen != Listen::Off];
        self.stop_restarted(desired, wanted).await?;
        self.media.settings = desired.clone();
        self.direction_errors = [None, None];
        if wanted == [false, false] {
            return Ok(());
        }
        // Sending the phone's playback needs no device: the app captures it.
        let device = [wanted[0], wanted[1] && desired.plays()];
        if device == [false, false] {
            let mut enabled = wanted;
            self.run_streams(desired.listen, &mut enabled).await?;
            if !enabled[1] {
                return Err(Failure::Refused.into());
            }
            return Ok(());
        }
        let (mut audio, opened) = self.open_audio(desired, device)?;
        let mut enabled = [opened[0], wanted[1] && (opened[1] || !desired.plays())];
        self.run_streams(desired.listen, &mut enabled).await?;
        let needed = [enabled[0], enabled[1] && desired.plays()];
        if needed != opened {
            drop(audio);
            if needed == [false, false] {
                if !enabled[1] {
                    return Err(Failure::Refused.into());
                }
                self.media.settings.mic = false;
                return Ok(());
            }
            let source = capture_source(desired);
            audio = Audio::open(needed[0], needed[1], desired.input, desired.output, source)?;
        }
        audio.set_playback_gain(desired.playback_gain);
        audio.start()?;
        self.media.last_capture_at = Instant::now();
        self.media.settings.mic = enabled[0];
        if !enabled[1] {
            self.media.settings.listen = Listen::Off;
        }
        self.media.audio = Some(audio);
        self.media.listen(self.media.listening)
    }

    /// Stops the running streams `enabled` leaves out, and the listening
    /// direction `listen` does not want, then starts the rest. A stream the
    /// computer refuses is cleared from `enabled`.
    async fn run_streams(&mut self, listen: Listen, enabled: &mut [bool; 2]) -> Result<()> {
        let streams = [Some(Stream::Mic), listen.stream()];
        for (index, wanted) in streams.into_iter().enumerate() {
            if let Some(running) = self.running[index]
                && (!enabled[index] || Some(running.stream) != wanted)
            {
                self.stop_stream(running.stream).await?;
            }
        }
        for (index, wanted) in streams.into_iter().enumerate() {
            let Some(stream) = wanted else {
                continue;
            };
            if !enabled[index] || self.running[index].is_some() {
                continue;
            }
            match self.start_stream(stream).await? {
                Ok(config) if stream == Stream::Mic => {
                    self.media.encoder = Some(Encoder::try_new(config)?);
                }
                // The receiver is installed once the device is open.
                Ok(config) if stream == Stream::Playback => self.media.listening = Some(config),
                Ok(config) => self.media.begin_listening(config)?,
                Err(code) => {
                    self.direction_errors[index] = Some(Failure::ComputerRefused { reason: code });
                    enabled[index] = false;
                }
            }
        }
        Ok(())
    }

    /// Closes the device and stops each running stream that `desired` no
    /// longer wants or has to restart.
    async fn stop_restarted(&mut self, desired: &Settings, wanted: [bool; 2]) -> Result<()> {
        let missing_codec = [
            self.running[0].is_some() && self.media.encoder.is_none(),
            self.running[1].is_some()
                && self.media.listening.is_none()
                && self.media.sending.is_none(),
        ];
        let restarts = stream_restarts(&self.media.settings, desired, missing_codec);
        self.media.audio.take();
        self.media.capture_block = None;
        self.media.capture_offset = 0;
        self.media.captured_len = 0;
        self.media.microphone_level = GainLimiter::new(1.0);
        self.media.outbox.pending = None;
        for (index, running) in self.running.into_iter().enumerate() {
            if let Some(running) = running
                && (!wanted[index] || restarts[index])
            {
                self.stop_stream(running.stream).await?;
            }
        }
        Ok(())
    }

    /// Opens the device for `wanted` (microphone, playback). If both cannot
    /// open together, keeps the one that opens and records why the other did
    /// not; the result says which directions are open.
    fn open_audio(&mut self, desired: &Settings, wanted: [bool; 2]) -> Result<(Audio, [bool; 2])> {
        let open = |mic, playback, source| {
            Audio::open(mic, playback, desired.input, desired.output, source)
        };
        let [mic, playback] = wanted;
        let source = capture_source(desired);
        let mut opened = open(mic, playback, source);
        if mic {
            for fallback in capture_sources(desired).into_iter().skip(1) {
                if opened.is_ok() {
                    break;
                }
                opened = open(mic, playback, fallback);
            }
        }
        let error = match opened {
            Ok(audio) => return Ok((audio, wanted)),
            Err(error) if mic && playback => error,
            Err(error) => return Err(error),
        };
        match open(true, false, source) {
            Ok(audio) => {
                self.direction_errors[1] = Some(Failure::of(error.as_ref()));
                Ok((audio, [true, false]))
            }
            Err(input_error) => {
                self.direction_errors[0] = Some(Failure::of(input_error.as_ref()));
                Ok((open(false, true, source)?, [false, true]))
            }
        }
    }

    async fn mute(&mut self) -> Result<()> {
        self.media.captured_len = 0;
        self.media.encoder = None;
        // A refusal while the microphone is still starting is harmless.
        self.rpc(Message::Stop {
            stream: Stream::Mic,
        })
        .await?;
        Ok(())
    }

    async fn unmute(&mut self) -> Result<()> {
        self.media.captured_len = 0;
        let Ok(config) = self.start_stream(Stream::Mic).await? else {
            return Err(Failure::UnexpectedReply.into());
        };
        self.media.encoder = Some(Encoder::try_new(config)?);
        self.media.last_capture_at = Instant::now();
        Ok(())
    }

    /// Starts `stream` under a fresh epoch. The inner error is the
    /// computer's refusal.
    async fn start_stream(&mut self, stream: Stream) -> Result<std::result::Result<Config, Code>> {
        let epoch = self
            .epoch
            .checked_add(1)
            .and_then(NonZeroU32::new)
            .ok_or("epoch exhausted")?;
        self.epoch = epoch.get();
        let config = Config { stream, epoch };
        if stream == Stream::Playback {
            // The computer pushes its player from the start of listening on.
            self.player = None;
        }
        match self.rpc(Message::Start(config)).await? {
            Message::Status { running, .. } if running[stream.index()] == Some(config) => {
                // Every listening start asks again, so a reconnection mutes too.
                if stream == Stream::Playback && self.media.settings.mute_computer {
                    self.mute_computer(true).await?;
                }
                Ok(Ok(config))
            }
            Message::Error { code } => Ok(Err(code)),
            _ => Err(Failure::UnexpectedReply.into()),
        }
    }

    async fn stop_stream(&mut self, stream: Stream) -> Result<()> {
        if !matches!(
            self.rpc(Message::Stop { stream }).await?,
            Message::Status { .. }
        ) {
            return Err(Failure::UnexpectedReply.into());
        }
        match stream {
            Stream::Mic => self.media.encoder = None,
            Stream::Playback => self.media.listening = None,
            Stream::Phone => self.media.sending = None,
        }
        Ok(())
    }
}

/// What the computer's answer to a request means for the person.
fn refusal(response: Message) -> Option<Failure> {
    match response {
        Message::Status { .. } => None,
        Message::Error { code } => Some(Failure::ComputerRefused { reason: code }),
        _ => Some(Failure::UnexpectedReply),
    }
}

async fn connect(identity: &Identity, shared: &Shared) -> Result<Box<Connected>> {
    let bind = if identity.endpoint.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let mut endpoint = transport::client_endpoint(bind.parse()?)?;
    endpoint.set_default_client_config(transport::client(
        identity.desktop.clone(),
        identity.certificate.clone(),
        identity.private_key.clone(),
    )?);
    let connection = tokio::time::timeout(
        Duration::from_secs(5),
        endpoint.connect(identity.endpoint, "litz.local")?,
    )
    .await
    .map_err(|_| Failure::ConnectTimeout)?
    .map_err(|error| -> transport::Error {
        if matches!(&error, quinn::ConnectionError::TransportError(e) if u64::from(e.code) == close::NO_COMMON_PROTOCOL)
        {
            Failure::ProtocolMismatch.into()
        } else {
            error.into()
        }
    })?;
    // Root verification alone would permit another CA-signed leaf. The pairing
    // approval pins the exact certificate as well.
    if transport::peer_certificate(&connection)? != identity.desktop {
        return Err(Failure::IdentityChanged.into());
    }
    let control = Control::new(connection.open_bi().await?);
    let mut c = Box::new(Connected {
        _endpoint: endpoint,
        control,
        request: 0,
        unanswered: 0,
        epoch: 0,
        revision: 0,
        running: [None, None],
        direction_errors: [None, None],
        desktop: None,
        owner: None,
        generation: 0,
        owned: false,
        capture_lost: false,
        player: None,
        media: Box::new(Media::new(connection, shared.clone())),
    });
    match c.rpc(Message::GetState {}).await? {
        Message::Status { .. } => {}
        Message::Error {
            code: Code::Unauthorized,
        } => return Err(Failure::Revoked.into()),
        Message::Error { code } => return Err(Failure::ComputerRefused { reason: code }.into()),
        _ => return Err(Failure::UnexpectedReply.into()),
    }
    c.rpc(Message::GetOwnership {}).await?;
    c.refresh_routes().await?;
    Ok(c)
}

fn retryable(error: &(dyn std::error::Error + 'static)) -> bool {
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
enum Recovery {
    Automatic,
    Manual,
    PairAgain,
}
impl Recovery {
    fn after(error: &(dyn std::error::Error + 'static), retry_anyway: bool) -> Self {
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

enum Event {
    Cancelled,
    Request(Option<Request>),
    HandedOff(Result<Box<Connected>>),
    Connection(Result<()>),
    Retry,
    Observe,
}

struct Supervisor {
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
    fn new(identity: Identity, shared: Shared) -> Self {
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
        self.desired.mic || self.desired.listen != Listen::Off
    }

    fn stop_wanting_audio(&mut self) {
        self.desired.mic = false;
        self.desired.listen = Listen::Off;
        self.handoff = None;
        self.retry = None;
        self.retry_auto_route = false;
    }

    fn retry_soon(&mut self) {
        self.attempt = 0;
        self.retry = Some(tokio::time::Instant::now() + Duration::from_millis(500));
    }

    fn connected(&mut self, connection: Box<Connected>) {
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

    fn status(&self) -> Status {
        let c = self.connected.as_deref();
        let audio = c.and_then(|c| c.media.audio.as_ref());
        let sending = c.is_some_and(|c| c.media.sending.is_some());
        let state = if self.retry.is_some() {
            SessionState::Reconnecting
        } else if audio.is_some() || sending {
            SessionState::Streaming
        } else if c.is_some() {
            SessionState::Authenticated
        } else {
            SessionState::Idle
        };
        let direction = |running: fn(&Media) -> bool, index: usize| Direction {
            running: c.is_some_and(|c| running(&c.media)),
            error: c.and_then(|c| c.direction_errors[index].clone()),
        };
        let listening_computer = c.is_some_and(|c| c.media.listening.is_some());
        Status {
            state,
            reconnect_allowed: self.recovery == Recovery::Automatic,
            revoked: self.recovery == Recovery::PairAgain,
            enrolled: !self.identity.desktop.is_empty(),
            desktop: self.identity.endpoint,
            connected_endpoint: c.map(|c| c.media.connection.remote_address()),
            desired: self.desired.clone(),
            microphone: direction(|media| media.encoder.is_some() && media.audio.is_some(), 0),
            listening: direction(
                |media| {
                    (media.listening.is_some() && media.audio.is_some()) || media.sending.is_some()
                },
                1,
            ),
            owner: c.and_then(|c| c.owner.clone()),
            ownership_generation: c.map(|c| c.generation),
            owned: c.is_some_and(|c| c.owned),
            desktop_routes: c.and_then(|c| c.desktop.clone()),
            media: c
                .filter(|_| listening_computer)
                .and_then(|c| c.player.clone()),
            error: self.error.clone(),
            audio: audio.map(Audio::info),
            callback_frames: audio.map(Audio::callback_frames),
            rtt_ms: c.map(|c| c.media.connection.rtt().as_secs_f64() * 1000.0),
            listening_stats: audio.filter(|_| listening_computer).map(Audio::listening),
            transport_drops: c.map(|c| c.media.outbox.dropped),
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
        let observing = self.handoff.is_none() && self.connected.as_ref().is_some_and(|c| !c.owned);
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
            _ = cancel.notified() => Event::Cancelled,
            request = requests.recv() => Event::Request(request),
            result = handoff => Event::HandedOff(result),
            result = connection => Event::Connection(result),
            _ = retry => Event::Retry,
            _ = observe.tick(), if observing => Event::Observe,
        }
    }

    fn cancel(&mut self) {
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

    fn address(&mut self, endpoint: std::net::SocketAddr) {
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
            .is_some_and(|c| c.media.connection.remote_address() != endpoint);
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

    async fn configure(&mut self, message: Message) {
        let result = match self.connected.as_mut() {
            Some(c) => c.configure(message).await,
            None => Err(Failure::NotConnected.into()),
        };
        self.settle(result);
    }

    /// Sends a request about what the phone is already listening to.
    async fn ask(&mut self, message: Message) {
        let result = match self.connected.as_mut() {
            Some(c) => c.rpc(message).await.map(refusal),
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

    async fn set(&mut self, settings: Settings, cancel: &tokio::sync::Notify) {
        let result = tokio::select! {
            biased;
            _ = cancel.notified() => Err(Failure::Cancelled.into()),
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
            _ if self.connected.as_ref().is_some_and(|c| !c.owned) => {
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
                c.media.settings = self.desired.clone();
            }
            return Ok(());
        }
        if self
            .connected
            .as_ref()
            .is_some_and(|c| c.media.connection.remote_address() != self.identity.endpoint)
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

    async fn handed_off(&mut self, result: Result<Box<Connected>>) {
        let Some((target, _)) = self.handoff.take() else {
            return;
        };
        let already = self
            .connected
            .as_ref()
            .is_some_and(|c| c.media.connection.remote_address() == target);
        if target != self.identity.endpoint || already {
            return;
        }
        let Ok(mut replacement) = result else {
            return;
        };
        self.connected = None;
        if !self.active() {
            replacement.media.settings = self.desired.clone();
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
                c.media.clear();
                if c.apply(&self.desired).await.is_ok() {
                    self.error = None;
                    return;
                }
            }
        }
        let closed = self
            .connected
            .as_ref()
            .and_then(|c| c.media.connection.close_reason());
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
            && !c.owned
        {
            let _ = c.rpc_within(Message::GetOwnership {}, OBSERVE_PERIOD).await;
        }
    }

    async fn check_audio_devices(&mut self) {
        let Some(c) = self.connected.as_mut() else {
            return;
        };
        let Some(audio) = c.media.audio.as_ref().filter(|audio| audio.fault()) else {
            return;
        };
        let faults = audio.info().error;
        if faults == 0 {
            return;
        }
        let (input, output) = (faults & 1 != 0, faults & 2 != 0);
        if input && self.desired.input != 0 {
            self.desired.mic = false;
        }
        if output && self.desired.output != 0 {
            self.desired.listen = Listen::Off;
        }
        match c.apply(&self.desired).await {
            Ok(()) => {
                self.recovery = Recovery::Automatic;
                if input && self.desired.input != 0 {
                    c.direction_errors[0] = Some(Failure::RouteDisconnected);
                }
                if output && self.desired.output != 0 {
                    c.direction_errors[1] = Some(Failure::RouteDisconnected);
                }
            }
            Err(e) => {
                self.retry_auto_route = (input && self.desired.mic && self.desired.input == 0)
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
            _ = cancel.notified() => Err(Failure::Cancelled.into()),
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

async fn run(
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
            && std::mem::take(&mut c.capture_lost)
            && let Err(error) = c.stop_listening().await
        {
            supervisor.connection_failed(error).await;
        }
        supervisor.check_audio_devices().await;
        published.offer(supervisor.status());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One computer answering at two addresses, as over Wi-Fi and USB.
    fn computer() -> Result<(Identity, [SocketAddr; 2])> {
        let desktop = rcgen::generate_simple_self_signed(vec!["litz.local".into()])?;
        let phone = rcgen::generate_simple_self_signed(vec!["litz.local".into()])?;
        let mut addresses = [SocketAddr::from(([127, 0, 0, 1], 0)); 2];
        for address in &mut addresses {
            let server = transport::server_endpoint(
                transport::server(
                    desktop.cert.der().to_vec(),
                    desktop.signing_key.serialize_der(),
                )?,
                *address,
            )?;
            *address = server.local_addr()?;
            tokio::spawn(async move {
                while let Some(incoming) = server.accept().await {
                    tokio::spawn(answer(incoming));
                }
            });
        }
        let identity = Identity {
            desktop: desktop.cert.der().to_vec(),
            certificate: phone.cert.der().to_vec(),
            private_key: phone.signing_key.serialize_der(),
            endpoint: addresses[0],
        };
        Ok((identity, addresses))
    }

    async fn answer(incoming: quinn::Incoming) -> Result<()> {
        let connection = incoming.await?;
        let mut control = Control::new(connection.accept_bi().await?);
        loop {
            let request = control.read().await?;
            let reply = match request.message {
                Message::GetState {} => Message::Status {
                    revision: 0,
                    running: [None, None],
                },
                Message::GetOwnership {} => Message::Ownership {
                    generation: 0,
                    owner: None,
                    owned: false,
                },
                Message::Capabilities { .. } => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Message::Capabilities { desktop: None }
                }
                Message::Stop { .. } => {
                    control
                        .write(&Record::new(
                            0,
                            Message::Error {
                                code: Code::RouteConflict,
                            },
                        ))
                        .await?;
                    Message::Status {
                        revision: 0,
                        running: [None, None],
                    }
                }
                _ => return Err("unexpected request".into()),
            };
            control
                .write(&Record::new(request.request_id, reply))
                .await?;
        }
    }

    fn remote(supervisor: &Supervisor) -> Option<SocketAddr> {
        supervisor
            .connected
            .as_ref()
            .map(|c| c.media.connection.remote_address())
    }

    #[tokio::test]
    async fn an_idle_connection_keeps_its_route_until_the_new_one_answers() -> Result<()> {
        let (identity, [wifi, usb]) = computer()?;
        let mut supervisor = Supervisor::new(identity, Shared::default());
        let first = connect(&supervisor.identity, &supervisor.shared).await?;
        supervisor.connected(first);
        supervisor.address(usb);
        assert_eq!(remote(&supervisor), Some(wifi));
        let result = supervisor
            .handoff
            .as_mut()
            .ok_or("no handoff")?
            .1
            .as_mut()
            .await;
        supervisor.handed_off(result).await;
        assert_eq!(remote(&supervisor), Some(usb));
        assert!(supervisor.handoff.is_none() && supervisor.error.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_capture_lost_during_a_request_is_not_a_protocol_error() -> Result<()> {
        let (identity, _) = computer()?;
        let mut connected = connect(&identity, &Shared::default()).await?;
        let reply = connected
            .rpc(Message::Stop {
                stream: Stream::Playback,
            })
            .await?;
        assert!(matches!(reply, Message::Status { .. }));
        assert!(connected.capture_lost);
        Ok(())
    }

    #[tokio::test]
    async fn a_reply_after_its_deadline_breaks_neither_the_next_request_nor_events() -> Result<()> {
        let (identity, _) = computer()?;
        let mut connected = connect(&identity, &Shared::default()).await?;
        let slow = Message::Capabilities { desktop: None };
        let short = Duration::from_millis(10);
        assert!(connected.rpc_within(slow.clone(), short).await.is_err());
        assert!(connected.rpc_within(slow.clone(), short).await.is_err());
        let reply = connected.rpc(Message::GetState {}).await?;
        assert!(matches!(reply, Message::Status { .. }));
        assert_eq!(connected.unanswered, 0);
        assert!(connected.rpc_within(slow, short).await.is_err());
        let waited = tokio::time::timeout(Duration::from_millis(200), connected.event()).await;
        assert!(matches!(waited, Ok(Ok(()))));
        assert_eq!(connected.unanswered, 0);
        Ok(())
    }

    #[tokio::test]
    async fn an_interrupted_event_leaves_no_reply_unread() -> Result<()> {
        let (identity, _) = computer()?;
        let mut connected = connect(&identity, &Shared::default()).await?;
        connected
            .rpc(Message::Stop {
                stream: Stream::Playback,
            })
            .await?;
        let _ = tokio::time::timeout(Duration::from_millis(20), connected.event()).await;
        let reply = connected.rpc(Message::GetState {}).await?;
        assert!(matches!(reply, Message::Status { .. }));
        Ok(())
    }

    #[test]
    fn unmute_reuses_duplex_audio_without_a_microphone_encoder() {
        let muted = Settings {
            mic: true,
            listen: Listen::Computer,
            muted: true,
            ..Settings::default()
        };
        let unmuted = Settings {
            muted: false,
            ..muted.clone()
        };
        assert!(can_reuse_audio(&muted, &unmuted, false, true));
        assert!(can_reuse_audio(&unmuted, &muted, true, true));
        assert!(!can_reuse_audio(&unmuted, &unmuted, false, true));
        assert!(!can_reuse_audio(&muted, &unmuted, false, false));
    }

    #[test]
    fn changing_one_direction_keeps_the_other_wire_stream() {
        let listening = Settings {
            listen: Listen::Computer,
            raw_supported: true,
            ..Settings::default()
        };
        let duplex = Settings {
            mic: true,
            ..listening.clone()
        };
        let microphone = Settings {
            mic: true,
            ..Settings::default()
        };
        let with = |base: &Settings, change: fn(&mut Settings)| {
            let mut next = base.clone();
            change(&mut next);
            next
        };
        let check = |old: &Settings, new: &Settings, missing: [bool; 2], restarts: [bool; 2]| {
            assert_eq!(
                stream_restarts(old, new, missing),
                restarts,
                "{old:?} -> {new:?}"
            );
        };
        let none = [false; 2];
        check(&listening, &duplex, none, [true, false]);
        check(&duplex, &listening, none, [false, false]);
        check(
            &duplex,
            &with(&duplex, |s| s.output = 12),
            none,
            [false, true],
        );
        check(
            &duplex,
            &with(&duplex, |s| s.source = 5),
            none,
            [true, false],
        );
        check(
            &microphone,
            &with(&microphone, |s| s.source = 5),
            none,
            [true, false],
        );
        check(&duplex, &duplex, [true, true], [true, true]);
        check(&microphone, &microphone, [true, false], [true, false]);
    }

    #[test]
    fn a_chosen_capture_source_wins_over_the_raw_default() {
        let selected = Settings {
            source: 5,
            ..Settings::default()
        };
        assert_eq!(capture_source(&selected), 5);
        let listening = Settings {
            listen: Listen::Computer,
            ..selected.clone()
        };
        assert_eq!(capture_source(&listening), 5);
        let raw = Settings {
            source: 0,
            raw_supported: true,
            ..selected
        };
        assert_eq!(capture_source(&raw), 9);
    }

    #[test]
    fn every_stream_the_engine_restarts_counts_as_an_audio_path_change() {
        let base = Settings {
            mic: true,
            listen: Listen::Computer,
            ..Settings::default()
        };
        let changes = [
            Settings {
                mic: false,
                ..base.clone()
            },
            Settings {
                listen: Listen::Off,
                ..base.clone()
            },
            Settings {
                source: 7,
                ..base.clone()
            },
            Settings {
                input: 3,
                ..base.clone()
            },
            Settings {
                output: 4,
                ..base.clone()
            },
        ];
        for next in changes {
            assert!(changes_audio_path(base.clone(), next.clone()));
            assert!(changes_audio_path(next, base.clone()));
        }
        let louder = Settings {
            playback_gain: 0.5,
            reconnect: false,
            ..base.clone()
        };
        assert!(!changes_audio_path(base.clone(), louder.clone()));
        let muted = Settings {
            muted: true,
            ..base.clone()
        };
        assert!(!changes_audio_path(base.clone(), muted.clone()));
        assert!(!changes_audio_path(muted, base.clone()));
        assert!(can_reuse_audio(&base, &louder, true, true));
        assert_eq!(
            stream_restarts(&base, &louder, [false, false]),
            [false, false]
        );
        assert!(is_capture_source(0) && is_capture_source(10) && !is_capture_source(2));
    }

    #[test]
    fn connection_and_reconnect_futures_keep_pcm_off_the_stack() {
        let identity = crate::identity::create_identity().unwrap();
        let (_, requests) = tokio::sync::mpsc::channel(2);
        let published = Published::default();
        let future = run(
            Supervisor::new(identity, Shared::default()),
            requests,
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(AtomicBool::new(false)),
            &published,
        );
        assert!(std::mem::size_of::<Connected>() < 4096);
        assert!(
            std::mem::size_of_val(&future) < 64 * 1024,
            "engine future is {} bytes",
            std::mem::size_of_val(&future)
        );
    }

    #[test]
    fn a_status_change_wakes_a_waiting_reader_and_shutdown_releases_it() {
        let mut identity = crate::identity::create_identity().unwrap();
        identity.desktop = identity.certificate.clone();
        identity.endpoint = "127.0.0.1:9".parse().unwrap();
        let engine = Engine::new(identity).unwrap();
        let first = engine.changes(0).unwrap();
        let waiting = std::thread::spawn({
            let engine = engine.clone();
            move || engine.changes(first.version)
        });
        let reply = engine.connect().unwrap();
        let next = waiting.join().unwrap().unwrap();
        assert!(next.version > first.version);
        assert!(next.status.error.is_some());
        assert!(reply.version >= next.version);
        assert_eq!(reply.status.settled(), next.status.settled());
        let blocked = std::thread::spawn({
            let engine = engine.clone();
            move || engine.changes(u64::MAX)
        });
        engine.shutdown();
        assert!(blocked.join().unwrap().is_err());
    }

    /// A computer that grants the audio, starts every stream it is asked to
    /// and hands each datagram it receives to the test.
    fn granting_computer() -> Result<(Identity, mpsc::Receiver<Vec<u8>>, mpsc::Receiver<Message>)> {
        let desktop = rcgen::generate_simple_self_signed(vec!["litz.local".into()])?;
        let phone = rcgen::generate_simple_self_signed(vec!["litz.local".into()])?;
        let (bound, address) = mpsc::channel();
        let (datagrams, received) = mpsc::channel();
        let (asked, requests) = mpsc::channel();
        let (cert, key) = (
            desktop.cert.der().to_vec(),
            desktop.signing_key.serialize_der(),
        );
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let server = transport::server_endpoint(
                    transport::server(cert, key).unwrap(),
                    SocketAddr::from(([127, 0, 0, 1], 0)),
                )
                .unwrap();
                bound.send(server.local_addr().unwrap()).unwrap();
                let connection = server.accept().await.unwrap().await.unwrap();
                let mut control = Control::new(connection.accept_bi().await.unwrap());
                let mut running = [None; 2];
                loop {
                    tokio::select! {
                        request = control.read() => {
                            let Ok(request) = request else { return };
                            let _ = asked.send(request.message.clone());
                            let reply = match request.message {
                                Message::Acquire { .. } | Message::Release {} => Message::Ownership {
                                    generation: 1,
                                    owner: None,
                                    owned: matches!(request.message, Message::Acquire { .. }),
                                },
                                Message::Capabilities { .. } => Message::Capabilities { desktop: None },
                                Message::Start(config) => {
                                    running[config.index()] = Some(config);
                                    Message::Status { revision: 0, running }
                                }
                                Message::Stop { stream } => {
                                    running[stream.index()] = None;
                                    Message::Status { revision: 0, running }
                                }
                                _ => Message::Status { revision: 0, running },
                            };
                            control.write(&Record::new(request.request_id, reply)).await.unwrap();
                        }
                        datagram = connection.read_datagram() => {
                            let Ok(datagram) = datagram else { return };
                            let _ = datagrams.send(datagram.to_vec());
                        }
                    }
                }
            });
        });
        let identity = Identity {
            desktop: desktop.cert.der().to_vec(),
            certificate: phone.cert.der().to_vec(),
            private_key: phone.signing_key.serialize_der(),
            endpoint: address.recv()?,
        };
        Ok((identity, received, requests))
    }

    #[tokio::test]
    async fn every_listening_start_mutes_the_computer_when_the_person_asked() -> Result<()> {
        let (identity, _, requests) = granting_computer()?;
        let mut connected = connect(&identity, &Shared::default()).await?;
        connected.acquire(None).await?;
        let asked_to_mute = || {
            std::iter::from_fn(|| requests.recv_timeout(Duration::from_millis(200)).ok())
                .any(|message| matches!(message, Message::MuteOutput { muted: true }))
        };
        assert!(connected.start_stream(Stream::Playback).await?.is_ok());
        assert!(!asked_to_mute(), "the option is off");
        connected.media.settings.mute_computer = true;
        assert!(connected.start_stream(Stream::Playback).await?.is_ok());
        assert!(asked_to_mute(), "a listening start with the option on");
        Ok(())
    }

    #[test]
    fn the_phones_playback_reaches_the_computer_without_opening_a_device() -> Result<()> {
        let (identity, datagrams, _) = granting_computer()?;
        let engine = Engine::new(identity).map_err(|e| format!("{e:?}"))?;
        let settings = Settings {
            listen: Listen::Phone,
            reconnect: false,
            ..Settings::default()
        };
        let status = engine.set(settings).map_err(|e| format!("{e:?}"))?.status;
        assert!(status.listening.running, "{status:?}");
        assert_eq!(status.state, SessionState::Streaming);
        assert!(status.audio.is_none(), "sending needs no phone device");
        let tone: Vec<u8> = (0..FRAME * 4)
            .flat_map(|i| {
                let sample = (8000.0 * (i as f32 * 0.05).sin()) as i16;
                [sample.to_le_bytes(), sample.to_le_bytes()].concat()
            })
            .collect();
        engine.phone_audio(tone);
        let packet = datagrams.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(&packet[2..4], &3u16.to_be_bytes(), "a Phone stream packet");
        let status = engine.stop().map_err(|e| format!("{e:?}"))?.status;
        assert!(!status.listening.running);
        std::thread::sleep(Duration::from_millis(100));
        while datagrams.try_recv().is_ok() {}
        engine.phone_audio(vec![0; FRAME * 4]);
        assert!(
            datagrams.recv_timeout(Duration::from_millis(300)).is_err(),
            "nothing is sent once listening stops"
        );
        Ok(())
    }

    #[test]
    fn offline_start_stop_and_close_do_not_panic() {
        let mut identity = crate::identity::create_identity().unwrap();
        identity.desktop = identity.certificate.clone();
        identity.endpoint = "127.0.0.1:9".parse().unwrap();
        let engine = Engine::new(identity).unwrap();
        for (mic, listen, reconnect) in [
            (true, Listen::Off, false),
            (false, Listen::Computer, false),
            (true, Listen::Phone, true),
        ] {
            let settings = Settings {
                mic,
                listen,
                reconnect,
                ..Settings::default()
            };
            let status = engine.set(settings).unwrap().status;
            assert!(!status.microphone.running && !status.listening.running);
            assert!(status.error.is_some());
            if reconnect {
                assert_eq!(status.state, SessionState::Reconnecting);
                assert!(status.reconnect_allowed);
            }
            let status = engine.stop().unwrap().status;
            assert!(!status.desired.mic && status.desired.listen == Listen::Off);
            assert_eq!(status.state, SessionState::Idle);
        }
        engine.cancel();
        drop(engine);
    }
    #[test]
    fn capture_sources_returns_expected_sources() {
        assert_eq!(
            capture_sources(&Settings {
                listen: Listen::Computer,
                ..Default::default()
            }),
            vec![6, 1]
        );
        assert_eq!(
            capture_sources(&Settings {
                listen: Listen::Computer,
                raw_supported: true,
                ..Default::default()
            }),
            vec![9, 6, 1]
        );
        assert_eq!(
            capture_sources(&Settings {
                listen: Listen::Computer,
                source: 7,
                ..Default::default()
            }),
            vec![7]
        );
    }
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
    #[test]
    fn defaults_are_stopped_raw_and_gains_are_bounded() {
        let s = Settings::default();
        assert!(!s.mic && s.listen == Listen::Off && s.reconnect);
        assert_eq!(sanitize(0.25), 0.25);
        assert_eq!(sanitize(f32::NAN), 0.0);
        assert_eq!(sanitize(1.5), 1.0);
        assert!(
            Settings {
                playback_gain: f32::INFINITY,
                ..s
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn every_recording_mode_has_explicit_capture_policy() {
        for source in [0, 1, 5, 6, 7, 9, 10] {
            for listen in [Listen::Off, Listen::Computer, Listen::Phone] {
                for raw_supported in [false, true] {
                    let settings = Settings {
                        mic: true,
                        source,
                        listen,
                        raw_supported,
                        ..Default::default()
                    };
                    settings.validate().unwrap();
                    let sources = capture_sources(&settings);
                    if source != 0 {
                        assert_eq!(sources, vec![source]);
                    } else {
                        assert_eq!(sources[0], if raw_supported { 9 } else { 6 });
                        assert_eq!(*sources.last().unwrap(), 1);
                    }
                }
            }
        }
    }
}
