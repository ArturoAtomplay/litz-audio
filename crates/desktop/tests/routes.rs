//! Real agent + private sound server, no hardware or global routing changes.
#![cfg(target_os = "linux")]
use litz_core::{
    protocol::{Code, Config, DeviceId, Message, Record, Route, Stream},
    transport::{self, Control},
};
use std::{
    fs,
    io::Write,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Fixture {
    children: Vec<Child>,
    daemon_input: Option<std::process::ChildStdin>,
    prompts: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,
    directory: std::path::PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.daemon_input = None;
        for child in self.children.iter_mut().rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(entries) = fs::read_dir(&self.directory) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| !t.is_dir()) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let state = self.directory.join("litz");
        for file in ["identity.json", "settings.json", "agent.lock"] {
            let _ = fs::remove_file(state.join(file));
        }
        let _ = fs::remove_dir(state);
        let _ = fs::remove_dir(&self.directory);
    }
}
async fn rpc(control: &mut Control, id: u32, message: Message) -> Message {
    control.write(&Record::new(id, message)).await.unwrap();
    let response = loop {
        let response = tokio::time::timeout(Duration::from_secs(5), control.read())
            .await
            .unwrap()
            .unwrap();
        if response.request_id == 0 && matches!(response.message, Message::Capabilities { .. }) {
            continue;
        }
        break response;
    };
    assert_eq!(response.request_id, id);
    response.message
}
async fn enroll(connection: &quinn::Connection, fixture: &mut Fixture) {
    let mut control = Control::new(connection.open_bi().await.unwrap());
    let id = [42; 16];
    let nonce = [5; 32];
    control
        .write(&Record::new(
            1,
            Message::PairRequest {
                id: DeviceId(id),
                name: "Test phone".into(),
                commitment: litz_core::session::commitment(&nonce),
            },
        ))
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), control.read())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(reply.message, Message::PairNonce { .. }));
    control
        .write(&Record::new(1, Message::PairReveal { nonce }))
        .await
        .unwrap();
    // Without a session bus the daemon asks on stdin; answer once it asks.
    // The result arrives only after the person approves, mirroring a phone.
    let prompts = fixture.prompts.as_mut().expect("daemon stderr");
    tokio::time::timeout(Duration::from_secs(10), prompts.recv())
        .await
        .expect("pairing prompt")
        .expect("daemon stderr open");
    fixture
        .daemon_input
        .as_mut()
        .expect("daemon stdin")
        .write_all(b"y\n")
        .unwrap();
    fixture.daemon_input.as_mut().unwrap().flush().unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), control.read())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        reply.message,
        Message::PairResult {
            id,
            outcome: litz_core::protocol::PairOutcome::Accepted,
        } if id == DeviceId([42; 16])
    ));
}

/// Echoes the daemon's stderr and reports each approval question it asks.
fn watch_prompts(
    mut stderr: std::process::ChildStderr,
) -> tokio::sync::mpsc::UnboundedReceiver<()> {
    use std::io::Read;
    let (prompted, prompts) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut seen = String::new();
        let mut chunk = [0; 4096];
        while let Ok(read @ 1..) = stderr.read(&mut chunk) {
            let _ = std::io::stderr().write_all(&chunk[..read]);
            seen.push_str(&String::from_utf8_lossy(&chunk[..read]));
            while let Some(end) = seen.find("[y/N]") {
                seen.drain(..end + 5);
                let _ = prompted.send(());
            }
        }
    });
    prompts
}

fn capabilities() -> Message {
    Message::Capabilities { desktop: None }
}

struct Agent {
    fixture: Fixture,
    daemon: usize,
    endpoint: quinn::Endpoint,
    address: std::net::SocketAddr,
    cert: Vec<u8>,
    directory: std::path::PathBuf,
    state: std::path::PathBuf,
}

enum Sound<'a> {
    PipeWire { config: &'a str, wireplumber: bool },
    Pulse { script: &'a str },
}

/// litzd confined to a test's private sound server, with its state under `state`.
fn litzd(runtime: &std::path::Path, state: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_litzd"));
    command
        // Keep the private fixture from advertising on the user's LAN.
        .env("LITZ_DISABLE_DISCOVERY", "1")
        .env("PATH", runtime)
        .env("XDG_STATE_HOME", state)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("PIPEWIRE_RUNTIME_DIR", runtime)
        .env("HOME", runtime)
        .env("XDG_CONFIG_HOME", runtime)
        .env_remove("PULSE_SERVER")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS");
    command
}

async fn exited(mut child: Child) -> std::process::Output {
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("litzd kept running");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    child.wait_with_output().unwrap()
}

async fn wait_for(path: &std::path::Path, server: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "private {server} did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn serve_sound(directory: &std::path::Path, sound: Sound<'_>) -> Vec<Child> {
    match sound {
        Sound::PipeWire {
            config: pipewire,
            wireplumber,
        } => {
            let config = directory.join("pipewire.conf");
            fs::write(&config, pipewire).unwrap();
            let mut children = vec![
                tool(directory, "pipewire")
                    .args(["-c", config.to_str().unwrap()])
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap(),
            ];
            wait_for(&directory.join("pipewire-0"), "PipeWire").await;
            if wireplumber {
                children.push(
                    tool(directory, "wireplumber")
                        .args(["-p", "policy"])
                        .env("XDG_STATE_HOME", directory)
                        .env("XDG_CONFIG_HOME", directory)
                        .env_remove("DBUS_SESSION_BUS_ADDRESS")
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap(),
                );
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            children
        }
        Sound::Pulse { script } => {
            let config = directory.join("default.pa");
            fs::write(&config, script).unwrap();
            let pulseaudio = tool(directory, "pulseaudio")
                .args(["-n", "--daemonize=no", "--exit-idle-time=-1", "-F"])
                .arg(&config)
                .env("XDG_CONFIG_HOME", directory)
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env_remove("DISPLAY")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            wait_for(&directory.join("pulse/native"), "PulseAudio").await;
            vec![pulseaudio]
        }
    }
}

/// Writes a fresh desktop identity bound to `address` and returns its
/// certificate.
fn write_identity(state: &std::path::Path, address: std::net::SocketAddr) -> Vec<u8> {
    use std::os::unix::fs::PermissionsExt;
    let desktop = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
    let cert = desktop.cert.der().to_vec();
    fs::create_dir(state).unwrap();
    fs::set_permissions(state, fs::Permissions::from_mode(0o700)).unwrap();
    let identity = serde_json::json!({"registry_version":1,
        "certificate":cert, "private_key":desktop.signing_key.serialize_der(),
        "bind":address, "trust":{"phones":[]}});
    let path = state.join("identity.json");
    fs::write(&path, identity.to_string()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    cert
}

/// A phone endpoint with its own new identity that trusts `desktop`.
fn phone_endpoint(desktop: &[u8]) -> quinn::Endpoint {
    let phone = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
    let mut endpoint = transport::client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(
        transport::client(
            desktop.to_vec(),
            phone.cert.der().to_vec(),
            phone.signing_key.serialize_der(),
        )
        .unwrap(),
    );
    endpoint
}

/// Starts a private sound server and the agent, and pairs one phone with it.
async fn start(name: &str, sound: Sound<'_>) -> Agent {
    let mut nonce = [0; 8];
    getrandom::fill(&mut nonce).unwrap();
    let directory =
        std::env::temp_dir().join(format!("litz-{name}-{:016x}", u64::from_ne_bytes(nonce)));
    fs::create_dir(&directory).unwrap();
    let mut fixture = Fixture {
        children: serve_sound(&directory, sound).await,
        daemon_input: None,
        prompts: None,
        directory: directory.clone(),
    };
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let state = directory.join("litz");
    let cert = write_identity(&state, address);
    fixture.children.push(
        litzd(&directory, &directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let daemon = fixture.children.len() - 1;
    fixture.daemon_input = fixture.children[daemon].stdin.take();
    fixture.prompts = Some(watch_prompts(
        fixture.children[daemon].stderr.take().unwrap(),
    ));
    let endpoint = phone_endpoint(&cert);
    tokio::time::sleep(Duration::from_millis(250)).await;
    let pairing_connection = tokio::time::timeout(
        Duration::from_secs(5),
        endpoint.connect(address, "litz.local").unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    enroll(&pairing_connection, &mut fixture).await;
    Agent {
        fixture,
        daemon,
        endpoint,
        address,
        cert,
        directory,
        state,
    }
}

fn mic(epoch: u32) -> Config {
    Config {
        stream: Stream::Mic,
        epoch: std::num::NonZeroU32::new(epoch).unwrap(),
    }
}

fn playback(epoch: u32) -> Config {
    Config {
        stream: Stream::Playback,
        epoch: std::num::NonZeroU32::new(epoch).unwrap(),
    }
}

fn chosen(name: &str) -> Route {
    Route::Mirror {
        name: Some(name.into()),
    }
}

fn apply(expected_revision: u64, route: Route) -> Message {
    Message::ApplySettings {
        expected_revision,
        route,
    }
}

fn acquire(expected_generation: Option<u64>) -> Message {
    Message::Acquire {
        expected_generation,
    }
}

fn stop(stream: Stream) -> Message {
    Message::Stop { stream }
}

/// The (revision, running) status the agent answers `message` with.
async fn status(control: &mut Control, id: u32, message: Message) -> (u64, [Option<Config>; 2]) {
    match rpc(control, id, message).await {
        Message::Status { revision, running } => (revision, running),
        other => panic!("expected a status, got {other:?}"),
    }
}

/// The code the agent refuses `message` with.
async fn refused(control: &mut Control, id: u32, message: Message) -> Code {
    match rpc(control, id, message).await {
        Message::Error { code } => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The (generation, owner, owned) the agent answers `message` with.
async fn ownership(
    control: &mut Control,
    id: u32,
    message: Message,
) -> (u64, Option<String>, bool) {
    match rpc(control, id, message).await {
        Message::Ownership {
            generation,
            owner,
            owned,
        } => (generation, owner, owned),
        other => panic!("expected the ownership, got {other:?}"),
    }
}

async fn routes(control: &mut Control, id: u32) -> litz_core::protocol::DesktopRoutes {
    match rpc(control, id, capabilities()).await {
        Message::Capabilities {
            desktop: Some(desktop),
        } => desktop,
        other => panic!("expected the routes, got {other:?}"),
    }
}

/// Waits for the agent to push routes that resolve to `resolved`. Any other
/// push means following the output stopped listening.
async fn followed(
    control: &mut Control,
    resolved: Option<&str>,
) -> litz_core::protocol::DesktopRoutes {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let record = tokio::time::timeout_at(deadline, control.read())
            .await
            .unwrap_or_else(|_| panic!("{resolved:?} was not followed"))
            .unwrap();
        assert_eq!(record.request_id, 0);
        let Message::Capabilities {
            desktop: Some(desktop),
        } = record.message
        else {
            panic!(
                "following the output stopped listening: {:?}",
                record.message
            );
        };
        if desktop.resolved.as_deref() == resolved {
            return desktop;
        }
    }
}

/// A sound-server tool aimed at the test's private server.
fn tool(directory: &std::path::Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env("XDG_RUNTIME_DIR", directory)
        .env("PIPEWIRE_RUNTIME_DIR", directory)
        .env("HOME", directory)
        .env_remove("PULSE_SERVER");
    command
}

/// Runs a tool against the private server and returns what it printed.
fn run(directory: &std::path::Path, program: &str, args: &[&str]) -> String {
    let output = tool(directory, program).args(args).output().unwrap();
    assert!(output.status.success(), "{program} {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn set_default(directory: &std::path::Path, key: &str, name: &str) {
    let value = serde_json::json!({ "name": name }).to_string();
    let args = ["-n", "default", "0", key, &value, "Spa:String:JSON"];
    run(directory, "pw-metadata", &args);
}

async fn dial(endpoint: &quinn::Endpoint, address: std::net::SocketAddr) -> quinn::Connection {
    endpoint
        .connect(address, "litz.local")
        .unwrap()
        .await
        .unwrap()
}

async fn connect(
    endpoint: &quinn::Endpoint,
    address: std::net::SocketAddr,
) -> (quinn::Connection, Control) {
    let connection = dial(endpoint, address).await;
    let control = Control::new(connection.open_bi().await.unwrap());
    (connection, control)
}

/// Writes a 400 Hz tone at a quarter of full scale to both channels of a
/// stereo player until it closes; Opus would remove a constant level.
fn play_tone(player: &mut Child) {
    let mut tone = player.stdin.take().unwrap();
    std::thread::spawn(move || {
        let frame: Vec<u8> = (0..480)
            .flat_map(|i| {
                let sample = 0.25 * (std::f32::consts::TAU * 400.0 * i as f32 / 48_000.0).sin();
                [sample.to_ne_bytes(), sample.to_ne_bytes()].concat()
            })
            .collect();
        while tone.write_all(&frame).is_ok() {}
    });
}

const ROUTES: &str = r#"
context.properties = { core.daemon = true core.name = pipewire-0 }
context.spa-libs = { support.* = support/libspa-support audio.convert.* = audioconvert/libspa-audioconvert }
context.modules = [
 { name = libpipewire-module-protocol-native }
 { name = libpipewire-module-client-node }
 { name = libpipewire-module-adapter }
 { name = libpipewire-module-metadata }
 { name = libpipewire-module-access args = { access.force = unrestricted } }
]
context.objects = [
 { factory = metadata args = { metadata.name = default } }
 { factory = adapter args = { factory.name = support.null-audio-sink node.name = test.output.two node.description = "Second physical output" media.class = Audio/Sink audio.position = [ FL FR ] device.id = 2 node.virtual = false } }
 { factory = adapter args = { factory.name = support.null-audio-sink node.name = test.output node.description = "Test physical output" media.class = Audio/Sink audio.position = [ FL FR ] device.id = 1 node.virtual = false } }
 { factory = adapter args = { factory.name = support.null-audio-sink node.name = test.virtual node.description = "Virtual output" media.class = Audio/Sink audio.position = [ FL FR ] node.virtual = true } }
]
"#;

fn private_routes() -> Sound<'static> {
    Sound::PipeWire {
        config: ROUTES,
        wireplumber: false,
    }
}

/// A phone that owns the agent's audio.
async fn owner(agent: &Agent) -> (quinn::Connection, Control) {
    let (connection, mut control) = connect(&agent.endpoint, agent.address).await;
    status(&mut control, 1, Message::GetState {}).await;
    assert!(ownership(&mut control, 2, acquire(None)).await.2);
    (connection, control)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire executable; run in nix develop"]
async fn routes_are_revision_checked_saved_and_do_not_restart_the_agent() {
    let agent = start("routes", private_routes()).await;
    let (_connection, mut control) = owner(&agent).await;
    let microphone = mic(1);
    let started = status(&mut control, 3, Message::Start(microphone)).await;
    assert_eq!(started.1, [Some(microphone), None]);

    let inventory = routes(&mut control, 4).await;
    assert!(
        inventory
            .endpoints
            .iter()
            .any(|e| e.name == "test.output" && e.label == "Test physical output")
    );
    let mut names: Vec<_> = inventory
        .endpoints
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["test.output", "test.output.two", "test.virtual"]);
    assert_eq!(inventory.effective, Some(Route::Mirror { name: None }));
    assert_eq!(inventory.resolved, None);

    let output = chosen("test.output");
    let applied = status(&mut control, 5, apply(0, output.clone())).await;
    assert_eq!(applied, (1, [Some(microphone), None]));
    let stale = refused(&mut control, 6, apply(0, chosen("test.output.two"))).await;
    assert_eq!(stale, Code::RevisionConflict);
    let ours = refused(&mut control, 7, apply(1, chosen("litz.microphone"))).await;
    assert_eq!(ours, Code::RouteConflict);
    let inventory = routes(&mut control, 8).await;
    assert_eq!((inventory.effective, inventory.revision), (Some(output), 1));
    let two = chosen("test.output.two");
    let applied = status(&mut control, 9, apply(1, two.clone())).await;
    assert_eq!(applied, (2, [Some(microphone), None]));
    assert_eq!(routes(&mut control, 10).await.effective, Some(two));

    let listening = playback(1);
    let started = status(&mut control, 11, Message::Start(listening)).await;
    assert_eq!(started.1, [Some(microphone), Some(listening)]);
    let busy = refused(&mut control, 12, apply(2, chosen("test.output"))).await;
    assert_eq!(busy, Code::RouteConflict);
    let stopped = status(&mut control, 13, stop(Stream::Playback)).await;
    assert_eq!(stopped, (2, [Some(microphone), None]));

    let voice = litz_core::protocol::VoiceSettings {
        suppression: litz_core::protocol::Suppression::Rnnoise,
        ..Default::default()
    };
    let apply_voice = |expected_revision| Message::ApplyVoice {
        expected_revision,
        voice,
    };
    let applied = status(&mut control, 14, apply_voice(2)).await;
    assert_eq!(applied, (3, [Some(microphone), None]));
    let stale = refused(&mut control, 15, apply_voice(2)).await;
    assert_eq!(stale, Code::RevisionConflict);

    let settings = fs::read(agent.state.join("settings.json")).unwrap();
    let persisted: serde_json::Value = serde_json::from_slice(&settings).unwrap();
    assert_eq!(persisted["revision"], 3);
    assert_eq!(persisted["route"]["Mirror"]["name"], "test.output.two");
    let mut fixture = agent.fixture;
    assert!(
        fixture.children[agent.daemon].try_wait().unwrap().is_none(),
        "agent exited during routing"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire executable; run in nix develop"]
async fn the_followed_default_output_is_reported_while_listening() {
    let agent = start("default", private_routes()).await;
    let (_connection, mut control) = owner(&agent).await;
    let set_default = |name| set_default(&agent.directory, "default.audio.sink", name);
    set_default("test.output");
    let microphone = mic(1);
    let listening = playback(1);
    status(&mut control, 3, Message::Start(microphone)).await;
    let started = status(&mut control, 4, Message::Start(listening)).await;
    assert_eq!(started.1, [Some(microphone), Some(listening)]);
    for (name, resolved) in [
        ("test.output.two", Some("test.output.two")),
        ("missing.output", None),
        ("test.output", Some("test.output")),
    ] {
        set_default(name);
        let desktop = followed(&mut control, resolved).await;
        assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
        assert_eq!(
            desktop.revision, 0,
            "following an output is not a settings change"
        );
        let state_now = status(&mut control, 5, Message::GetState {}).await;
        assert_eq!(state_now.1, [Some(microphone), Some(listening)]);
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire executable; run in nix develop"]
async fn a_second_phone_takes_over_only_with_the_current_generation() {
    let Agent {
        mut fixture,
        endpoint,
        address,
        cert,
        state,
        ..
    } = start("handoff", private_routes()).await;
    let (connection, mut control) = connect(&endpoint, address).await;
    status(&mut control, 1, Message::GetState {}).await;
    assert!(ownership(&mut control, 1, acquire(None)).await.2);
    let microphone = mic(1);
    status(&mut control, 2, Message::Start(microphone)).await;

    let other_endpoint = phone_endpoint(&cert);
    // Avoid fixture bursts hitting the production handshake admission limit.
    tokio::time::sleep(Duration::from_secs(1)).await;
    enroll(&dial(&other_endpoint, address).await, &mut fixture).await;
    let (other, mut other_control) = connect(&other_endpoint, address).await;
    status(&mut other_control, 1, Message::GetState {}).await;
    let (generation, owner, owned) =
        ownership(&mut other_control, 1, Message::GetOwnership {}).await;
    assert!(!owned && owner.is_some());
    assert!(!ownership(&mut other_control, 2, acquire(None)).await.2);
    assert!(
        !ownership(&mut other_control, 3, acquire(Some(generation - 1)))
            .await
            .2
    );
    let state_now = status(&mut control, 3, Message::GetState {}).await;
    assert_eq!(state_now.1, [Some(microphone), None]);
    assert!(
        ownership(&mut other_control, 4, acquire(Some(generation)))
            .await
            .2
    );
    let started = status(&mut other_control, 5, Message::Start(microphone)).await;
    assert_eq!(started.1, [Some(microphone), None]);
    let closed = tokio::time::timeout(Duration::from_secs(3), connection.closed())
        .await
        .unwrap();
    assert!(
        matches!(closed, quinn::ConnectionError::ApplicationClosed(close) if close.error_code == quinn::VarInt::from_u32(0x20))
    );
    let (_, owner, owned) = ownership(&mut other_control, 6, Message::Release {}).await;
    assert!(owner.is_none() && !owned);

    let (_reconnected, mut reconnected_control) = connect(&endpoint, address).await;
    let idle = status(&mut reconnected_control, 1, Message::GetState {}).await;
    assert_eq!(idle.1, [None, None]);
    other_control
        .write(&Record::new(7, Message::Unpair {}))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), other.closed())
        .await
        .unwrap();
    let identity: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("identity.json")).unwrap()).unwrap();
    assert_eq!(identity["trust"]["phones"].as_array().unwrap().len(), 1);
    let (_revoked, mut revoked_control) = connect(&other_endpoint, address).await;
    let revoked = refused(&mut revoked_control, 1, Message::GetState {}).await;
    assert_eq!(revoked, Code::Unauthorized);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire executable; run in nix develop"]
async fn forgetting_a_phone_from_the_command_line_disconnects_it() {
    let agent = start("forget", private_routes()).await;
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_litzd"))
            .args(args)
            .env("XDG_STATE_HOME", &agent.directory)
            .env("XDG_RUNTIME_DIR", &agent.directory)
            .output()
            .unwrap()
    };
    let (connection, _control) = owner(&agent).await;
    assert!(String::from_utf8_lossy(&cli(&["devices"]).stdout).contains("Test phone"));
    let forget = cli(&["forget", "Test phone"]);
    assert!(forget.status.success(), "{forget:?}");
    tokio::time::timeout(Duration::from_secs(3), connection.closed())
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&cli(&["devices"]).stdout).contains("No phones are paired"));
}

const SESSION: &str = r#"
context.properties = { core.daemon = true core.name = pipewire-0 }
context.spa-libs = { support.* = support/libspa-support audio.convert.* = audioconvert/libspa-audioconvert }
context.modules = [
 { name = libpipewire-module-protocol-native }
 { name = libpipewire-module-metadata }
 { name = libpipewire-module-spa-node-factory }
 { name = libpipewire-module-client-node }
 { name = libpipewire-module-client-device }
 { name = libpipewire-module-access args = { access.force = unrestricted } }
 { name = libpipewire-module-adapter }
 { name = libpipewire-module-link-factory }
 { name = libpipewire-module-session-manager }
]
context.objects = [
 { factory = adapter args = { factory.name = support.null-audio-sink node.name = test.a media.class = Audio/Sink audio.position = [ FL FR ] device.id = 1 priority.session = 1000 } }
 { factory = adapter args = { factory.name = support.null-audio-sink node.name = test.b media.class = Audio/Sink audio.position = [ FL FR ] device.id = 2 priority.session = 900 } }
]
"#;

async fn longest_pause(connection: &quinn::Connection, window: Duration) -> Duration {
    let mut longest = Duration::ZERO;
    let mut last = Instant::now();
    let listened = Instant::now();
    while listened.elapsed() < window {
        connection.read_datagram().await.unwrap();
        longest = longest.max(last.elapsed());
        last = Instant::now();
    }
    longest
}

/// Waits for the agent to follow `resolved` and returns the longest pause
/// between captured packets around that change.
async fn longest_gap(
    connection: &quinn::Connection,
    control: &mut Control,
    resolved: Option<&str>,
) -> Duration {
    let mut last = Instant::now();
    let mut longest = Duration::ZERO;
    let mut settle = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => panic!("{resolved:?} was not followed"),
            _ = async { tokio::time::sleep_until(settle.unwrap()).await }, if settle.is_some() => {
                return longest;
            }
            record = control.read() => {
                let record = record.unwrap();
                assert_eq!(record.request_id, 0);
                let Message::Capabilities { desktop: Some(desktop) } = record.message else {
                    panic!("following the default output stopped listening: {:?}", record.message);
                };
                assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
                if desktop.resolved.as_deref() == resolved {
                    settle = Some(tokio::time::Instant::now() + Duration::from_millis(500));
                }
            }
            datagram = connection.read_datagram() => {
                datagram.unwrap();
                longest = longest.max(last.elapsed());
                last = Instant::now();
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire and wireplumber executables; run in nix develop"]
async fn the_default_output_is_followed_without_reopening_the_capture() {
    let session = Sound::PipeWire {
        config: SESSION,
        wireplumber: true,
    };
    let agent = start("follow", session).await;
    let directory = agent.directory.clone();
    let (connection, mut control) = owner(&agent).await;
    let desktop = routes(&mut control, 3).await;
    assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
    assert_eq!(desktop.resolved.as_deref(), Some("test.a"));
    let listening = playback(1);
    let started = status(&mut control, 4, Message::Start(listening)).await;
    assert_eq!(started.1, [None, Some(listening)]);
    let mut player = tool(&directory, "pw-cat")
        .args(["-p", "--raw", "--format", "f32"])
        .args(["-P", "{ node.linger = true }", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    play_tone(&mut player);
    let mut fixture = agent.fixture;
    fixture.children.push(player);

    connection.read_datagram().await.unwrap();
    let audio = longest_pause(&connection, Duration::from_secs(1)).await;
    assert!(
        audio < Duration::from_millis(60),
        "no steady audio: {audio:?}"
    );
    let switch = |name| set_default(&directory, "default.configured.audio.sink", name);
    let sink = |name: &str| {
        let props = format!(
            "{{ factory.name = support.null-audio-sink node.name = {name} media.class = Audio/Sink audio.position = [ FL FR ] object.linger = true priority.session = 2000 }}"
        );
        run(&directory, "pw-cli", &["create-node", "adapter", &props]);
    };
    let brief = |gap: Duration, change: &str| {
        assert!(
            gap < Duration::from_millis(150),
            "{change} paused audio {gap:?}"
        );
    };
    switch("test.b");
    brief(
        longest_gap(&connection, &mut control, Some("test.b")).await,
        "switching",
    );
    run(&directory, "pw-cli", &["destroy", "test.b"]);
    brief(
        longest_gap(&connection, &mut control, Some("test.a")).await,
        "removal",
    );
    sink("test.c");
    brief(
        longest_gap(&connection, &mut control, Some("test.c")).await,
        "a new output",
    );
    run(&directory, "pw-cli", &["destroy", "test.c"]);
    longest_gap(&connection, &mut control, Some("test.a")).await;
    run(&directory, "pw-cli", &["destroy", "test.a"]);
    longest_gap(&connection, &mut control, None).await;
    sink("test.d");
    longest_gap(&connection, &mut control, Some("test.d")).await;
    let state_now = status(&mut control, 5, Message::GetState {}).await;
    assert_eq!(state_now.1, [None, Some(listening)]);
    assert!(
        fixture.children[agent.daemon].try_wait().unwrap().is_none(),
        "agent exited while following the default output"
    );
    connection.close(0u8.into(), b"test complete");
}

const HOLD: &str = r#"
context.properties = { core.daemon = true core.name = pipewire-0 }
context.spa-libs = { support.* = support/libspa-support audio.convert.* = audioconvert/libspa-audioconvert }
context.modules = [
 { name = libpipewire-module-protocol-native }
 { name = libpipewire-module-metadata }
 { name = libpipewire-module-spa-node-factory }
 { name = libpipewire-module-client-node }
 { name = libpipewire-module-client-device }
 { name = libpipewire-module-access args = { access.force = unrestricted } }
 { name = libpipewire-module-adapter }
 { name = libpipewire-module-link-factory }
 { name = libpipewire-module-session-manager }
]
context.objects = [
 { factory = adapter args = { factory.name = support.null-audio-sink node.name = test.a media.class = Audio/Sink audio.position = [ FL FR ] priority.session = 1000 monitor.channel-volumes = true } }
]
"#;

/// The sink's mute and whether its volume reaches its monitor, from pw-dump.
fn sink_controls(directory: &std::path::Path, name: &str) -> (bool, bool) {
    let dump: serde_json::Value = serde_json::from_str(&run(directory, "pw-dump", &[])).unwrap();
    let props = dump
        .as_array()
        .unwrap()
        .iter()
        .find(|object| object["info"]["props"]["node.name"] == name)
        .map(|node| &node["info"]["params"]["Props"][0])
        .unwrap_or_else(|| panic!("{name} is not in the graph"));
    let params = props["params"].as_array().unwrap();
    let monitor = params
        .chunks(2)
        .find(|pair| pair[0] == "monitor.channel-volumes")
        .map(|pair| pair[1].as_bool().unwrap())
        .unwrap();
    (props["mute"].as_bool().unwrap(), monitor)
}

async fn until_controls(directory: &std::path::Path, wanted: (bool, bool), why: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while sink_controls(directory, "test.a") != wanted {
        assert!(
            Instant::now() < deadline,
            "{why}: {:?}",
            sink_controls(directory, "test.a")
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Asks for the routes until the listened output reports `wanted`.
async fn until_output(
    control: &mut Control,
    id: &mut u32,
    wanted: Option<litz_core::protocol::OutputState>,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        *id += 1;
        let output = routes(control, *id).await.output;
        if output == wanted {
            return;
        }
        assert!(Instant::now() < deadline, "the output stayed {output:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The level of what the phone hears over `window`.
async fn loudness(connection: &quinn::Connection, config: Config, window: Duration) -> f32 {
    use litz_core::media::receiver::{CHUNK, Receiver};
    let mut receiver = Receiver::try_new(config).unwrap();
    let origin = Instant::now();
    let mut chunk = [0.0; CHUNK * 2];
    let (mut energy, mut samples) = (0.0, 0);
    while origin.elapsed() < window {
        let packet = connection.read_datagram().await.unwrap();
        let now = origin.elapsed().as_secs_f64();
        receiver.push(&packet, now).unwrap();
        for _ in 0..litz_core::protocol::FRAME / CHUNK {
            receiver.render(now, &mut chunk).unwrap();
            if origin.elapsed() > window / 2 {
                energy += chunk.iter().map(|sample| sample * sample).sum::<f32>();
                samples += chunk.len();
            }
        }
    }
    (energy / samples.max(1) as f32).sqrt()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire and wireplumber executables; run in nix develop"]
async fn muting_the_computer_while_listening_keeps_the_audio_and_is_undone() {
    use litz_core::protocol::OutputState;
    let session = Sound::PipeWire {
        config: HOLD,
        wireplumber: true,
    };
    let agent = start("hold", session).await;
    let directory = agent.directory.clone();
    let (connection, mut control) = owner(&agent).await;
    let desktop = routes(&mut control, 3).await;
    assert_eq!(
        desktop.output, None,
        "the mute is reported only while listening"
    );
    let mut player = tool(&directory, "pw-cat")
        .args(["-p", "--raw", "--format", "f32"])
        .args(["-P", "{ node.linger = true }", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    play_tone(&mut player);
    let mut fixture = agent.fixture;
    fixture.children.push(player);
    let state = |muted, held| Some(OutputState { muted, held });
    let mut id = 10;

    let first = playback(1);
    status(&mut control, 4, Message::Start(first)).await;
    until_output(&mut control, &mut id, state(false, false)).await;
    assert_eq!(
        sink_controls(&directory, "test.a"),
        (false, true),
        "untouched"
    );
    let level = loudness(&connection, first, Duration::from_millis(600)).await;
    assert!(level > 0.1, "listening is silent: {level}");
    status(&mut control, 5, Message::MuteOutput { muted: true }).await;
    until_output(&mut control, &mut id, state(true, true)).await;
    until_controls(&directory, (true, false), "muting").await;
    let level = loudness(&connection, first, Duration::from_millis(600)).await;
    assert!(
        level > 0.1,
        "muting the computer silenced listening: {level}"
    );
    status(
        &mut control,
        6,
        Message::Stop {
            stream: Stream::Playback,
        },
    )
    .await;
    until_controls(&directory, (false, true), "stopping").await;

    let second = playback(2);
    status(&mut control, 7, Message::Start(second)).await;
    status(&mut control, 8, Message::MuteOutput { muted: true }).await;
    until_output(&mut control, &mut id, state(true, true)).await;
    let node = |mute: bool| format!("{{ mute: {mute} }}");
    run(
        &directory,
        "pw-cli",
        &["set-param", "test.a", "Props", &node(false)],
    );
    until_output(&mut control, &mut id, state(false, false)).await;
    run(
        &directory,
        "pw-cli",
        &["set-param", "test.a", "Props", &node(true)],
    );
    until_output(&mut control, &mut id, state(true, false)).await;
    status(
        &mut control,
        9,
        Message::Stop {
            stream: Stream::Playback,
        },
    )
    .await;
    until_controls(&directory, (true, true), "a mute the person set").await;
    run(
        &directory,
        "pw-cli",
        &["set-param", "test.a", "Props", &node(false)],
    );

    let third = playback(3);
    status(&mut control, 20, Message::Start(third)).await;
    status(&mut control, 21, Message::MuteOutput { muted: true }).await;
    until_controls(&directory, (true, false), "muting again").await;
    connection.close(0u8.into(), b"gone");
    until_controls(&directory, (false, true), "the phone leaving").await;

    let (connection, mut control) = connect(&agent.endpoint, agent.address).await;
    status(&mut control, 1, Message::GetState {}).await;
    assert!(ownership(&mut control, 2, acquire(None)).await.2);
    status(&mut control, 3, Message::Start(playback(4))).await;
    status(&mut control, 4, Message::MuteOutput { muted: true }).await;
    until_controls(&directory, (true, false), "muting before litzd stops").await;
    let daemon = &mut fixture.children[agent.daemon];
    let pid = daemon.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while daemon.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "litzd did not stop");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        sink_controls(&directory, "test.a"),
        (false, true),
        "litzd stopping"
    );
    drop(connection);
}
/// Sends a 400 Hz tone at a quarter of full scale as the phone's audio, in
/// real time, until `stop` is set.
fn send_tone(
    connection: quinn::Connection,
    config: Config,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    use litz_core::protocol::{FRAME, MAX_DATAGRAM};
    tokio::spawn(async move {
        let mut encoder = litz_core::media::codec::Encoder::try_new(config).unwrap();
        let mut packet = [0; MAX_DATAGRAM];
        let mut pcm = [0.0; FRAME * 2];
        let mut ticks = tokio::time::interval(Duration::from_millis(10));
        let mut phase = 0usize;
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            ticks.tick().await;
            for frame in pcm.as_chunks_mut::<2>().0 {
                let sample = 0.25 * (std::f32::consts::TAU * 400.0 * phase as f32 / 48_000.0).sin();
                *frame = [sample; 2];
                phase += 1;
            }
            let limit = connection.max_datagram_size().unwrap_or(0);
            let size = encoder.encode(&pcm, &mut packet, limit).unwrap();
            let _ = connection.send_datagram(packet[..size].to_vec().into());
        }
    })
}

/// The level of what `sink` plays over one second, recorded from its monitor.
fn sink_level(directory: &std::path::Path, sink: &str) -> f32 {
    let mut recorder = tool(directory, "pw-cat");
    recorder
        .args([
            "-r",
            "--raw",
            "--format",
            "f32",
            "--rate",
            "48000",
            "--channels",
            "2",
        ])
        .args([
            "--target",
            sink,
            "-P",
            "{ stream.capture.sink = true }",
            "-",
        ]);
    level(recorder)
}

/// The level `recorder` prints as raw stereo f32 over one second.
fn level(mut recorder: Command) -> f32 {
    let mut recorder = recorder.stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let _ = recorder.kill();
    let recorded = recorder.wait_with_output().unwrap().stdout;
    let samples: Vec<f32> = recorded
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_ne_bytes(*bytes))
        .collect();
    let tail = &samples[samples.len() / 2..];
    (tail.iter().map(|sample| sample * sample).sum::<f32>() / tail.len().max(1) as f32).sqrt()
}

fn phone_audio(epoch: u32) -> Config {
    Config {
        stream: Stream::Phone,
        epoch: std::num::NonZeroU32::new(epoch).unwrap(),
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire and wireplumber executables; run in nix develop"]
async fn the_phones_audio_plays_on_the_listened_output() {
    let session = Sound::PipeWire {
        config: HOLD,
        wireplumber: true,
    };
    let agent = start("phone-audio", session).await;
    let directory = agent.directory.clone();
    let (connection, mut control) = owner(&agent).await;
    let quiet = sink_level(&directory, "test.a");
    assert!(quiet < 0.01, "the output already plays: {quiet}");

    let phone = phone_audio(1);
    let started = status(&mut control, 3, Message::Start(phone)).await;
    assert_eq!(started.1, [None, Some(phone)]);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sender = send_tone(connection.clone(), phone, stop.clone());
    let level = tokio::task::spawn_blocking(move || sink_level(&directory, "test.a"))
        .await
        .unwrap();
    assert!(
        level > 0.1,
        "the phone is not heard on the computer: {level}"
    );
    assert_eq!(
        refused(&mut control, 4, Message::Start(playback(1))).await,
        Code::Busy,
        "only one listening direction runs"
    );

    let stopped = status(
        &mut control,
        5,
        Message::Stop {
            stream: Stream::Phone,
        },
    )
    .await;
    assert_eq!(stopped.1, [None, None]);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sender.await.unwrap();
    let nodes = run(&agent.directory, "pw-cli", &["ls", "Node"]);
    assert!(
        !nodes.contains("litz.phone"),
        "the phone's stream stayed: {nodes}"
    );
    let listening = playback(2);
    let started = status(&mut control, 6, Message::Start(listening)).await;
    assert_eq!(started.1, [None, Some(listening)]);

    status(
        &mut control,
        7,
        Message::Stop {
            stream: Stream::Playback,
        },
    )
    .await;
    status(&mut control, 8, Message::Start(phone_audio(3))).await;
    assert!(run(&agent.directory, "pw-cli", &["ls", "Node"]).contains("litz.phone"));
    connection.close(0u8.into(), b"gone");
    let deadline = Instant::now() + Duration::from_secs(5);
    while run(&agent.directory, "pw-cli", &["ls", "Node"]).contains("litz.phone") {
        assert!(
            Instant::now() < deadline,
            "the phone's stream outlived its phone"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(agent.fixture);
}

/// litzd left these behind when it was killed; it must replace them.
const PULSE: &str = r#"
load-module module-native-protocol-unix
load-module module-null-sink sink_name=test.a sink_properties='device.description="Output A" device.class=sound'
load-module module-null-sink sink_name=test.b sink_properties='device.description="Output B" device.class=sound'
load-module module-null-sink sink_name=test.virtual sink_properties='device.description="Virtual output"'
load-module module-null-sink sink_name=litz.microphone_sink format=float32le rate=48000 channels=1
load-module module-remap-source source_name=litz.microphone master=litz.microphone_sink.monitor channels=1
set-default-sink test.a
"#;

/// How many `kind` objects named `name` the private PulseAudio lists.
fn pulse_named(directory: &std::path::Path, kind: &str, name: &str) -> usize {
    run(directory, "pactl", &["list", "short", kind])
        .lines()
        .filter(|line| line.split('\t').nth(1) == Some(name))
        .count()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the pulseaudio executable; run in nix develop"]
async fn pulseaudio_carries_the_phone_voice_to_its_microphone() {
    let agent = start("pulse-voice", Sound::Pulse { script: PULSE }).await;
    let directory = agent.directory.clone();
    assert_eq!(pulse_named(&directory, "sources", "litz.microphone"), 1);
    assert_eq!(pulse_named(&directory, "sinks", "litz.microphone_sink"), 1);
    let (connection, mut control) = owner(&agent).await;
    let desktop = routes(&mut control, 3).await;
    assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
    assert_eq!(desktop.resolved.as_deref(), Some("test.a"));
    let mut names: Vec<_> = desktop.endpoints.iter().map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["test.a", "test.b", "test.virtual"]);
    assert!(desktop.endpoints.iter().any(|e| e.label == "Output A"));

    let microphone = mic(1);
    let started = status(&mut control, 4, Message::Start(microphone)).await;
    assert_eq!(started.1, [Some(microphone), None]);
    let mut recorder = tool(&directory, "parec")
        .args(["-d", "litz.microphone", "--raw", "--format=float32le"])
        .args(["--rate=48000", "--channels=1", "--latency-msec=20"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut recorded = recorder.stdout.take().unwrap();
    let heard = std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = vec![0; 48_000 * 4];
        recorded.read_exact(&mut bytes).unwrap();
        bytes
    });
    let mut encoder = litz_core::media::codec::Encoder::try_new(microphone).unwrap();
    let mut packet = [0; litz_core::protocol::MAX_DATAGRAM];
    let mut ticks = tokio::time::interval(Duration::from_millis(10));
    for frame in 0..200 {
        ticks.tick().await;
        let voice: Vec<f32> = (0..480)
            .map(|n| ((frame * 480 + n) as f32 * 0.13).sin() * 0.5)
            .collect();
        let size = encoder.encode(&voice, &mut packet, 1100).unwrap();
        connection
            .send_datagram(packet[..size].to_vec().into())
            .unwrap();
    }
    let heard = heard.join().unwrap();
    let _ = recorder.kill();
    let _ = recorder.wait();
    let loudest = heard
        .as_chunks::<4>()
        .0
        .iter()
        .map(|sample| f32::from_ne_bytes(*sample).abs())
        .fold(0.0, f32::max);
    assert!(
        loudest > 0.2,
        "the phone's voice did not reach litz.microphone: {loudest}"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the pulseaudio executable; run in nix develop"]
async fn pulseaudio_plays_the_phones_audio_on_the_listened_output() {
    let agent = start("pulse-phone", Sound::Pulse { script: PULSE }).await;
    let directory = agent.directory.clone();
    let (connection, mut control) = owner(&agent).await;
    let phone = phone_audio(1);
    let started = status(&mut control, 3, Message::Start(phone)).await;
    assert_eq!(started.1, [None, Some(phone)]);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sender = send_tone(connection.clone(), phone, stop.clone());
    let monitor = directory.clone();
    let heard = tokio::task::spawn_blocking(move || {
        // A null sink sleeps through its first default-latency block.
        (0..4).any(|_| {
            let mut recorder = tool(&monitor, "parec");
            recorder.args([
                "--raw",
                "--format=float32le",
                "--rate=48000",
                "--channels=2",
                "--device=test.a.monitor",
            ]);
            level(recorder) > 0.1
        })
    })
    .await
    .unwrap();
    assert!(heard, "the phone is not heard on the computer");
    let stopped = status(
        &mut control,
        4,
        Message::Stop {
            stream: Stream::Phone,
        },
    )
    .await;
    assert_eq!(stopped.1, [None, None]);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sender.await.unwrap();
    let inputs = run(&directory, "pactl", &["list", "short", "sink-inputs"]);
    assert!(
        inputs.trim().lines().count() <= 1,
        "the phone's stream stayed: {inputs}"
    );
    drop(agent.fixture);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the pulseaudio executable; run in nix develop"]
async fn pulseaudio_follows_the_default_output_while_listening() {
    let agent = start("pulse-follow", Sound::Pulse { script: PULSE }).await;
    let directory = agent.directory.clone();
    let pactl = |args: &[&str]| run(&directory, "pactl", args);
    let (connection, mut control) = owner(&agent).await;
    let listening = playback(1);
    let started = status(&mut control, 3, Message::Start(listening)).await;
    assert_eq!(started.1, [None, Some(listening)]);
    let mut player = tool(&directory, "pacat")
        .args([
            "--raw",
            "--format=float32le",
            "--rate=48000",
            "--channels=2",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    play_tone(&mut player);
    let mut fixture = agent.fixture;
    fixture.children.push(player);
    // A null sink sleeps through its first default-latency block (about two
    // seconds after the server starts) before it renders at the latency the
    // capture asks for, so the steady flow is measured from the first packet.
    tokio::time::timeout(Duration::from_secs(3), connection.read_datagram())
        .await
        .expect("no computer audio")
        .unwrap();
    let listened = Instant::now();
    let mut packets = 0;
    while listened.elapsed() < Duration::from_secs(1) {
        connection.read_datagram().await.unwrap();
        packets += 1;
    }
    assert!(packets > 50, "no computer audio: {packets} packets");

    pactl(&["set-default-sink", "test.b"]);
    followed(&mut control, Some("test.b")).await;
    let moved = Instant::now();
    connection.read_datagram().await.unwrap();
    assert!(moved.elapsed() < Duration::from_millis(150));
    let module = pactl(&["list", "short", "modules"])
        .lines()
        .find(|line| line.contains("sink_name=test.b"))
        .and_then(|line| line.split('\t').next().map(str::to_owned))
        .unwrap();
    pactl(&["unload-module", &module]);
    followed(&mut control, Some("test.a")).await;
    pactl(&["set-default-sink", "litz.microphone_sink"]);
    followed(&mut control, None).await;
    pactl(&["set-default-sink", "test.a"]);
    followed(&mut control, Some("test.a")).await;
    let state_now = status(&mut control, 4, Message::GetState {}).await;
    assert_eq!(state_now.1, [None, Some(listening)]);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the pulseaudio executable; run in nix develop"]
async fn pulseaudio_refuses_its_own_sink_and_leaves_nothing_behind() {
    let agent = start("pulse-own", Sound::Pulse { script: PULSE }).await;
    let directory = agent.directory.clone();
    let (connection, mut control) = owner(&agent).await;
    let ours = refused(&mut control, 3, apply(0, chosen("litz.microphone_sink"))).await;
    assert_eq!(ours, Code::RouteConflict);
    assert_eq!(
        status(&mut control, 4, apply(0, chosen("test.a"))).await.0,
        1
    );
    let desktop = routes(&mut control, 5).await;
    assert_eq!(desktop.effective, Some(chosen("test.a")));
    assert_eq!(desktop.resolved.as_deref(), Some("test.a"));

    connection.close(0u8.into(), b"test complete");
    let mut fixture = agent.fixture;
    let daemon = &mut fixture.children[agent.daemon];
    assert!(
        Command::new("kill")
            .arg(daemon.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while daemon.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "litzd ignored SIGTERM");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let modules = run(&directory, "pactl", &["list", "short", "modules"]);
    assert!(!modules.contains("litz."), "litzd left its devices behind");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the pulseaudio executable; run in nix develop"]
async fn a_second_litzd_leaves_the_running_microphone_alone() {
    let agent = start("pulse-second", Sound::Pulse { script: PULSE }).await;
    let modules = || run(&agent.directory, "pactl", &["list", "short", "modules"]);
    let before = modules();
    assert!(before.contains("litz.microphone"));
    let second = litzd(&agent.directory, &agent.directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exited(second).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("litzd is already running"));
    assert_eq!(modules(), before);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire executable; run in nix develop"]
async fn an_engine_that_cannot_listen_stops_litzd_with_its_cause() {
    use std::os::unix::fs::PermissionsExt;
    let agent = start("busy", private_routes()).await;
    let other = agent.directory.join("other");
    let state = other.join("litz");
    fs::create_dir_all(&state).unwrap();
    for directory in [&other, &state] {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::copy(
        agent.state.join("identity.json"),
        state.join("identity.json"),
    )
    .unwrap();
    let busy = litzd(&agent.directory, &other)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = exited(busy).await;
    for file in ["identity.json", "settings.json", "agent.lock"] {
        let _ = fs::remove_file(state.join(file));
    }
    let _ = fs::remove_dir(&state);
    let _ = fs::remove_dir(&other);
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("in use"), "{log}");
}
