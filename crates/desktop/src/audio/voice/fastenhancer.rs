//! Experimental Base-only CPU inference. Adapted from RemakeLive/nnnoiseless
//! src/fastenhancer.rs at 20d949d6ea34a265ed72dc2f0b03970623849e4b.
//! BSD-3-Clause; see THIRD_PARTY_NOTICES.

#[cfg(not(feature = "fastenhancer"))]
use super::worker::Result;
#[cfg(not(feature = "fastenhancer"))]
use litz_core::protocol::FRAME;
use litz_core::protocol::Suppression;
use std::path::PathBuf;

#[cfg(feature = "fastenhancer")]
fn model_path() -> Option<PathBuf> {
    super::suppression::model_file("base.onnx")
}

#[cfg(not(feature = "fastenhancer"))]
fn model_path() -> Option<PathBuf> {
    None
}

pub fn available() -> Option<Suppression> {
    model_path()
        .is_some()
        .then_some(Suppression::FastEnhancerBase)
}

#[cfg(feature = "fastenhancer")]
pub(super) use implementation::Adapter;

#[cfg(not(feature = "fastenhancer"))]
const NOT_ENABLED: &str = "FastEnhancer is not enabled in this build";

#[cfg(not(feature = "fastenhancer"))]
pub(super) struct Adapter;

#[cfg(not(feature = "fastenhancer"))]
impl Adapter {
    pub(super) fn try_new() -> Result<Self> {
        Err(NOT_ENABLED.into())
    }

    pub(super) fn reset(&mut self) {}

    pub(super) fn process(&mut self, _samples: &mut [f32; FRAME]) -> Result<()> {
        Err(NOT_ENABLED.into())
    }
}

#[cfg(feature = "fastenhancer")]
mod implementation {
    use super::super::suppression::FASTENHANCER_LATENCY as LATENCY;
    use super::super::worker::Result;
    use super::model_path;
    use litz_core::protocol::FRAME;
    use std::{collections::VecDeque, path::Path, sync::Arc};
    use tract_onnx::prelude::*;
    use tract_onnx::tract_hir::internal::DimLike;

    const HOP: usize = 512;
    const CACHE_COUNT: usize = 5;
    // Prefilled with LATENCY silent samples so each 480-sample frame yields
    // exactly one frame at the model's 512-sample hop boundaries.
    const CAPACITY: usize = LATENCY + FRAME + HOP;

    pub(crate) struct Adapter {
        model: FastEnhancer,
        pending: VecDeque<f32>,
        output: Vec<f32>,
    }

    impl Adapter {
        pub(crate) fn try_new() -> Result<Self> {
            let path = model_path().ok_or("FastEnhancer model not installed")?;
            let model = FastEnhancer::from_path(path)?;
            let mut adapter = Self {
                model,
                pending: VecDeque::with_capacity(CAPACITY),
                output: Vec::with_capacity(FRAME + HOP),
            };
            adapter.reset();
            Ok(adapter)
        }

        pub(crate) fn reset(&mut self) {
            self.model.reset();
            self.pending.clear();
            self.pending.resize(LATENCY, 0.0);
            self.output.clear();
        }

        pub(crate) fn process(&mut self, samples: &mut [f32; FRAME]) -> Result<()> {
            self.output.clear();
            self.model.process(samples, &mut self.output)?;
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

    struct Cache {
        shape: Vec<usize>,
        state: Vec<f32>,
        next: Vec<f32>,
    }

    struct FastEnhancer {
        model: Arc<TypedRunnableModel>,
        inputs: Vec<usize>,
        outputs: Vec<usize>,
        cache: Vec<Cache>,
        frame: Vec<f32>,
        pending: usize,
        remaining: usize,
        skip: usize,
        failed: bool,
    }

    fn fact_shape(fact: &TypedFact) -> Result<Vec<usize>> {
        fact.shape
            .iter()
            .map(|dim| dim.to_usize().map_err(|_| "dynamic ONNX shape".to_string()))
            .collect()
    }

    fn source_of(name: &str, wav: &str, prefix: &str) -> Option<usize> {
        if name == wav {
            Some(0)
        } else {
            name.strip_prefix(prefix)?
                .parse::<usize>()
                .ok()
                .and_then(|index| (index < CACHE_COUNT).then_some(index + 1))
        }
    }

    fn is_permutation(sources: &[usize]) -> bool {
        let mut sorted = sources.to_vec();
        sorted.sort_unstable();
        sorted == (0..=CACHE_COUNT).collect::<Vec<usize>>()
    }

    impl FastEnhancer {
        fn from_path(path: impl AsRef<Path>) -> Result<Self> {
            let typed = tract_onnx::onnx()
                .model_for_path(path)
                .map_err(|e| e.to_string())?
                .into_typed()
                .map_err(|e| e.to_string())?;
            let input_outlets = typed.input_outlets().map_err(|e| e.to_string())?;
            let output_outlets = typed.output_outlets().map_err(|e| e.to_string())?;
            if input_outlets.len() != CACHE_COUNT + 1 || output_outlets.len() != input_outlets.len()
            {
                return Err("unexpected ONNX stream signature".into());
            }
            let mut inputs = Vec::with_capacity(input_outlets.len());
            let mut cache_shapes: Vec<Option<Vec<usize>>> = Vec::with_capacity(CACHE_COUNT);
            cache_shapes.resize_with(CACHE_COUNT, || None);
            for outlet in input_outlets {
                let name = &typed.node(outlet.node).name;
                let shape = fact_shape(typed.outlet_fact(*outlet).map_err(|e| e.to_string())?)?;
                let src = source_of(name, "wav_in", "cache_in_")
                    .ok_or_else(|| format!("unexpected ONNX input: {name}"))?;
                if src == 0 {
                    if shape != [1, HOP] {
                        return Err("unexpected wav_in shape".into());
                    }
                } else {
                    cache_shapes[src - 1] = Some(shape);
                }
                inputs.push(src);
            }
            let mut outputs = Vec::with_capacity(output_outlets.len());
            for outlet in output_outlets {
                let name = typed
                    .outlet_label(*outlet)
                    .unwrap_or(typed.node(outlet.node).name.as_str());
                let shape = fact_shape(typed.outlet_fact(*outlet).map_err(|e| e.to_string())?)?;
                let src = source_of(name, "wav_out", "cache_out_")
                    .ok_or_else(|| format!("unexpected ONNX output: {name}"))?;
                if src == 0 {
                    if shape != [1, HOP] {
                        return Err("unexpected wav_out shape".into());
                    }
                } else if cache_shapes[src - 1].as_ref() != Some(&shape) {
                    return Err(format!("unexpected cache shape: {name}"));
                }
                outputs.push(src);
            }
            if !is_permutation(&inputs) || !is_permutation(&outputs) {
                return Err("unexpected ONNX stream signature".into());
            }
            let cache = cache_shapes
                .into_iter()
                .map(|shape| {
                    let shape = shape.ok_or_else(|| "missing ONNX cache".to_string())?;
                    let len = shape
                        .iter()
                        .try_fold(1usize, |n, &dim| n.checked_mul(dim))
                        .ok_or_else(|| "ONNX cache is too large".to_string())?;
                    Ok(Cache {
                        shape,
                        state: vec![0.0; len],
                        next: vec![0.0; len],
                    })
                })
                .collect::<Result<Vec<Cache>>>()?;
            let model = typed
                .into_optimized()
                .map_err(|e| e.to_string())?
                .into_runnable()
                .map_err(|e| e.to_string())?;
            Ok(Self {
                model,
                inputs,
                outputs,
                cache,
                frame: vec![0.0; HOP],
                pending: 0,
                remaining: 0,
                skip: HOP,
                failed: false,
            })
        }

        fn reset(&mut self) {
            for cache in &mut self.cache {
                cache.state.fill(0.0);
            }
            self.pending = 0;
            self.remaining = 0;
            self.skip = HOP;
            self.failed = false;
        }

        fn process(&mut self, mut input: &[f32], output: &mut Vec<f32>) -> Result<()> {
            if self.failed {
                return Err("reset the FastEnhancer stream before processing again".into());
            }
            if input.iter().any(|value| !value.is_finite()) {
                return Err("FastEnhancer input contains non-finite samples".into());
            }
            while !input.is_empty() {
                let take = input.len().min(self.frame.len() - self.pending);
                self.frame[self.pending..self.pending + take].copy_from_slice(&input[..take]);
                self.pending += take;
                self.remaining += take;
                input = &input[take..];
                if self.pending == self.frame.len() {
                    self.emit(output)?;
                }
            }
            Ok(())
        }

        fn emit(&mut self, output: &mut Vec<f32>) -> Result<()> {
            self.failed = true;
            let mut inputs = TVec::with_capacity(self.inputs.len());
            for &src in &self.inputs {
                let tensor = if src == 0 {
                    Tensor::from_shape(&[1, self.frame.len()], &self.frame)
                } else {
                    let cache = &self.cache[src - 1];
                    Tensor::from_shape(&cache.shape, &cache.state)
                }
                .map_err(|e| e.to_string())?;
                inputs.push(tensor.into());
            }
            let outputs = self.model.run(inputs).map_err(|e| e.to_string())?;
            if outputs.len() != self.outputs.len() {
                return Err("unexpected ONNX output count".into());
            }
            for (i, &src) in self.outputs.iter().enumerate() {
                let tensor = outputs[i].cast_to::<f32>().map_err(|e| e.to_string())?;
                let samples = tensor
                    .try_as_plain_ram()
                    .map_err(|e| e.to_string())?
                    .as_slice::<f32>()
                    .map_err(|e| e.to_string())?;
                if samples.iter().any(|value| !value.is_finite()) {
                    return Err("invalid ONNX output".into());
                }
                if src == 0 {
                    if samples.len() != self.frame.len() {
                        return Err("unexpected wav_out length".into());
                    }
                    let skip = self.skip.min(samples.len());
                    self.skip -= skip;
                    let count = (samples.len() - skip).min(self.remaining);
                    output.extend_from_slice(&samples[skip..skip + count]);
                    self.remaining -= count;
                } else {
                    let cache = &mut self.cache[src - 1];
                    if samples.len() != cache.state.len() {
                        return Err("unexpected ONNX cache length".into());
                    }
                    cache.next.copy_from_slice(samples);
                }
            }
            self.pending = 0;
            for cache in &mut self.cache {
                std::mem::swap(&mut cache.state, &mut cache.next);
            }
            self.failed = false;
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::{available, model_path};
        use super::*;
        use crate::audio::voice::suppression::Processor;
        use litz_core::protocol::Suppression;

        fn finish(model: &mut FastEnhancer, output: &mut Vec<f32>) -> Result<()> {
            if model.failed {
                return Err("reset the failed FastEnhancer stream".into());
            }
            while model.remaining > 0 {
                model.frame[model.pending..].fill(0.0);
                model.emit(output)?;
            }
            Ok(())
        }

        #[test]
        fn fastenhancer_frame_adapter_matches_aligned_stream_and_resets() {
            if available().is_none() {
                assert!(
                    std::env::var_os("LITZ_TEST_FASTENHANCER").is_none(),
                    "the Base test model must be installed"
                );
                eprintln!("skipping FastEnhancer adapter test: model not installed");
                return;
            }
            let path = model_path().unwrap();
            let mut reference = FastEnhancer::from_path(path).unwrap();
            let mut adapter = Adapter::try_new().unwrap();
            let mut seed = 42u32;
            let input: Vec<f32> = (0..FRAME * 64)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    seed as i32 as f32 / i32::MAX as f32 * 0.05
                })
                .collect();
            let mut expected = vec![0.0; LATENCY];
            reference.process(&input, &mut expected).unwrap();
            finish(&mut reference, &mut expected).unwrap();
            let run = |adapter: &mut Adapter| {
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
                "adapter output differs from the aligned stream"
            );
            adapter.reset();
            assert_eq!(actual, run(&mut adapter), "reset");
            let mut processor = Processor::try_new(Suppression::FastEnhancerBase).unwrap();
            processor.reset(Suppression::None).unwrap();
            assert!(matches!(processor, Processor::None));
        }
    }
}
