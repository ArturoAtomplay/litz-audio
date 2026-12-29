use crate::Identity;
use crate::failure::Failure;
use litz_core::protocol::{MediaAction, Route, VoiceSettings};
use litz_core::transport::Result;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

mod connected;
mod media;
mod settings;
mod shared;
mod status;
mod supervisor;

// Only the types named in `Engine`'s exported signatures are re-exported;
// UniFFI registers the remaining record/enum types from their own modules.
pub use settings::Settings;
pub use status::StatusUpdate;

use shared::{Feed, Shared};
use status::Published;
use supervisor::{Supervisor, run};

pub(super) enum Command {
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
pub(super) struct Request {
    pub(super) command: Command,
    pub(super) reply: mpsc::SyncSender<StatusUpdate>,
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
    pub fn phone_audio(&self, pcm: &[u8]) {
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

#[cfg(test)]
mod tests {
    use super::connected::Connected;
    use super::connected::rpc::connect;
    use super::settings::Microphone;

    use super::settings::Listen;

    use super::status::RecoveryPolicy;
    use super::status::SessionState;

    use super::*;
    use litz_core::protocol::{Code, FRAME, Message, Record, Stream};
    use litz_core::transport::{self, Control};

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
        supervisor.remote_address()
    }

    #[tokio::test]
    async fn an_idle_connection_keeps_its_route_until_the_new_one_answers() -> Result<()> {
        let (identity, [wifi, usb]) = computer()?;
        let mut supervisor = Supervisor::new(identity, Shared::default());
        let first = connect(supervisor.identity(), supervisor.shared()).await?;
        supervisor.connected(first);
        supervisor.address(usb);
        assert_eq!(remote(&supervisor), Some(wifi));
        let result = supervisor
            .handoff_future()
            .ok_or("no handoff")?
            .as_mut()
            .await;
        supervisor.handed_off(result).await;
        assert_eq!(remote(&supervisor), Some(usb));
        assert!(!supervisor.has_handoff() && supervisor.error().is_none());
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
        assert!(connected.capture_lost());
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
        assert_eq!(connected.unanswered(), 0);
        assert!(connected.rpc_within(slow, short).await.is_err());
        let waited = tokio::time::timeout(Duration::from_millis(200), connected.event()).await;
        assert!(matches!(waited, Ok(Ok(()))));
        assert_eq!(connected.unanswered(), 0);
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
        connected.media_mut().settings_mut().mutes.computer = true;
        assert!(connected.start_stream(Stream::Playback).await?.is_ok());
        assert!(asked_to_mute(), "a listening start with the option on");
        Ok(())
    }

    #[test]
    fn the_phones_playback_reaches_the_computer_without_opening_a_device() -> Result<()> {
        const SINE: [i16; 8] = [-8000, -5657, 0, 5657, 8000, 5657, 0, -5657];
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
                let sample = SINE[i % 8];
                [sample.to_le_bytes(), sample.to_le_bytes()].concat()
            })
            .collect();
        engine.phone_audio(&tone);
        let packet = datagrams.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(&packet[2..4], &3u16.to_be_bytes(), "a Phone stream packet");
        let status = engine.stop().map_err(|e| format!("{e:?}"))?.status;
        assert!(!status.listening.running);
        std::thread::sleep(Duration::from_millis(100));
        while datagrams.try_recv().is_ok() {}
        engine.phone_audio(&vec![0; FRAME * 4]);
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
                microphone: Microphone {
                    enabled: mic,
                    ..Default::default()
                },
                listen,
                reconnect,
                ..Settings::default()
            };
            let status = engine.set(settings).unwrap().status;
            assert!(!status.microphone.running && !status.listening.running);
            assert!(status.error.is_some());
            if reconnect {
                assert_eq!(status.state, SessionState::Reconnecting);
                assert_eq!(status.recovery, RecoveryPolicy::Automatic);
            }
            let status = engine.stop().unwrap().status;
            assert!(!status.desired.microphone.enabled && status.desired.listen == Listen::Off);
            assert_eq!(status.state, SessionState::Idle);
        }
        engine.cancel();
        drop(engine);
    }
}
