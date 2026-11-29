use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::watch;

use litz_core::protocol::{Endpoint, MAX_ENDPOINTS, Route};
use litz_core::wake::Wake;

use super::Result;
use super::output::{Bound, Held};
use crate::audio::hold::{Hold, Muting, OutputMute};
use crate::audio::{CAPACITY, Captured};
use crate::server::CaptureRoute;

const MAX_SINKS: usize = 256;

/// Litz's own nodes carry the phone's audio, so capturing them echoes it.
fn ours(name: &str) -> bool {
    name.starts_with("litz.")
}

struct Sink {
    name: String,
    label: String,
    node: u32,
}

enum Target {
    Follow,
    Sink(u32),
}

/// The capture the graph reports to: its output as it moves, that output's
/// mute, and a fault when the sink it is pinned to goes away.
struct Watched {
    target: Target,
    fault: Arc<AtomicBool>,
    wake: Wake,
    resolved: watch::Sender<Option<String>>,
    output: watch::Sender<Option<OutputMute>>,
    /// The resolved sink, bound to read its mute.
    bound: Option<Bound>,
}

struct State {
    registry: pw::registry::RegistryRc,
    /// This state, for the callbacks of the sinks it binds.
    me: Weak<RefCell<State>>,
    sinks: BTreeMap<u32, Sink>,
    default: Option<String>,
    metadata: Option<(pw::metadata::MetadataListener, pw::metadata::Metadata)>,
    changed: watch::Sender<()>,
    watched: Option<Watched>,
    held: Option<Held>,
}

impl State {
    /// The sink WirePlumber links a stream without a target to.
    fn followed(&self) -> Option<String> {
        self.default
            .clone()
            .filter(|name| self.sinks.values().any(|sink| &sink.name == name))
    }

    fn node(&self, name: &str) -> Option<u32> {
        self.sinks
            .values()
            .find(|sink| sink.name == name && !ours(name))
            .map(|sink| sink.node)
    }

    fn bind(&self, node: u32) -> Option<Bound> {
        let me = self.me.clone();
        let changed = move || {
            if let Some(state) = me.upgrade() {
                state.borrow_mut().refresh();
            }
        };
        Bound::new(&self.registry, node, changed)
            .inspect_err(|error| crate::log::warning!("cannot watch the output: {error}"))
            .ok()
    }

    fn publish(&mut self) {
        if let Some(Watched {
            target: Target::Follow,
            resolved,
            ..
        }) = &self.watched
        {
            let followed = self.followed();
            resolved.send_if_modified(|current| {
                let changed = *current != followed;
                *current = followed;
                changed
            });
        }
        self.watch_resolved();
    }

    /// Keeps the watched capture's sink bound as it moves.
    fn watch_resolved(&mut self) {
        let Some(watched) = &self.watched else {
            return;
        };
        let node = watched
            .resolved
            .borrow()
            .as_deref()
            .and_then(|name| self.node(name));
        if watched.bound.as_ref().map(|bound| bound.node) != node {
            let bound = node.and_then(|node| self.bind(node));
            if let Some(watched) = &mut self.watched {
                watched.bound = bound;
            }
        }
        self.refresh();
    }

    fn set_hold(&mut self, hold: Option<Hold>) {
        match (self.held.take(), hold) {
            (Some(mut held), Some(hold)) if held.hold.output == hold.output => {
                held.hold = hold;
                self.held = Some(held);
            }
            (previous, hold) => {
                if let Some(previous) = previous {
                    previous.release();
                }
                self.held = hold.and_then(|hold| {
                    let bound = self.bind(self.node(&hold.output)?)?;
                    Some(Held::new(hold, bound))
                });
            }
        }
        self.refresh();
    }

    /// Applies the hold to what its sink last reported, and reports the
    /// watched sink's mute.
    fn refresh(&mut self) {
        if let Some(held) = &mut self.held {
            held.apply();
        }
        let Some(watched) = &self.watched else {
            return;
        };
        let resolved = watched.resolved.borrow().clone();
        let state = match (&self.held, resolved) {
            (Some(held), Some(name)) if held.hold.output == name => held.mute(),
            _ => watched
                .bound
                .as_ref()
                .and_then(|bound| bound.controls().muted)
                .map(|muted| OutputMute {
                    muted,
                    muting: Muting::Released,
                }),
        };
        watched.output.send_if_modified(|current| {
            let changed = *current != state;
            *current = state;
            changed
        });
    }

    fn add(&mut self, id: u32, props: &spa::utils::dict::DictRef) {
        if props.get("media.class") != Some("Audio/Sink") || self.sinks.len() >= MAX_SINKS {
            return;
        }
        let Some(name) = props.get("node.name") else {
            return;
        };
        let label = props.get("node.description").unwrap_or_default();
        self.sinks.insert(
            id,
            Sink {
                name: name.to_owned(),
                label: label.to_owned(),
                node: id,
            },
        );
        if !ours(name) {
            self.changed.send_replace(());
        }
        self.publish();
    }

    fn remove(&mut self, id: u32) {
        if self
            .held
            .as_ref()
            .is_some_and(|held| held.bound().node == id)
        {
            self.held = None;
        }
        if let Some(sink) = self.sinks.remove(&id) {
            if !ours(&sink.name) {
                self.changed.send_replace(());
            }
            self.publish();
        }
        if let Some(watched) = &self.watched
            && matches!(watched.target, Target::Sink(pinned) if pinned == id)
        {
            watched.fault.store(true, Ordering::Release);
            watched.wake.signal();
        }
    }
}

/// PipeWire's sinks and default output, kept current by registry events.
pub struct Graph {
    // The listener must be dropped before the registry it was registered on.
    _listener: pw::registry::Listener,
    _registry: pw::registry::RegistryRc,
    state: Rc<RefCell<State>>,
}

impl Graph {
    pub fn new(core: &pw::core::CoreRc, mainloop: &pw::main_loop::MainLoopRc) -> Result<Self> {
        let registry = core.get_registry_rc()?;
        let state = Rc::new_cyclic(|me| {
            RefCell::new(State {
                registry: registry.clone(),
                me: me.clone(),
                sinks: BTreeMap::new(),
                default: None,
                metadata: None,
                changed: watch::channel(()).0,
                watched: None,
                held: None,
            })
        });
        let added = Rc::downgrade(&state);
        let removed = Rc::downgrade(&state);
        let binder = core.clone();
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                let (Some(state), Some(props)) = (added.upgrade(), global.props) else {
                    return;
                };
                match global.type_ {
                    pw::types::ObjectType::Node => state.borrow_mut().add(global.id, props),
                    pw::types::ObjectType::Metadata
                        if props.get("metadata.name") == Some("default")
                            && state.borrow().metadata.is_none() =>
                    {
                        match bind_default(&binder, global, Rc::downgrade(&state)) {
                            Ok(metadata) => state.borrow_mut().metadata = Some(metadata),
                            Err(error) => crate::log::warning!("default output unknown: {error}"),
                        }
                    }
                    _ => {}
                }
            })
            .global_remove(move |id| {
                if let Some(state) = removed.upgrade() {
                    state.borrow_mut().remove(id);
                }
            })
            .register();
        // The first sync delivers the globals; the second, the default
        // output that binding the metadata asked for.
        roundtrip(core, mainloop)?;
        roundtrip(core, mainloop)?;
        Ok(Self {
            _listener: listener,
            _registry: registry,
            state,
        })
    }

    /// Marked changed whenever an output appears or goes away.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.state.borrow().changed.subscribe()
    }

    pub fn hold(&self, hold: Option<Hold>) {
        self.state.borrow_mut().set_hold(hold);
    }

    /// Undoes the hold before litzd leaves the graph.
    pub fn release(&self, core: &pw::core::CoreRc, mainloop: &pw::main_loop::MainLoopRc) {
        self.state.borrow_mut().set_hold(None);
        if let Err(error) = roundtrip(core, mainloop) {
            crate::log::warning!("could not restore the listened output: {error}");
        }
    }

    /// Unmutes `name` if it is still muted: an earlier litzd held it muted
    /// and ended before it could undo that.
    pub fn restore_mute(
        &self,
        name: &str,
        core: &pw::core::CoreRc,
        mainloop: &pw::main_loop::MainLoopRc,
    ) -> Result<()> {
        let bound = {
            let state = self.state.borrow();
            let node = state.node(name).ok_or("the muted output is gone")?;
            Bound::new(&state.registry, node, || {})?
        };
        // Syncs in turn bind the node, bring its info and params, bind its
        // card and bring the card's route.
        for _ in 0..3 {
            roundtrip(core, mainloop)?;
        }
        if bound.controls().muted == Some(true) && bound.controls().settable() {
            bound.set_mute(false)?;
            roundtrip(core, mainloop)?;
            crate::log::info!("unmuted {name}, which an earlier litzd left muted");
        }
        Ok(())
    }

    /// What a capture of `route` follows, and the output it starts on.
    fn target(&self, route: &Route) -> Result<(Target, Option<String>)> {
        let state = self.state.borrow();
        Ok(match route {
            Route::Mirror { name: None } => (Target::Follow, state.followed()),
            Route::Mirror { name: Some(name) } => {
                let id = state
                    .sinks
                    .iter()
                    .find(|(_, sink)| &sink.name == name && !ours(name))
                    .map(|(id, _)| *id)
                    .ok_or("the chosen output is gone")?;
                (Target::Sink(id), Some(name.clone()))
            }
        })
    }

    pub fn endpoints(&self) -> Vec<Endpoint> {
        self.state
            .borrow()
            .sinks
            .values()
            .filter(|sink| !ours(&sink.name))
            .filter_map(|sink| Endpoint::new(sink.name.clone(), sink.label.clone()))
            .take(MAX_ENDPOINTS)
            .collect()
    }
}

fn bind_default(
    core: &pw::core::CoreRc,
    global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
    state: Weak<RefCell<State>>,
) -> Result<(pw::metadata::MetadataListener, pw::metadata::Metadata)> {
    #[derive(serde::Deserialize)]
    struct DefaultNode {
        name: String,
    }
    let metadata = core
        .get_registry()?
        .bind::<pw::metadata::Metadata, _>(global)?;
    let listener = metadata
        .add_listener_local()
        .property(move |subject, key, _, value| {
            if subject == 0
                && key == Some("default.audio.sink")
                && let Some(state) = state.upgrade()
            {
                let mut state = state.borrow_mut();
                state.default = value
                    .and_then(|value| serde_json::from_str::<DefaultNode>(value).ok())
                    .map(|node| node.name);
                state.publish();
            }
            0
        })
        .register();
    Ok((listener, metadata))
}

/// Dispatches the loop until the server has answered everything sent so far.
fn roundtrip(core: &pw::core::CoreRc, mainloop: &pw::main_loop::MainLoopRc) -> Result<()> {
    let seq = core.sync(0)?;
    let complete = Rc::new(std::cell::Cell::new(false));
    let done = complete.clone();
    let _listener = core
        .add_listener_local()
        .done(move |id, answered| {
            if id == pw::core::PW_ID_CORE && answered == seq {
                done.set(true);
            }
        })
        .register();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    // Do not nest MainLoop::run/quit: quit would also stop the agent's loop.
    while !complete.get() {
        if std::time::Instant::now() >= deadline {
            return Err("PipeWire did not answer".into());
        }
        let timeout = pw::loop_::Timeout::Finite(std::time::Duration::from_millis(20));
        if mainloop.loop_().iterate(timeout) < 0 {
            return Err("PipeWire dispatch failed".into());
        }
    }
    Ok(())
}

pub struct Capture {
    _listener: pw::stream::StreamListener<rtrb::Producer<Captured>>,
    pub stream: pw::stream::StreamRc,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}

pub fn open(
    core: &pw::core::CoreRc,
    graph: &Graph,
    route: &Route,
    wake: Wake,
) -> Result<(Capture, CaptureRoute)> {
    let (target, output) = graph.target(route)?;
    let stream =
        pw::stream::StreamRc::new(core.clone(), "Litz Playback Capture", properties(route))?;
    let fault = Arc::new(AtomicBool::new(false));
    let (producer, samples) = rtrb::RingBuffer::new(CAPACITY);
    let listener = listen(&stream, producer, fault.clone(), wake.clone())?;
    let flags = pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS
        | pw::stream::StreamFlags::INACTIVE
        | pw::stream::StreamFlags::AUTOCONNECT;
    let format = super::format(&[
        spa::sys::SPA_AUDIO_CHANNEL_FL,
        spa::sys::SPA_AUDIO_CHANNEL_FR,
    ])?;
    let pod = spa::pod::Pod::from_bytes(&format).ok_or("format pod")?;
    stream.connect(spa::utils::Direction::Input, None, flags, &mut [pod])?;
    let (resolved, output) = watch::channel(output);
    let (state, mute) = watch::channel(None);
    {
        let mut graph = graph.state.borrow_mut();
        graph.watched = Some(Watched {
            target,
            fault: fault.clone(),
            wake,
            resolved,
            output: state,
            bound: None,
        });
        graph.watch_resolved();
    }
    let capture = Capture {
        _listener: listener,
        stream,
    };
    let route = CaptureRoute {
        samples,
        fault,
        resolved: output,
        output: mute,
    };
    Ok((capture, route))
}

fn properties(route: &Route) -> pw::properties::PropertiesBox {
    let mut props = properties! {
        "node.name" => "litz.capture", "media.type" => "Audio", "media.category" => "Capture",
        "media.role" => "Music", "audio.channels" => "2", "audio.position" => "[ FL FR ]",
        "node.latency" => "512/48000", "node.pause-on-idle" => "true",
    };
    match route {
        // WirePlumber links a stream without a target to the default sink,
        // moves it when the default changes, and with node.linger waits for
        // a sink instead of failing the stream while there is none.
        Route::Mirror { name: None } => {
            props.insert("stream.capture.sink", "true");
            props.insert("node.autoconnect", "true");
            props.insert("node.linger", "true");
        }
        Route::Mirror { name: Some(name) } => {
            props.insert("target.object", name.as_str());
            props.insert("stream.capture.sink", "true");
            props.insert("node.autoconnect", "true");
            props.insert("node.dont-reconnect", "true");
            props.insert("node.dont-fallback", "true");
        }
    }
    props
}

fn listen(
    stream: &pw::stream::StreamRc,
    producer: rtrb::Producer<Captured>,
    fault: Arc<AtomicBool>,
    wake: Wake,
) -> Result<pw::stream::StreamListener<rtrb::Producer<Captured>>> {
    let ready = Arc::new(AtomicBool::new(false));
    let accepted = ready.clone();
    let signal = wake.clone();
    let listener = stream
        .add_local_listener_with_user_data(producer)
        .param_changed(move |_, _, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let valid = param.is_some_and(|pod| super::accepts(pod, 2));
            accepted.store(valid, Ordering::Release);
            if param.is_some() && !valid {
                fault.store(true, Ordering::Release);
                signal.signal();
            }
        })
        .process(move |stream, producer| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !ready.load(Ordering::Acquire) {
                return;
            }
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            if !matches!(data.chunk().stride(), 0 | 8) {
                return;
            }
            let Some(bytes) = data.data() else {
                return;
            };
            let start = offset.min(bytes.len());
            let end = start.saturating_add(size).min(bytes.len());
            let at = std::time::Instant::now();
            for frame in crate::audio::stereo(&bytes[start..end]) {
                if producer.push(Captured::new(frame, at)).is_err() {
                    break;
                }
            }
            wake.signal();
        })
        .register()?;
    Ok(listener)
}
