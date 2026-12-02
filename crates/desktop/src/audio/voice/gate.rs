use litz_core::protocol::{FRAME, InputSensitivity};

const HOLD_FRAMES: u8 = (0.200 * 48000.0 / FRAME as f64) as u8;
const AUTOMATIC_THRESHOLD_FACTOR: f32 = 4.0;
const GATE_ATTACK: f32 = 1.0 / 240.0;
const GATE_RELEASE_SAMPLES: f32 = 0.150 * 48000.0;
const GATE_FLOOR: f32 = 0.001;

/// Opens over 5 ms of the lookahead frame and, once the hold ends, fades to
/// -60 dB over 150 ms before muting, so word endings are not cut.
pub(super) struct Gate {
    previous: [f32; FRAME],
    ready: bool,
    open: bool,
    gain: f32,
    hold: u8,
    noise_floor: f32,
}
impl Default for Gate {
    fn default() -> Self {
        Self {
            previous: [0.0; FRAME],
            ready: false,
            open: false,
            gain: 0.0,
            hold: 0,
            noise_floor: 0.001,
        }
    }
}
impl Gate {
    pub(super) fn process(
        &mut self,
        samples: &mut [f32; FRAME],
        input: &[f32; FRAME],
        sensitivity: InputSensitivity,
        periodicity: f32,
    ) {
        if sensitivity == InputSensitivity::Off {
            *self = Self::default();
            return;
        }
        let rms = (input.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
        let threshold = match sensitivity {
            InputSensitivity::Off => unreachable!(),
            InputSensitivity::Automatic => {
                (self.noise_floor * AUTOMATIC_THRESHOLD_FACTOR).clamp(0.004, 0.06)
            }
            InputSensitivity::Manual(db) => 10f32.powf(db as f32 / 20.0),
        };
        let was_open = self.open;
        if rms >= threshold {
            self.open = true;
            self.hold = HOLD_FRAMES;
        } else if self.open {
            if rms >= threshold * 0.5 {
                self.hold = HOLD_FRAMES;
            } else {
                self.hold = self.hold.saturating_sub(1);
                self.open = self.hold != 0;
            }
        }
        if sensitivity == InputSensitivity::Automatic
            && !was_open
            && !self.open
            && periodicity < 0.45
        {
            let rate = if rms > self.noise_floor { 0.005 } else { 0.01 };
            self.noise_floor = (self.noise_floor * (1.0 - rate) + rms * rate).clamp(0.0005, 0.03);
        }
        let current = *samples;
        if self.ready {
            *samples = self.previous;
        } else {
            samples.fill(0.0);
        }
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
        self.previous = current;
        self.ready = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::voice::periodicity::periodicity;
    fn process_gate(
        gate: &mut Gate,
        previous_input: &mut [f32; FRAME],
        samples: &mut [f32; FRAME],
        mode: InputSensitivity,
    ) {
        let input = *samples;
        let p = periodicity(previous_input, &input);
        *previous_input = input;
        gate.process(samples, &input, mode, p);
    }
    #[test]
    fn gate_keeps_a_leading_frame_and_holds_short_pauses() {
        let mut gate = Gate::default();
        let mode = InputSensitivity::Manual(-40);
        let mut previous_input = [0.0; FRAME];
        let mut quiet = [0.001; FRAME];
        process_gate(&mut gate, &mut previous_input, &mut quiet, mode);
        assert_eq!(quiet, [0.0; FRAME]);
        let mut speech = [0.1; FRAME];
        process_gate(&mut gate, &mut previous_input, &mut speech, mode);
        assert!(speech[FRAME - 1] > 0.0);
        let mut speech = [0.1; FRAME];
        process_gate(&mut gate, &mut previous_input, &mut speech, mode);
        assert!(speech.iter().all(|sample| *sample > 0.0));
        for _ in 0..19 {
            let mut pause = [0.0; FRAME];
            process_gate(&mut gate, &mut previous_input, &mut pause, mode);
            assert!(gate.open);
        }
        let mut pause = [0.0; FRAME];
        process_gate(&mut gate, &mut previous_input, &mut pause, mode);
        assert!(!gate.open);
        let mut dry = [0.2; FRAME];
        process_gate(
            &mut gate,
            &mut previous_input,
            &mut dry,
            InputSensitivity::Off,
        );
        assert_eq!(dry, [0.2; FRAME]);
    }
    #[test]
    fn automatic_gate_does_not_learn_active_audio_as_noise() {
        let mut gate = Gate::default();
        let mut previous_input = [0.0; FRAME];
        let mut seed = 1u32;
        for _ in 0..400 {
            let mut noise = [0.0; FRAME];
            for sample in &mut noise {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *sample = (seed as f32 / u32::MAX as f32 - 0.5) * 0.08;
            }
            process_gate(
                &mut gate,
                &mut previous_input,
                &mut noise,
                InputSensitivity::Automatic,
            );
        }
        assert!(gate.open);
        assert_eq!(gate.noise_floor, 0.001);
        let mut speech = [0.1; FRAME];
        process_gate(
            &mut gate,
            &mut previous_input,
            &mut speech,
            InputSensitivity::Automatic,
        );
        assert!(gate.open);
    }
    #[test]
    fn manual_gate_uses_input_before_voice_effects() {
        let mut gate = Gate::default();
        let input = [0.05; FRAME];
        let mut processed = [0.005; FRAME];
        gate.process(&mut processed, &input, InputSensitivity::Manual(-40), 0.0);
        assert!(gate.open);
        let mut processed = [0.005; FRAME];
        gate.process(&mut processed, &input, InputSensitivity::Manual(-40), 0.0);
        assert!(processed.iter().all(|sample| *sample > 0.0));
    }
    #[test]
    fn gate_fades_out_over_its_release_instead_of_cutting() {
        let mut gate = Gate::default();
        let mode = InputSensitivity::Manual(-40);
        let mut previous_input = [0.0; FRAME];
        for _ in 0..3 {
            process_gate(&mut gate, &mut previous_input, &mut [0.1; FRAME], mode);
        }
        let mut closing = None;
        let mut frames = Vec::new();
        for frame in 0..60 {
            let mut room = [0.004; FRAME];
            process_gate(&mut gate, &mut previous_input, &mut room, mode);
            if !gate.open && closing.is_none() {
                closing = Some(frame);
            }
            frames.push(room);
        }
        let closing = closing.unwrap();
        assert!(frames[closing][FRAME - 1] > 0.002);
        let fading = &frames[closing + 5];
        assert!(fading.iter().all(|s| *s > 0.0 && *s < 0.004));
        assert!(fading.windows(2).all(|w| w[1] <= w[0]));
        assert!(frames[closing + 16..].iter().flatten().all(|s| *s == 0.0));
    }
    #[test]
    fn automatic_gate_noise_floor_recovers_after_the_room_quiets() {
        let mut gate = Gate {
            noise_floor: 0.025,
            ..Gate::default()
        };

        let mut seed = 3u32;
        let mut previous_input = [0.0; FRAME];
        let mut recovered_at = None;
        for frame in 0..2000 {
            let mut quiet = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed as i32 as f32 / i32::MAX as f32 * 0.001
            });
            let input = quiet;
            let p = periodicity(&previous_input, &input);
            previous_input = input;
            gate.process(&mut quiet, &input, InputSensitivity::Automatic, p);
            if gate.noise_floor < 0.0025 {
                recovered_at = Some(frame);
                break;
            }
        }
        assert!(
            recovered_at.is_some_and(|frame| frame < 500),
            "noise floor took {recovered_at:?} frames to release after the room quieted"
        );
    }
}
