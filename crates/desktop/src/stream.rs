use crate::audio::voice::Worker;
use crate::log::{info, warning};
use crate::pairing::Hub;
use crate::server::{
    CaptureRoute, Pending, Ports, capture_active, desktop_routes, install_capture, inventory,
    listed, open_capture, remember_label, routes,
};
use litz_core::{
    media::{
        codec::Encoder,
        receiver::{CHUNK, Receiver},
    },
    pcm::PcmProducer,
    protocol::{
        Code, Config, DesktopRoutes, Endpoint, FRAME, MAX_DATAGRAM, Message, Record, Route, Stream,
        VoiceRuntime, VoiceSettings,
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
}

enum RouteDone {
    Inventory(Result<Vec<Endpoint>>),
    Apply(Result<Applied>),
    Reopen(Result<Option<CaptureRoute>>),
}

async fn route_done(work: &mut RouteWork) -> RouteDone {
    match work {
        RouteWork::Inventory { task, .. } => RouteDone::Inventory(task.await),
        RouteWork::Apply { task, .. } => RouteDone::Apply(task.await),
        RouteWork::Reopen { task, .. } => RouteDone::Reopen(task.await),
    }
}

fn chosen(ports: &Ports) -> Route {
    ports.route.clone().unwrap_or(Route::Mirror { name: None })
}

fn label(route: &Route, endpoints: &[Endpoint]) -> Option<String> {
    let Route::Mirror { name: Some(name) } = route else {
        return None;
    };
    endpoints
        .iter()
        .find(|endpoint| &endpoint.name == name)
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
    receiver: Option<Receiver>,
    encoder: Option<Encoder>,
    mic_pending: [f32; FRAME],
    mic_offset: usize,
    mic_len: usize,
    captured: [f32; FRAME * 2],
    captured_frames: usize,
    mic_start: Option<MicStart>,
    voice_change: Option<VoiceChange>,
    route_work: Option<RouteWork>,
    /// The capture failed while listening and is reopened once route work settles.
    lost: bool,
    advertised: DesktopRoutes,
    packet: [u8; MAX_DATAGRAM],
    sender: MediaSender,
    reduced_at: Instant,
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
            receiver: None,
            encoder: None,
            mic_pending: [0.0; FRAME],
            mic_offset: 0,
            mic_len: 0,
            captured: [0.0; FRAME * 2],
            captured_frames: 0,
            mic_start: None,
            voice_change: None,
            route_work: None,
            lost: false,
            advertised,
            packet: [0; MAX_DATAGRAM],
            sender: MediaSender::default(),
            reduced_at: Instant::now(),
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
                prepared = async { (&mut self.mic_start.as_mut().unwrap().worker).await },
                    if self.mic_start.is_some() => self.mic_ready(prepared).await?,
                changed = async { self.ports.outputs.changed().await },
                    if self.route_work.is_none() => {
                    changed.map_err(|_| "audio loop closed")?;
                    self.route_work = Some(RouteWork::Inventory {
                        request_id: 0,
                        recover: true,
                        task: inventory(self.ports),
                    });
                }
                step = async { next_step(self.voice_change.as_mut().unwrap()).await },
                    if self.voice_change.is_some() => self.voice_step(step).await?,
                done = async { route_done(self.route_work.as_mut().unwrap()).await },
                    if self.route_work.is_some() => {
                        self.route_finished(done).await?;
                        self.recover_capture();
                    }
                moved = async { self.ports.resolved.as_mut().unwrap().changed().await },
                    if self.ports.resolved.is_some() && self.route_work.is_none() => {
                        self.output_moved(moved.is_ok());
                    }
                request = self.control.read(), if self.route_work.is_none() => {
                    if let Some(exit) = self.request(request?).await? {
                        return Ok(exit);
                    }
                }
                datagram = self.c.read_datagram() => self.datagram(&datagram?)?,
                ready = wake.wait() => {
                    ready?;
                    self.audio_ready().await?;
                }
            }
            self.publish_voice_runtime().await?;
        }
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

    fn reset_mic(&mut self) {
        self.mic_offset = 0;
        self.mic_len = 0;
    }

    fn drain_capture(&mut self) {
        if let Some(capture) = &mut self.ports.capture {
            while capture.pop().is_ok() {}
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
        self.reset_mic();
        self.ports.reset.store(true, Ordering::Release);
        self.session.start(config).map_err(|_| "start")?;
        info!("microphone on");
        self.reply(request_id, self.status()).await
    }

    /// Only this loop changes the worker, so checking after each event
    /// reports every change as it happens.
    async fn publish_voice_runtime(&mut self) -> Result<()> {
        let state = self.voice_runtime();
        if self.advertised.voice_runtime == state {
            return Ok(());
        }
        self.advertised.voice_runtime = state;
        self.advertised.voice = self.ports.voice;
        self.advertised.revision = self.ports.revision;
        self.advertised.effective = self.ports.route.clone();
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
                    revision: self
                        .ports
                        .revision
                        .checked_add(1)
                        .ok_or("settings revision exhausted")?,
                    route: self.ports.route.clone(),
                    label: self.ports.label.clone(),
                    voice: settings,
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
                if let Some(mut next) = next {
                    if let Some(old) = &self.voice {
                        next.transition_from(old);
                    }
                    retire(self.voice.replace(next));
                } else if let Some(current) = &mut self.voice {
                    current.configure(settings);
                }
                // Keep the pending PCM tail: dropping it splices the waveform.
                let revision = self
                    .ports
                    .revision
                    .checked_add(1)
                    .ok_or("settings revision exhausted")?;
                self.ports.voice = settings;
                self.ports.revision = revision;
                self.session.revision = revision;
                self.reply(request_id, self.status()).await
            }
            _ => Err("voice change out of order".into()),
        }
    }

    fn output_moved(&mut self, open: bool) {
        if !open {
            self.ports.resolved = None;
            return;
        }
        self.route_work = Some(RouteWork::Inventory {
            request_id: 0,
            recover: false,
            task: inventory(self.ports),
        });
    }

    fn listed_again(&self, endpoints: &[Endpoint]) -> bool {
        self.encoder.is_some()
            && self.ports.capture.is_none()
            && match &self.ports.route {
                Some(Route::Mirror { name: Some(name) }) => {
                    endpoints.iter().any(|endpoint| &endpoint.name == name)
                }
                _ => true,
            }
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
                let last = std::mem::take(&mut self.advertised.endpoints);
                let endpoints = listed(endpoints, last);
                let back = recover && self.listed_again(&endpoints);
                remember_label(self.ports, &endpoints);
                self.advertised = routes(self.ports, endpoints);
                self.advertised.voice_runtime = self.voice_runtime();
                self.reply(request_id, self.capabilities()).await?;
                if back {
                    self.route_work = Some(RouteWork::Reopen {
                        start: None,
                        task: open_capture(self.ports, chosen(self.ports)),
                    });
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
                install_capture(self.ports, route, next);
                self.lost = false;
                info!("output set to {}", self.describe(self.ports.route.as_ref()));
                self.ports.revision = self
                    .ports
                    .revision
                    .checked_add(1)
                    .ok_or("settings revision exhausted")?;
                self.session.revision = self.ports.revision;
                self.captured_frames = 0;
                self.sender = MediaSender::default();
                self.reply(request_id, self.status()).await
            }
            (Some(RouteWork::Reopen { start, .. }), RouteDone::Reopen(reopened)) => {
                let route = chosen(self.ports);
                match reopened {
                    Ok(Some(next)) => {
                        install_capture(self.ports, route, next);
                        self.lost = false;
                        self.captured_frames = 0;
                        if start.is_none() {
                            if capture_active(self.ports, true).await.is_ok() {
                                info!(
                                    "capturing {} again",
                                    self.describe(self.ports.route.as_ref())
                                );
                            } else {
                                self.drop_capture();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => warning!("capture route unavailable: {error}"),
                }
                if let Some((request_id, config)) = start {
                    let reply = self.start_playback(config).await?;
                    self.reply(request_id, reply).await?;
                }
                self.route_work = Some(RouteWork::Inventory {
                    request_id: 0,
                    recover: false,
                    task: inventory(self.ports),
                });
                Ok(())
            }
            _ => Err("route work out of order".into()),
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
                self.route_work = Some(RouteWork::Inventory {
                    request_id: id,
                    recover: false,
                    task: inventory(self.ports),
                });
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
        if !config.valid() {
            return error(Code::Invalid);
        }
        if config.stream == Stream::Mic && self.mic_start.is_some() {
            return error(Code::Busy);
        }
        if let Err(code) = self.session.validate_start(config) {
            return error(code);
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
            self.mic_start = Some(MicStart {
                request_id,
                config,
                worker: tokio::task::spawn_blocking(move || Worker::try_new(settings)),
            });
            return Ok(None);
        }
        let encoder = Encoder::try_new(config)?;
        if self.ports.capture.is_none()
            || self.ports.capture_fault.load(Ordering::Acquire)
            || !self.activate_capture().await
        {
            self.route_work = Some(RouteWork::Reopen {
                start: Some((request_id, config)),
                task: open_capture(self.ports, chosen(self.ports)),
            });
            return Ok(None);
        }
        self.begin_playback(config, encoder).map(Some)
    }

    /// An output as the person knows it, for the log.
    fn describe(&self, route: Option<&Route>) -> String {
        let label = |name: &str| {
            self.advertised
                .endpoints
                .iter()
                .find(|endpoint| endpoint.name == name)
                .map(|endpoint| endpoint.label.clone())
                .or_else(|| self.ports.label.clone())
                .unwrap_or_else(|| name.to_owned())
        };
        match route {
            Some(Route::Mirror { name: Some(name) }) => label(name),
            Some(Route::Mirror { name: None }) => match self.ports.output() {
                Some(output) => format!("the default output ({})", label(&output)),
                None => "the default output".into(),
            },
            Some(Route::PhoneOnly) => "the Litz Phone Speaker".into(),
            None => "no output".into(),
        }
    }

    async fn activate_capture(&mut self) -> bool {
        self.drain_capture();
        self.ports.capture_fault.store(false, Ordering::Release);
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
        let output = self.describe(self.ports.route.as_ref());
        if self.ports.capture.is_some() {
            info!("listening to {output}");
        } else {
            warning!("listening to {output}, which is not connected; waiting for it");
        }
        Ok(self.status())
    }

    fn drop_capture(&mut self) {
        self.ports.capture = None;
        self.ports.resolved = None;
        self.captured_frames = 0;
    }

    async fn stop(&mut self, stream: Stream) -> Result<Message> {
        if stream == Stream::Mic && self.mic_start.is_some() {
            return Ok(Message::Error { code: Code::Busy });
        }
        if self.session.running[stream.index()].is_some() {
            match stream {
                Stream::Mic => info!("microphone off"),
                Stream::Playback => info!("listening stopped"),
            }
        }
        self.session.stop(stream);
        if stream == Stream::Mic {
            retire(self.voice.take());
            self.receiver = None;
            self.reset_mic();
            self.ports.reset.store(true, Ordering::Release);
        } else {
            if self.ports.capture.is_some()
                && let Err(error) = capture_active(self.ports, false).await
            {
                warning!("capture deactivation failed: {error}");
            }
            self.encoder = None;
            self.captured_frames = 0;
            self.drain_capture();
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
            revision: self
                .ports
                .revision
                .checked_add(1)
                .ok_or("settings revision exhausted")?,
            label: label(&route, &self.advertised.endpoints),
            route: Some(route.clone()),
            voice: self.ports.voice,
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
        let Some(receiver) = &mut self.receiver else {
            return Ok(());
        };
        let generation = receiver.generation();
        let _ = receiver.push(datagram, self.origin.elapsed().as_secs_f64());
        if receiver.generation() != generation {
            self.reset_mic();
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
        self.send_capture().await
    }

    async fn fill_demand(&mut self) -> Result<()> {
        while let Ok(demand) = self.ports.demand.pop() {
            let Some(receiver) = &mut self.receiver else {
                continue;
            };
            let stale = demand.at.elapsed() > Duration::from_millis(40);
            if stale || demand.reset {
                receiver.clear();
                self.mic_offset = 0;
                self.mic_len = 0;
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
                    &mut self.mic_pending,
                    (&mut self.mic_offset, &mut self.mic_len),
                    self.voice.as_mut(),
                ),
            )
            .await??;
        }
        Ok(())
    }

    async fn send_capture(&mut self) -> Result<()> {
        let failed = self.ports.capture_fault.swap(false, Ordering::AcqRel);
        if let Some(capture) = &mut self.ports.capture {
            for popped in 0..crate::audio::CAPACITY {
                let Ok(frame) = capture.pop() else { break };
                if popped == 0 && frame.at.elapsed() > Duration::from_millis(40) {
                    while capture.pop().is_ok() {}
                    self.captured_frames = 0;
                    break;
                }
                let Some(encoder) = &mut self.encoder else {
                    continue;
                };
                if failed {
                    continue;
                }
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
                if !sent && self.reduced_at.elapsed() > Duration::from_secs(1) {
                    encoder.reduce_bitrate()?;
                    self.reduced_at = Instant::now();
                } else if sent && self.reduced_at.elapsed() > Duration::from_secs(10) {
                    encoder.recover_bitrate()?;
                    self.reduced_at = Instant::now();
                }
            }
        }
        if !failed {
            return Ok(());
        }
        if self.encoder.is_some() {
            warning!(
                "lost {}; listening waits for it",
                self.describe(self.ports.route.as_ref())
            );
        }
        self.drop_capture();
        self.lost = true;
        self.recover_capture();
        Ok(())
    }

    /// A capture that failed while listening is tried once more after other
    /// route work settles; if its output is gone, a later output change
    /// brings it back.
    fn recover_capture(&mut self) {
        if self.lost && self.route_work.is_none() {
            self.lost = false;
            if self.encoder.is_some() && self.ports.capture.is_none() {
                self.route_work = Some(RouteWork::Reopen {
                    start: None,
                    task: open_capture(self.ports, chosen(self.ports)),
                });
            }
        }
    }
}

async fn fill_mic(
    producer: &mut PcmProducer,
    receiver: &mut Receiver,
    frames: usize,
    now: f64,
    pending: &mut [f32; FRAME],
    (offset, len): (&mut usize, &mut usize),
    mut voice: Option<&mut Worker>,
) -> Result<()> {
    // Voice processing works on whole codec frames, so it decodes a frame ahead.
    let block = if voice.is_some() { FRAME } else { CHUNK };
    receiver.set_render_quantum(frames.max(block));
    let mut remaining = frames.min(litz_core::pcm::CAPACITY);
    while remaining > 0 {
        if *offset == *len {
            let generation = receiver.generation();
            for chunk in pending[..block].as_chunks_mut::<CHUNK>().0 {
                receiver.render(now, chunk)?;
            }
            if let Some(voice) = &mut voice {
                if receiver.generation() != generation {
                    voice.reset()?;
                }
                voice.process(pending).await?;
            }
            *offset = 0;
            *len = block;
        }
        let take = remaining.min(*len - *offset).min(producer.free_samples());
        if take == 0 {
            break;
        }
        producer.push(&pending[*offset..*offset + take]);
        *offset += take;
        remaining -= take;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{CaptureOperation, Demand};
    use litz_core::session::Trust;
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
            capture_fault: Arc::default(),
            demand: rtrb::RingBuffer::new(8).1,
            wake: litz_core::wake::Wake::try_new()?,
            reset: Arc::default(),
            route: None,
            label: None,
            resolved: None,
            outputs: Box::leak(Box::new(tokio::sync::watch::channel(()).0)).subscribe(),
            revision: 0,
            voice: VoiceSettings::default(),
            commands,
            command_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        })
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
            epoch: 1,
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
            epoch: 1,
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
        })
    }

    #[tokio::test]
    async fn a_failed_output_listing_still_answers_the_phone() -> Result<()> {
        let ports = ports(audio_thread(|operation| match operation {
            CaptureOperation::Active(_, reply) => drop(reply.send(true)),
            CaptureOperation::Inventory(reply) => drop(reply.send(Err("unavailable".into()))),
            CaptureOperation::Route(_, reply) => drop(reply.send(None)),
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
                drop(reply.send(Some(CaptureRoute {
                    samples: rtrb::RingBuffer::new(1).1,
                    fault: Arc::default(),
                    resolved: tokio::sync::watch::channel(Some("headphones".into())).1,
                })));
            }
        }))?;
        ports.capture = Some(rtrb::RingBuffer::new(1).1);
        ports.route = Some(chosen.clone());
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: 1,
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
            CaptureOperation::Active(_, reply) => drop(reply.send(true)),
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
                    Route::PhoneOnly => None,
                };
                drop(reply.send(resolved.map(|resolved| CaptureRoute {
                    samples: rtrb::RingBuffer::new(1).1,
                    fault: Arc::default(),
                    resolved: tokio::sync::watch::channel(Some(resolved)).1,
                })));
            }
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
        ports.route = Some(headphones_route());
        ports.label = Some("Headphones".into());
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: 1,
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
        let fault = ports.capture_fault.clone();
        let wake = ports.wake.clone();
        ports.capture = Some(rtrb::RingBuffer::new(1).1);
        ports.route = Some(headphones_route());
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: 1,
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
        }))?;
        let fault = ports.capture_fault.clone();
        let wake = ports.wake.clone();
        ports.capture = Some(rtrb::RingBuffer::new(1).1);
        ports.route = Some(headphones_route());
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: 1,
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
        ports.capture = Some(rtrb::RingBuffer::new(1).1);
        ports.route = Some(Route::Mirror { name: None });
        ports.resolved = Some(resolved);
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
        ports.capture = Some(samples);
        ports.route = Some(chosen.clone());
        let (_client, mut control) = phone(ports).await?;
        let playback = Config {
            stream: Stream::Playback,
            epoch: 1,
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
