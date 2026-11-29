//! Plays the phone's audio on the listened endpoint. The device thread opens
//! the endpoint; the audio loop feeds it from a ring that outlives the
//! endpoint, so following a new default output keeps the network's port.
use super::capture::{Result, select};
use crate::server::{Demand, PhonePort};
use litz_core::pcm::{self, PcmConsumer};
use litz_core::protocol::Route;
use litz_core::wake::Wake;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use wasapi::{
    AudioClient, AudioRenderClient, Direction, Handle, SampleType, StreamMode, WaveFormat,
};

const FRAME_BYTES: usize = 2 * size_of::<f32>();

/// A started render stream on one endpoint.
pub struct Output {
    client: AudioClient,
    render: AudioRenderClient,
    pub event: Handle,
}

impl Output {
    pub fn open(route: &Route) -> Result<Self> {
        let device = select(route)?;
        let mut client = device.get_iaudioclient()?;
        client.initialize_client(
            &WaveFormat::new(32, 32, SampleType::Float, pcm::RATE as usize, 2, None),
            Direction::Render,
            StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 200_000,
            },
            None,
        )?;
        let event = client.set_get_eventhandle()?;
        let render = client.get_audiorenderclient()?;
        client.start_stream()?;
        Ok(Self {
            client,
            render,
            event,
        })
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

/// What the audio loop owns of the phone's audio.
pub struct Phone {
    pub output: Option<Output>,
    pcm: PcmConsumer,
    demand: rtrb::Producer<Demand>,
    reset: Arc<AtomicBool>,
    fault: Arc<AtomicBool>,
    bytes: [u8; pcm::CAPACITY * size_of::<f32>()],
}

impl Phone {
    pub fn new(output: Output) -> (Self, PhonePort) {
        let (producer, consumer) = pcm::channel();
        let (demand, demands) = rtrb::RingBuffer::new(8);
        let reset = Arc::new(AtomicBool::new(true));
        let fault = Arc::new(AtomicBool::new(false));
        let port = PhonePort {
            pcm: producer,
            demand: demands,
            reset: reset.clone(),
            fault: fault.clone(),
        };
        let phone = Self {
            output: Some(output),
            pcm: consumer,
            demand,
            reset,
            fault,
            bytes: [0; pcm::CAPACITY * size_of::<f32>()],
        };
        (phone, port)
    }

    /// Writes what the endpoint has room for and asks the network for as
    /// much again. An endpoint that fails is dropped and reported.
    pub fn feed(&mut self, wake: &Wake) {
        let Some(output) = &self.output else {
            return;
        };
        let restart = self.reset.swap(false, Ordering::AcqRel);
        if restart {
            self.pcm.clear();
        }
        let written = (|| -> Result<usize> {
            let frames = output.client.get_available_space_in_frames()? as usize;
            let size = (frames * FRAME_BYTES).min(self.bytes.len()) / FRAME_BYTES * FRAME_BYTES;
            self.pcm.render(&mut self.bytes[..size]);
            output.render.write_to_device(&self.bytes[..size], None)?;
            Ok(size / FRAME_BYTES)
        })();
        match written {
            Ok(0) => {
                if restart {
                    self.reset.store(true, Ordering::Release);
                }
            }
            Ok(frames) => {
                let demand = Demand {
                    frames,
                    at: Instant::now(),
                    reset: restart,
                };
                if self.demand.push(demand).is_err() {
                    self.reset.store(true, Ordering::Release);
                }
                wake.signal();
            }
            Err(error) => {
                crate::log::warning!("the phone's audio stopped: {error}");
                self.output = None;
                self.fault.store(true, Ordering::Release);
                wake.signal();
            }
        }
    }
}
