use super::filter::{Biquad, HIGH_PASS_HZ, equalizer};
use super::gate::Gate;
use super::level::Level;
use super::limiter::Limiter;
use super::suppression;
use super::worker::Result;
use litz_core::protocol::{FRAME, InputSensitivity, VoiceSettings};
use nnnoiseless::DenoiseState;

/// -60 dBFS. DeepFilterNet takes quieter room noise for speech.
const QUIETEST_SPEECH: f32 = 1e-6;

pub(super) struct Pipeline {
    high_pass: Biquad,
    noise: suppression::Processor,
    /// Detects speech when no denoiser runs.
    detector: Box<DenoiseState<'static>>,
    eq: [Biquad; 3],
    pub(super) level: Level,
    gate: Gate,
    limiter: Limiter,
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
            self.gate = self.gate.restart();
        }
        self.settings = settings;
    }
    pub(super) fn reset(&mut self, settings: VoiceSettings) -> Result<()> {
        self.settings = settings;
        self.settling = 0;
        self.high_pass = Biquad::high_pass(HIGH_PASS_HZ);
        self.eq_target = equalizer(settings.eq_db);
        self.noise.reset(settings.suppression)?;
        self.detector = DenoiseState::new();
        self.eq = equalizer(settings.eq_db);
        self.level = self.level.restart(settings.auto_level);
        self.gate = self.gate.restart();
        self.limiter = Limiter::default();
        Ok(())
    }
    pub(super) fn try_new(settings: VoiceSettings) -> Result<Self> {
        Ok(Self {
            settings,
            settling: 0,
            high_pass: Biquad::high_pass(HIGH_PASS_HZ),
            eq_target: equalizer(settings.eq_db),
            noise: suppression::Processor::try_new(settings.suppression)?,
            detector: DenoiseState::new(),
            eq: equalizer(settings.eq_db),
            level: Level::new(settings.auto_level),
            gate: Gate::default(),
            limiter: Limiter::default(),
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
        let mut detected = *samples;
        let denoiser_speech = self.noise.process(samples)?;
        // FastEnhancer returns delayed audio and has no VAD output. Detect speech
        // and power from the same audio frame, not a future undelayed frame.
        let delayed_detector = self.noise.uses_delayed_detector();
        if delayed_detector {
            detected = *samples;
        }
        let power = detected.iter().map(|x| x * x).sum::<f32>() / FRAME as f32;
        let speech = if delayed_detector
            || self.settings.auto_level
            || self.settings.input_sensitivity != InputSensitivity::Off
        {
            denoiser_speech
                .unwrap_or_else(|| suppression::rnnoise(&mut self.detector, &mut detected))
        } else {
            0.0
        };
        let speech = if power < QUIETEST_SPEECH { 0.0 } else { speech };
        let denoised = *samples;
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
        self.level.process(samples, speech);
        self.gate
            .process(samples, &denoised, self.settings.input_sensitivity, speech);
        for sample in samples.iter_mut() {
            *sample = self.limiter.process(*sample);
        }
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
    fn reset_keeps_the_talkers_level_and_clears_the_filters() {
        let settings = VoiceSettings {
            auto_level: true,
            eq_db: [12; 3],
            ..Default::default()
        };
        let mut pipeline = Pipeline::try_new(settings).unwrap();
        for _ in 0..100 {
            pipeline.process(&mut [0.0; FRAME]).unwrap();
        }
        for block in super::super::audit::speech().as_chunks::<FRAME>().0 {
            pipeline.process(&mut block.map(|x| x * 0.1)).unwrap();
        }
        let learned = pipeline.level;
        assert!(learned.gain_db > 10.0, "{}", learned.gain_db);
        pipeline.reset(settings).unwrap();
        assert_eq!(pipeline.level.gain_db, learned.gain_db);
        let mut silence = [0.0; FRAME];
        pipeline.process(&mut silence).unwrap();
        assert_eq!(silence, [0.0; FRAME]);
        assert!(pipeline.process(&mut [f32::NAN; FRAME]).is_err());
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
}
