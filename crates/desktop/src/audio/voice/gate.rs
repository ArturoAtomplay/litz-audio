use super::noise_floor::NoiseFloor;
use litz_core::protocol::{FRAME, InputSensitivity};

/// Voice activity notices a word one or two frames after it starts.
const LOOKAHEAD_FRAMES: usize = 2;
const HOLD_FRAMES: u8 = (0.200 * 48000.0 / FRAME as f64) as u8;
/// Sound at the threshold keeps the automatic gate open this long after the
/// last frame that may be speech, so a steady noise cannot hold it open.
const SPEECH_GAP_FRAMES: u8 = (0.500 * 48000.0 / FRAME as f64) as u8;
const AUTOMATIC_THRESHOLD_FACTOR: f32 = 4.0;
/// Voice activity that opens the automatic gate, so typing, clicks
/// and bumps above the threshold stay muted.
const AUTOMATIC_SPEECH: f32 = 0.5;
/// Until it has heard the room, only clear speech opens it.
const AUTOMATIC_SPEECH_UNKNOWN_ROOM: f32 = 0.9;
const GATE_ATTACK: f32 = 1.0 / 240.0;
const GATE_RELEASE_SAMPLES: f32 = 0.150 * 48000.0;
const GATE_FLOOR: f32 = 0.001;

/// Opens over 5 ms, `LOOKAHEAD_FRAMES` before the frame that opened it, and
/// once the hold ends fades to -60 dB over 150 ms before muting, so neither
/// the start nor the end of a word is cut.
pub(super) struct Gate {
    delayed: [[f32; FRAME]; LOOKAHEAD_FRAMES],
    open: bool,
    gain: f32,
    hold: u8,
    since_speech: u8,
    noise: NoiseFloor,
}
impl Default for Gate {
    fn default() -> Self {
        Self {
            delayed: [[0.0; FRAME]; LOOKAHEAD_FRAMES],
            open: false,
            gain: 0.0,
            hold: 0,
            since_speech: 0,
            noise: NoiseFloor::default(),
        }
    }
}
impl Gate {
    /// Closed and empty, but still knowing the room.
    pub(super) fn restart(&self) -> Self {
        Self {
            noise: self.noise,
            ..Self::default()
        }
    }
    pub(super) fn process(
        &mut self,
        samples: &mut [f32; FRAME],
        key: &[f32; FRAME],
        sensitivity: InputSensitivity,
        speech: f32,
    ) {
        if sensitivity == InputSensitivity::Off {
            *self = self.restart();
            return;
        }
        let power = key.iter().map(|x| x * x).sum::<f32>() / FRAME as f32;
        self.noise.update(power, speech);
        let rms = power.sqrt();
        let (threshold, opening_speech) = match sensitivity {
            InputSensitivity::Off => unreachable!(),
            InputSensitivity::Automatic => match self.noise.db() {
                Some(db) => {
                    let floor = 10f32.powf(db / 20.0);
                    let threshold = (floor * AUTOMATIC_THRESHOLD_FACTOR).clamp(0.001, 0.06);
                    (threshold, AUTOMATIC_SPEECH)
                }
                None => (0.001, AUTOMATIC_SPEECH_UNKNOWN_ROOM),
            },
            InputSensitivity::Manual(db) => (10f32.powf(db as f32 / 20.0), 0.0),
        };
        if speech >= opening_speech.min(AUTOMATIC_SPEECH) {
            self.since_speech = 0;
        } else {
            self.since_speech = self.since_speech.saturating_add(1);
        }
        if rms >= threshold && speech >= opening_speech {
            self.open = true;
            self.hold = HOLD_FRAMES;
        } else if self.open {
            if rms >= threshold * 0.5 && self.since_speech < SPEECH_GAP_FRAMES {
                self.hold = HOLD_FRAMES;
            } else {
                self.hold = self.hold.saturating_sub(1);
                self.open = self.hold != 0;
            }
        }
        let current = *samples;
        *samples = self.delayed[0];
        self.delayed.copy_within(1.., 0);
        self.delayed[LOOKAHEAD_FRAMES - 1] = current;
        let release = GATE_FLOOR.powf(1.0 / GATE_RELEASE_SAMPLES);
        for sample in samples.iter_mut() {
            self.gain = if self.open {
                (self.gain + GATE_ATTACK).min(1.0)
            } else if self.gain > GATE_FLOOR {
                self.gain * release
            } else {
                0.0
            };
            *sample *= self.gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run(gate: &mut Gate, level: f32, speech: f32, mode: InputSensitivity) -> [f32; FRAME] {
        let mut frame = [level; FRAME];
        gate.process(&mut frame, &[level; FRAME], mode, speech);
        frame
    }
    #[test]
    fn automatic_gate_opens_for_speech_but_not_for_a_click_as_loud() {
        let mut gate = Gate::default();
        for _ in 0..200 {
            run(&mut gate, 0.001, 0.0, InputSensitivity::Automatic);
        }
        run(&mut gate, 0.1, 0.0, InputSensitivity::Automatic);
        assert_eq!(
            run(&mut gate, 0.001, 0.0, InputSensitivity::Automatic),
            [0.0; FRAME]
        );
        run(&mut gate, 0.1, 1.0, InputSensitivity::Automatic);
        run(&mut gate, 0.1, 1.0, InputSensitivity::Automatic);
        assert!(run(&mut gate, 0.1, 1.0, InputSensitivity::Automatic)[FRAME - 1] > 0.09);
    }
    #[test]
    fn manual_gate_holds_short_pauses_then_fades_out() {
        let mode = InputSensitivity::Manual(-40);
        let mut gate = Gate::default();
        assert_eq!(run(&mut gate, 0.001, 0.0, mode), [0.0; FRAME]);
        run(&mut gate, 0.1, 0.0, mode);
        run(&mut gate, 0.1, 0.0, mode);
        for _ in 1..HOLD_FRAMES {
            assert!(run(&mut gate, 0.004, 0.0, mode)[FRAME - 1] > 0.0039);
        }
        let fade: Vec<f32> = (0..20)
            .flat_map(|_| run(&mut gate, 0.004, 0.0, mode))
            .collect();
        assert!(fade[FRAME..].windows(2).all(|pair| pair[1] <= pair[0]));
        assert!(fade[5 * FRAME] > 0.0);
        assert_eq!(fade[16 * FRAME..], [0.0; 4 * FRAME]);
    }
}
