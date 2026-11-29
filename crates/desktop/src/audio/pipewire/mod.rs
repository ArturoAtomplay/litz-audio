mod capture;
mod output;
mod phone;

use super::mic::{Backoff, Control, render};
use crate::log::{debug, error, warning};
use crate::server::{CaptureCommand, CaptureOperation, Demand, Ports};
use litz_core::pcm::{self, PcmConsumer};
use litz_core::protocol::Route;
use litz_core::wake::Wake;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub fn run(claim: &crate::server::Claim, tone: bool, route: Option<&Route>) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let stopped = Rc::new(Cell::new(false));
    let on_signal = || {
        let stopped = stopped.clone();
        let mainloop = mainloop.clone();
        move || {
            stopped.set(true);
            mainloop.quit();
        }
    };
    let _term = mainloop
        .loop_()
        .add_signal_local(pw::loop_::Signal::TERM, on_signal());
    let _int = mainloop
        .loop_()
        .add_signal_local(pw::loop_::Signal::INT, on_signal());
    let mut backoff = Backoff::default();
    while !stopped.get() {
        let started = Instant::now();
        let served = serve(claim, &mainloop, &stopped, tone, route);
        if stopped.get() {
            return served;
        }
        if let Err(error) = served {
            warning!("{error}");
        }
        if started.elapsed() >= Duration::from_secs(30) {
            backoff = Backoff::default();
        }
        let delay = backoff.next();
        warning!("recreating PipeWire source in {} ms", delay.as_millis());
        let timer = mainloop.loop_().add_timer({
            let mainloop = mainloop.clone();
            move |_| mainloop.quit()
        });
        timer.update_timer(Some(delay), None).into_result()?;
        mainloop.run();
    }
    Ok(())
}

fn serve(
    claim: &crate::server::Claim,
    mainloop: &pw::main_loop::MainLoopRc,
    stopped: &Rc<Cell<bool>>,
    tone: bool,
    route: Option<&Route>,
) -> Result<()> {
    let saved = crate::settings::load()?;
    let route = route
        .or(saved.route.as_ref())
        .cloned()
        .unwrap_or(Route::Mirror { name: None });
    let context = pw::context::ContextRc::new(mainloop, None)?;
    let core = context.connect_rc(None)?;
    let _core_listener = watch_core(&core, mainloop);
    let graph = Rc::new(capture::Graph::new(&core, mainloop)?);
    if let Some(name) = &saved.held_output {
        if let Err(error) = graph.restore_mute(name, &core, mainloop) {
            warning!("could not unmute {name}: {error}");
        }
        crate::settings::forget_held_output()?;
    }
    let wake = Wake::try_new()?;
    let (capture, opened) = capture::open(&core, &graph, &route, wake.clone())
        .inspect_err(|error| warning!("capture route unavailable: {error}"))
        .ok()
        .unzip();
    let (commands, operations) = pw::channel::channel::<CaptureCommand>();
    let _commands = operations.attach(
        mainloop.loop_(),
        answer(core.clone(), graph.clone(), capture, wake.clone()),
    );
    let (producer, consumer) = pcm::channel();
    let control = Arc::new(Control::default());
    let (demand, demands) = rtrb::RingBuffer::new(8);
    let ports = Ports {
        mic: producer,
        mic_available: Arc::new(AtomicBool::new(true)),
        capture: opened,
        demand: demands,
        wake: wake.clone(),
        reset: control.reset.clone(),
        label: saved.label_of(&route),
        route,
        outputs: graph.changes(),
        revision: saved.revision,
        voice: saved.voice,
        held_output: None,
        media_controls: true,
        commands: crate::audio::CommandSender::PipeWire(commands),
        command_slots: Arc::new(tokio::sync::Semaphore::new(1)),
    };
    let (failed, failure) = pw::channel::channel::<()>();
    let _failure = failure.attach(mainloop.loop_(), {
        let (mainloop, stopped) = (mainloop.clone(), stopped.clone());
        move |()| {
            stopped.set(true);
            mainloop.quit();
        }
    });
    let failed = move || {
        let _ = failed.send(());
    };
    let Started {
        network,
        fixture: _fixture,
        on_streaming,
    } = start(claim, ports, failed, tone)?;
    let microphone = Microphone::open(
        &core,
        mainloop,
        &control,
        consumer,
        demand,
        wake,
        on_streaming,
    )?;
    mainloop.run();
    drop(microphone);
    control.report();
    let finished = network.map_or(Ok(()), crate::server::Network::finish);
    graph.release(&core, mainloop);
    crate::settings::forget_held_output()?;
    finished
}

fn watch_core(core: &pw::core::CoreRc, mainloop: &pw::main_loop::MainLoopRc) -> pw::core::Listener {
    let mainloop = mainloop.clone();
    core.add_listener_local()
        .error(move |id, _, res, message| {
            // Route replacement can leave queued commands for a node the
            // server has already removed (ENOENT). That is not a lost core.
            if core_failure_requires_restart(id, res) {
                error!("PipeWire core error {res}: {message}");
                mainloop.quit();
            }
        })
        .register()
}

#[cfg(feature = "test-tone")]
type Fixture = Option<super::tone::Fixture>;
#[cfg(not(feature = "test-tone"))]
type Fixture = ();

struct Started {
    network: Option<crate::server::Network>,
    fixture: Fixture,
    /// Told whether the microphone streams.
    on_streaming: Box<dyn Fn(bool)>,
}

/// Starts serving phones, or with `tone` only the tone fixture.
fn start(
    claim: &crate::server::Claim,
    ports: Ports,
    failed: impl FnOnce() + Send + 'static,
    tone: bool,
) -> Result<Started> {
    #[cfg(feature = "test-tone")]
    if tone {
        let fixture = super::tone::Fixture::new(ports.mic, true);
        let control = fixture.control();
        return Ok(Started {
            network: None,
            fixture: Some(fixture),
            on_streaming: Box::new(move |on| control.set_streaming(on)),
        });
    }
    let _ = tone;
    Ok(Started {
        network: Some(crate::server::start(claim, ports, failed)?),
        fixture: Fixture::default(),
        on_streaming: Box::new(|_| {}),
    })
}

/// Answers the network side's audio commands on the PipeWire thread.
fn answer(
    core: pw::core::CoreRc,
    graph: Rc<capture::Graph>,
    capture: Option<capture::Capture>,
    wake: Wake,
) -> impl Fn(CaptureCommand) {
    let capture = RefCell::new(capture);
    let phone = RefCell::new(None);
    move |(operation, _permit)| match operation {
        CaptureOperation::Active(active, reply) => {
            let applied = capture
                .borrow()
                .as_ref()
                .is_some_and(|capture| capture.stream.set_active(active).is_ok());
            let _ = reply.send(applied);
        }
        CaptureOperation::Inventory(reply) => {
            let _ = reply.send(Ok(graph.endpoints()));
        }
        CaptureOperation::Route(route, reply) => {
            let opened = capture::open(&core, &graph, &route, wake.clone())
                .inspect_err(|error| warning!("capture route unavailable: {error}"))
                .ok()
                .map(|(next, opened)| {
                    capture.replace(Some(next));
                    opened
                });
            let _ = reply.send(opened);
        }
        CaptureOperation::Hold(hold, reply) => {
            graph.hold(hold);
            let _ = reply.send(());
        }
        CaptureOperation::Phone(route, reply) => {
            phone.replace(None);
            let opened = route.and_then(|route| {
                phone::Phone::open(&core, &route, wake.clone())
                    .inspect_err(|error| warning!("cannot play the phone: {error}"))
                    .ok()
            });
            let port = opened.map(|(stream, port)| {
                phone.replace(Some(stream));
                port
            });
            let _ = reply.send(port);
        }
    }
}

/// The virtual source recording apps see, fed from the phone's audio.
struct Microphone<'c> {
    // Listeners must be dropped before the stream they were registered on.
    _state: pw::stream::StreamListener<()>,
    _process: pw::stream::StreamListener<PcmConsumer>,
    stream: pw::stream::StreamBox<'c>,
}

impl Drop for Microphone<'_> {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}

impl<'c> Microphone<'c> {
    fn open(
        core: &'c pw::core::CoreRc,
        mainloop: &pw::main_loop::MainLoopRc,
        control: &Arc<Control>,
        consumer: PcmConsumer,
        demand: rtrb::Producer<Demand>,
        wake: Wake,
        on_streaming: impl Fn(bool) + 'static,
    ) -> Result<Self> {
        let stream = pw::stream::StreamBox::new(
            core,
            "Litz Microphone",
            properties! {
                "node.name" => "litz.microphone",
                "node.description" => "Litz Microphone",
                "media.class" => "Audio/Source",
                "media.type" => "Audio",
                "media.category" => "Capture",
                "media.role" => "Communication",
                "node.virtual" => "true",
                "audio.channels" => "1",
                "audio.position" => "[ MONO ]",
                "node.latency" => "512/48000",
                "node.always-process" => "false",
                "node.pause-on-idle" => "true",
            },
        )?;
        let state = Self::watch(&stream, control, mainloop, on_streaming)?;
        let process = Self::feed(&stream, control.clone(), consumer, demand, wake)?;
        let format = format(&[spa::sys::SPA_AUDIO_CHANNEL_MONO])?;
        let pod = spa::pod::Pod::from_bytes(&format).ok_or("format pod")?;
        stream.connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
            &mut [pod],
        )?;
        Ok(Self {
            _state: state,
            _process: process,
            stream,
        })
    }

    /// Restarts litzd's PipeWire side when the source dies or the server
    /// settles on another format; any pause resets the phone's audio.
    fn watch(
        stream: &pw::stream::StreamBox<'c>,
        control: &Arc<Control>,
        mainloop: &pw::main_loop::MainLoopRc,
        on_streaming: impl Fn(bool) + 'static,
    ) -> Result<pw::stream::StreamListener<()>> {
        let listener = stream
            .add_local_listener_with_user_data(())
            .state_changed({
                let (control, mainloop) = (control.clone(), mainloop.clone());
                move |_, _, old, new| {
                    debug!("stream {old:?} -> {new:?}");
                    let streaming = matches!(new, pw::stream::StreamState::Streaming);
                    if !streaming {
                        control.reset.store(true, Ordering::Release);
                    }
                    on_streaming(streaming);
                    if matches!(
                        new,
                        pw::stream::StreamState::Error(_) | pw::stream::StreamState::Unconnected
                    ) {
                        mainloop.quit();
                    }
                }
            })
            .param_changed({
                let (control, mainloop) = (control.clone(), mainloop.clone());
                move |_, _, id, param| {
                    if id != spa::param::ParamType::Format.as_raw() {
                        return;
                    }
                    let valid = param.is_some_and(|pod| accepts(pod, 1));
                    control.format_ready.store(valid, Ordering::Release);
                    control.reset.store(true, Ordering::Release);
                    if param.is_some() && !valid {
                        warning!("rejected unexpected stream format");
                        mainloop.quit();
                    }
                }
            })
            .register()?;
        Ok(listener)
    }

    /// Fills each buffer the server asks for with the phone's voice, on the
    /// realtime thread.
    fn feed(
        stream: &pw::stream::StreamBox<'c>,
        control: Arc<Control>,
        consumer: PcmConsumer,
        mut demand: rtrb::Producer<Demand>,
        wake: Wake,
    ) -> Result<pw::stream::StreamListener<PcmConsumer>> {
        let listener = stream
            .add_local_listener_with_user_data(consumer)
            .process(move |stream, consumer| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buffer.requested();
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let reset = control.reset.load(Ordering::Acquire);
                let size = data
                    .data()
                    .map_or(0, |bytes| render(consumer, &control, bytes, requested));
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = size_of::<f32>() as i32;
                *chunk.size_mut() = size as u32;
                let _ = demand.push(Demand {
                    frames: size / size_of::<f32>(),
                    at: Instant::now(),
                    reset,
                });
                wake.signal();
            })
            .register()?;
        Ok(listener)
    }
}

/// The one format Litz streams: 32-bit float at the protocol rate, with one
/// channel per entry of `positions`.
fn format(positions: &[u32]) -> Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(pcm::RATE);
    info.set_channels(u32::try_from(positions.len())?);
    let mut all = [0; spa::param::audio::MAX_CHANNELS];
    all.get_mut(..positions.len())
        .ok_or("too many channels")?
        .copy_from_slice(positions);
    info.set_position(all);
    let (bytes, _) = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        }),
    )?;
    Ok(bytes.into_inner())
}

/// Whether the server settled on the format `format` offered.
fn accepts(pod: &spa::pod::Pod, channels: u32) -> bool {
    let mut info = AudioInfoRaw::new();
    spa::param::format_utils::parse_format(pod).is_ok_and(|(kind, subtype)| {
        kind == spa::param::format::MediaType::Audio
            && subtype == spa::param::format::MediaSubtype::Raw
    }) && info.parse(pod).is_ok()
        && info.format() == AudioFormat::F32LE
        && info.rate() == pcm::RATE
        && info.channels() == channels
}

fn core_failure_requires_restart(id: u32, result: i32) -> bool {
    id == pw::core::PW_ID_CORE && result != -libc::ENOENT
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retired_route_object_does_not_restart_the_core() {
        assert!(!core_failure_requires_restart(
            pw::core::PW_ID_CORE,
            -libc::ENOENT
        ));
        assert!(core_failure_requires_restart(
            pw::core::PW_ID_CORE,
            -libc::EPIPE
        ));
        assert!(core_failure_requires_restart(
            pw::core::PW_ID_CORE,
            -libc::ECONNRESET
        ));
        assert!(!core_failure_requires_restart(7, -libc::ENOENT));
    }
}
