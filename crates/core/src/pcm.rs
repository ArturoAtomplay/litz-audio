use rtrb::{Consumer, Producer, RingBuffer};

pub const RATE: u32 = 48_000;
pub const CAPACITY: usize = 4096;

pub struct PcmProducer(Producer<f32>);
pub struct PcmConsumer(Consumer<f32>);

pub fn channel() -> (PcmProducer, PcmConsumer) {
    let (tx, rx) = RingBuffer::new(CAPACITY);
    (PcmProducer(tx), PcmConsumer(rx))
}

impl PcmProducer {
    pub fn push(&mut self, samples: &[f32]) -> usize {
        let count = samples.len().min(self.0.slots());
        self.0
            .write_chunk_uninit(count)
            .map_or(0, |chunk| chunk.fill_from_iter(samples.iter().copied()))
    }

    pub fn free_samples(&self) -> usize {
        self.0.slots()
    }
}

impl PcmConsumer {
    /// Write native-endian f32 samples into a byte buffer of any length.
    /// Missing samples and trailing bytes become silence. Returns how many
    /// ring samples were written.
    pub fn render(&mut self, bytes: &mut [u8]) -> usize {
        if self.0.is_abandoned() {
            self.clear();
            bytes.fill(0);
            return 0;
        }
        let (frames, remainder) = bytes.as_chunks_mut::<4>();
        let count = frames.len().min(self.0.slots());
        let Ok(queued) = self.0.read_chunk(count) else {
            bytes.fill(0);
            return 0;
        };
        let (first, second) = queued.as_slices();
        let (filled, silent) = frames.split_at_mut(count);
        for (frame, sample) in filled.iter_mut().zip(first.iter().chain(second)) {
            *frame = sample.to_ne_bytes();
        }
        queued.commit_all();
        silent.as_flattened_mut().fill(0);
        remainder.fill(0);
        count
    }

    /// Discard currently queued samples. Call from the audio callback after a reset.
    pub fn clear(&mut self) {
        if let Ok(queued) = self.0.read_chunk(self.0.slots()) {
            queued.commit_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Vec<f32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_ne_bytes(*b))
            .collect()
    }

    #[test]
    fn empty_and_disconnected_are_silent() {
        let (mut tx, mut rx) = channel();
        tx.push(&[1.0; CAPACITY]);
        drop(tx);
        let mut bytes = [255; 1031];
        assert_eq!(rx.render(&mut bytes), 0);
        assert!(bytes.iter().all(|&b| b == 0));
    }

    #[test]
    fn bounded_overflow_wraparound_and_arbitrary_callback_sizes() {
        let (mut tx, mut rx) = channel();
        assert_eq!(tx.push(&[0.25; CAPACITY + 1]), CAPACITY);
        assert_eq!(tx.free_samples(), 0);
        let mut first = [0; 13 * 4];
        assert_eq!(rx.render(&mut first), 13);
        assert_eq!(tx.push(&[0.5; 13]), 13);
        let mut rest = vec![255; (CAPACITY + 17) * 4];
        assert_eq!(rx.render(&mut rest), CAPACITY);
        let values = decode(&rest);
        assert!(values[..CAPACITY - 13].iter().all(|&s| s == 0.25));
        assert!(values[CAPACITY - 13..CAPACITY].iter().all(|&s| s == 0.5));
        assert!(values[CAPACITY..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn reset_drops_stale_audio() {
        let (mut tx, mut rx) = channel();
        tx.push(&[1.0; 100]);
        rx.clear();
        tx.push(&[0.5]);
        let mut bytes = [255; 12];
        assert_eq!(rx.render(&mut bytes), 1);
        assert_eq!(decode(&bytes), [0.5, 0.0, 0.0]);
    }
}
