use super::worker::Result;
use litz_core::protocol::{FRAME, Suppression};
use nnnoiseless::DenoiseState;
use std::path::PathBuf;

#[cfg(any(feature = "fastenhancer", test))]
pub(super) const FASTENHANCER_LATENCY: usize = 1024;
const DEEP_FILTER_MODEL: &str = "DeepFilterNet3_onnx.tar.gz";
// DeepFilterNet's local SNR, -15 to 35 dB, as a speech probability: noise
// stays below 5 dB, where it reaches 0.5, and most speech frames above.
const DEEP_FILTER_NOISE_SNR_DB: f32 = -5.0;
const DEEP_FILTER_SNR_SPAN_DB: f32 = 20.0;

pub fn deep_filter_model() -> Option<PathBuf> {
    model_file(DEEP_FILTER_MODEL)
}

pub(super) fn model_file(filename: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(std::path::Path::parent);
    let user = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|data| data.join("litz"));
    [
        std::env::var_os("LITZ_DATA_DIR").map(PathBuf::from),
        exe_dir.map(|dir| dir.join("../share/litz")),
        exe_dir.map(PathBuf::from),
        user,
    ]
    .into_iter()
    .flatten()
    .map(|dir| dir.join(filename))
    .find(|path| path.is_file())
}

pub fn available_fastenhancer() -> Vec<Suppression> {
    #[cfg(feature = "fastenhancer")]
    {
        super::fastenhancer::installed().collect()
    }
    #[cfg(not(feature = "fastenhancer"))]
    Vec::new()
}

/// Denoises a frame in place and returns the probability that it is speech.
pub(super) fn rnnoise(state: &mut DenoiseState, samples: &mut [f32; FRAME]) -> f32 {
    // RNNoise uses signed 16-bit amplitude, represented as floats.
    let input = samples.map(|sample| sample * 32768.0);
    let speech = state.process_frame(samples, &input);
    for sample in samples {
        *sample /= 32768.0;
    }
    speech
}

pub(super) enum Processor {
    None,
    Rnnoise(Box<DenoiseState<'static>>),
    #[cfg(feature = "fastenhancer")]
    FastEnhancer(Box<super::fastenhancer::Processor>),
    DeepFilterNet {
        active: Box<df::tract::DfTract>,
        pristine: Box<df::tract::DfTract>,
    },
}
impl Processor {
    pub fn try_new(algorithm: Suppression) -> Result<Self> {
        Ok(match algorithm {
            Suppression::None => Self::None,
            Suppression::Rnnoise => Self::Rnnoise(DenoiseState::new()),
            Suppression::FastEnhancerNano
            | Suppression::FastEnhancerBase
            | Suppression::FastEnhancerSmall => {
                #[cfg(feature = "fastenhancer")]
                {
                    Self::FastEnhancer(Box::new(super::fastenhancer::Processor::try_new(
                        algorithm,
                    )?))
                }
                #[cfg(not(feature = "fastenhancer"))]
                {
                    return Err("FastEnhancer is not enabled in this build".into());
                }
            }
            Suppression::DeepFilterNet => {
                let path = deep_filter_model().ok_or("DeepFilterNet model not installed")?;
                let params = df::tract::DfParams::new(path)
                    .map_err(|e| format!("DeepFilterNet model: {e:#}"))?;
                let model = df::tract::DfTract::new(
                    params,
                    &df::tract::RuntimeParams::default_with_ch(1)
                        .with_atten_lim(24.0)
                        .with_thresholds(-12.0, 35.0, 35.0),
                )
                .map_err(|e| format!("DeepFilterNet initialization: {e:#}"))?;
                if model.hop_size != FRAME {
                    return Err("Unsupported DeepFilterNet frame size".into());
                }
                Self::DeepFilterNet {
                    active: Box::new(model.clone()),
                    pristine: Box::new(model),
                }
            }
        })
    }
    /// Denoises in place and returns how likely the input is speech.
    pub fn process(&mut self, samples: &mut [f32; FRAME]) -> Result<Option<f32>> {
        match self {
            Self::None => Ok(None),
            Self::Rnnoise(processor) => Ok(Some(rnnoise(processor, samples))),
            #[cfg(feature = "fastenhancer")]
            Self::FastEnhancer(processor) => {
                processor.process(samples)?;
                // FastEnhancer has no VAD output; the pipeline uses its existing RNNoise detector.
                Ok(None)
            }
            Self::DeepFilterNet { active: p, .. } => {
                let input = *samples;
                let input = ndarray::ArrayView2::from_shape((1, FRAME), &input)
                    .map_err(|e| e.to_string())?;
                let output = ndarray::ArrayViewMut2::from_shape((1, FRAME), samples)
                    .map_err(|e| e.to_string())?;
                let snr_db = p
                    .process(input, output)
                    .map_err(|e| format!("DeepFilterNet processing: {e}"))?;
                Ok(Some(
                    ((snr_db - DEEP_FILTER_NOISE_SNR_DB) / DEEP_FILTER_SNR_SPAN_DB).clamp(0.0, 1.0),
                ))
            }
        }
    }
    pub(super) fn uses_delayed_detector(&self) -> bool {
        #[cfg(feature = "fastenhancer")]
        {
            matches!(self, Self::FastEnhancer(_))
        }
        #[cfg(not(feature = "fastenhancer"))]
        {
            false
        }
    }

    pub fn reset(&mut self, algorithm: Suppression) -> Result<()> {
        #[cfg(feature = "fastenhancer")]
        if let Self::FastEnhancer(processor) = self
            && processor.matches(algorithm)
        {
            processor.reset();
            return Ok(());
        }
        if let Self::DeepFilterNet { active, pristine } = self
            && algorithm == Suppression::DeepFilterNet
        {
            *active = pristine.clone();
        } else {
            *self = Self::try_new(algorithm)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denoisers_reduce_stationary_noise_after_warmup() {
        let mut seed = 7u32;
        let (mut input_energy, mut output_energy) = (0.0f64, 0.0f64);
        let mut processor = Processor::try_new(Suppression::Rnnoise).unwrap();
        for block in 0..300 {
            let mut frame = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                seed as i32 as f32 / i32::MAX as f32 * 0.05
            });
            if block >= 200 {
                input_energy += frame.iter().map(|v| f64::from(v * v)).sum::<f64>();
            }
            processor.process(&mut frame).unwrap();
            if block >= 200 {
                output_energy += frame.iter().map(|v| f64::from(v * v)).sum::<f64>();
            }
        }
        eprintln!(
            "Rnnoise: noise reduction {:.1} dB",
            10.0 * (input_energy / output_energy.max(1e-20)).log10()
        );
        assert!(
            output_energy < input_energy * 0.5,
            "Rnnoise did not suppress stationary noise"
        );
    }

    #[test]
    fn deep_filter_net_reduces_stationary_noise() {
        let Some(mut processor) = Processor::try_new(Suppression::DeepFilterNet).ok() else {
            return;
        };
        let mut seed = 7u32;
        let (mut input_energy, mut output_energy) = (0.0f64, 0.0f64);
        for block in 0..300 {
            let mut frame = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                seed as i32 as f32 / i32::MAX as f32 * 0.05
            });
            if block >= 200 {
                input_energy += frame.iter().map(|v| f64::from(v * v)).sum::<f64>();
            }
            processor.process(&mut frame).unwrap();
            if block >= 200 {
                output_energy += frame.iter().map(|v| f64::from(v * v)).sum::<f64>();
            }
        }
        eprintln!(
            "DeepFilterNet: noise reduction {:.1} dB",
            10.0 * (input_energy / output_energy.max(1e-20)).log10()
        );
        assert!(
            output_energy < input_energy * 0.5,
            "DeepFilterNet did not suppress stationary noise"
        );
        assert!(
            output_energy > input_energy * 0.001,
            "DeepFilterNet exceeded its live attenuation limit"
        );
        processor.reset(Suppression::None).unwrap();
        assert!(matches!(processor, Processor::None));
    }
}
