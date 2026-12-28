use crate::audio::hold::Hold;
use crate::audio::voice::{Level, Worker};
use crate::media::Media;
use crate::pairing::Hub;
use crate::server::{CaptureRoute, Pending, PhonePort, Ports, desktop_routes, find_endpoint};
use litz_core::{
    media::{
        codec::Encoder,
        receiver::{CHUNK, Receiver},
    },
    optional,
    pcm::PcmProducer,
    protocol::{
        Code, Config, DesktopRoutes, Endpoint, FRAME, MAX_DATAGRAM, Message, Record, Route,
        VoiceRuntime, VoiceSettings,
    },
    session::Session,
    transport::{Control, MediaSender, Result},
    wake::WakeListener,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::task::{JoinError, JoinHandle};

mod pump;
mod requests;
mod routes;
mod voice;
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

struct MicState {
    receiver: Option<Receiver>,
    encoder: Option<Encoder>,
    block: MicBlock,
    captured: [f32; FRAME * 2],
    captured_frames: usize,
    mic_start: Option<MicStart>,
    /// The capture failed while listening and is reopened once route work settles.
    lost: bool,
}

impl Default for MicState {
    fn default() -> Self {
        Self {
            receiver: None,
            encoder: None,
            block: MicBlock::default(),
            captured: [0.0; FRAME * 2],
            captured_frames: 0,
            mic_start: None,
            lost: false,
        }
    }
}

#[derive(Default)]
struct VoiceState {
    voice: Option<Worker>,
    /// The talker's level from the last microphone run, to start the next one.
    voice_level: Option<Level>,
    voice_change: Option<VoiceChange>,
}

struct RouteState {
    route_work: Option<RouteWork>,
    /// The phone asked to mute the computer while it listens.
    mute_output: bool,
    /// What the audio thread was last told to change on the listened output.
    hold: Option<Hold>,
    advertised: DesktopRoutes,
}

impl RouteState {
    fn new(advertised: DesktopRoutes) -> Self {
        Self {
            route_work: None,
            mute_output: false,
            hold: None,
            advertised,
        }
    }
}

struct PlaybackState {
    /// The computer's media player, while the phone listens to the computer.
    media: Option<Media>,
    phone: Option<PhoneAudio>,
    packet: [u8; MAX_DATAGRAM],
    sender: MediaSender,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            media: None,
            phone: None,
            packet: [0; MAX_DATAGRAM],
            sender: MediaSender::default(),
        }
    }
}

struct Streaming<'a> {
    c: &'a quinn::Connection,
    control: &'a mut Control,
    ports: &'a mut Ports,
    hub: &'a Arc<Hub>,
    session: Session,
    mic: MicState,
    voice_state: VoiceState,
    route_state: RouteState,
    playback: PlaybackState,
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
    let next = match stream.voice_state.voice_change.take() {
        Some(VoiceChange::Committing { next, .. }) => next,
        _ => None,
    };
    let workers = [stream.voice_state.voice.take(), next];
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
            mic: MicState::default(),
            voice_state: VoiceState::default(),
            route_state: RouteState::new(advertised),
            playback: PlaybackState::default(),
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
                prepared = optional(self.mic.mic_start.as_mut().map(|start| &mut start.worker)) => {
                    self.mic_ready(prepared).await?;
                }
                changed = async { self.ports.outputs.changed().await },
                    if self.route_state.route_work.is_none() => {
                    changed.map_err(|_| "audio loop closed")?;
                    self.list_outputs(0, true);
                }
                step = optional(self.voice_state.voice_change.as_mut().map(next_step)) => {
                    self.voice_step(step).await?;
                }
                done = optional(self.route_state.route_work.as_mut().map(route_done)) => {
                    self.route_finished(done).await?;
                    self.recover_capture();
                }
                changed = optional(self.ports.capture.as_mut().map(capture_changed)),
                    if self.route_state.route_work.is_none() => match changed {
                        CaptureChange::Moved => self.list_outputs(0, false),
                        CaptureChange::Output => self.output_changed(),
                        CaptureChange::Closed => self.lose_capture(),
                    },
                request = self.control.read(), if self.route_state.route_work.is_none() => {
                    if let Some(exit) = self.request(request?).await? {
                        return Ok(exit);
                    }
                }
                () = optional(self.playback.media.as_mut().map(Media::changed)) => {
                    let media = self.playback.media.as_ref().and_then(Media::current);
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

    fn status(&self) -> Message {
        Message::Status {
            revision: self.session.revision,
            running: self.session.running,
        }
    }

    fn voice_runtime(&self) -> Option<VoiceRuntime> {
        self.mic.receiver.as_ref()?;
        self.voice_state.voice.as_ref().map(Worker::runtime)
    }

    fn capabilities(&self) -> Message {
        Message::Capabilities {
            desktop: Some(self.route_state.advertised.clone()),
        }
    }

    async fn reply(&mut self, request_id: u32, message: Message) -> Result<()> {
        self.control.write(&Record::new(request_id, message)).await
    }

    async fn error(&mut self, request_id: u32, code: Code) -> Result<()> {
        self.reply(request_id, Message::Error { code }).await
    }

    async fn publish_runtime(&mut self) -> Result<()> {
        let state = self.voice_runtime();
        let output = self.output_state();
        if self.route_state.advertised.voice_runtime == state
            && self.route_state.advertised.output == output
        {
            return Ok(());
        }
        self.route_state.advertised.voice_runtime = state;
        self.route_state.advertised.output = output;
        self.route_state.advertised.voice = self.ports.voice;
        self.route_state.advertised.revision = self.ports.revision;
        self.route_state.advertised.effective = Some(self.ports.route.clone());
        self.route_state.advertised.resolved = self.ports.output();
        self.reply(0, self.capabilities()).await
    }

    fn describe(&self) -> String {
        let listed = |name: &str| {
            find_endpoint(&self.route_state.advertised.endpoints, name)
                .map(|endpoint| endpoint.label.clone())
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

    fn next_revision(&self) -> Result<u64> {
        Ok(self
            .ports
            .revision
            .checked_add(1)
            .ok_or("settings revision exhausted")?)
    }
}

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
    use crate::server::routes;
    use crate::server::{CaptureOperation, Demand};
    use litz_core::protocol::Stream;
    use litz_core::session::Trust;
    use litz_core::transport;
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
                answer(operation);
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
    async fn mic_start_and_voice_apply_cannot_install_workers_out_of_order() -> Result<()> {
        let mut ports = ports(answering_audio_thread())?;
        let (cert, key) = id();
        let (client_cert, client_key) = id();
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
        let mut client = transport::client_endpoint("127.0.0.1:0".parse()?)?;
        client.set_default_client_config(transport::client(cert, client_cert, client_key)?);
        let connecting = client.connect(server.local_addr()?, "litz.local")?;
        let incoming = server.accept().await.ok_or("no phone")?;
        let (connection, peer) = tokio::try_join!(async { incoming.await }, connecting)?;
        let mut peer_control = Control::new(peer.open_bi().await?);
        // QUIC exposes the bidirectional stream to the other end after its first write.
        peer_control
            .write(&Record::new(99, Message::GetState {}))
            .await?;
        let mut control = Control::new(connection.accept_bi().await?);
        let advertised = routes(&ports, Vec::new());
        let mut stream = Streaming::new(&connection, &mut control, &mut ports, &hub, advertised);
        let config = Config {
            stream: Stream::Mic,
            epoch: NonZeroU32::MIN,
        };

        stream.mic.mic_start = Some(MicStart {
            request_id: 1,
            config,
            worker: tokio::spawn(std::future::pending()),
        });
        assert!(matches!(
            stream.apply_voice(2, 0, VoiceSettings::default()),
            Some(Message::Error { code: Code::Busy })
        ));
        stream.mic.mic_start.take().unwrap().worker.abort();

        stream.voice_state.voice_change = Some(VoiceChange::Preparing {
            request_id: 3,
            settings: VoiceSettings::default(),
            expected: 0,
            task: tokio::spawn(std::future::pending()),
        });
        assert!(matches!(
            stream.start(4, config).await?,
            Some(Message::Error { code: Code::Busy })
        ));
        if let Some(VoiceChange::Preparing { task, .. }) = stream.voice_state.voice_change.take() {
            task.abort();
        }
        assert!(stream.mic.mic_start.is_none());
        Ok(())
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
        let late = Instant::now()
            .checked_sub(Duration::from_millis(100))
            .expect("100 ms before now");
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
