use super::{MIC_SINK, Result, Server};
use crate::audio::hold::{Hold, Muting, OutputMute};
use crate::audio::{CAPACITY, Captured};
use crate::server::CaptureRoute;
use libpulse_binding as pulse;
use litz_core::protocol::{Endpoint, MAX_ENDPOINTS, Route};
use litz_core::wake::Wake;
use pulse::callbacks::ListResult;
use pulse::def::BufferAttr;
use pulse::def::SinkFlagSet;
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlags, PeekResult, State as StreamState, Stream};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct Sink {
    endpoint: Endpoint,
    monitor: String,
}

/// Every sink except Litz's own, whose monitors carry the phone's audio.
fn sinks(server: &mut Server) -> Result<Vec<Sink>> {
    server.wait(|context, answer| {
        let mut found = Vec::new();
        context
            .introspect()
            .get_sink_info_list(move |item| match item {
                ListResult::Item(sink) => {
                    if let (Some(name), Some(monitor)) = (&sink.name, &sink.monitor_source_name)
                        && !name.starts_with("litz.")
                        && let Some(endpoint) = Endpoint::new(
                            name.to_string(),
                            sink.description.as_deref().unwrap_or_default().to_owned(),
                        )
                    {
                        found.push(Sink {
                            endpoint,
                            monitor: monitor.to_string(),
                        });
                    }
                }
                _ => *answer.borrow_mut() = Some(std::mem::take(&mut found)),
            });
    })
}

/// A sink's mute, and whether its card mutes it: a software mute also
/// silences the monitor that listening records.
struct SinkMute {
    muted: bool,
    hardware: bool,
}

fn sink_mute(server: &mut Server, name: &str) -> Result<Option<SinkMute>> {
    let name = name.to_owned();
    server.wait(move |context, answer| {
        context
            .introspect()
            .get_sink_info_by_name(&name, move |item| match item {
                ListResult::Item(sink) => {
                    *answer.borrow_mut() = Some(Some(SinkMute {
                        muted: sink.mute,
                        hardware: sink.flags.contains(SinkFlagSet::HW_MUTE_CTRL),
                    }));
                }
                ListResult::End | ListResult::Error => {
                    answer.borrow_mut().get_or_insert(None);
                }
            });
    })
}

pub fn set_mute(server: &mut Server, name: &str, muted: bool) -> Result<bool> {
    let name = name.to_owned();
    server.wait(move |context, answer| {
        context.introspect().set_sink_mute_by_name(
            &name,
            muted,
            Some(Box::new(move |success| {
                *answer.borrow_mut() = Some(success)
            })),
        );
    })
}

/// Unmutes `name` if it is still muted: an earlier litzd held it muted and
/// ended before it could undo that.
pub fn restore_mute(server: &mut Server, name: &str) -> Result<()> {
    if sink_mute(server, name)?.is_some_and(|sink| sink.muted) {
        if !set_mute(server, name, false)? {
            return Err("PulseAudio refused to unmute it".into());
        }
        crate::log::info!("unmuted {name}, which an earlier litzd left muted");
    }
    Ok(())
}

/// What listening changed on a sink, kept until it is undone.
#[derive(Default)]
pub struct Holding {
    held: Option<(Hold, Muting)>,
}

impl Holding {
    pub fn set(&mut self, server: &mut Server, hold: Option<Hold>) -> Result<()> {
        match (self.held.take(), hold) {
            (Some((current, muting)), Some(hold)) if current.output == hold.output => {
                self.held = Some((hold, muting));
            }
            (previous, hold) => {
                if let Some((previous, mut muting)) = previous
                    && let Some(mute) = muting.release()
                {
                    set_mute(server, &previous.output, mute)?;
                }
                self.held = hold.map(|hold| (hold, Muting::default()));
            }
        }
        Ok(())
    }

    /// Applies the hold to the sink's current mute and reports the
    /// captured sink's mute.
    pub fn refresh(&mut self, server: &mut Server, capture: Option<&Capture>) -> Result<()> {
        if let Some((hold, muting)) = &mut self.held
            && let Some(sink) = sink_mute(server, &hold.output)?
            && sink.hardware
            && let Some(mute) = muting.update(sink.muted)
        {
            set_mute(server, &hold.output, mute)?;
        }
        let Some(capture) = capture else {
            return Ok(());
        };
        let resolved = capture.resolved.borrow().clone();
        let state = match resolved {
            Some(name) => sink_mute(server, &name)?
                .filter(|sink| sink.hardware)
                .map(|sink| OutputMute {
                    muted: sink.muted,
                    muting: match &self.held {
                        Some((hold, muting)) if hold.output == name => *muting,
                        _ => Muting::Released,
                    },
                }),
            None => None,
        };
        capture.output.send_if_modified(|current| {
            let changed = *current != state;
            *current = state;
            changed
        });
        Ok(())
    }
}

pub fn outputs(server: &mut Server) -> Result<Vec<Endpoint>> {
    Ok(sinks(server)?
        .into_iter()
        .map(|sink| sink.endpoint)
        .take(MAX_ENDPOINTS)
        .collect())
}

pub struct Capture {
    stream: Rc<RefCell<Stream>>,
    follows: bool,
    /// Set while the default output is Litz's own microphone sink, which
    /// would send the phone's voice back to its speaker.
    muted: Rc<Cell<bool>>,
    fault: Arc<AtomicBool>,
    resolved: tokio::sync::watch::Sender<Option<String>>,
    output: tokio::sync::watch::Sender<Option<OutputMute>>,
}

impl Capture {
    pub fn open(server: &mut Server, route: &Route, wake: Wake) -> Result<(Self, CaptureRoute)> {
        let (resolved, _) = tokio::sync::watch::channel(None);
        let (output, _) = tokio::sync::watch::channel(None);
        let device = match route {
            Route::Mirror { name: None } => "@DEFAULT_MONITOR@".into(),
            Route::Mirror { name: Some(name) } => {
                let sink = sinks(server)?
                    .into_iter()
                    .find(|sink| sink.endpoint.name == *name)
                    .ok_or("the chosen output is gone")?;
                resolved.send_replace(Some(sink.endpoint.name));
                sink.monitor
            }
        };
        let follows = matches!(route, Route::Mirror { name: None });
        let spec = Spec {
            format: Format::F32le,
            rate: litz_core::pcm::RATE,
            channels: 2,
        };
        let Some(stream) = Stream::new(&mut server.context, "Litz Playback Capture", &spec, None)
        else {
            return Err("PulseAudio capture stream".into());
        };
        let mut capture = Self {
            stream: Rc::new(RefCell::new(stream)),
            follows,
            muted: Rc::default(),
            fault: Arc::default(),
            resolved,
            output,
        };
        let opened = capture.connect(server, &device, wake).and_then(|samples| {
            if follows {
                capture.follow(server.default_sink()?);
            }
            Ok(samples)
        });
        match opened {
            Ok(samples) => {
                let route = CaptureRoute {
                    samples,
                    fault: capture.fault.clone(),
                    resolved: capture.resolved.subscribe(),
                    output: capture.output.subscribe(),
                };
                Ok((capture, route))
            }
            Err(error) => {
                capture.close();
                server.finish();
                Err(error)
            }
        }
    }

    fn connect(
        &mut self,
        server: &mut Server,
        device: &str,
        wake: Wake,
    ) -> Result<rtrb::Consumer<Captured>> {
        let (mut producer, consumer) = rtrb::RingBuffer::new(CAPACITY);
        let reader = Rc::downgrade(&self.stream);
        let muted = self.muted.clone();
        let fault_wake = wake.clone();
        let mut stream = self.stream.borrow_mut();
        stream.set_read_callback(Some(Box::new(move |_| {
            let Some(stream) = reader.upgrade() else {
                return;
            };
            let mut stream = stream.borrow_mut();
            let at = std::time::Instant::now();
            while let Ok(peeked) = stream.peek() {
                match peeked {
                    PeekResult::Empty => break,
                    PeekResult::Data(bytes) if !muted.get() => {
                        for frame in crate::audio::stereo(bytes) {
                            if producer.push(Captured::new(frame, at)).is_err() {
                                break;
                            }
                        }
                    }
                    PeekResult::Hole(_) | PeekResult::Data(_) => (),
                }
                if stream.discard().is_err() {
                    break;
                }
            }
            wake.signal();
        })));
        let watched = Rc::downgrade(&self.stream);
        let fault = self.fault.clone();
        stream.set_state_callback(Some(Box::new(move || {
            let Some(stream) = watched.upgrade() else {
                return;
            };
            let Ok(stream) = stream.try_borrow() else {
                return;
            };
            if matches!(
                stream.get_state(),
                StreamState::Failed | StreamState::Terminated
            ) {
                fault.store(true, Ordering::Release);
                fault_wake.signal();
            }
        })));
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: 512 * 8,
        };
        let mut flags = StreamFlags::START_CORKED | StreamFlags::ADJUST_LATENCY;
        if !self.follows {
            flags |= StreamFlags::DONT_MOVE;
        }
        stream.connect_record(Some(device), Some(&attr), flags)?;
        drop(stream);
        let ready = self.stream.clone();
        server.settle(|| ready.borrow().get_state() == StreamState::Ready)?;
        Ok(consumer)
    }

    /// Publishes the default output the server has moved this capture to.
    pub fn follow(&self, default: Option<String>) {
        if !self.follows {
            return;
        }
        let own = default.as_deref() == Some(MIC_SINK);
        self.muted.set(own);
        let default = default.filter(|_| !own);
        self.resolved.send_if_modified(|current| {
            let changed = *current != default;
            *current = default;
            changed
        });
    }

    pub fn set_active(&mut self, server: &mut Server, active: bool) -> Result<()> {
        let stream = self.stream.clone();
        let applied = server.wait(move |_, answer| {
            let done = move |success| *answer.borrow_mut() = Some(success);
            let mut stream = stream.borrow_mut();
            if active {
                stream.uncork(Some(Box::new(done)));
            } else {
                stream.cork(Some(Box::new(done)));
            }
        })?;
        if applied {
            Ok(())
        } else {
            Err("PulseAudio refused to change the capture".into())
        }
    }

    pub fn close(self) {
        let mut stream = self.stream.borrow_mut();
        stream.set_read_callback(None);
        stream.set_state_callback(None);
        let _ = stream.disconnect();
    }
}
