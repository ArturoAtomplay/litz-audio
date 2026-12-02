use litz_core::protocol::FRAME;

const LEVEL_RELEASE_FRAMES: u16 = (0.200 * 48000.0 / FRAME as f64) as u16;
const COMPRESSOR_THRESHOLD_DB: f32 = -10.0;
const COMPRESSOR_RATIO: f32 = 3.0;
const COMPRESSOR_KNEE_DB: f32 = 6.0;
// One-pole time constants at 48 kHz: a 10 ms RMS window, then 5 ms attack
// and 150 ms release on the gain.
const COMPRESSOR_WINDOW: f32 = 1.0 / 480.0;
const COMPRESSOR_ATTACK: f32 = 1.0 / 240.0;
const COMPRESSOR_RELEASE: f32 = 1.0 / 7200.0;

/// Bounded RMS level adaptation, a compressor for what it is too slow to
/// follow, and a sample-peak envelope limiter. Gain rises slowly on periodic
/// voiced input; non-voiced noise cannot pump it, and the compressor only
/// lowers loud passages.
#[derive(Clone, Copy)]
pub(super) struct Level {
    pub(super) automatic: bool,
    pub(super) gain_db: f32,
    power: f32,
    compressor: f32,
    pub(super) limiter: f32,
    inactive_frames: u16,
}
impl Level {
    pub(super) fn new(automatic: bool) -> Self {
        Self {
            automatic,
            gain_db: 0.0,
            power: 0.0,
            compressor: 1.0,
            limiter: 1.0,
            inactive_frames: 0,
        }
    }
    pub(super) fn process(&mut self, samples: &mut [f32; FRAME], periodicity: f32) {
        let rms = (samples.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
        let speech = self.automatic && rms > 0.001 && periodicity > 0.55;
        if self.automatic && speech {
            self.inactive_frames = 0;
            let target = (-16.0 - 20.0 * rms.log10()).clamp(0.0, 18.0);
            // 3 dB/s increase, 12 dB/s decrease, at 100 blocks per second.
            self.gain_db += (target - self.gain_db).clamp(-0.12, 0.03);
        } else if self.automatic {
            self.inactive_frames = self.inactive_frames.saturating_add(1);
            if rms > 0.01 {
                let target = (-16.0 - 20.0 * rms.log10()).clamp(0.0, 18.0);
                self.gain_db += (target - self.gain_db).clamp(-0.12, 0.0);
            }
            if self.inactive_frames >= LEVEL_RELEASE_FRAMES {
                self.gain_db += (-self.gain_db).clamp(-0.06, 0.06);
            }
        }
        if !self.automatic {
            self.inactive_frames = 0;
            self.gain_db += (-self.gain_db).clamp(-0.3, 0.3);
        }
        let gain = 10f32.powf(self.gain_db / 20.0);
        for sample in samples {
            let x = *sample * gain;
            self.power += (x * x - self.power) * COMPRESSOR_WINDOW;
            let target = if self.automatic {
                compression(self.power)
            } else {
                1.0
            };
            let rate = if target < self.compressor {
                COMPRESSOR_ATTACK
            } else {
                COMPRESSOR_RELEASE
            };
            self.compressor += (target - self.compressor) * rate;
            let x = x * self.compressor;
            let required = (0.95 / x.abs().max(0.95)).min(1.0);
            self.limiter = required.min(self.limiter + (1.0 - self.limiter) * 0.0002);
            *sample = x * self.limiter;
        }
    }
}

/// Downward gain for an RMS power, on a soft knee.
fn compression(power: f32) -> f32 {
    let over = 10.0 * power.max(1e-12).log10() - COMPRESSOR_THRESHOLD_DB;
    let half = COMPRESSOR_KNEE_DB / 2.0;
    let slope = 1.0 - 1.0 / COMPRESSOR_RATIO;
    if over <= -half {
        return 1.0;
    }
    let reduction = if over < half {
        slope * (over + half).powi(2) / (2.0 * COMPRESSOR_KNEE_DB)
    } else {
        slope * over
    };
    10f32.powf(-reduction / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::voice::periodicity::periodicity;
    #[test]
    fn automatic_level_is_bounded_slow_and_does_not_raise_silence() {
        let mut level = Level::new(true);
        for _ in 0..1000 {
            level.process(&mut [0.0001; FRAME], 0.0);
        }
        assert_eq!(level.gain_db, 0.0);
        let voice = std::array::from_fn(|i| {
            let phase = i as f32 * std::f32::consts::TAU * 200.0 / 48000.0;
            0.02 * phase.sin()
        });
        let mut frame = voice;
        level.process(&mut frame, 0.8);
        assert!((level.gain_db - 0.03).abs() < 1e-6);
        for _ in 0..1000 {
            let mut frame = voice;
            level.process(&mut frame, 0.8);
        }
        assert!(level.gain_db <= 18.0);
        let mut loud = [16.0; FRAME];
        level.process(&mut loud, 0.0);
        assert!(loud.iter().all(|v| v.abs() <= 0.951));
    }
    #[test]
    fn compressor_lowers_only_loud_passages_with_automatic_level() {
        let sine = |amplitude: f32, block: usize| -> [f32; FRAME] {
            std::array::from_fn(|i| {
                let phase = (block * FRAME + i) as f32 * std::f32::consts::TAU * 220.0 / 48000.0;
                amplitude * phase.sin()
            })
        };
        let rms =
            |frame: &[f32; FRAME]| (frame.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
        for (amplitude, automatic, expected) in
            [(0.1, true, 0.0707), (0.7, true, 0.367), (0.7, false, 0.495)]
        {
            let mut level = Level::new(automatic);
            let mut output = [0.0; FRAME];
            for block in 0..100 {
                output = sine(amplitude, block);
                level.process(&mut output, 0.0);
            }
            assert_eq!(level.gain_db, 0.0);
            assert!(
                (rms(&output) - expected).abs() < 0.01,
                "{amplitude} {automatic}"
            );
        }
    }
    #[test]
    fn automatic_level_preserves_an_already_loud_voice() {
        let mut level = Level::new(true);
        let mut output = [0.0; FRAME];
        for block in 0..100 {
            output = std::array::from_fn(|i| {
                let phase = (block * FRAME + i) as f32 * std::f32::consts::TAU * 220.0 / 48000.0;
                0.3 * phase.sin()
            });
            level.process(&mut output, 0.8);
        }
        let rms = (output.iter().map(|sample| sample * sample).sum::<f32>() / FRAME as f32).sqrt();
        assert!(level.gain_db >= 0.0);
        assert!(
            rms > 0.2,
            "automatic level attenuated an already clear voice"
        );
    }
    #[test]
    fn automatic_level_lifts_quiet_voiced_sound_without_pumping_room_noise() {
        let mut level = Level::new(true);
        let mut seed = 19u32;
        for _ in 0..100 {
            let mut noise = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                seed as i32 as f32 / i32::MAX as f32 * 0.04
            });
            level.process(&mut noise, 0.0);
        }
        assert_eq!(level.gain_db, 0.0);
        for block in 0..100 {
            let mut voice = std::array::from_fn(|i| {
                let phase = (block * FRAME + i) as f32 * std::f32::consts::TAU * 200.0 / 48000.0;
                0.003 * phase.sin()
            });
            level.process(&mut voice, 0.8);
        }
        assert!(level.gain_db > 2.0, "quiet voice was not raised");
        for _ in 0..100 {
            let mut noise = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                seed as i32 as f32 / i32::MAX as f32 * 0.04
            });
            level.process(&mut noise, 0.0);
        }
        assert!(level.gain_db < 0.1, "noise retained the voice gain");
        assert_eq!(periodicity(&[0.02; FRAME], &[0.02; FRAME]), 0.0);
    }
}
