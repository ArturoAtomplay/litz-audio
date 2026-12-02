use litz_core::protocol::FRAME;

/// Voice activity from which a frame may be speech.
const POSSIBLE_SPEECH: f32 = 0.5;
const BLOCK_FRAMES: u8 = (0.100 * 48000.0 / FRAME as f64) as u8;
/// Unvoiced consonants and breaths sit within 300 ms of the voiced frames of
/// a word, on either side.
const MARGIN_BLOCKS: usize = 3;
const SMOOTHING: f32 = 0.100 / 0.5;
/// 6 dB/s, so noise that comes and goes does not pump the gain.
const FALL_DB: f32 = 6.0 * 0.100;

/// The level of the 100 ms blocks at least 300 ms away from any frame that
/// may be speech: their mean power over half a second, which it follows up
/// at once and down at `FALL_DB` per block. A mean rather than a minimum,
/// because typing, chewing or a vacuum are heard at their mean, far above
/// their quietest frames. Each block waits for the margin after it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct NoiseFloor {
    mean: Option<f32>,
    db: f32,
    pending: [f32; MARGIN_BLOCKS],
    pending_len: usize,
    next: usize,
    block: f32,
    block_frames: u8,
    hangover: u8,
}
impl Default for NoiseFloor {
    fn default() -> Self {
        Self {
            mean: None,
            db: f32::MIN,
            pending: [0.0; MARGIN_BLOCKS],
            pending_len: 0,
            next: 0,
            block: 0.0,
            block_frames: 0,
            hangover: 0,
        }
    }
}
impl NoiseFloor {
    pub(super) fn update(&mut self, power: f32, speech: f32) {
        if speech >= POSSIBLE_SPEECH {
            self.pending_len = 0;
            self.block = 0.0;
            self.block_frames = 0;
            self.hangover = MARGIN_BLOCKS as u8 * BLOCK_FRAMES;
            return;
        }
        if self.hangover > 0 {
            self.hangover -= 1;
            return;
        }
        self.block += power;
        self.block_frames += 1;
        if self.block_frames < BLOCK_FRAMES {
            return;
        }
        let block = self.block / f32::from(BLOCK_FRAMES);
        self.block = 0.0;
        self.block_frames = 0;
        if self.pending_len == MARGIN_BLOCKS {
            let oldest = self.pending[self.next];
            let mean = self.mean.get_or_insert(oldest);
            *mean += (oldest - *mean) * SMOOTHING;
            self.db = (10.0 * mean.max(1e-12).log10()).max(self.db - FALL_DB);
        } else {
            self.pending_len += 1;
        }
        self.pending[self.next] = block;
        self.next = (self.next + 1) % MARGIN_BLOCKS;
    }
    /// None until the first block clear of speech.
    pub(super) fn db(&self) -> Option<f32> {
        self.mean.map(|_| self.db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn background_is_the_mean_away_from_speech_and_falls_slowly() {
        let mut noise = NoiseFloor::default();
        for frame in 0..200 {
            let power = if frame % 4 == 0 { 4e-4 } else { 1e-6 };
            noise.update(power, 0.0);
        }
        let mean_db = 10.0 * (1e-4f32 + 0.75e-6).log10();
        assert!((noise.db().unwrap() - mean_db).abs() < 1.5);
        for _ in 0..100 {
            noise.update(1e-1, 1.0);
        }
        assert!((noise.db().unwrap() - mean_db).abs() < 1.5);
        for _ in 0..70 + 100 {
            noise.update(1e-9, 0.0);
        }
        let fallen = mean_db - noise.db().unwrap();
        assert!(fallen > 5.0 && fallen < 6.5, "{fallen}");
    }
}
