use crate::approval::Answer;
use crate::audio::hold::Hold;
use crate::identity::Identity;
use crate::log::{debug, error, info, warning};
use crate::pairing::{Hub, phone_id};
use crate::stream::Exit;
use litz_core::{
    pcm::PcmProducer,
    protocol::{
        Code, DesktopRoutes, DeviceId, Endpoint, Message, PairOutcome, Record, Route, Suppression,
        VoiceSettings, close,
    },
    transport::{self, Control},
    wake::Wake,
};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn computer_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty() && name.len() <= 63 && !name.chars().any(char::is_control))
        .unwrap_or_else(|| "Litz computer".into())
}
#[derive(Clone, Copy)]
pub struct Demand {
    pub frames: usize,
    pub at: Instant,
    pub reset: bool,
}
pub enum CaptureOperation {
    Active(bool, oneshot::Sender<bool>),
    Inventory(oneshot::Sender<std::result::Result<Vec<Endpoint>, String>>),
    Route(Route, oneshot::Sender<Option<CaptureRoute>>),
    /// Replaces what listening changes on its output; `None` undoes it all.
    Hold(Option<Hold>, oneshot::Sender<()>),
    /// Plays the phone's audio on `route`'s output, or with `None` stops.
    Phone(Option<Route>, oneshot::Sender<Option<PhonePort>>),
}
/// The output stream that plays the phone's audio, as the network sees it.
/// Its callback asks for frames through `demand`, like the microphone's.
pub struct PhonePort {
    /// Interleaved stereo samples.
    pub pcm: PcmProducer,
    pub demand: rtrb::Consumer<Demand>,
    /// Tells the callback to drop what is queued.
    pub reset: Arc<AtomicBool>,
    /// Set when the stream fails or its output goes away for good.
    pub fault: Arc<AtomicBool>,
}
pub type Resolved = tokio::sync::watch::Receiver<Option<String>>;
pub struct CaptureRoute {
    pub samples: rtrb::Consumer<crate::audio::Captured>,
    pub fault: Arc<AtomicBool>,
    pub resolved: Resolved,
    /// The mute of the output the capture is on, while muting it keeps the
    /// capture going.
    pub output: tokio::sync::watch::Receiver<Option<crate::audio::hold::OutputMute>>,
}
pub type CaptureCommand = (CaptureOperation, tokio::sync::OwnedSemaphorePermit);
pub struct Ports {
    pub mic: PcmProducer,
    pub mic_available: Arc<AtomicBool>,
    /// `None` while the chosen output is gone.
    pub capture: Option<CaptureRoute>,
    pub demand: rtrb::Consumer<Demand>,
    pub wake: Wake,
    pub reset: Arc<AtomicBool>,
    pub route: Route,
    /// The chosen output's label, to name it while it is gone.
    pub label: Option<String>,
    /// Marked changed whenever an output appears or goes away.
    pub outputs: tokio::sync::watch::Receiver<()>,
    pub revision: u64,
    pub voice: VoiceSettings,
    /// The output Litz muted while listening, saved so a later litzd can
    /// unmute it if this one dies first.
    pub held_output: Option<String>,
    /// Offers the computer's media player to a phone that listens to it.
    pub media_controls: bool,
    pub commands: crate::audio::CommandSender,
    pub command_slots: Arc<tokio::sync::Semaphore>,
}
impl Ports {
    /// The settings as they stand, for a save that changes some of them.
    pub fn settings(&self) -> crate::settings::Settings {
        crate::settings::Settings {
            revision: self.revision,
            route: Some(self.route.clone()),
            label: self.label.clone(),
            voice: self.voice,
            held_output: self.held_output.clone(),
        }
    }

    pub fn output(&self) -> Option<String> {
        self.capture
            .as_ref()
            .and_then(|capture| capture.resolved.borrow().clone())
    }
}
pub struct Network {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<transport::Result<()>>>,
}
impl Network {
    /// Stops the engine and returns why it ended, if it failed first.
    pub fn finish(mut self) -> Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        match self.thread.take().map(std::thread::JoinHandle::join) {
            None | Some(Ok(Ok(()))) => Ok(()),
            Some(Ok(Err(error))) => Err(error),
            Some(Err(_)) => Err("the secure engine panicked".into()),
        }
    }
}
impl Drop for Network {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// The right to serve phones, which one litzd holds for its whole life.
pub struct Claim {
    _lock: fs::File,
    path: PathBuf,
}

/// Taken before touching the sound server, whose leftovers from an earlier
/// litzd are removed on start.
pub fn claim() -> Result<Claim> {
    let directory = crate::identity::directory()?;
    fs::create_dir_all(&directory)?;
    let lock = crate::identity::agent_lock(&directory)?.ok_or("litzd is already running")?;
    Ok(Claim {
        _lock: lock,
        path: directory.join("identity.json"),
    })
}

/// Starts the engine that serves phones; `failed` asks the audio loop to stop
/// if the engine ends with an error.
pub fn start(
    claim: &Claim,
    ports: Ports,
    failed: impl FnOnce() + Send + 'static,
) -> Result<Network> {
    let path = claim.path.clone();
    let identity = crate::identity::load_or_create(&path)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (stop, stopped) = oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("litz-engine".into())
        .spawn(move || {
            let result = runtime.block_on(listen(path, identity, ports, stopped));
            if result.is_err() {
                failed();
            }
            result
        })?;
    Ok(Network {
        stop: Some(stop),
        thread: Some(thread),
    })
}

async fn listen(
    path: PathBuf,
    identity: Identity,
    ports: Ports,
    mut stop: oneshot::Receiver<()>,
) -> transport::Result<()> {
    crate::platform::raise_thread_priority().await;
    let config = transport::server(identity.certificate.clone(), identity.private_key.clone())?;
    let endpoint = transport::server_endpoint(config, identity.bind)
        .map_err(|error| format!("cannot listen on {}: {error}", identity.bind))?;
    info!(
        "version {} listening on {} (UDP)",
        env!("CARGO_PKG_VERSION"),
        identity.bind
    );
    let identity = Arc::new(std::sync::Mutex::new(identity));
    let hub = Hub::new(identity.clone(), path.clone());
    let commands = tokio::spawn({
        let hub = hub.clone();
        async move {
            if let Err(error) = crate::devices::serve(hub).await {
                error!("litzd devices/forget unavailable: {error}");
            }
        }
    });
    let service_name = computer_name();
    let device_id =
        litz_core::session::fingerprint(&identity.lock().unwrap().certificate).to_string();
    let _discovery = crate::discovery::Publisher::try_new(
        &service_name,
        &device_id,
        endpoint.local_addr()?.port(),
    )?;
    let ports = Arc::new(tokio::sync::Mutex::new(ports));
    let mut workers = tokio::task::JoinSet::new();
    let mut window = Instant::now();
    let mut count = 0;
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = hub.storage_failed() => break,
            Some(_) = workers.join_next(), if !workers.is_empty() => {},
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                if window.elapsed() >= Duration::from_secs(1) {
                    window = Instant::now();
                    count = 0;
                }
                count += 1;
                if count > 8 || workers.len() >= 16 {
                    incoming.refuse();
                    continue;
                }
                if !incoming.remote_address_validated() {
                    let _ = incoming.retry();
                    continue;
                }
                workers.spawn(serve_incoming(incoming, hub.clone(), ports.clone()));
            }
        }
    }
    commands.abort();
    endpoint.close(close::ENDED, b"shutdown");
    workers.shutdown().await;

    Ok(())
}

async fn serve_incoming(
    incoming: quinn::Incoming,
    hub: Arc<Hub>,
    ports: Arc<tokio::sync::Mutex<Ports>>,
) {
    let Ok(Ok(c)) = tokio::time::timeout(Duration::from_secs(5), incoming).await else {
        return;
    };
    let result = match hub.register(&c) {
        Ok(()) => serve_connection(&c, &hub, &ports).await,
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        debug!("connection from {} closed: {error}", c.remote_address());
    }
    hub.release(&c);
    hub.unregister(&c);
    let code = if result.is_ok() {
        close::ENDED
    } else {
        close::FAILED
    };
    c.close(code, b"session ended");
}

async fn serve_connection(
    c: &quinn::Connection,
    hub: &Arc<Hub>,
    ports: &tokio::sync::Mutex<Ports>,
) -> transport::Result<()> {
    let mut control =
        Control::new(tokio::time::timeout(Duration::from_secs(5), c.accept_bi()).await??);
    let first = tokio::time::timeout(Duration::from_secs(5), control.read()).await??;
    let cert = transport::peer_certificate(c)?;
    if matches!(first.message, Message::PairRequest { .. }) {
        return pair(c, &mut control, hub, first, cert).await;
    }
    if !matches!(first.message, Message::GetState {}) || !hub.trusted(&cert) {
        info!(
            "refused {} from {}: not paired",
            hub.describe(&cert),
            c.remote_address().ip()
        );
        control
            .write(&Record::new(
                first.request_id,
                Message::Error {
                    code: Code::Unauthorized,
                },
            ))
            .await?;
        control.send.finish()?;
        let _ = tokio::time::timeout(Duration::from_secs(2), control.send.stopped()).await;
        return Err("pair again".into());
    }
    if let Err(error) = hub.touch(&cert).await {
        warning!("could not record phone activity: {error}");
    }
    let who = hub.describe(&cert);
    info!("{who} connected from {}", c.remote_address().ip());
    let since = Instant::now();
    let result = serve_phone(c, &mut control, hub, ports, &cert, first.request_id).await;
    info!(
        "{who} disconnected after {}: {}",
        elapsed(since.elapsed()),
        ended(c, &result)
    );
    result
}

/// How long a session lasted, to the second.
fn elapsed(time: Duration) -> String {
    let seconds = time.as_secs();
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

/// Why a phone's session ended, as the person would put it.
fn ended(c: &quinn::Connection, result: &transport::Result<()>) -> String {
    match (c.close_reason(), result) {
        (_, Ok(())) => "the phone was unpaired".into(),
        (Some(quinn::ConnectionError::ApplicationClosed(closed)), _)
            if closed.error_code == close::ENDED =>
        {
            "the phone closed the connection".into()
        }
        (Some(quinn::ConnectionError::TimedOut), _) => "the phone stopped answering".into(),
        (Some(quinn::ConnectionError::LocallyClosed) | None, Err(error)) => error.to_string(),
        (Some(reason), _) => reason.to_string(),
    }
}

async fn serve_phone(
    c: &quinn::Connection,
    control: &mut Control,
    hub: &Arc<Hub>,
    ports: &tokio::sync::Mutex<Ports>,
    cert: &[u8],
    first: u32,
) -> transport::Result<()> {
    let idle = || Message::Status {
        revision: 0,
        running: [None; 2],
    };
    control.write(&Record::new(first, idle())).await?;
    loop {
        let request = control.read().await?;
        if !hub.trusted(cert) {
            return Err("forgotten; pair again".into());
        }
        let message = match request.message {
            Message::GetOwnership {} | Message::Release {} => hub.status(c),
            Message::GetState {} => idle(),
            Message::Capabilities { .. } => {
                let desktop = if let Ok(mut available) = ports.try_lock() {
                    Some(desktop_routes(&mut available).await)
                } else {
                    None
                };
                Message::Capabilities { desktop }
            }
            Message::Unpair {} => {
                hub.forget(cert).await?;
                return Ok(());
            }
            Message::Acquire {
                expected_generation,
            } => {
                let lease = hub.acquire(cert, c, expected_generation)?;
                if matches!(lease, Message::Ownership { owned: true, .. }) {
                    match own_audio(c, control, hub, ports, request.request_id, lease).await? {
                        Exit::Released(id) => {
                            control.write(&Record::new(id, hub.status(c))).await?;
                            continue;
                        }
                        Exit::Unpaired => return Ok(()),
                    }
                } else {
                    lease
                }
            }
            _ => Message::Error {
                code: Code::Unsupported,
            },
        };
        control
            .write(&Record::new(request.request_id, message))
            .await?;
    }
}

/// Holds the audio for this phone from the granted `lease` until it lets go.
async fn own_audio(
    c: &quinn::Connection,
    control: &mut Control,
    hub: &Arc<Hub>,
    ports: &tokio::sync::Mutex<Ports>,
    request_id: u32,
    lease: Message,
) -> transport::Result<Exit> {
    let cancelled = || -> transport::Result<Exit> { Err("cancelled acquisition".into()) };
    let mut audio = tokio::select! {
        audio = ports.lock() => audio,
        _ = c.closed() => return cancelled(),
    };
    if c.close_reason().is_some() {
        return cancelled();
    }
    control.write(&Record::new(request_id, lease)).await?;
    let result = crate::stream::run(c, control, &mut audio, hub).await;
    audio.reset.store(true, Ordering::Release);
    if audio.capture.is_some() {
        let _ = capture_active(&audio, false).await;
    }
    hub.release(c);
    result
}

pub fn available_suppression() -> Vec<Suppression> {
    let mut algorithms = vec![Suppression::None, Suppression::Rnnoise];
    if crate::audio::voice::deep_filter_model().is_some() {
        algorithms.push(Suppression::DeepFilterNet);
    }
    if let Some(fastenhancer) = crate::audio::voice::available_fastenhancer() {
        algorithms.push(fastenhancer);
    }
    algorithms
}

async fn pair(
    c: &quinn::Connection,
    control: &mut Control,
    hub: &Arc<Hub>,
    request: Record,
    cert: Vec<u8>,
) -> transport::Result<()> {
    let request_id = request.request_id;
    let Message::PairRequest {
        id,
        name,
        commitment,
    } = request.message
    else {
        return Err("not a pairing request".into());
    };
    if id == DeviceId::default() {
        return Err("invalid pairing request".into());
    }
    let _permit = hub.begin_pairing()?;
    let (nonce, phone_nonce) = exchange_nonces(control, request_id, commitment).await?;
    let who = format!("\"{name}\" ({})", phone_id(&cert));
    info!("{who} asks to pair from {}", c.remote_address().ip());
    let code =
        litz_core::session::verification_code(&cert, &hub.certificate(), &phone_nonce, &nonce);
    let replaces = if hub.trusted(&cert) {
        None
    } else {
        hub.replacement()
    };
    let prompt = crate::approval::Request {
        name: &name,
        address: c.remote_address().ip(),
        code: &code,
        replaces: replaces
            .as_ref()
            .map(|(_, name, seen)| (name.as_str(), *seen)),
    };
    let allowed = crate::approval::approve(&prompt, async {
        c.closed().await;
    })
    .await;
    if c.close_reason().is_some() {
        info!("{who} cancelled pairing");
        return Err("pairing cancelled".into());
    }
    let replaced = replaces.map(|(cert, ..)| cert);
    let outcome = settle(hub, &cert, &name, &who, replaced, allowed).await;
    control
        .write(&Record::new(
            request_id,
            Message::PairResult { id, outcome },
        ))
        .await?;
    control.send.finish()?;
    let _ = tokio::time::timeout(Duration::from_secs(2), control.send.stopped()).await;
    if outcome == PairOutcome::Accepted {
        Ok(())
    } else {
        Err("pairing declined".into())
    }
}

/// Saves the phone if the person allowed it. `replaced` is the phone it
/// takes the place of when every slot is in use.
async fn settle(
    hub: &Arc<Hub>,
    cert: &[u8],
    name: &str,
    who: &str,
    replaced: Option<Vec<u8>>,
    answer: Option<Answer>,
) -> PairOutcome {
    let refused = if replaced.is_some() {
        PairOutcome::Full
    } else {
        PairOutcome::Declined
    };
    match answer {
        None => {
            warning!("could not ask whether to pair {who}: no prompt can be shown");
            PairOutcome::Unavailable
        }
        Some(Answer::Unanswered) => {
            info!("nobody answered whether to pair {who}");
            refused
        }
        Some(Answer::Declined) => {
            info!("declined {who}");
            refused
        }
        Some(Answer::Allowed) => match hub.approve(cert, name, replaced).await {
            Ok(()) => {
                info!("paired {who}");
                PairOutcome::Accepted
            }
            Err(error) => {
                warning!("could not save approved phone \"{name}\": {error}");
                PairOutcome::Cancelled
            }
        },
    }
}

/// Sends this computer's nonce and checks the phone's reveal against the
/// commitment it sent first. Returns (ours, the phone's).
async fn exchange_nonces(
    control: &mut Control,
    request_id: u32,
    commitment: [u8; 32],
) -> transport::Result<([u8; 32], [u8; 32])> {
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    control
        .write(&Record::new(request_id, Message::PairNonce { nonce }))
        .await?;
    let reveal = tokio::time::timeout(Duration::from_secs(10), control.read()).await??;
    let Message::PairReveal { nonce: phone_nonce } = reveal.message else {
        return Err("pairing reveal missing".into());
    };
    if litz_core::session::commitment(&phone_nonce) != commitment {
        return Err("pairing commitment mismatch".into());
    }
    Ok((nonce, phone_nonce))
}

/// An audio-thread operation that no longer borrows `Ports`, so the media
/// loop can keep running while it waits.
pub type Pending<T> = std::pin::Pin<Box<dyn Future<Output = transport::Result<T>> + Send>>;

/// Run one operation on the audio thread. A timed-out request keeps its
/// permit until the audio loop consumes it, which bounds PipeWire's otherwise
/// unbounded channel to one queued command.
fn command<T: Send + 'static>(
    ports: &Ports,
    operation: impl FnOnce(oneshot::Sender<T>) -> CaptureOperation + Send + 'static,
    timeout: Duration,
) -> Pending<T> {
    let commands = ports.commands.clone();
    let slots = ports.command_slots.clone();
    Box::pin(async move {
        let (tx, rx) = oneshot::channel();
        let permit = tokio::time::timeout(Duration::from_secs(2), slots.acquire_owned()).await??;
        commands
            .send((operation(tx), permit))
            .map_err(|_| "audio loop closed")?;
        Ok(tokio::time::timeout(timeout, rx).await??)
    })
}

pub fn capture_active(ports: &Ports, active: bool) -> Pending<()> {
    let present = ports.capture.is_some();
    let applied = command(
        ports,
        move |tx| CaptureOperation::Active(active, tx),
        Duration::from_secs(2),
    );
    Box::pin(async move {
        if !present {
            return Err("capture route unavailable".into());
        }
        if !applied.await? {
            return Err("capture activation failed".into());
        }
        Ok(())
    })
}

pub fn inventory(ports: &Ports) -> Pending<Vec<Endpoint>> {
    let listed = command(ports, CaptureOperation::Inventory, Duration::from_secs(3));
    Box::pin(async move { Ok(listed.await??) })
}

pub async fn desktop_routes(ports: &mut Ports) -> DesktopRoutes {
    let endpoints = listed(inventory(ports).await, Vec::new());
    remember_label(ports, &endpoints);
    routes(ports, endpoints)
}

pub fn find_endpoint<'a>(endpoints: &'a [Endpoint], name: &str) -> Option<&'a Endpoint> {
    endpoints.iter().find(|endpoint| endpoint.name == name)
}

pub fn remember_label(ports: &mut Ports, endpoints: &[Endpoint]) {
    if let Some(endpoint) = ports
        .route
        .output()
        .and_then(|name| find_endpoint(endpoints, name))
    {
        ports.label = Some(endpoint.label.clone());
    }
}

/// A slow or failed inventory keeps `last` rather than ending the session.
pub fn listed(inventory: transport::Result<Vec<Endpoint>>, last: Vec<Endpoint>) -> Vec<Endpoint> {
    inventory.unwrap_or_else(|error| {
        warning!("output inventory failed: {error}");
        last
    })
}

/// A chosen output that is gone stays listed so the phone can name it.
pub fn routes(ports: &Ports, mut endpoints: Vec<Endpoint>) -> DesktopRoutes {
    if let Some(name) = ports.route.output()
        && find_endpoint(&endpoints, name).is_none()
        && let Some(chosen) =
            Endpoint::new(name.to_owned(), ports.label.clone().unwrap_or_default())
    {
        endpoints.truncate(litz_core::protocol::MAX_ENDPOINTS - 1);
        endpoints.push(chosen);
    }
    DesktopRoutes {
        voice_runtime: None,
        platform: crate::audio::PLATFORM.into(),
        name: computer_name(),
        endpoints,
        effective: Some(ports.route.clone()),
        resolved: ports.output(),
        revision: ports.revision,
        voice: ports.voice,
        suppression_algorithms: available_suppression(),
        output: None,
    }
}

pub fn hold(ports: &Ports, hold: Option<Hold>) -> Pending<()> {
    command(
        ports,
        move |tx| CaptureOperation::Hold(hold, tx),
        Duration::from_secs(2),
    )
}

/// `None` when the audio thread could not play on `route`'s output, or
/// after it stopped playing with `route` `None`.
pub fn play_phone(ports: &Ports, route: Option<Route>) -> Pending<Option<PhonePort>> {
    command(
        ports,
        move |tx| CaptureOperation::Phone(route, tx),
        Duration::from_secs(3),
    )
}

/// `None` when the audio thread could not open `route`.
pub fn open_capture(ports: &Ports, route: Route) -> Pending<Option<CaptureRoute>> {
    command(
        ports,
        move |tx| CaptureOperation::Route(route, tx),
        Duration::from_secs(3),
    )
}

pub fn install_capture(ports: &mut Ports, route: Route, next: CaptureRoute) {
    ports.capture = Some(next);
    ports.route = route;
}

#[cfg(test)]
mod tests {
    use super::*;
    use litz_core::session::Trust;

    fn ports() -> transport::Result<Ports> {
        #[cfg(target_os = "linux")]
        let commands = crate::audio::CommandSender::PipeWire(pipewire::channel::channel().0);
        #[cfg(windows)]
        let commands = crate::audio::CommandSender::channel().0;
        Ok(Ports {
            mic: litz_core::pcm::channel().0,
            mic_available: Arc::default(),
            capture: None,
            demand: rtrb::RingBuffer::new(1).1,
            wake: Wake::try_new()?,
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

    fn id() -> (Vec<u8>, Vec<u8>) {
        let identity = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
        (
            identity.cert.der().to_vec(),
            identity.signing_key.serialize_der(),
        )
    }

    #[tokio::test]
    async fn an_unknown_certificate_is_refused_and_a_paired_one_is_served() -> transport::Result<()>
    {
        let (cert, key) = id();
        let (phone, phone_key) = id();
        let (stranger, stranger_key) = id();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let paired = Trust::default()
            .approve(&phone, "Phone", now, None)
            .map_err(|_| "approve")?;
        let hub = Hub::new(
            Arc::new(std::sync::Mutex::new(Identity {
                registry_version: 1,
                certificate: cert.clone(),
                private_key: key.clone(),
                trust: paired,
                bind: "127.0.0.1:0".parse()?,
            })),
            PathBuf::from("never-written"),
        );
        let ports = Arc::new(tokio::sync::Mutex::new(ports()?));
        let server = transport::server_endpoint(
            transport::server(cert.clone(), key)?,
            "127.0.0.1:0".parse()?,
        )?;
        let address = server.local_addr()?;
        let listener = tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                let (hub, ports) = (hub.clone(), ports.clone());
                tokio::spawn(async move {
                    if let Ok(c) = incoming.await {
                        let _ = serve_connection(&c, &hub, &ports).await;
                    }
                });
            }
        });
        let first_reply = |certificate: Vec<u8>, key: Vec<u8>| {
            let desktop = cert.clone();
            async move {
                let mut client = transport::client_endpoint("127.0.0.1:0".parse()?)?;
                client.set_default_client_config(transport::client(desktop, certificate, key)?);
                let connection = client.connect(address, "litz.local")?.await?;
                let mut control = Control::new(connection.open_bi().await?);
                control.write(&Record::new(1, Message::GetState {})).await?;
                let reply = tokio::time::timeout(Duration::from_secs(5), control.read()).await??;
                Ok::<_, transport::Error>(reply.message)
            }
        };
        assert!(matches!(
            first_reply(stranger, stranger_key).await?,
            Message::Error {
                code: Code::Unauthorized
            }
        ));
        assert!(matches!(
            first_reply(phone, phone_key).await?,
            Message::Status { .. }
        ));
        listener.abort();
        Ok(())
    }
}
