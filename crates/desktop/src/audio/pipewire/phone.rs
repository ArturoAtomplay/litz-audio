//! The output stream that plays the phone's audio on the computer. It
//! targets the output listening uses and, like the capture, waits for a
//! chosen output that is gone instead of falling back to another.
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::Result;
use crate::server::{Demand, PhonePort};
use litz_core::pcm::{self, PcmConsumer};
use litz_core::protocol::Route;
use litz_core::wake::Wake;

const FRAME_BYTES: usize = 2 * size_of::<f32>();

pub struct Phone {
    // The listener must be dropped before the stream it was registered on.
    _listener: pw::stream::StreamListener<Feed>,
    stream: pw::stream::StreamRc,
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}

/// What the realtime callback owns.
struct Feed {
    pcm: PcmConsumer,
    demand: rtrb::Producer<Demand>,
}

impl Phone {
    pub fn open(core: &pw::core::CoreRc, route: &Route, wake: Wake) -> Result<(Self, PhonePort)> {
        let stream = pw::stream::StreamRc::new(core.clone(), "Litz Phone", properties(route))?;
        let (producer, consumer) = pcm::channel();
        let (demand, demands) = rtrb::RingBuffer::new(8);
        let reset = Arc::new(AtomicBool::new(true));
        let fault = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let listener = stream
            .add_local_listener_with_user_data(Feed {
                pcm: consumer,
                demand,
            })
            .state_changed({
                let (fault, wake) = (fault.clone(), wake.clone());
                move |_, _, _, state| {
                    if matches!(state, pw::stream::StreamState::Error(_)) {
                        fault.store(true, Ordering::Release);
                        wake.signal();
                    }
                }
            })
            .param_changed({
                let (ready, fault, wake) = (ready.clone(), fault.clone(), wake.clone());
                move |_, _, id, param| {
                    if id != spa::param::ParamType::Format.as_raw() {
                        return;
                    }
                    let valid = param.is_some_and(|pod| super::accepts(pod, 2));
                    ready.store(valid, Ordering::Release);
                    if param.is_some() && !valid {
                        fault.store(true, Ordering::Release);
                        wake.signal();
                    }
                }
            })
            .process({
                let reset = reset.clone();
                move |stream, feed| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let requested = buffer.requested() as usize;
                    let Some(data) = buffer.datas_mut().first_mut() else {
                        return;
                    };
                    let restart = reset.swap(false, Ordering::AcqRel);
                    if restart {
                        feed.pcm.clear();
                    }
                    let size = data.data().map_or(0, |bytes| {
                        let frames = match requested {
                            0 => bytes.len() / FRAME_BYTES,
                            requested => requested.min(bytes.len() / FRAME_BYTES),
                        };
                        let bytes = &mut bytes[..frames * FRAME_BYTES];
                        if ready.load(Ordering::Acquire) {
                            feed.pcm.render(bytes);
                        } else {
                            bytes.fill(0);
                        }
                        bytes.len()
                    });
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = FRAME_BYTES as i32;
                    *chunk.size_mut() = size as u32;
                    if feed
                        .demand
                        .push(Demand {
                            frames: size / FRAME_BYTES,
                            at: Instant::now(),
                            reset: restart,
                        })
                        .is_err()
                    {
                        reset.store(true, Ordering::Release);
                    }
                    wake.signal();
                }
            })
            .register()?;
        let format = super::format(&[
            spa::sys::SPA_AUDIO_CHANNEL_FL,
            spa::sys::SPA_AUDIO_CHANNEL_FR,
        ])?;
        let pod = spa::pod::Pod::from_bytes(&format).ok_or("format pod")?;
        stream.connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS
                | pw::stream::StreamFlags::AUTOCONNECT,
            &mut [pod],
        )?;
        let port = PhonePort {
            pcm: producer,
            demand: demands,
            reset,
            fault,
        };
        Ok((
            Self {
                _listener: listener,
                stream,
            },
            port,
        ))
    }
}

fn properties(route: &Route) -> pw::properties::PropertiesBox {
    let mut props = properties! {
        "node.name" => "litz.phone", "node.description" => "Litz Phone",
        "media.type" => "Audio", "media.category" => "Playback", "media.role" => "Music",
        "audio.channels" => "2", "audio.position" => "[ FL FR ]",
        "node.latency" => "512/48000", "node.autoconnect" => "true",
    };
    match route {
        Route::Mirror { name: None } => {
            props.insert("node.linger", "true");
        }
        Route::Mirror { name: Some(name) } => {
            props.insert("target.object", name.as_str());
            props.insert("node.dont-reconnect", "true");
            props.insert("node.dont-fallback", "true");
            props.insert("node.linger", "true");
        }
    }
    props
}
