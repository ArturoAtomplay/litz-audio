use super::worker::Result;
use fastenhancer_backend::{FastEnhancer, FastEnhancerPreset};
use litz_core::protocol::{FRAME, Suppression};
use std::{collections::VecDeque, path::PathBuf};

use super::suppression::FASTENHANCER_LATENCY as LATENCY;

// The aligned streaming API first emits after two 512-sample hops.
// A fixed 1024-sample prefill keeps every Litz frame exactly 480 samples
// without dropping or duplicating output on hop boundaries.
const HOP: usize = 512;
const CAPACITY: usize = LATENCY + FRAME + HOP;

pub(super) fn preset(algorithm: Suppression) -> Option<FastEnhancerPreset> {
    match algorithm {
        Suppression::FastEnhancerNano => Some(FastEnhancerPreset::Nano),
        Suppression::FastEnhancerBase => Some(FastEnhancerPreset::Base),
        // The upstream v1.2.0 small.onnx and current mini.onnx are byte-identical.
        Suppression::FastEnhancerSmall => Some(FastEnhancerPreset::Mini),
        _ => None,
    }
}

fn model_path(algorithm: Suppression) -> Option<PathBuf> {
    let preset = preset(algorithm)?;
    super::suppression::model_file(&format!("{}.onnx", preset.name()))
}

// Presence check only. Expensive model hashing and runtime loading belong to
// worker preparation; never initialize a model while publishing capabilities.
pub(super) fn installed() -> impl Iterator<Item = Suppression> {
    let runtime = std::env::var_os("ORT_DYLIB_PATH")
        .map(PathBuf::from)
        .is_some_and(|path| path.is_absolute() && path.is_file());
    [
        Suppression::FastEnhancerNano,
        Suppression::FastEnhancerBase,
        Suppression::FastEnhancerSmall,
    ]
    .into_iter()
    .filter(move |algorithm| runtime && model_path(*algorithm).is_some())
}

pub(super) struct Processor {
    model: FastEnhancer,
    pending: VecDeque<f32>,
    output: Vec<f32>,
}

impl Processor {
    pub(super) fn try_new(algorithm: Suppression) -> Result<Self> {
        let preset = preset(algorithm).ok_or("Unsupported FastEnhancer preset")?;
        let path = model_path(algorithm).ok_or("FastEnhancer model not installed")?;
        let model = FastEnhancer::from_path(preset, path).map_err(|error| error.to_string())?;
        let mut processor = Self {
            model,
            pending: VecDeque::with_capacity(CAPACITY),
            output: Vec::with_capacity(FRAME + HOP),
        };
        processor.reset();
        Ok(processor)
    }

    pub(super) fn matches(&self, algorithm: Suppression) -> bool {
        preset(algorithm) == Some(self.model.preset())
    }

    pub(super) fn reset(&mut self) {
        self.model.reset();
        self.pending.clear();
        self.pending.resize(LATENCY, 0.0);
        self.output.clear();
    }

    pub(super) fn process(&mut self, samples: &mut [f32; FRAME]) -> Result<()> {
        self.output.clear();
        self.model
            .process(samples, &mut self.output)
            .map_err(|error| error.to_string())?;
        if self.output.len() > HOP || self.pending.len() + self.output.len() > CAPACITY {
            return Err("FastEnhancer output buffer overflow".into());
        }
        self.pending.extend(self.output.iter().copied());
        if self.pending.len() < FRAME {
            return Err("FastEnhancer output buffer underrun".into());
        }
        for sample in samples {
            *sample = self
                .pending
                .pop_front()
                .ok_or("FastEnhancer output buffer underrun")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fastenhancer_frame_adapter_matches_aligned_stream_and_resets() {
        let algorithms: Vec<_> = installed().collect();
        if std::env::var_os("LITZ_TEST_FASTENHANCER").is_some() {
            assert_eq!(
                algorithms.len(),
                3,
                "all three test models must be installed"
            );
        }
        for algorithm in algorithms {
            let preset = preset(algorithm).unwrap();
            let path = model_path(algorithm).unwrap();
            let mut reference = FastEnhancer::from_path(preset, path).unwrap();
            let mut adapter = Processor::try_new(algorithm).unwrap();
            let mut seed = 42u32;
            let input: Vec<f32> = (0..FRAME * 64)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    seed as i32 as f32 / i32::MAX as f32 * 0.05
                })
                .collect();
            let mut expected = vec![0.0; LATENCY];
            reference.process(&input, &mut expected).unwrap();
            reference.finish(&mut expected).unwrap();
            let run = |adapter: &mut Processor| {
                let mut actual = Vec::new();
                for block in input.as_chunks::<FRAME>().0 {
                    let mut block = *block;
                    adapter.process(&mut block).unwrap();
                    assert!(block.iter().all(|sample| sample.is_finite()));
                    actual.extend(block);
                }
                actual
            };
            let actual = run(&mut adapter);
            assert_eq!(actual.len(), input.len());
            assert!(actual[..LATENCY].iter().all(|&x| x == 0.0));
            assert!(
                actual
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| (a - b).abs() < 1e-5),
                "{algorithm:?}"
            );
            adapter.reset();
            assert_eq!(actual, run(&mut adapter), "{algorithm:?} reset");
            assert!(adapter.matches(algorithm));
            assert!(!adapter.matches(Suppression::None));
        }
        if std::env::var_os("LITZ_TEST_FASTENHANCER").is_some() {
            let mut processor =
                super::super::suppression::Processor::try_new(Suppression::FastEnhancerNano)
                    .unwrap();
            processor.reset(Suppression::FastEnhancerBase).unwrap();
            let super::super::suppression::Processor::FastEnhancer(ref adapter) = processor else {
                panic!("incorrect processor after preset switch");
            };
            assert!(adapter.matches(Suppression::FastEnhancerBase));
            processor.reset(Suppression::None).unwrap();
            assert!(matches!(
                processor,
                super::super::suppression::Processor::None
            ));
        }
    }
}
