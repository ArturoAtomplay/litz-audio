use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

/// The phone's own playback, captured by the app, on its way to the
/// computer. The app's capture thread writes; the engine reads.
pub(super) struct Feed {
    pub(super) producer: Mutex<rtrb::Producer<f32>>,
    pub(super) consumer: Mutex<rtrb::Consumer<f32>>,
    pub(super) ready: tokio::sync::Notify,
}

/// Interleaved stereo samples the feed holds: 200 ms.
const FEED_SAMPLES: usize = litz_core::pcm::RATE as usize * 2 / 5;

impl Default for Feed {
    fn default() -> Self {
        let (producer, consumer) = rtrb::RingBuffer::new(FEED_SAMPLES);
        Self {
            producer: Mutex::new(producer),
            consumer: Mutex::new(consumer),
            ready: tokio::sync::Notify::new(),
        }
    }
}

impl Feed {
    pub(super) fn clear(&self) {
        let mut consumer = self.consumer.lock().unwrap();
        let queued = consumer.slots();
        if let Ok(chunk) = consumer.read_chunk(queued) {
            chunk.commit_all();
        }
    }
}

/// What every connection shares with the app's threads.
#[derive(Clone, Default)]
pub(super) struct Shared {
    pub(super) rms: Arc<AtomicU32>,
    pub(super) feed: Arc<Feed>,
}
