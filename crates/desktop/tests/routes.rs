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
        // Only this test's exact files; never remove a user directory recursively.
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
        .env("LITZ_DISABLE_DISCOVERY", "1")
        // Keep the private fixture from advertising on the user's LAN.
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

/// Starts a private sound server and the agent, and pairs one phone with it.
async fn start(name: &str, sound: Sound<'_>) -> Agent {
    let mut nonce = [0; 8];
    getrandom::fill(&mut nonce).unwrap();
    let directory =
        std::env::temp_dir().join(format!("litz-{name}-{:016x}", u64::from_ne_bytes(nonce)));
    fs::create_dir(&directory).unwrap();
    let mut fixture = Fixture {
        children: vec![],
        daemon_input: None,
        prompts: None,
        directory: directory.clone(),
    };
    match sound {
        Sound::PipeWire {
            config: pipewire,
            wireplumber,
        } => {
            let config = directory.join("pipewire.conf");
            fs::write(&config, pipewire).unwrap();
            fixture.children.push(
                Command::new("pipewire")
                    .args(["-c", config.to_str().unwrap()])
                    .env("XDG_RUNTIME_DIR", &directory)
                    .env("PIPEWIRE_RUNTIME_DIR", &directory)
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap(),
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while !directory.join("pipewire-0").exists() {
                assert!(Instant::now() < deadline, "private PipeWire did not start");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if wireplumber {
                fixture.children.push(
                    Command::new("wireplumber")
                        .args(["-p", "policy"])
                        .env("XDG_RUNTIME_DIR", &directory)
                        .env("PIPEWIRE_RUNTIME_DIR", &directory)
                        .env("XDG_STATE_HOME", &directory)
                        .env("XDG_CONFIG_HOME", &directory)
                        .env_remove("DBUS_SESSION_BUS_ADDRESS")
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap(),
                );
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        }
        Sound::Pulse { script } => {
            let config = directory.join("default.pa");
            fs::write(&config, script).unwrap();
            fixture.children.push(
                Command::new("pulseaudio")
                    .args(["-n", "--daemonize=no", "--exit-idle-time=-1", "-F"])
                    .arg(&config)
                    .env("XDG_RUNTIME_DIR", &directory)
                    .env("HOME", &directory)
                    .env("XDG_CONFIG_HOME", &directory)
                    .env_remove("PULSE_SERVER")
                    .env_remove("DBUS_SESSION_BUS_ADDRESS")
                    .env_remove("DISPLAY")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while !directory.join("pulse/native").exists() {
                assert!(
                    Instant::now() < deadline,
                    "private PulseAudio did not start"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let desktop = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
    let phone = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
    let cert = desktop.cert.der().to_vec();
    let state = directory.join("litz");
    fs::create_dir(&state).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let identity = serde_json::json!({"registry_version":1,
        "certificate":cert, "private_key":desktop.signing_key.serialize_der(),
        "bind":address, "trust":{"phones":[]}});
    fs::write(state.join("identity.json"), identity.to_string()).unwrap();
    fs::set_permissions(
        state.join("identity.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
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
    let mut endpoint = transport::client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(
        transport::client(
            cert.clone(),
            phone.cert.der().to_vec(),
            phone.signing_key.serialize_der(),
        )
        .unwrap(),
    );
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

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire executable; run in nix develop"]
async fn live_routes_are_revision_checked_and_do_not_restart_the_agent() {
    let Agent {
        mut fixture,
        daemon,
        endpoint,
        address,
        cert,
        directory,
        state,
    } = start(
        "routes",
        Sound::PipeWire {
            config: ROUTES,
            wireplumber: false,
        },
    )
    .await;
    let cli_directory = fixture.directory.clone();
    let litzd = move |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_litzd"))
            .args(args)
            .env("XDG_STATE_HOME", &cli_directory)
            .env("XDG_RUNTIME_DIR", &cli_directory)
            .output()
            .unwrap()
    };
    let devices = litzd(&["devices"]);
    assert!(String::from_utf8_lossy(&devices.stdout).contains("Test phone"));
    let connection = endpoint
        .connect(address, "litz.local")
        .unwrap()
        .await
        .unwrap();
    let mut control = Control::new(connection.open_bi().await.unwrap());
    assert!(matches!(
        rpc(&mut control, 1, Message::GetState {}).await,
        Message::Status { .. }
    ));
    assert!(matches!(
        rpc(
            &mut control,
            2,
            Message::Acquire {
                expected_generation: None
            }
        )
        .await,
        Message::Ownership { owned: true, .. }
    ));
    let mic = Config {
        stream: Stream::Mic,
        epoch: 1,
    };
    assert!(matches!(
        rpc(&mut control, 2, Message::Start(mic)).await,
        Message::Status {
            running: [Some(_), None],
            ..
        }
    ));
    let Message::Capabilities {
        desktop: Some(inventory),
        ..
    } = rpc(&mut control, 3, capabilities()).await
    else {
        panic!("missing inventory")
    };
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
    names.sort();
    assert_eq!(names, ["test.output", "test.output.two", "test.virtual"]);
    assert_eq!(inventory.effective, Some(Route::Mirror { name: None }));
    assert_eq!(inventory.resolved, None);
    let route = Route::Mirror {
        name: Some("test.output".into()),
    };
    assert!(
        matches!(rpc(&mut control, 4, Message::ApplySettings { expected_revision: 0, route: route.clone() }).await, Message::Status { revision: 1, running: [Some(config), None] } if config == mic)
    );
    assert!(matches!(
        rpc(
            &mut control,
            5,
            Message::ApplySettings {
                expected_revision: 0,
                route: Route::PhoneOnly
            }
        )
        .await,
        Message::Error {
            code: Code::RevisionConflict
        }
    ));
    assert!(matches!(
        rpc(
            &mut control,
            6,
            Message::ApplySettings {
                expected_revision: 1,
                route: Route::Mirror {
                    name: Some("litz.microphone".into())
                }
            }
        )
        .await,
        Message::Error {
            code: Code::RouteConflict
        }
    ));
    let Message::Capabilities {
        desktop: Some(inventory),
        ..
    } = rpc(&mut control, 7, capabilities()).await
    else {
        panic!("missing actual route")
    };
    assert_eq!(inventory.effective, Some(route));
    assert_eq!(inventory.revision, 1);
    assert!(
        matches!(rpc(&mut control, 8, Message::ApplySettings { expected_revision: 1, route: Route::PhoneOnly }).await, Message::Status { revision: 2, running: [Some(config), None] } if config == mic)
    );
    let Message::Capabilities {
        desktop: Some(inventory),
        ..
    } = rpc(&mut control, 9, capabilities()).await
    else {
        panic!("missing phone sink route")
    };
    assert_eq!(inventory.effective, Some(Route::PhoneOnly));
    let playback = Config {
        stream: Stream::Playback,
        epoch: 1,
    };
    assert!(
        matches!(rpc(&mut control, 10, Message::Start(playback)).await, Message::Status { running: [Some(config),Some(other)], .. } if config == mic && other == playback)
    );
    assert!(matches!(
        rpc(
            &mut control,
            11,
            Message::ApplySettings {
                expected_revision: 2,
                route: Route::Mirror {
                    name: Some("test.output".into())
                }
            }
        )
        .await,
        Message::Error {
            code: Code::RouteConflict
        }
    ));
    assert!(
        matches!(rpc(&mut control, 12, Message::GetState {}).await, Message::Status { revision: 2, running: [Some(config),Some(other)] } if config == mic && other == playback)
    );
    assert!(
        matches!(rpc(&mut control, 13, Message::Stop { stream: Stream::Playback }).await, Message::Status { running: [Some(config),None], .. } if config == mic)
    );
    assert!(
        fixture.children[daemon].try_wait().unwrap().is_none(),
        "agent exited during routing"
    );
    let persisted: serde_json::Value =
        serde_json::from_slice(&fs::read(directory.join("litz/settings.json")).unwrap()).unwrap();
    assert_eq!(persisted["revision"], 2);
    assert_eq!(persisted["route"], "PhoneOnly");
    let settings = litz_core::protocol::VoiceSettings {
        suppression: litz_core::protocol::Suppression::Rnnoise,
        ..Default::default()
    };
    assert!(matches!(rpc(&mut control, 14, Message::ApplyVoice {
        expected_revision: 2, voice: settings,
    }).await, Message::Status { revision: 3, running: [Some(config), None] } if config == mic));
    assert!(matches!(
        rpc(
            &mut control,
            15,
            Message::ApplyVoice {
                expected_revision: 2,
                voice: settings,
            }
        )
        .await,
        Message::Error {
            code: Code::RevisionConflict
        }
    ));
    let set_default = |name: &str| {
        let value = serde_json::json!({"name": name}).to_string();
        assert!(
            Command::new("pw-metadata")
                .args([
                    "-n",
                    "default",
                    "0",
                    "default.audio.sink",
                    &value,
                    "Spa:String:JSON"
                ])
                .env("XDG_RUNTIME_DIR", &directory)
                .env("PIPEWIRE_RUNTIME_DIR", &directory)
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    };
    set_default("test.output");
    assert!(matches!(
        rpc(
            &mut control,
            16,
            Message::ApplySettings {
                expected_revision: 3,
                route: Route::Mirror { name: None }
            }
        )
        .await,
        Message::Status { revision: 4, .. }
    ));
    let playback = Config {
        stream: Stream::Playback,
        epoch: 2,
    };
    assert!(
        matches!(rpc(&mut control, 17, Message::Start(playback)).await, Message::Status { running: [Some(a), Some(b)], .. } if a == mic && b == playback)
    );
    set_default("test.output.two");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let record =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), control.read())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(record.request_id, 0);
        if let Message::Capabilities {
            desktop: Some(desktop),
            ..
        } = record.message
        {
            if desktop.resolved.as_deref() == Some("test.output.two") {
                assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
                assert_eq!(desktop.revision, 4);
                break;
            }
        } else {
            panic!("default output change stopped audio");
        }
    }
    assert!(
        matches!(rpc(&mut control, 18, Message::GetState {}).await, Message::Status { running: [Some(a), Some(b)], .. } if a == mic && b == playback)
    );
    for (name, resolved) in [
        ("missing.output", None),
        ("test.output", Some("test.output")),
    ] {
        set_default(name);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let record = tokio::time::timeout_at(deadline, control.read())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.request_id, 0);
            let Message::Capabilities {
                desktop: Some(desktop),
                ..
            } = record.message
            else {
                panic!("temporary default loss stopped audio");
            };
            if desktop.resolved.as_deref() == resolved {
                assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
                assert_eq!(desktop.revision, 4);
                break;
            }
        }
    }
    assert!(
        matches!(rpc(&mut control, 18, Message::GetState {}).await, Message::Status { running: [Some(a), Some(b)], .. } if a == mic && b == playback)
    );
    assert!(matches!(
        rpc(
            &mut control,
            19,
            Message::Stop {
                stream: Stream::Playback
            }
        )
        .await,
        Message::Status { .. }
    ));
    let second = rcgen::generate_simple_self_signed(vec!["litz.local".into()]).unwrap();
    let mut other_endpoint = transport::client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    other_endpoint.set_default_client_config(
        transport::client(
            cert,
            second.cert.der().to_vec(),
            second.signing_key.serialize_der(),
        )
        .unwrap(),
    );
    // Avoid fixture bursts hitting the production handshake admission limit.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let provisional = other_endpoint
        .connect(address, "litz.local")
        .unwrap()
        .await
        .unwrap();
    enroll(&provisional, &mut fixture).await;
    let other = other_endpoint
        .connect(address, "litz.local")
        .unwrap()
        .await
        .unwrap();
    let mut other_control = Control::new(other.open_bi().await.unwrap());
    assert!(matches!(
        rpc(&mut other_control, 1, Message::GetState {}).await,
        Message::Status { .. }
    ));
    let Message::Ownership {
        generation,
        owned: false,
        owner: Some(_),
    } = rpc(&mut other_control, 2, Message::GetOwnership {}).await
    else {
        panic!("owner missing")
    };
    assert!(matches!(
        rpc(
            &mut other_control,
            3,
            Message::Acquire {
                expected_generation: None
            }
        )
        .await,
        Message::Ownership { owned: false, .. }
    ));
    assert!(matches!(
        rpc(
            &mut other_control,
            4,
            Message::Acquire {
                expected_generation: Some(generation - 1)
            }
        )
        .await,
        Message::Ownership { owned: false, .. }
    ));
    assert!(matches!(
        rpc(&mut control, 14, Message::GetState {}).await,
        Message::Status {
            running: [Some(_), None],
            ..
        }
    ));
    assert!(matches!(
        rpc(
            &mut other_control,
            5,
            Message::Acquire {
                expected_generation: Some(generation)
            }
        )
        .await,
        Message::Ownership { owned: true, .. }
    ));
    assert!(matches!(
        rpc(&mut other_control, 6, Message::Start(mic)).await,
        Message::Status {
            running: [Some(_), None],
            ..
        }
    ));
    assert!(
        matches!(tokio::time::timeout(Duration::from_secs(3), connection.closed()).await.unwrap(), quinn::ConnectionError::ApplicationClosed(close) if close.error_code == quinn::VarInt::from_u32(0x20))
    );
    assert!(matches!(
        rpc(&mut other_control, 7, Message::Release {}).await,
        Message::Ownership {
            owner: None,
            owned: false,
            ..
        }
    ));
    let reconnected = endpoint
        .connect(address, "litz.local")
        .unwrap()
        .await
        .unwrap();
    let mut reconnected_control = Control::new(reconnected.open_bi().await.unwrap());
    assert!(matches!(
        rpc(&mut reconnected_control, 1, Message::GetState {}).await,
        Message::Status {
            running: [None, None],
            ..
        }
    ));
    other_control
        .write(&Record::new(8, Message::Unpair {}))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), other.closed())
        .await
        .unwrap();
    let persisted: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("identity.json")).unwrap()).unwrap();
    assert_eq!(persisted["trust"]["phones"].as_array().unwrap().len(), 1);
    let revoked = other_endpoint
        .connect(address, "litz.local")
        .unwrap()
        .await
        .unwrap();
    let mut revoked_control = Control::new(revoked.open_bi().await.unwrap());
    assert!(matches!(
        rpc(&mut revoked_control, 1, Message::GetState {}).await,
        Message::Error {
            code: Code::Unauthorized
        }
    ));
    let forget = litzd(&["forget", "Test phone"]);
    assert!(forget.status.success(), "{forget:?}");
    tokio::time::timeout(Duration::from_secs(3), reconnected.closed())
        .await
        .unwrap();
    let devices = litzd(&["devices"]);
    assert!(String::from_utf8_lossy(&devices.stdout).contains("No phones are paired"));
    connection.close(0u8.into(), b"test complete");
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

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires pipewire and wireplumber executables; run in nix develop"]
async fn the_default_output_is_followed_without_reopening_the_capture() {
    let agent = start(
        "follow",
        Sound::PipeWire {
            config: SESSION,
            wireplumber: true,
        },
    )
    .await;
    let directory = agent.directory.clone();
    let tool = |program: &str, args: &[&str]| {
        assert!(
            Command::new(program)
                .args(args)
                .env("XDG_RUNTIME_DIR", &directory)
                .env("PIPEWIRE_RUNTIME_DIR", &directory)
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    };
    let connection = agent
        .endpoint
        .connect(agent.address, "litz.local")
        .unwrap()
        .await
        .unwrap();
    let mut control = Control::new(connection.open_bi().await.unwrap());
    rpc(&mut control, 1, Message::GetState {}).await;
    rpc(
        &mut control,
        2,
        Message::Acquire {
            expected_generation: None,
        },
    )
    .await;
    let Message::Capabilities {
        desktop: Some(desktop),
    } = rpc(&mut control, 3, capabilities()).await
    else {
        panic!("missing routes")
    };
    assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
    assert_eq!(desktop.resolved.as_deref(), Some("test.a"));
    let playback = Config {
        stream: Stream::Playback,
        epoch: 1,
    };
    assert!(matches!(
        rpc(&mut control, 4, Message::Start(playback)).await,
        Message::Status {
            running: [None, Some(_)],
            ..
        }
    ));
    let mut player = Command::new("pw-cat")
        .args([
            "-p",
            "--raw",
            "--format",
            "f32",
            "-P",
            "{ node.linger = true }",
            "-",
        ])
        .env("XDG_RUNTIME_DIR", &directory)
        .env("PIPEWIRE_RUNTIME_DIR", &directory)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tone = player.stdin.take().unwrap();
    std::thread::spawn(move || {
        let frame: Vec<u8> = (0..480)
            .flat_map(|_| [0.25f32.to_ne_bytes(), 0.25f32.to_ne_bytes()].concat())
            .collect();
        while tone.write_all(&frame).is_ok() {}
    });
    let mut fixture = agent.fixture;
    fixture.children.push(player);

    // Waits for the agent to advertise `resolved`, then returns the longest
    // pause between captured packets around that change.
    async fn followed(
        connection: &quinn::Connection,
        control: &mut Control,
        resolved: Option<&str>,
    ) -> Duration {
        let mut last = Instant::now();
        let mut longest = Duration::ZERO;
        let mut reported = false;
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
                        reported = true;
                        settle = Some(tokio::time::Instant::now() + Duration::from_millis(500));
                    }
                }
                datagram = connection.read_datagram() => {
                    datagram.unwrap();
                    if reported || settle.is_none() {
                        longest = longest.max(last.elapsed());
                    }
                    last = Instant::now();
                }
            }
        }
    }
    let mut audio = Duration::ZERO;
    connection.read_datagram().await.unwrap();
    let mut last = Instant::now();
    let listened = Instant::now();
    while listened.elapsed() < Duration::from_secs(1) {
        connection.read_datagram().await.unwrap();
        audio = audio.max(last.elapsed());
        last = Instant::now();
    }
    assert!(
        audio < Duration::from_millis(60),
        "no steady audio: {audio:?}"
    );
    let switch = |name: &str| {
        let value = serde_json::json!({ "name": name }).to_string();
        tool(
            "pw-metadata",
            &[
                "-n",
                "default",
                "0",
                "default.configured.audio.sink",
                &value,
                "Spa:String:JSON",
            ],
        );
    };
    let sink = |name: &str| {
        let props = format!(
            "{{ factory.name = support.null-audio-sink node.name = {name} media.class = Audio/Sink audio.position = [ FL FR ] object.linger = true priority.session = 2000 }}"
        );
        tool("pw-cli", &["create-node", "adapter", &props]);
    };
    switch("test.b");
    let gap = followed(&connection, &mut control, Some("test.b")).await;
    assert!(
        gap < Duration::from_millis(150),
        "switching paused audio {gap:?}"
    );
    tool("pw-cli", &["destroy", "test.b"]);
    let gap = followed(&connection, &mut control, Some("test.a")).await;
    assert!(
        gap < Duration::from_millis(150),
        "removal paused audio {gap:?}"
    );
    sink("test.c");
    let gap = followed(&connection, &mut control, Some("test.c")).await;
    assert!(
        gap < Duration::from_millis(150),
        "a new output paused audio {gap:?}"
    );
    tool("pw-cli", &["destroy", "test.c"]);
    followed(&connection, &mut control, Some("test.a")).await;
    tool("pw-cli", &["destroy", "test.a"]);
    followed(&connection, &mut control, None).await;
    sink("test.d");
    followed(&connection, &mut control, Some("test.d")).await;
    assert!(matches!(
        rpc(&mut control, 5, Message::GetState {}).await,
        Message::Status {
            running: [None, Some(config)],
            ..
        } if config == playback
    ));
    assert!(
        fixture.children[agent.daemon].try_wait().unwrap().is_none(),
        "agent exited while following the default output"
    );
    connection.close(0u8.into(), b"test complete");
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

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the pulseaudio executable; run in nix develop"]
async fn pulseaudio_serves_the_microphone_and_follows_the_default_output() {
    let agent = start("pulse", Sound::Pulse { script: PULSE }).await;
    let directory = agent.directory.clone();
    let pactl = |args: &[&str]| {
        let output = Command::new("pactl")
            .args(args)
            .env("XDG_RUNTIME_DIR", &directory)
            .env("HOME", &directory)
            .env_remove("PULSE_SERVER")
            .output()
            .unwrap();
        assert!(output.status.success(), "pactl {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let named = |kind: &str, name: &str| {
        pactl(&["list", "short", kind])
            .lines()
            .filter(|line| line.split('\t').nth(1) == Some(name))
            .count()
    };
    assert_eq!(named("sources", "litz.microphone"), 1);
    assert_eq!(named("sinks", "litz.microphone_sink"), 1);

    let connection = agent
        .endpoint
        .connect(agent.address, "litz.local")
        .unwrap()
        .await
        .unwrap();
    let mut control = Control::new(connection.open_bi().await.unwrap());
    rpc(&mut control, 1, Message::GetState {}).await;
    rpc(
        &mut control,
        2,
        Message::Acquire {
            expected_generation: None,
        },
    )
    .await;
    let Message::Capabilities {
        desktop: Some(desktop),
    } = rpc(&mut control, 3, capabilities()).await
    else {
        panic!("missing routes")
    };
    assert_eq!(desktop.effective, Some(Route::Mirror { name: None }));
    assert_eq!(desktop.resolved.as_deref(), Some("test.a"));
    let mut names: Vec<_> = desktop.endpoints.iter().map(|e| e.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["test.a", "test.b", "test.virtual"]);
    assert!(desktop.endpoints.iter().any(|e| e.label == "Output A"));

    let mic = Config {
        stream: Stream::Mic,
        epoch: 1,
    };
    assert!(matches!(
        rpc(&mut control, 4, Message::Start(mic)).await,
        Message::Status {
            running: [Some(_), None],
            ..
        }
    ));
    let mut recorder = Command::new("parec")
        .args(["-d", "litz.microphone", "--raw", "--format=float32le"])
        .args(["--rate=48000", "--channels=1", "--latency-msec=20"])
        .env("XDG_RUNTIME_DIR", &directory)
        .env("HOME", &directory)
        .env_remove("PULSE_SERVER")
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
    let mut encoder = litz_core::media::codec::Encoder::try_new(mic).unwrap();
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

    let playback = Config {
        stream: Stream::Playback,
        epoch: 2,
    };
    assert!(matches!(
        rpc(&mut control, 5, Message::Start(playback)).await,
        Message::Status {
            running: [Some(_), Some(_)],
            ..
        }
    ));
    let mut player = Command::new("pacat")
        .args([
            "--raw",
            "--format=float32le",
            "--rate=48000",
            "--channels=2",
        ])
        .env("XDG_RUNTIME_DIR", &directory)
        .env("HOME", &directory)
        .env_remove("PULSE_SERVER")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tone = player.stdin.take().unwrap();
    std::thread::spawn(move || {
        let frame: Vec<u8> = (0..480)
            .flat_map(|_| [0.25f32.to_ne_bytes(), 0.25f32.to_ne_bytes()].concat())
            .collect();
        while tone.write_all(&frame).is_ok() {}
    });
    let mut fixture = agent.fixture;
    fixture.children.push(player);
    let listened = Instant::now();
    let mut packets = 0;
    while listened.elapsed() < Duration::from_secs(1) {
        connection.read_datagram().await.unwrap();
        packets += 1;
    }
    assert!(packets > 50, "no computer audio: {packets} packets");

    async fn pushed(control: &mut Control, resolved: Option<&str>) {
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
                panic!("following the default output stopped listening");
            };
            if desktop.resolved.as_deref() == resolved {
                return;
            }
        }
    }
    pactl(&["set-default-sink", "test.b"]);
    pushed(&mut control, Some("test.b")).await;
    let started = Instant::now();
    connection.read_datagram().await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(150));
    let module = pactl(&["list", "short", "modules"])
        .lines()
        .find(|line| line.contains("sink_name=test.b"))
        .and_then(|line| line.split('\t').next().map(str::to_owned))
        .unwrap();
    pactl(&["unload-module", &module]);
    pushed(&mut control, Some("test.a")).await;
    pactl(&["set-default-sink", "litz.microphone_sink"]);
    pushed(&mut control, None).await;
    pactl(&["set-default-sink", "test.a"]);
    pushed(&mut control, Some("test.a")).await;
    assert!(matches!(
        rpc(&mut control, 6, Message::GetState {}).await,
        Message::Status {
            running: [Some(_), Some(_)],
            ..
        }
    ));
    rpc(
        &mut control,
        7,
        Message::Stop {
            stream: Stream::Playback,
        },
    )
    .await;

    assert!(matches!(
        rpc(
            &mut control,
            8,
            Message::ApplySettings {
                expected_revision: 0,
                route: Route::PhoneOnly,
            }
        )
        .await,
        Message::Status { revision: 1, .. }
    ));
    assert_eq!(named("sinks", "litz.speaker"), 1);
    assert!(matches!(
        rpc(
            &mut control,
            9,
            Message::ApplySettings {
                expected_revision: 1,
                route: Route::PhoneOnly,
            }
        )
        .await,
        Message::Status { revision: 2, .. }
    ));
    assert_eq!(named("sinks", "litz.speaker"), 1);
    assert!(matches!(
        rpc(
            &mut control,
            10,
            Message::ApplySettings {
                expected_revision: 2,
                route: Route::Mirror {
                    name: Some("litz.microphone_sink".into())
                },
            }
        )
        .await,
        Message::Error {
            code: Code::RouteConflict
        }
    ));
    let chosen = Route::Mirror {
        name: Some("test.a".into()),
    };
    assert!(matches!(
        rpc(
            &mut control,
            11,
            Message::ApplySettings {
                expected_revision: 2,
                route: chosen.clone(),
            }
        )
        .await,
        Message::Status { revision: 3, .. }
    ));
    assert_eq!(named("sinks", "litz.speaker"), 0);
    let Message::Capabilities {
        desktop: Some(desktop),
    } = rpc(&mut control, 12, capabilities()).await
    else {
        panic!("missing routes")
    };
    assert_eq!(desktop.effective, Some(chosen));
    assert_eq!(desktop.resolved.as_deref(), Some("test.a"));

    connection.close(0u8.into(), b"test complete");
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
    assert!(
        !pactl(&["list", "short", "modules"]).contains("litz."),
        "litzd left its devices behind"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the pulseaudio executable; run in nix develop"]
async fn a_second_litzd_leaves_the_running_microphone_alone() {
    let agent = start("pulse-second", Sound::Pulse { script: PULSE }).await;
    let modules = || {
        let output = Command::new("pactl")
            .args(["list", "short", "modules"])
            .env("XDG_RUNTIME_DIR", &agent.directory)
            .env("HOME", &agent.directory)
            .env_remove("PULSE_SERVER")
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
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
    let agent = start(
        "busy",
        Sound::PipeWire {
            config: ROUTES,
            wireplumber: false,
        },
    )
    .await;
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
