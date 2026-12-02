use crate::audio::hold::{Hold, Muting, OutputMute};
use crate::audio::voice::{Level, Worker};
use crate::log::{info, warning};
use crate::media::Media;
use crate::pairing::Hub;
use crate::server::{
    CaptureRoute, Pending, PhonePort, Ports, capture_active, desktop_routes, find_endpoint, hold,
    install_capture, inventory, listed, open_capture, play_phone, remember_label, routes,
};
use litz_core::{
    media::{
        codec::Encoder,
        receiver::{CHUNK, Receiver},
    },
    optional,
    pcm::PcmProducer,
    protocol::{
        Code, Config, DesktopRoutes, Endpoint, FRAME, MAX_DATAGRAM, Message, OutputState, Record,
        Route, Stream, VoiceRuntime, VoiceSettings,
    },
    session::Session,
    transport::{self, Control, MediaSender, Result},
    wake::WakeListener,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::task::{JoinError, JoinHandle};

pub enum Exit {
    Released(u32),
    Unpaired,
}

type Task<T> = JoinHandle<std::result::Result<T, String>>;

struct MicStart {
    request_id: u32,
    config: Config,
    worker: Task<Worker>,
}

enum VoiceChange {
    Preparing {
        request_id: u32,
        settings: VoiceSettings,
        expected: u64,
        task: Task<Option<Worker>>,
    },
    Committing {
        request_id: u32,
        settings: VoiceSettings,
        expected: u64,
        next: Option<Worker>,
        task: Task<()>,
    },
}

enum VoiceStep {
    Prepared(std::result::Result<std::result::Result<Option<Worker>, String>, JoinError>),
    Persisted(std::result::Result<std::result::Result<(), String>, JoinError>),
}

async fn next_step(change: &mut VoiceChange) -> VoiceStep {
    match change {
        VoiceChange::Preparing { task, .. } => VoiceStep::Prepared(task.await),
        VoiceChange::Committing { task, .. } => VoiceStep::Persisted(task.await),
    }
}

type Applied = Option<(CaptureRoute, std::result::Result<(), String>)>;

/// Audio-thread and disk work for routes. The loop polls it like any other
/// branch and reads no further request until it settles, so requests keep
/// their order while audio keeps flowing.
enum RouteWork {
    /// Lists the outputs. `recover` reopens the chosen output if it is listed
    /// again while listening waits for it.
    Inventory {
        request_id: u32,
        recover: bool,
        task: Pending<Vec<Endpoint>>,
    },
    Apply {
        request_id: u32,
        route: Route,
        task: Pending<Applied>,
    },
    /// Opens the chosen output again, for a pending playback start or for
    /// listening that lost it.
    Reopen {
        start: Option<(u32, Config)>,
        task: Pending<Option<CaptureRoute>>,
    },
    /// Saves which output Litz holds muted.
    SaveHeld { task: Pending<()> },
    /// Opens the output stream for a phone audio start.
    PlayPhone {
        request_id: u32,
        config: Config,
        task: Pending<Option<PhonePort>>,
    },
}

enum RouteDone {
    Inventory(Result<Vec<Endpoint>>),
    Apply(Result<Applied>),
    Reopen(Result<Option<CaptureRoute>>),
    Saved(Result<()>),
    Playing(Result<Option<PhonePort>>),
}

async fn route_done(work: &mut RouteWork) -> RouteDone {
    match work {
        RouteWork::Inventory { task, .. } => RouteDone::Inventory(task.await),
        RouteWork::Apply { task, .. } => RouteDone::Apply(task.await),
        RouteWork::Reopen { task, .. } => RouteDone::Reopen(task.await),
        RouteWork::SaveHeld { task } => RouteDone::Saved(task.await),
        RouteWork::PlayPhone { task, .. } => RouteDone::Playing(task.await),
    }
}

enum CaptureChange {
    /// The capture follows another output.
    Moved,
    /// The listened output's mute changed.
    Output,
    /// The audio thread dropped the capture.
    Closed,
}

async fn capture_changed(capture: &mut CaptureRoute) -> CaptureChange {
    let changed = tokio::select! {
        biased;
        moved = capture.resolved.changed() => moved.map(|()| CaptureChange::Moved),
        state = capture.output.changed() => state.map(|()| CaptureChange::Output),
    };
    changed.unwrap_or(CaptureChange::Closed)
}

fn save(settings: crate::settings::Settings) -> Pending<()> {
    Box::pin(async move {
        tokio::task::spawn_blocking(move || {
            crate::settings::save(&settings).map_err(|e| e.to_string())
        })
        .await??;
        Ok(())
    })
}

fn label(route: &Route, endpoints: &[Endpoint]) -> Option<String> {
    route
        .output()
        .and_then(|name| find_endpoint(endpoints, name))
        .map(|endpoint| endpoint.label.clone())
}

/// Workers join their thread on drop; never do that on the runtime.
fn retire(worker: Option<Worker>) {
    if let Some(worker) = worker {
        tokio::task::spawn_blocking(move || drop(worker));
    }
}

struct Streaming<'a> {
    c: &'a quinn::Connection,
    control: &'a mut Control,
    ports: &'a mut Ports,
    hub: &'a Arc<Hub>,
    session: Session,
    voice: Option<Worker>,
    /// The talker's level from the last microphone run, to start the next one.
    voice_level: Option<Level>,
    receiver: Option<Receiver>,
    encoder: Option<Encoder>,
    mic: MicBlock,
    captured: [f32; FRAME * 2],
    captured_frames: usize,
    mic_start: Option<MicStart>,
    voice_change: Option<VoiceChange>,
    route_work: Option<RouteWork>,
    /// The capture failed while listening and is reopened once route work settles.
    lost: bool,
    /// The phone asked to mute the computer while it listens.
    mute_output: bool,
    /// What the audio thread was last told to change on the listened output.
    hold: Option<Hold>,
    /// The computer's media player, while the phone listens to the computer.
    media: Option<Media>,
    phone: Option<PhoneAudio>,
    advertised: DesktopRoutes,
    packet: [u8; MAX_DATAGRAM],
    sender: MediaSender,
    origin: Instant,
}

pub async fn run(
    c: &quinn::Connection,
    control: &mut Control,
    ports: &mut Ports,
    hub: &Arc<Hub>,
) -> Result<Exit> {
    let advertised = desktop_routes(ports).await;
    let mut stream = Streaming::new(c, control, ports, hub, advertised);
    let result = stream.serve().await;
    stream.release_output().await;
    stream.stop_phone().await;
    stream.ports.reset.store(true, Ordering::Release);
    let next = match stream.voice_change.take() {
        Some(VoiceChange::Committing { next, .. }) => next,
        _ => None,
    };
    let workers = [stream.voice.take(), next];
    tokio::task::spawn_blocking(move || drop(workers)).await?;
    result
}

impl<'a> Streaming<'a> {
    fn new(
        c: &'a quinn::Connection,
        control: &'a mut Control,
        ports: &'a mut Ports,
        hub: &'a Arc<Hub>,
        advertised: DesktopRoutes,
    ) -> Box<Self> {
        Box::new(Self {
            c,
            session: Session::new(ports.revision),
            control,
            ports,
            hub,
            voice: None,
            voice_level: None,
            receiver: None,
            encoder: None,
            mic: MicBlock::default(),
            captured: [0.0; FRAME * 2],
            captured_frames: 0,
            mic_start: None,
            voice_change: None,
            route_work: None,
            lost: false,
            mute_output: false,
            hold: None,
            media: None,
            phone: None,
            advertised,
            packet: [0; MAX_DATAGRAM],
            sender: MediaSender::default(),
            origin: Instant::now(),
        })
    }

    async fn serve(&mut self) -> Result<Exit> {
        let wake = WakeListener::try_new(self.ports.wake.clone())?;
        self.ports.reset.store(true, Ordering::Release);
        while self.ports.demand.pop().is_ok() {}
        self.drain_capture();
        loop {
            tokio::select! {
                biased;
                prepared = optional(self.mic_start.as_mut().map(|start| &mut start.worker)) => {
                    self.mic_ready(prepared).await?;
                }
                changed = async { self.ports.outputs.changed().await },
                    if self.route_work.is_none() => {
                    changed.map_err(|_| "audio loop closed")?;
                    self.list_outputs(0, true);
                }
                step = optional(self.voice_change.as_mut().map(next_step)) => {
                    self.voice_step(step).await?;
                }
                done = optional(self.route_work.as_mut().map(route_done)) => {
                    self.route_finished(done).await?;
                    self.recover_capture();
                }
                changed = optional(self.ports.capture.as_mut().map(capture_changed)),
                    if self.route_work.is_none() => match changed {
                        CaptureChange::Moved => self.list_outputs(0, false),
                        CaptureChange::Output => self.output_changed(),
                        CaptureChange::Closed => self.lose_capture(),
                    },
                request = self.control.read(), if self.route_work.is_none() => {
                    if let Some(exit) = self.request(request?).await? {
                        return Ok(exit);
                    }
                }
                () = optional(self.media.as_mut().map(Media::changed)) => {
                    let media = self.media.as_ref().and_then(Media::current);
                    self.reply(0, Message::Media { media }).await?;
                }
                datagram = self.c.read_datagram() => self.datagram(&datagram?)?,
                ready = wake.wait() => {
                    ready?;
                    self.audio_ready().await?;
                }
            }
            self.update_hold().await;
            self.save_held_output();
            self.publish_runtime().await?;
        }
    }

    /// The listened output's mute, while listening.
    fn output_mute(&self) -> Option<OutputMute> {
        self.encoder.as_ref()?;
        *self.ports.capture.as_ref()?.output.borrow()
    }

    fn output_state(&self) -> Option<OutputState> {
        self.output_mute().map(OutputMute::state)
    }

    fn wanted_hold(&self) -> Option<Hold> {
        self.encoder.as_ref()?;
        if !self.mute_output {
            return None;
        }
        Some(Hold {
            output: self.ports.output()?,
        })
    }

    /// Once the person unmutes the computer themselves, the phone's request
    /// to mute it no longer stands.
    fn output_changed(&mut self) {
        if self.mute_output
            && self
                .output_mute()
                .is_some_and(|mute| mute.muting == Muting::Overridden)
        {
            info!("the computer was unmuted on the computer");
            self.mute_output = false;
        }
    }

    /// Tells the audio thread what listening wants of its output. A failure
    /// is not retried: the next change of what listening wants sends it again.
    async fn update_hold(&mut self) {
        let wanted = self.wanted_hold();
        if self.route_work.is_some() || wanted == self.hold {
            return;
        }
        if let Err(error) = hold(self.ports, wanted.clone()).await {
            warning!("could not change the listened output: {error}");
        }
        self.hold = wanted;
    }

    /// Undoes the hold when the session ends. A save still running would
    /// otherwise land after the one that forgets the held output.
    async fn release_output(&mut self) {
        match self.route_work.take() {
            Some(RouteWork::PlayPhone { task, .. }) => {
                if let Ok(Some(_)) = task.await
                    && let Err(error) = play_phone(self.ports, None).await
                {
                    warning!("could not stop playing the phone: {error}");
                }
            }
            Some(RouteWork::SaveHeld { task }) => {
                if let Err(error) = task.await {
                    warning!("could not save the muted output: {error}");
                }
            }
            _ => (),
        }
        if self.hold.take().is_some()
            && let Err(error) = hold(self.ports, None).await
        {
            warning!("could not restore the listened output: {error}");
        }
        if self.ports.held_output.take().is_some()
            && let Err(error) = save(self.ports.settings()).await
        {
            warning!("could not save settings: {error}");
        }
    }

    /// Saves which output Litz holds muted, so a later litzd unmutes it.
    fn save_held_output(&mut self) {
        let held = self
            .output_mute()
            .filter(|mute| mute.muting == Muting::Held)
            .and_then(|_| self.ports.output());
        let saving_voice = matches!(self.voice_change, Some(VoiceChange::Committing { .. }));
        if self.route_work.is_some() || saving_voice || held == self.ports.held_output {
            return;
        }
        self.ports.held_output = held;
        self.route_work = Some(RouteWork::SaveHeld {
            task: save(self.ports.settings()),
        });
    }

    fn status(&self) -> Message {
        Message::Status {
            revision: self.session.revision,
            running: self.session.running,
        }
    }

    fn voice_runtime(&self) -> Option<VoiceRuntime> {
        self.receiver.as_ref()?;
        self.voice.as_ref().map(Worker::runtime)
    }

    fn capabilities(&self) -> Message {
        Message::Capabilities {
            desktop: Some(self.advertised.clone()),
        }
    }

    async fn reply(&mut self, request_id: u32, message: Message) -> Result<()> {
        self.control.write(&Record::new(request_id, message)).await
    }

    async fn error(&mut self, request_id: u32, code: Code) -> Result<()> {
        self.reply(request_id, Message::Error { code }).await
    }

    fn drain_capture(&mut self) {
        if let Some(capture) = &mut self.ports.capture {
            while capture.samples.pop().is_ok() {}
        }
    }

    async fn mic_ready(
        &mut self,
        prepared: std::result::Result<std::result::Result<Worker, String>, JoinError>,
    ) -> Result<()> {
        let MicStart {
            request_id, config, ..
        } = self.mic_start.take().ok_or("missing microphone start")?;
        let next = match prepared.map_err(|e| e.to_string()).and_then(|r| r) {
            Ok(worker) => worker,
            Err(error) => {
                warning!("microphone voice preparation failed: {error}");
                return self.error(request_id, Code::Invalid).await;
            }
        };
        retire(self.voice.replace(next));
        self.receiver = Some(Receiver::try_new(config)?);
        self.mic.clear();
        self.ports.reset.store(true, Ordering::Release);
        self.session.start(config).map_err(|_| "start")?;
        info!("microphone on");
        self.reply(request_id, self.status()).await
    }

    /// Only this loop changes the worker and listening, so checking after
    /// each event reports every change as it happens.
    async fn publish_runtime(&mut self) -> Result<()> {
        let state = self.voice_runtime();
        let output = self.output_state();
        if self.advertised.voice_runtime == state && self.advertised.output == output {
            return Ok(());
        }
        self.advertised.voice_runtime = state;
        self.advertised.output = output;
        self.advertised.voice = self.ports.voice;
        self.advertised.revision = self.ports.revision;
        self.advertised.effective = Some(self.ports.route.clone());
        self.advertised.resolved = self.ports.output();
        self.reply(0, self.capabilities()).await
    }

    async fn voice_step(&mut self, step: VoiceStep) -> Result<()> {
        match (self.voice_change.take(), step) {
            (
                Some(VoiceChange::Preparing {
                    request_id,
                    settings,
                    expected,
                    ..
                }),
                VoiceStep::Prepared(prepared),
            ) => {
                let prepared = prepared.map_err(|e| e.to_string()).and_then(|r| r);
                self.voice_prepared(request_id, settings, expected, prepared)
                    .await
            }
            (
                Some(VoiceChange::Committing {
                    request_id,
                    settings,
                    expected,
                    next,
                    ..
                }),
                VoiceStep::Persisted(persisted),
            ) => {
                if self.session.revision != expected {
                    retire(next);
                    return self.error(request_id, Code::RevisionConflict).await;
                }
                if !matches!(persisted, Ok(Ok(()))) {
                    retire(next);
                    return self.error(request_id, Code::Invalid).await;
                }
                self.voice_committed(request_id, settings, next).await
            }
            _ => Err("voice change out of order".into()),
        }
    }

    async fn voice_prepared(
        &mut self,
        request_id: u32,
        settings: VoiceSettings,
        expected: u64,
        prepared: std::result::Result<Option<Worker>, String>,
    ) -> Result<()> {
        let routing = matches!(self.route_work, Some(RouteWork::Apply { .. }));
        let next = match prepared {
            Ok(next) if self.session.revision == expected && !routing => next,
            Ok(next) => {
                retire(next);
                return self.error(request_id, Code::RevisionConflict).await;
            }
            Err(_) => return self.error(request_id, Code::Invalid).await,
        };
        let saved = crate::settings::Settings {
            revision: self.next_revision()?,
            voice: settings,
            ..self.ports.settings()
        };
        let task = tokio::task::spawn_blocking(move || {
            crate::settings::save(&saved).map_err(|e| e.to_string())
        });
        self.voice_change = Some(VoiceChange::Committing {
            request_id,
            settings,
            expected,
            next,
            task,
        });
        Ok(())
    }

    async fn voice_committed(
        &mut self,
        request_id: u32,
        settings: VoiceSettings,
        next: Option<Worker>,
    ) -> Result<()> {
        if let Some(mut next) = next {
            if let Some(old) = &self.voice {
                next.transition_from(old);
            }
            retire(self.voice.replace(next));
        } else if let Some(current) = &mut self.voice {
            current.configure(settings);
        }
        // Keep the pending PCM tail: dropping it splices the waveform.
        let revision = self.next_revision()?;
        self.ports.voice = settings;
        self.ports.revision = revision;
        self.session.revision = revision;
        self.reply(request_id, self.status()).await
    }

    fn next_revision(&self) -> Result<u64> {
        Ok(self
            .ports
            .revision
            .checked_add(1)
            .ok_or("settings revision exhausted")?)
    }

    fn list_outputs(&mut self, request_id: u32, recover: bool) {
        self.route_work = Some(RouteWork::Inventory {
            request_id,
            recover,
            task: inventory(self.ports),
        });
    }

    fn listed_again(&self, endpoints: &[Endpoint]) -> bool {
        self.encoder.is_some()
            && self.ports.capture.is_none()
            && self
                .ports
                .route
                .output()
                .is_none_or(|name| find_endpoint(endpoints, name).is_some())
    }

    async fn route_finished(&mut self, done: RouteDone) -> Result<()> {
        match (self.route_work.take(), done) {
            (
                Some(RouteWork::Inventory {
                    request_id,
                    recover,
                    ..
                }),
                RouteDone::Inventory(endpoints),
            ) => {
                let back = recover && endpoints.as_ref().is_ok_and(|e| self.listed_again(e));
                let last = std::mem::take(&mut self.advertised.endpoints);
                let endpoints = listed(endpoints, last);
                remember_label(self.ports, &endpoints);
                self.advertised = routes(self.ports, endpoints);
                self.advertised.voice_runtime = self.voice_runtime();
                self.advertised.output = self.output_state();
                self.reply(request_id, self.capabilities()).await?;
                if back {
                    self.reopen(None);
                }
                Ok(())
            }
            (
                Some(RouteWork::Apply {
                    request_id, route, ..
                }),
                RouteDone::Apply(applied),
            ) => {
                let Some((next, persisted)) = applied? else {
                    return self.error(request_id, Code::RouteConflict).await;
                };
                if let Err(error) = persisted {
                    warning!("route applied but settings persistence failed: {error}");
                }
                self.ports.label = label(&route, &self.advertised.endpoints);
                self.install(route, next);
                info!("output set to {}", self.describe());
                self.ports.revision = self.next_revision()?;
                self.session.revision = self.ports.revision;
                self.sender = MediaSender::default();
                self.reply(request_id, self.status()).await
            }
            (Some(RouteWork::Reopen { start, .. }), RouteDone::Reopen(reopened)) => {
                self.capture_reopened(start.is_none(), reopened).await;
                if let Some((request_id, config)) = start {
                    let reply = self.start_playback(config).await?;
                    self.reply(request_id, reply).await?;
                }
                self.list_outputs(0, false);
                Ok(())
            }
            (Some(RouteWork::SaveHeld { .. }), RouteDone::Saved(saved)) => {
                if let Err(error) = saved {
                    warning!("could not save the muted output: {error}");
                }
                Ok(())
            }
            (
                Some(RouteWork::PlayPhone {
                    request_id, config, ..
                }),
                RouteDone::Playing(opened),
            ) => {
                let Some(port) = opened? else {
                    warning!("cannot play the phone on {}", self.describe());
                    return self.error(request_id, Code::RouteConflict).await;
                };
                self.phone = Some(PhoneAudio::new(Receiver::try_new(config)?, port));
                self.session.start(config).map_err(|_| "start")?;
                info!("playing the phone on {}", self.describe());
                self.reply(request_id, self.status()).await
            }
            _ => Err("route work out of order".into()),
        }
    }

    fn reopen(&mut self, start: Option<(u32, Config)>) {
        self.route_work = Some(RouteWork::Reopen {
            start,
            task: open_capture(self.ports, self.ports.route.clone()),
        });
    }

    fn install(&mut self, route: Route, next: CaptureRoute) {
        install_capture(self.ports, route, next);
        self.lost = false;
        self.captured_frames = 0;
    }

    /// While listening, a reopened capture starts at once; one that will not
    /// start is as good as gone.
    async fn capture_reopened(&mut self, listening: bool, reopened: Result<Option<CaptureRoute>>) {
        match reopened {
            Ok(Some(next)) => {
                self.install(self.ports.route.clone(), next);
                if !listening {
                    return;
                }
                if capture_active(self.ports, true).await.is_ok() {
                    info!("capturing {} again", self.describe());
                } else {
                    self.drop_capture();
                }
            }
            Ok(None) => self.drop_capture(),
            Err(error) => {
                warning!("capture route unavailable: {error}");
                self.drop_capture();
            }
        }
    }

    async fn request(&mut self, request: Record) -> Result<Option<Exit>> {
        let id = request.request_id;
        let message = match request.message {
            Message::Unpair {} => {
                let cert = transport::peer_certificate(self.c)?;
                self.hub.forget(&cert).await?;
                return Ok(Some(Exit::Unpaired));
            }
            Message::Release {} => return Ok(Some(Exit::Released(id))),
            Message::GetOwnership {} => self.hub.status(self.c),
            Message::GetState {} => self.status(),
            Message::Capabilities { .. } => {
                self.list_outputs(id, false);
                return Ok(None);
            }
            Message::Start(config) => match self.start(id, config).await? {
                Some(message) => message,
                None => return Ok(None),
            },
            Message::Stop { stream } => self.stop(stream).await?,
            Message::ApplyVoice {
                expected_revision,
                voice,
            } => match self.apply_voice(id, expected_revision, voice) {
                Some(message) => message,
                None => return Ok(None),
            },
            Message::ApplySettings {
                expected_revision,
                route,
            } => match self.apply_settings(id, expected_revision, route)? {
                Some(message) => message,
                None => return Ok(None),
            },
            Message::MuteOutput { muted } => self.mute_output(muted),
            Message::MediaControl { action } => match &self.media {
                Some(media) if media.control(action).await => self.status(),
                Some(_) => Message::Error {
                    code: Code::Invalid,
                },
                None => Message::Error {
                    code: Code::RouteConflict,
                },
            },
            _ => Message::Error {
                code: Code::Unsupported,
            },
        };
        self.reply(id, message).await?;
        Ok(None)
    }

    /// Returns `None` when the reply is sent later, after the voice worker is ready.
    async fn start(&mut self, request_id: u32, config: Config) -> Result<Option<Message>> {
        let error = |code| Ok(Some(Message::Error { code }));
        if config.stream == Stream::Mic && self.mic_start.is_some() {
            return error(Code::Busy);
        }
        if let Err(code) = self.session.validate_start(config) {
            return error(code);
        }
        if config.stream == Stream::Phone {
            if let Some(phone) = &mut self.phone {
                phone.receiver = Receiver::try_new(config)?;
                self.session.start(config).map_err(|_| "start")?;
                return Ok(Some(self.status()));
            }
            self.route_work = Some(RouteWork::PlayPhone {
                request_id,
                config,
                task: play_phone(self.ports, Some(self.ports.route.clone())),
            });
            return Ok(None);
        }
        if config.stream == Stream::Mic {
            if !self.ports.mic_available.load(Ordering::Acquire) {
                return error(Code::RouteConflict);
            }
            let mut settings = self.ports.voice;
            if !crate::server::available_suppression().contains(&settings.suppression) {
                warning!("saved noise suppression is not installed; starting without it");
                settings.suppression = litz_core::protocol::Suppression::None;
            }
            let level = self.voice_level;
            self.mic_start = Some(MicStart {
                request_id,
                config,
                worker: tokio::task::spawn_blocking(move || {
                    Worker::warm(settings, std::collections::VecDeque::new(), level)
                }),
            });
            return Ok(None);
        }
        let encoder = Encoder::try_new(config)?;
        if self
            .ports
            .capture
            .as_ref()
            .is_none_or(|capture| capture.fault.load(Ordering::Acquire))
            || !self.activate_capture().await
        {
            self.reopen(Some((request_id, config)));
            return Ok(None);
        }
        self.begin_playback(config, encoder).map(Some)
    }

    /// The chosen output as the person knows it, for the log.
    fn describe(&self) -> String {
        let listed = |name: &str| {
            find_endpoint(&self.advertised.endpoints, name).map(|endpoint| endpoint.label.clone())
        };
        match &self.ports.route {
            Route::Mirror { name: Some(name) } => listed(name)
                .or_else(|| self.ports.label.clone())
                .unwrap_or_else(|| name.clone()),
            Route::Mirror { name: None } => match self.ports.output() {
                Some(output) => {
                    format!("the default output ({})", listed(&output).unwrap_or(output))
                }
                None => "the default output".into(),
            },
        }
    }

    async fn activate_capture(&mut self) -> bool {
        self.drain_capture();
        if let Some(capture) = &self.ports.capture {
            capture.fault.store(false, Ordering::Release);
        }
        capture_active(self.ports, true).await.is_ok()
    }

    /// Listening to an output that is gone starts silent and waits for it.
    async fn start_playback(&mut self, config: Config) -> Result<Message> {
        let encoder = Encoder::try_new(config)?;
        if self.ports.capture.is_some() && !self.activate_capture().await {
            return Ok(Message::Error {
                code: Code::RouteConflict,
            });
        }
        self.begin_playback(config, encoder)
    }

    fn begin_playback(&mut self, config: Config, encoder: Encoder) -> Result<Message> {
        self.encoder = Some(encoder);
        self.captured_frames = 0;
        self.session.start(config).map_err(|_| "start")?;
        if self.ports.media_controls {
            self.media = Some(Media::start());
        }
        let output = self.describe();
        if self.ports.capture.is_some() {
            info!("listening to {output}");
        } else {
            warning!("listening to {output}, which is not connected; waiting for it");
        }
        Ok(self.status())
    }

    fn drop_capture(&mut self) {
        self.ports.capture = None;
        self.captured_frames = 0;
    }

    async fn stop(&mut self, stream: Stream) -> Result<Message> {
        if stream == Stream::Mic && self.mic_start.is_some() {
            return Ok(Message::Error { code: Code::Busy });
        }
        if self.session.running[stream.index()].is_some_and(|running| running.stream == stream) {
            match stream {
                Stream::Mic => info!("microphone off"),
                Stream::Playback | Stream::Phone => info!("listening stopped"),
            }
        }
        self.session.stop(stream);
        match stream {
            Stream::Mic => {
                if let Some(level) = self.voice.as_ref().and_then(Worker::level) {
                    self.voice_level = Some(level);
                }
                retire(self.voice.take());
                self.receiver = None;
                self.mic.clear();
                self.ports.reset.store(true, Ordering::Release);
            }
            Stream::Playback => {
                if self.ports.capture.is_some()
                    && let Err(error) = capture_active(self.ports, false).await
                {
                    warning!("capture deactivation failed: {error}");
                }
                self.encoder = None;
                self.mute_output = false;
                self.media = None;
                self.captured_frames = 0;
                self.drain_capture();
            }
            Stream::Phone => self.stop_phone().await,
        }
        Ok(self.status())
    }

    /// Returns `None` when the reply is sent later, after the change commits.
    fn apply_voice(
        &mut self,
        request_id: u32,
        expected: u64,
        settings: VoiceSettings,
    ) -> Option<Message> {
        let error = |code| Some(Message::Error { code });
        if expected != self.session.revision {
            return error(Code::RevisionConflict);
        }
        if self.voice_change.is_some() {
            return error(Code::Busy);
        }
        if !crate::server::available_suppression().contains(&settings.suppression) {
            return error(Code::Unsupported);
        }
        let current = self.voice.as_ref();
        let reuse = current.is_some_and(|voice| voice.can_configure(settings));
        let history = current.map(Worker::history).unwrap_or_default();
        let level = current.and_then(Worker::level);
        let task = tokio::task::spawn_blocking(move || {
            if reuse {
                Ok(None)
            } else {
                Worker::warm(settings, history, level).map(Some)
            }
        });
        self.voice_change = Some(VoiceChange::Preparing {
            request_id,
            settings,
            expected,
            task,
        });
        None
    }

    /// Accepted as soon as listening starts, before the output's mute is
    /// known: the hold applies once it is. Unmuting undoes only Litz's mute.
    fn mute_output(&mut self, muted: bool) -> Message {
        if self.encoder.is_none() {
            return Message::Error {
                code: Code::RouteConflict,
            };
        }
        self.mute_output = muted;
        self.status()
    }

    /// Returns `None` when the reply is sent later, after the route is open and saved.
    fn apply_settings(
        &mut self,
        request_id: u32,
        expected: u64,
        route: Route,
    ) -> Result<Option<Message>> {
        let error = |code| Ok(Some(Message::Error { code }));
        if expected != self.session.revision {
            return error(Code::RevisionConflict);
        }
        if matches!(self.voice_change, Some(VoiceChange::Committing { .. })) {
            return error(Code::Busy);
        }
        if self.session.running[1].is_some() {
            return error(Code::RouteConflict);
        }
        let saved = crate::settings::Settings {
            revision: self.next_revision()?,
            label: label(&route, &self.advertised.endpoints),
            route: Some(route.clone()),
            ..self.ports.settings()
        };
        let open = open_capture(self.ports, route.clone());
        self.route_work = Some(RouteWork::Apply {
            request_id,
            route,
            task: Box::pin(async move {
                let Some(next) = open.await? else {
                    return Ok(None);
                };
                let persisted = tokio::task::spawn_blocking(move || {
                    crate::settings::save(&saved).map_err(|e| e.to_string())
                })
                .await?;
                Ok(Some((next, persisted)))
            }),
        });
        Ok(None)
    }

    fn datagram(&mut self, datagram: &[u8]) -> Result<()> {
        let arrival = self.origin.elapsed().as_secs_f64();
        if let Some(phone) = &mut self.phone
            && phone.receiver.push(datagram, arrival).is_ok()
        {
            return Ok(());
        }
        let Some(receiver) = &mut self.receiver else {
            return Ok(());
        };
        let generation = receiver.generation();
        let _ = receiver.push(datagram, arrival);
        if receiver.generation() != generation {
            self.mic.clear();
            self.ports.reset.store(true, Ordering::Release);
            if let Some(voice) = &mut self.voice {
                voice.reset()?;
            }
        }
        Ok(())
    }

    async fn audio_ready(&mut self) -> Result<()> {
        if self.receiver.is_some() && !self.ports.mic_available.load(Ordering::Acquire) {
            return Err("Virtual microphone endpoint disconnected".into());
        }
        self.fill_demand().await?;
        self.play_phone().await?;
        self.send_capture().await
    }

    async fn play_phone(&mut self) -> Result<()> {
        let Some(phone) = &mut self.phone else {
            return Ok(());
        };
        if !phone.port.fault.load(Ordering::Acquire) {
            return phone.fill(self.origin);
        }
        warning!("the phone's audio could not play on {}", self.describe());
        self.stop_phone().await;
        self.session.stop(Stream::Phone);
        self.error(0, Code::RouteConflict).await
    }

    async fn stop_phone(&mut self) {
        if self.phone.take().is_some()
            && let Err(error) = play_phone(self.ports, None).await
        {
            warning!("could not stop playing the phone: {error}");
        }
    }

    async fn fill_demand(&mut self) -> Result<()> {
        while let Ok(demand) = self.ports.demand.pop() {
            let Some(receiver) = &mut self.receiver else {
                continue;
            };
            let stale = demand.at.elapsed() > Duration::from_millis(40);
            if stale || demand.reset {
                receiver.clear();
                self.mic.clear();
                if let Some(voice) = &mut self.voice {
                    voice.reset()?;
                }
            }
            if stale {
                self.ports.reset.store(true, Ordering::Release);
                continue;
            }
            let now = demand.at.saturating_duration_since(self.origin);
            tokio::time::timeout(
                Duration::from_millis(40),
                fill_mic(
                    &mut self.ports.mic,
                    receiver,
                    demand.frames,
                    now.as_secs_f64(),
                    &mut self.mic,
                    self.voice.as_mut(),
                ),
            )
            .await??;
        }
        Ok(())
    }

    async fn send_capture(&mut self) -> Result<()> {
        let Some(capture) = &mut self.ports.capture else {
            return Ok(());
        };
        if capture.fault.swap(false, Ordering::AcqRel) {
            self.lose_capture();
            return Ok(());
        }
        for popped in 0..crate::audio::CAPACITY {
            let Ok(frame) = capture.samples.pop() else {
                break;
            };
            if popped == 0 && frame.at.elapsed() > Duration::from_millis(40) {
                while capture.samples.pop().is_ok() {}
                self.captured_frames = 0;
                break;
            }
            let Some(encoder) = &mut self.encoder else {
                continue;
            };
            let at = self.captured_frames * 2;
            self.captured[at..at + 2].copy_from_slice(&frame.samples);
            self.captured_frames += 1;
            if self.captured_frames < FRAME {
                continue;
            }
            self.captured_frames = 0;
            let limit = self.c.max_datagram_size().unwrap_or(0);
            let size = encoder.encode(&self.captured, &mut self.packet, limit)?;
            let sent = self.sender.send(self.c, &self.packet[..size]).await?;
            encoder.adapt(sent)?;
        }
        Ok(())
    }

    fn lose_capture(&mut self) {
        if self.encoder.is_some() {
            warning!("lost {}; listening waits for it", self.describe());
        }
        self.drop_capture();
        self.lost = true;
        self.recover_capture();
    }

    /// A capture that failed while listening is tried once more after other
    /// route work settles; if its output is gone, a later output change
    /// brings it back.
    fn recover_capture(&mut self) {
        if self.lost && self.route_work.is_none() {
            self.lost = false;
            if self.encoder.is_some() && self.ports.capture.is_none() {
                self.reopen(None);
            }
        }
    }
}

/// Decoded microphone audio not yet written to the virtual microphone:
/// `samples[offset..len]`.
/// The phone's own audio on its way to the computer's output: decoded as
/// the output's callback asks for it, so the receiver follows its clock.
struct PhoneAudio {
    receiver: Receiver,
    port: PhonePort,
    /// Decoded samples not yet queued: `block[offset..len]`.
    block: [f32; CHUNK * 2],
    offset: usize,
    len: usize,
}

impl PhoneAudio {
    fn new(receiver: Receiver, port: PhonePort) -> Self {
        Self {
            receiver,
            port,
            block: [0.0; CHUNK * 2],
            offset: 0,
            len: 0,
        }
    }

    fn fill(&mut self, origin: Instant) -> Result<()> {
        while let Ok(demand) = self.port.demand.pop() {
            let stale = demand.at.elapsed() > Duration::from_millis(40);
            if stale || demand.reset {
                self.receiver.clear();
                self.offset = 0;
                self.len = 0;
            }
            if stale {
                self.port.reset.store(true, Ordering::Release);
                continue;
            }
            self.receiver.set_render_quantum(demand.frames);
            let now = demand.at.saturating_duration_since(origin).as_secs_f64();
            let mut remaining = demand.frames * 2;
            while remaining > 0 {
                if self.offset == self.len {
                    self.receiver.render(now, &mut self.block)?;
                    self.offset = 0;
                    self.len = self.block.len();
                }
                // Whole frames only, so the channels never swap.
                let take = remaining
                    .min(self.len - self.offset)
                    .min(self.port.pcm.free_samples())
                    / 2
                    * 2;
                if take == 0 {
                    break;
                }
                self.port
                    .pcm
                    .push(&self.block[self.offset..self.offset + take]);
                self.offset += take;
                remaining -= take;
            }
        }
        Ok(())
    }
}

struct MicBlock {
    samples: [f32; FRAME],
    offset: usize,
    len: usize,
}

impl Default for MicBlock {
    fn default() -> Self {
        Self {
            samples: [0.0; FRAME],
            offset: 0,
            len: 0,
        }
    }
}

impl MicBlock {
    fn clear(&mut self) {
        self.offset = 0;
        self.len = 0;
    }
}

async fn fill_mic(
    producer: &mut PcmProducer,
    receiver: &mut Receiver,
    frames: usize,
    now: f64,
    mic: &mut MicBlock,
    mut voice: Option<&mut Worker>,
) -> Result<()> {
    // Voice processing works on whole codec frames, so it decodes a frame ahead.
    let block = if voice.is_some() { FRAME } else { CHUNK };
    receiver.set_render_quantum(frames.max(block));
    let mut remaining = frames.min(litz_core::pcm::CAPACITY);
    while remaining > 0 {
        if mic.offset == mic.len {
            let generation = receiver.generation();
            for chunk in mic.samples[..block].as_chunks_mut::<CHUNK>().0 {
                receiver.render(now, chunk)?;
            }
            if let Some(voice) = &mut voice {
                if receiver.generation() != generation {
                    voice.reset()?;
                }
                voice.process(&mut mic.samples).await?;
            }
            mic.offset = 0;
            mic.len = block;
        }
        let take = remaining
            .min(mic.len - mic.offset)
            .min(producer.free_samples());
        if take == 0 {
            break;
        }
        producer.push(&mic.samples[mic.offset..mic.offset + take]);
        mic.offset += take;
        remaining -= take;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{CaptureOperation, Demand};
    use litz_core::session::Trust;
    use std::num::NonZeroU32;
    use std::sync::atomic::AtomicBool;

    fn id() -> (Vec<u8>, Vec<u8>) {
        let identity = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
        (
            identity.cert.der().to_vec(),
            identity.signing_key.serialize_der(),
        )
    }

    #[cfg(target_os = "linux")]
    fn audio_thread(
        answer: impl Fn(CaptureOperation) + Send + 'static,
    ) -> crate::audio::CommandSender {
        let (commands, operations) = pipewire::channel::channel::<crate::server::CaptureCommand>();
        std::thread::spawn(move || {
            pipewire::init();
            let mainloop = pipewire::main_loop::MainLoopRc::new(None).unwrap();
            let _operations = operations.attach(mainloop.loop_(), move |(operation, _permit)| {
                answer(operation)
            });
            mainloop.run();
        });
        crate::audio::CommandSender::PipeWire(commands)
    }

    #[cfg(windows)]
    fn audio_thread(
        answer: impl Fn(CaptureOperation) + Send + 'static,
    ) -> crate::audio::CommandSender {
        let (commands, work) = crate::audio::CommandSender::channel();
        std::thread::spawn(move || {
            while let Ok(crate::audio::wasapi::DeviceWork::Command((operation, _permit))) =
                work.recv()
            {
                answer(operation);
            }
        });
        commands
    }

    fn ports(commands: crate::audio::CommandSender) -> Result<Ports> {
        Ok(Ports {
            mic: litz_core::pcm::channel().0,
            mic_available: Arc::new(AtomicBool::new(true)),
            capture: None,
            demand: rtrb::RingBuffer::new(8).1,
            wake: litz_core::wake::Wake::try_new()?,
            reset: Arc::default(),
            route: Route::Mirror { name: None },
            label: None,
            outputs: Box::leak(Box::new(tokio::sync::watch::channel(()).0)).subscribe(),
            revision: 0,
            voice: VoiceSettings::default(),
            held_output: None,
            media_controls: false,
            commands,
            command_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    /// A capture of `output` whose audio thread never goes away.
    fn capture(output: Option<&str>) -> CaptureRoute {
        let (sender, resolved) = tokio::sync::watch::channel(output.map(str::to_owned));
        Box::leak(Box::new(sender));
        let (state, output) = tokio::sync::watch::channel(None);
        Box::leak(Box::new(state));
        CaptureRoute {
            samples: rtrb::RingBuffer::new(1).1,
            fault: Arc::default(),
            resolved,
            output,
        }
    }

    async fn phone(mut ports: Ports) -> Result<(quinn::Endpoint, Control)> {
        let (cert, key) = id();
        let (phone, phone_key) = id();
        let hub = Hub::new(
            Arc::new(std::sync::Mutex::new(crate::identity::Identity {
                registry_version: 1,
                certificate: cert.clone(),
                private_key: key.clone(),
                trust: Trust::default(),
                bind: "127.0.0.1:0".parse()?,
            })),
            "never-written".into(),
        );
        let server = transport::server_endpoint(
            transport::server(cert.clone(), key)?,
            "127.0.0.1:0".parse()?,
        )?;
        let address = server.local_addr()?;
        tokio::spawn(async move {
            let c = server.accept().await.ok_or("no phone")?.await?;
            let mut control = Control::new(c.accept_bi().await?);
            let advertised = routes(&ports, Vec::new());
            let mut stream = Streaming::new(&c, &mut control, &mut ports, &hub, advertised);
            stream.serve().await.map(|_| ())
        });
        let mut client = transport::client_endpoint("127.0.0.1:0".parse()?)?;
        client.set_default_client_config(transport::client(cert, phone, phone_key)?);
        let connection = client.connect(address, "litz.local")?.await?;
        let control = Control::new(connection.open_bi().await?);
        Ok((client, control))
    }

    #[tokio::test]
    async fn every_voice_state_change_reaches_the_phone_as_it_happens() -> Result<()> {
        let (_client, mut control) = phone(ports(answering_audio_thread())?).await?;
        let runtime = async |control: &mut Control| -> Result<Option<VoiceRuntime>> {
            let Message::Capabilities {
                desktop: Some(desktop),
            } = pushed(control).await?
            else {
                return Err("expected the voice state".into());
            };
            Ok(desktop.voice_runtime)
        };
        let mic = Config {
            stream: Stream::Mic,
            epoch: NonZeroU32::MIN,
        };
        control.write(&Record::new(1, Message::Start(mic))).await?;
        reply(&mut control, 1).await?;
        assert_eq!(runtime(&mut control).await?, Some(VoiceRuntime::Off));
        control
            .write(&Record::new(
                2,
                Message::Stop {
                    stream: Stream::Mic,
                },
            ))
            .await?;
        reply(&mut control, 2).await?;
        assert_eq!(runtime(&mut control).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn microphone_keeps_flowing_while_the_audio_thread_lists_outputs() -> Result<()> {
        // Nothing answers audio-thread commands, like an audio loop that is busy.
        #[cfg(target_os = "linux")]
        let (commands, _audio_thread) = pipewire::channel::channel();
        #[cfg(target_os = "linux")]
        let commands = crate::audio::CommandSender::PipeWire(commands);
        #[cfg(windows)]
        let (commands, _audio_thread) = crate::audio::CommandSender::channel();
        let (mic, mut heard) = litz_core::pcm::channel();
        let (mut demands, demand) = rtrb::RingBuffer::new(8);
        let mut ports = ports(commands)?;
        let wake = ports.wake.clone();
        ports.mic = mic;
        ports.demand = demand;
        let (_client, mut control) = phone(ports).await?;
        let start = Message::Start(Config {
            stream: Stream::Mic,
            epoch: NonZeroU32::MIN,
        });
        control.write(&Record::new(1, start)).await?;
        let started = tokio::time::timeout(Duration::from_secs(5), control.read()).await??;
        assert!(matches!(started.message, Message::Status { .. }));
        control
            .write(&Record::new(2, Message::Capabilities { desktop: None }))
            .await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut bytes = [0; 480 * 4];
        heard.render(&mut bytes);
        let mut served = 0;
        for _ in 0..50 {
            let _ = demands.push(Demand {
                frames: 480,
                at: Instant::now(),
                reset: false,
            });
            wake.signal();
            tokio::time::sleep(Duration::from_millis(10)).await;
            served += heard.render(&mut bytes);
        }
        assert!(served > 0, "the listing stalled the microphone");
        Ok(())
    }

    fn answering_audio_thread() -> crate::audio::CommandSender {
        audio_thread(|operation| match operation {
            CaptureOperation::Active(_, reply) => drop(reply.send(true)),
            CaptureOperation::Inventory(reply) => drop(reply.send(Ok(Vec::new()))),
            CaptureOperation::Route(_, reply) => drop(reply.send(None)),
            CaptureOperation::Hold(_, reply) => drop(reply.send(())),
            CaptureOperation::Phone(_, reply) => drop(reply.send(None)),
        })
    }

    #[tokio::test]
    async fn a_failed_output_listing_still_answers_the_phone() -> Result<()> {
        let ports = ports(audio_thread(|operation| match operation {
            CaptureOperation::Active(_, reply) => drop(reply.send(true)),
            CaptureOperation::Inventory(reply) => drop(reply.send(Err("unavailable".into()))),
            CaptureOperation::Route(_, reply) => drop(reply.send(None)),
            CaptureOperation::Hold(_, reply) => drop(reply.send(())),
            CaptureOperation::Phone(_, reply) => drop(reply.send(None)),
        }))?;
        let (_client, mut control) = phone(ports).await?;
        control
            .write(&Record::new(1, Message::Capabilities { desktop: None }))
            .await?;
        let reply = tokio::time::timeout(Duration::from_secs(5), control.read()).await??;
        assert_eq!(reply.request_id, 1);
        assert!(matches!(
            reply.message,
            Message::Capabilities { desktop: Some(_) }
        ));
        Ok(())
    }

    async fn reply(control: &mut Control, request_id: u32) -> Result<Message> {
        loop {
            let record = tokio::time::timeout(Duration::from_secs(10), control.read()).await??;
            if record.request_id == request_id {
                return Ok(record.message);
            }
            assert!(matches!(record.message, Message::Capabilities { .. }));
        }
    }

    fn listening(message: &Message) -> bool {
        matches!(
            message,
            Message::Status {
                running: [None, Some(_)],
                ..
            }
        )
    }

    #[tokio::test]
    async fn listening_reopens_a_capture_invalidated_while_idle() -> Result<()> {
        let chosen = Route::Mirror {
            name: Some("headphones".into()),
        };
        let reopened = Arc::new(std::sync::Mutex::new(None));
        let opened = reopened.clone();
        let mut ports = ports(audio_thread(move |operation| match operation {
            CaptureOperation::Active(active, reply) => {
                let fresh = opened.lock().unwrap().is_some();
                let _ = reply.send(!active || fresh);
            }
            CaptureOperation::Inventory(reply) => drop(reply.send(Ok(Vec::new()))),
            CaptureOperation::Route(route, reply) => {
                *opened.lock().unwrap() = Some(route);
                drop(reply.send(Some(capture(Some("headphones")))));
            }
            CaptureOperation::Hold(_, reply) => drop(reply.send(())),
            CaptureOperation::Phone(_, reply) => drop(reply.send(None)),
        }))?;
        ports.capture = Some(capture(Some("headphones")));
        ports.route = chosen.clone();
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: NonZeroU32::MIN,
        };
        control
            .write(&Record::new(1, Message::Start(playback)))
            .await?;
        assert!(listening(&reply(&mut control, 1).await?));
        assert_eq!(*reopened.lock().unwrap(), Some(chosen));
        Ok(())
    }

    /// An audio thread where the chosen "headphones" can come and go. It
    /// records every route it is asked to open.
    fn headphones(
        present: Arc<AtomicBool>,
        opened: Arc<std::sync::Mutex<Vec<Route>>>,
    ) -> crate::audio::CommandSender {
        audio_thread(move |operation| match operation {
            CaptureOperation::Active(_, reply) => drop(reply.send(present.load(Ordering::Acquire))),
            CaptureOperation::Inventory(reply) => {
                let endpoints = present.load(Ordering::Acquire).then(|| Endpoint {
                    name: "headphones".into(),
                    label: "Headphones".into(),
                });
                drop(reply.send(Ok(endpoints.into_iter().collect())));
            }
            CaptureOperation::Route(route, reply) => {
                opened.lock().unwrap().push(route.clone());
                let resolved = match &route {
                    Route::Mirror { name: None } => Some("speakers".to_owned()),
                    Route::Mirror { name: Some(name) } => {
                        present.load(Ordering::Acquire).then(|| name.clone())
                    }
                };
                drop(reply.send(resolved.map(|resolved| capture(Some(&resolved)))));
            }
            CaptureOperation::Hold(_, reply) => drop(reply.send(())),
            CaptureOperation::Phone(_, reply) => drop(reply.send(None)),
        })
    }

    /// The routes the phone is told about until one satisfies `done`.
    async fn advertised_until(
        control: &mut Control,
        done: impl Fn(&DesktopRoutes) -> bool,
    ) -> Result<DesktopRoutes> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let record = tokio::time::timeout_at(deadline, control.read()).await??;
            if let Message::Capabilities {
                desktop: Some(desktop),
            } = record.message
                && done(&desktop)
            {
                return Ok(desktop);
            }
        }
    }

    fn headphones_route() -> Route {
        Route::Mirror {
            name: Some("headphones".into()),
        }
    }

    #[tokio::test]
    async fn listening_to_a_chosen_output_that_is_gone_waits_for_it() -> Result<()> {
        let present = Arc::new(AtomicBool::new(false));
        let opened = Arc::default();
        let mut ports = ports(headphones(present.clone(), Arc::clone(&opened)))?;
        let (outputs, changed) = tokio::sync::watch::channel(());
        ports.outputs = changed;
        ports.capture = Some(capture(Some("headphones")));
        ports.route = headphones_route();
        ports.label = Some("Headphones".into());
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: NonZeroU32::MIN,
        };
        control
            .write(&Record::new(1, Message::Start(playback)))
            .await?;
        assert!(listening(&reply(&mut control, 1).await?));
        let gone = advertised_until(&mut control, |_| true).await?;
        assert_eq!(gone.effective, Some(headphones_route()));
        assert_eq!(gone.resolved, None);
        assert!(
            gone.endpoints
                .iter()
                .any(|e| e.name == "headphones" && e.label == "Headphones"),
            "the chosen output must stay listed while it is gone"
        );
        present.store(true, Ordering::Release);
        outputs.send_replace(());
        let back = advertised_until(&mut control, |d| d.resolved.is_some()).await?;
        assert_eq!(back.resolved.as_deref(), Some("headphones"));
        assert_eq!(back.effective, Some(headphones_route()));
        control.write(&Record::new(2, Message::GetState {})).await?;
        assert!(listening(&reply(&mut control, 2).await?));
        assert!(
            !opened
                .lock()
                .unwrap()
                .contains(&Route::Mirror { name: None }),
            "the default output must never be captured instead"
        );
        Ok(())
    }

    #[tokio::test]
    async fn listening_keeps_the_chosen_output_while_it_comes_and_goes() -> Result<()> {
        let present = Arc::new(AtomicBool::new(true));
        let opened = Arc::default();
        let mut ports = ports(headphones(present.clone(), Arc::clone(&opened)))?;
        let (outputs, changed) = tokio::sync::watch::channel(());
        ports.outputs = changed;
        let headphones = capture(Some("headphones"));
        let fault = headphones.fault.clone();
        let wake = ports.wake.clone();
        ports.capture = Some(headphones);
        ports.route = headphones_route();
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: NonZeroU32::MIN,
        };
        control
            .write(&Record::new(1, Message::Start(playback)))
            .await?;
        assert!(listening(&reply(&mut control, 1).await?));
        control
            .write(&Record::new(2, Message::Capabilities { desktop: None }))
            .await?;
        reply(&mut control, 2).await?;
        present.store(false, Ordering::Release);
        fault.store(true, Ordering::Release);
        wake.signal();
        let gone = advertised_until(&mut control, |d| d.resolved.is_none()).await?;
        assert_eq!(gone.effective, Some(headphones_route()));
        assert!(gone.endpoints.iter().any(|e| e.label == "Headphones"));
        control.write(&Record::new(3, Message::GetState {})).await?;
        assert!(listening(&reply(&mut control, 3).await?));
        present.store(true, Ordering::Release);
        outputs.send_replace(());
        let back = advertised_until(&mut control, |d| d.resolved.is_some()).await?;
        assert_eq!(back.resolved.as_deref(), Some("headphones"));
        assert!(
            !opened
                .lock()
                .unwrap()
                .contains(&Route::Mirror { name: None }),
            "the default output must never be captured instead"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_output_lost_while_listing_outputs_keeps_listening() -> Result<()> {
        let mut ports = ports(audio_thread(|operation| match operation {
            CaptureOperation::Active(_, reply) => drop(reply.send(true)),
            CaptureOperation::Inventory(reply) => {
                std::thread::sleep(Duration::from_millis(300));
                drop(reply.send(Ok(Vec::new())));
            }
            CaptureOperation::Route(_, reply) => drop(reply.send(None)),
            CaptureOperation::Hold(_, reply) => drop(reply.send(())),
            CaptureOperation::Phone(_, reply) => drop(reply.send(None)),
        }))?;
        let headphones = capture(Some("headphones"));
        let fault = headphones.fault.clone();
        let wake = ports.wake.clone();
        ports.capture = Some(headphones);
        ports.route = headphones_route();
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: NonZeroU32::MIN,
        };
        control
            .write(&Record::new(1, Message::Start(playback)))
            .await?;
        assert!(listening(&reply(&mut control, 1).await?));
        control
            .write(&Record::new(2, Message::Capabilities { desktop: None }))
            .await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        fault.store(true, Ordering::Release);
        wake.signal();
        reply(&mut control, 2).await?;
        let gone = advertised_until(&mut control, |d| d.resolved.is_none()).await?;
        assert_eq!(gone.effective, Some(headphones_route()));
        control.write(&Record::new(3, Message::GetState {})).await?;
        assert!(listening(&reply(&mut control, 3).await?));
        Ok(())
    }

    async fn pushed(control: &mut Control) -> Result<Message> {
        let record = tokio::time::timeout(Duration::from_millis(500), control.read())
            .await
            .map_err(|_| "nothing was pushed")??;
        assert_eq!(record.request_id, 0);
        Ok(record.message)
    }

    #[tokio::test]
    async fn a_followed_output_change_reaches_the_phone_at_once() -> Result<()> {
        let mut ports = ports(answering_audio_thread())?;
        let (output, resolved) = tokio::sync::watch::channel(Some("first".into()));
        ports.capture = Some(CaptureRoute {
            resolved,
            ..capture(None)
        });
        let (_client, mut control) = phone(ports).await?;
        control.write(&Record::new(1, Message::GetState {})).await?;
        control.read().await?;
        output.send_replace(Some("second".into()));
        let Message::Capabilities {
            desktop: Some(desktop),
        } = pushed(&mut control).await?
        else {
            return Err("expected the new output".into());
        };
        assert_eq!(desktop.resolved.as_deref(), Some("second"));
        assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
        Ok(())
    }

    #[tokio::test]
    async fn falling_behind_keeps_listening_to_a_chosen_output() -> Result<()> {
        let mut ports = ports(answering_audio_thread())?;
        let (mut captured, samples) = rtrb::RingBuffer::new(crate::audio::CAPACITY);
        let wake = ports.wake.clone();
        let chosen = Route::Mirror {
            name: Some("speakers".into()),
        };
        ports.capture = Some(CaptureRoute {
            samples,
            ..capture(Some("speakers"))
        });
        ports.route = chosen.clone();
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: NonZeroU32::MIN,
        };
        control
            .write(&Record::new(1, Message::Start(playback)))
            .await?;
        assert!(matches!(
            control.read().await?.message,
            Message::Status {
                running: [None, Some(_)],
                ..
            }
        ));
        let late = Instant::now() - Duration::from_millis(100);
        for _ in 0..FRAME * 2 {
            let _ = captured.push(crate::audio::Captured::new([0.1, 0.1], late));
        }
        wake.signal();
        assert!(pushed(&mut control).await.is_err(), "the route was dropped");
        control.write(&Record::new(2, Message::GetState {})).await?;
        assert!(matches!(
            control.read().await?.message,
            Message::Status {
                running: [None, Some(config)],
                ..
            } if config == playback
        ));
        Ok(())
    }
}
