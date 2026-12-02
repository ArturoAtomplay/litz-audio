use super::noise_floor::NoiseFloor;
use litz_core::protocol::FRAME;

/// Mean power of speech frames, which puts active speech near -19 dBFS.
const LEVEL_TARGET_DB: f32 = -16.0;
const LEVEL_GAIN_MAX_DB: f32 = 30.0;
const LEVEL_CUT_MAX_DB: f32 = 20.0;
/// ACX's ceiling for the noise floor of a voice recording.
const LEVEL_NOISE_MAX_DB: f32 = -60.0;
// Per 10 ms frame: 20 dB/s up, 30 dB/s down.
const LEVEL_RISE_DB: f32 = 0.2;
const LEVEL_FALL_DB: f32 = 0.3;
/// Voice activity that teaches the talker's level.
const SPEECH: f32 = 0.9;
const LEVEL_SPEECH_FRAMES: u16 = (1.0 * 48000.0 / FRAME as f64) as u16;
const COMPRESSOR_THRESHOLD_DB: f32 = -10.0;
const COMPRESSOR_RATIO: f32 = 3.0;
const COMPRESSOR_KNEE_DB: f32 = 6.0;
// One-pole time constants at 48 kHz: a 10 ms RMS window, then 5 ms attack
// and 150 ms release on the gain.
const COMPRESSOR_WINDOW: f32 = 1.0 / 480.0;
const COMPRESSOR_ATTACK: f32 = 1.0 / 240.0;
const COMPRESSOR_RELEASE: f32 = 1.0 / 7200.0;

/// Learns the talker's level from speech frames and holds the gain through
/// pauses. The gain never lifts the background above `LEVEL_NOISE_MAX_DB`; a
/// compressor lowers loud passages; the pipeline's limiter catches the rest.
/// What it learned outlives stream resets, the envelopes do not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Level {
    pub(super) automatic: bool,
    pub(super) gain_db: f32,
    pub(super) speech_power: f32,
    speech_frames: u16,
    noise: NoiseFloor,
    power: f32,
    pub(super) compressor: f32,
}
impl Level {
    pub(super) fn new(automatic: bool) -> Self {
        Self {
            automatic,
            gain_db: 0.0,
            speech_power: 0.0,
            speech_frames: 0,
            noise: NoiseFloor::default(),
            power: 0.0,
            compressor: 1.0,
        }
    }
    pub(super) fn restart(self, automatic: bool) -> Self {
        Self {
            automatic,
            power: 0.0,
            compressor: 1.0,
            ..self
        }
    }
    pub(super) fn process(&mut self, samples: &mut [f32; FRAME], speech: f32) {
        let target_db = if self.automatic {
            let power = samples.iter().map(|x| x * x).sum::<f32>() / FRAME as f32;
            self.noise.update(power, speech);
            if speech >= SPEECH {
                self.speech_frames = (self.speech_frames + 1).min(LEVEL_SPEECH_FRAMES);
                self.speech_power += (power - self.speech_power) / f32::from(self.speech_frames);
            }
            match self.noise.db() {
                Some(noise_db) if self.speech_frames > 0 => {
                    let voice_db = LEVEL_TARGET_DB - 10.0 * self.speech_power.max(1e-12).log10();
                    let noise_db = LEVEL_NOISE_MAX_DB - noise_db;
                    voice_db
                        .min(noise_db.max(0.0))
                        .clamp(-LEVEL_CUT_MAX_DB, LEVEL_GAIN_MAX_DB)
                }
                _ => self.gain_db,
            }
        } else {
            0.0
        };
        let previous = 10f32.powf(self.gain_db / 20.0);
        self.gain_db += (target_db - self.gain_db).clamp(-LEVEL_FALL_DB, LEVEL_RISE_DB);
        let step = (10f32.powf(self.gain_db / 20.0) - previous) / FRAME as f32;
        for (i, sample) in samples.iter_mut().enumerate() {
            let x = *sample * (previous + step * (i + 1) as f32);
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
            *sample = x * self.compressor;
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
    #[test]
    fn quiet_voice_rises_to_speech_level_unless_that_lifts_the_room_past_the_ceiling() {
        let voice: [f32; FRAME] = std::array::from_fn(|i| {
            0.01 * (i as f32 * std::f32::consts::TAU * 200.0 / 48000.0).sin()
        });
        let voice_db = 10.0 * (0.01f32 * 0.01 / 2.0).log10();
        for (room_db, expected_db) in [
            (-100.0, LEVEL_TARGET_DB - voice_db),
            (-70.0, LEVEL_NOISE_MAX_DB + 70.0),
        ] {
            let room: [f32; FRAME] = std::array::from_fn(|i| {
                10f32.powf(room_db / 20.0) * if i % 2 == 0 { 1.0 } else { -1.0 }
            });
            let mut level = Level::new(true);
            for _ in 0..10 {
                for _ in 0..100 {
                    level.process(&mut voice.clone(), 1.0);
                }
                for _ in 0..100 {
                    level.process(&mut room.clone(), 0.0);
                }
            }
            assert!(
                (level.gain_db - expected_db).abs() < 0.5,
                "{room_db}: {}",
                level.gain_db
            );
        }
    }
}
