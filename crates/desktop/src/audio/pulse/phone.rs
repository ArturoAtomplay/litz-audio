//! The playback stream that plays the phone's audio on the listened output.
use super::{Result, Server};
use crate::server::{Demand, PhonePort};
use libpulse_binding as pulse;
use litz_core::pcm;
use litz_core::protocol::Route;
use litz_core::wake::Wake;
use pulse::def::BufferAttr;
use pulse::proplist::{Proplist, properties};
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlags, SeekMode, State as StreamState, Stream};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const FRAME_BYTES: usize = 2 * size_of::<f32>();

pub struct Phone {
    stream: Rc<RefCell<Stream>>,
}

impl Phone {
    pub fn open(server: &mut Server, route: &Route, wake: Wake) -> Result<(Self, PhonePort)> {
        let spec = Spec {
            format: Format::F32le,
            rate: pcm::RATE,
            channels: 2,
        };
        let mut props = Proplist::new().ok_or("PulseAudio properties")?;
        let _ = props.set_str(properties::MEDIA_ROLE, "music");
        let stream =
            Stream::new_with_proplist(&mut server.context, "Litz Phone", &spec, None, &mut props)
                .ok_or("PulseAudio phone stream")?;
        let stream = Rc::new(RefCell::new(stream));
        let (producer, mut consumer) = pcm::channel();
        let (mut demand, demands) = rtrb::RingBuffer::new(8);
        let reset = Arc::new(AtomicBool::new(true));
        let fault = Arc::new(AtomicBool::new(false));
        let writer = Rc::downgrade(&stream);
        let mut bytes = [0u8; pcm::CAPACITY * size_of::<f32>()];
        let restart = reset.clone();
        let signal = wake.clone();
        stream
            .borrow_mut()
            .set_write_callback(Some(Box::new(move |requested| {
                let Some(stream) = writer.upgrade() else {
                    return;
                };
                let reset = restart.swap(false, Ordering::AcqRel);
                if reset {
                    consumer.clear();
                }
                let size = requested.min(bytes.len()) / FRAME_BYTES * FRAME_BYTES;
                consumer.render(&mut bytes[..size]);
                if size == 0 {
                    return;
                }
                let _ = stream
                    .borrow_mut()
                    .write_copy(&bytes[..size], 0, SeekMode::Relative);
                if demand
                    .push(Demand {
                        frames: size / FRAME_BYTES,
                        at: Instant::now(),
                        reset,
                    })
                    .is_err()
                {
                    restart.store(true, Ordering::Release);
                }
                signal.signal();
            })));
        let watched = Rc::downgrade(&stream);
        let failed = fault.clone();
        stream
            .borrow_mut()
            .set_state_callback(Some(Box::new(move || {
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
                    failed.store(true, Ordering::Release);
                    wake.signal();
                }
            })));
        let frame = FRAME_BYTES as u32;
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: 1024 * frame,
            prebuf: 0,
            minreq: 256 * frame,
            fragsize: u32::MAX,
        };
        let (device, flags) = match route {
            Route::Mirror { name: None } => (None, StreamFlags::ADJUST_LATENCY),
            Route::Mirror { name: Some(name) } => (
                Some(name.as_str()),
                StreamFlags::ADJUST_LATENCY | StreamFlags::DONT_MOVE,
            ),
        };
        let phone = Self { stream };
        let connected =
            phone
                .stream
                .borrow_mut()
                .connect_playback(device, Some(&attr), flags, None, None);
        let ready = phone.stream.clone();
        if let Err(error) = connected
            .map_err(Into::into)
            .and_then(|()| server.settle(|| ready.borrow().get_state() == StreamState::Ready))
        {
            phone.close();
            return Err(error);
        }
        let port = PhonePort {
            pcm: producer,
            demand: demands,
            reset,
            fault,
        };
        Ok((phone, port))
    }

    pub fn close(self) {
        let mut stream = self.stream.borrow_mut();
        stream.set_write_callback(None);
        stream.set_state_callback(None);
        let _ = stream.disconnect();
    }
}
