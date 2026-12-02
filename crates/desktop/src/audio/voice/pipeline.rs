use super::filter::{Biquad, HIGH_PASS_HZ, equalizer};
use super::gate::Gate;
use super::level::Level;
use super::limiter::Limiter;
use super::periodicity::periodicity;
use super::suppression;
use super::worker::Result;
use litz_core::protocol::{FRAME, InputSensitivity, VoiceSettings};

pub(super) struct Pipeline {
    high_pass: Biquad,
    noise: suppression::Processor,
    eq: [Biquad; 3],
    pub(super) level: Level,
    limiter: Limiter,
    gate: Gate,
    // Input of the previous frame; periodicity is measured pre-denoiser
    // because DeepFilterNet can suppress voiced vowels it misclassifies as noise.
    previous_input: [f32; FRAME],
    settings: VoiceSettings,
    eq_target: [Biquad; 3],
    settling: usize,
}
impl Pipeline {
    pub(super) fn configure(&mut self, settings: VoiceSettings) {
        if settings.eq_db != self.settings.eq_db {
            self.eq_target = equalizer(settings.eq_db);
            self.settling = 2400; // 50 ms coefficient ramp; retain delay state.
        }
        self.level.automatic = settings.auto_level;
        if settings.input_sensitivity != self.settings.input_sensitivity {
            self.gate = Gate::default();
        }
        self.settings = settings;
    }
    pub(super) fn reset(&mut self, settings: VoiceSettings) -> Result<()> {
        self.settings = settings;
        self.settling = 0;
        self.high_pass = Biquad::high_pass(HIGH_PASS_HZ);
        self.eq_target = equalizer(settings.eq_db);
        self.noise.reset(settings.suppression)?;
        self.eq = equalizer(settings.eq_db);
        self.level = Level::new(settings.auto_level);
        self.limiter = Limiter::default();
        self.gate = Gate::default();
        self.previous_input = [0.0; FRAME];
        Ok(())
    }
    pub(super) fn try_new(settings: VoiceSettings) -> Result<Self> {
        Ok(Self {
            settings,
            settling: 0,
            high_pass: Biquad::high_pass(HIGH_PASS_HZ),
            eq_target: equalizer(settings.eq_db),
            noise: suppression::Processor::try_new(settings.suppression)?,
            eq: equalizer(settings.eq_db),
            level: Level::new(settings.auto_level),
            limiter: Limiter::default(),
            gate: Gate::default(),
            previous_input: [0.0; FRAME],
        })
    }
    pub(super) fn process(&mut self, samples: &mut [f32; FRAME]) -> Result<()> {
        if samples.iter().any(|s| !s.is_finite() || s.abs() > 16.0) {
            return Err("Invalid microphone PCM".into());
        }
        if !self.settings.enabled() && self.settling == 0 && self.level.gain_db == 0.0 {
            self.high_pass.z = [0.0; 2];
            return Ok(());
        }
        for sample in samples.iter_mut() {
            *sample = self.high_pass.process(*sample);
        }
        let input = *samples;
        let p = if self.settings.auto_level
            || self.settings.input_sensitivity != InputSensitivity::Off
        {
            periodicity(&self.previous_input, &input)
        } else {
            0.0
        };
        self.noise.process(samples)?;
        if self.settling == 0 && self.settings.eq_db == [0; 3] {
            self.eq.iter_mut().for_each(|filter| filter.z = [0.0; 2]);
        } else {
            for sample in samples.iter_mut() {
                if self.settling > 0 {
                    for (filter, target) in self.eq.iter_mut().zip(&self.eq_target) {
                        for (value, goal) in filter.b.iter_mut().zip(target.b) {
                            *value += (goal - *value) / self.settling as f64;
                        }
                        for (value, goal) in filter.a.iter_mut().zip(target.a) {
                            *value += (goal - *value) / self.settling as f64;
                        }
                    }
                    self.settling -= 1;
                }
                for filter in &mut self.eq {
                    *sample = filter.process(*sample);
                }
            }
        }
        self.level.process(samples, p);
        for sample in samples.iter_mut() {
            *sample = self.limiter.process(*sample);
        }
        self.gate
            .process(samples, &input, self.settings.input_sensitivity, p);
        self.previous_input = input;
        if samples.iter().any(|s| !s.is_finite()) {
            return Err("Voice processor produced invalid PCM".into());
        }
        for sample in samples {
            *sample = sample.clamp(-1.0, 1.0);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sensitivity_alone_enables_the_voice_pipeline() {
        let settings = VoiceSettings {
            input_sensitivity: InputSensitivity::Manual(-40),
            ..Default::default()
        };
        assert!(settings.enabled());
        let mut pipeline = Pipeline::try_new(settings).unwrap();
        let mut quiet = [0.001; FRAME];
        pipeline.process(&mut quiet).unwrap();
        assert_eq!(quiet, [0.0; FRAME]);
        let tone = |frame: usize| {
            std::array::from_fn(|i| {
                let t = (frame * FRAME + i) as f32 / 48000.0;
                (std::f32::consts::TAU * 300.0 * t).sin() * 0.1
            })
        };
        let mut speech: [f32; FRAME] = tone(0);
        pipeline.process(&mut speech).unwrap();
        let mut speech = tone(1);
        pipeline.process(&mut speech).unwrap();
        let mut speech = tone(2);
        pipeline.process(&mut speech).unwrap();
        let rms = (speech.iter().map(|x| x * x).sum::<f32>() / FRAME as f32).sqrt();
        assert!(rms > 0.06);
    }
    #[test]
    fn sustained_tone_stays_audible_with_general_effects() {
        use litz_core::protocol::Suppression;
        let profiles = [
            (
                "rnnoise",
                VoiceSettings {
                    suppression: Suppression::Rnnoise,
                    ..Default::default()
                },
            ),
            (
                "level",
                VoiceSettings {
                    auto_level: true,
                    ..Default::default()
                },
            ),
            (
                "eq",
                VoiceSettings {
                    eq_db: [12, -12, 12],
                    ..Default::default()
                },
            ),
            (
                "rnnoise_all",
                VoiceSettings {
                    suppression: Suppression::Rnnoise,
                    auto_level: true,
                    eq_db: [12, -12, 12],
                    ..Default::default()
                },
            ),
        ];
        for (name, settings) in profiles {
            let mut pipeline = Pipeline::try_new(settings).unwrap();
            let mut powers = [0.0f64; 4];
            for block in 0..160 {
                let mut frame = std::array::from_fn(|i| {
                    let phase =
                        (block * FRAME + i) as f32 * std::f32::consts::TAU * 200.0 / 48000.0;
                    0.08 * phase.sin() + 0.04 * (2.0 * phase).sin()
                });
                pipeline.process(&mut frame).unwrap();
                assert!(
                    frame.iter().all(|x| x.is_finite() && x.abs() <= 1.0),
                    "{name}"
                );
                powers[block / 40] += frame.iter().map(|x| f64::from(x * x)).sum::<f64>();
            }
            let rms = powers.map(|p| (p / (40 * FRAME) as f64).sqrt());
            assert!(rms[3] > 0.04, "{name} erased sustained voice: {rms:?}");
            assert!(rms[3] > rms[2] * 0.85, "{name} kept fading voice: {rms:?}");
        }
    }
    #[test]
    fn room_reduction_does_not_gate_tones_across_pitch_range() {
        for pitch in [100.0f32, 120.0, 300.0, 380.0, 500.0] {
            let mut pipeline = Pipeline::try_new(VoiceSettings {
                auto_level: true,
                ..Default::default()
            })
            .unwrap();
            let (mut before, mut after) = (0.0f64, 0.0f64);
            for block in 0..120 {
                let mut frame = std::array::from_fn(|i| {
                    let phase =
                        (block * FRAME + i) as f32 * std::f32::consts::TAU * pitch / 48000.0;
                    0.08 * phase.sin() + 0.04 * (2.0 * phase).sin()
                });
                if block >= 80 {
                    before += frame.iter().map(|x| f64::from(x * x)).sum::<f64>();
                }
                pipeline.process(&mut frame).unwrap();
                if block >= 80 {
                    after += frame.iter().map(|x| f64::from(x * x)).sum::<f64>();
                }
            }
            assert!(
                after > before * 0.4,
                "room gated {pitch} Hz voice: {before} -> {after}"
            );
        }
    }
    #[test]
    fn live_eq_and_level_edits_preserve_history_and_ramp() {
        let settings = VoiceSettings {
            auto_level: true,
            ..Default::default()
        };
        let mut pipeline = Pipeline::try_new(settings).unwrap();
        for _ in 0..100 {
            pipeline.process(&mut [0.02; FRAME]).unwrap();
        }
        let previous_gain = pipeline.level.gain_db;
        let previous_state = pipeline.eq[0].z;
        pipeline.configure(VoiceSettings {
            eq_db: [12, -12, 6],
            ..settings
        });
        assert_eq!(pipeline.level.gain_db, previous_gain);
        assert_eq!(pipeline.eq[0].z, previous_state);
        assert_eq!(pipeline.settling, 2400);
        for _ in 0..5 {
            let mut frame = [0.02; FRAME];
            pipeline.process(&mut frame).unwrap();
            assert!(frame.iter().all(|v| v.is_finite() && v.abs() < 0.5));
        }
        assert_eq!(pipeline.settling, 0);
        assert_eq!(pipeline.eq[0].b, pipeline.eq_target[0].b);
        let previous_gain = pipeline.level.gain_db;
        pipeline.configure(VoiceSettings {
            auto_level: false,
            ..pipeline.settings
        });
        assert_eq!(pipeline.level.gain_db, previous_gain);
        pipeline.process(&mut [0.02; FRAME]).unwrap();
        assert!((pipeline.level.gain_db - previous_gain).abs() <= 0.301);
    }
    #[test]
    fn rapid_extreme_eq_edits_do_not_create_spikes_or_invalid_pcm() {
        let mut pipeline = Pipeline::try_new(VoiceSettings {
            eq_db: [12, -12, 12],
            ..Default::default()
        })
        .unwrap();
        let mut previous = 0.0f32;
        for block in 0..300 {
            if block % 3 == 0 {
                pipeline.configure(VoiceSettings {
                    eq_db: if block % 2 == 0 {
                        [-12, 12, -12]
                    } else {
                        [12, -12, 12]
                    },
                    ..Default::default()
                });
            }
            let mut frame = std::array::from_fn(|i| {
                let phase = (block * FRAME + i) as f32 * std::f32::consts::TAU / 48000.0;
                0.05 * (200.0 * phase).sin() + 0.05 * (1200.0 * phase).sin()
            });
            pipeline.process(&mut frame).unwrap();
            assert!(frame.iter().all(|x| x.is_finite() && x.abs() < 0.8));
            assert!(
                (frame[0] - previous).abs() < 0.2,
                "EQ edit clicked at frame {block}"
            );
            previous = frame[FRAME - 1];
        }
    }

    #[test]
    fn silence_and_invalid_pcm_do_not_escape() {
        let mut p = Pipeline::try_new(VoiceSettings {
            auto_level: true,
            eq_db: [12; 3],
            ..Default::default()
        })
        .unwrap();
        for _ in 0..30 {
            let mut frame = [0.0; FRAME];
            p.process(&mut frame).unwrap();
            assert!(frame.iter().all(|x| x.is_finite() && x.abs() < 1e-5));
        }
        assert!(p.process(&mut [f32::NAN; FRAME]).is_err());
    }
}
