//! Experimental Base-only CPU inference. Adapted from RemakeLive/nnnoiseless
//! src/fastenhancer.rs at 20d949d6ea34a265ed72dc2f0b03970623849e4b.
//! BSD-3-Clause; see THIRD_PARTY_NOTICES.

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

fn runtime_path() -> Result<PathBuf> {
    let path = std::env::var_os("ORT_DYLIB_PATH")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "FastEnhancer requires ONNX Runtime 1.24 or later; \
             set ORT_DYLIB_PATH to the CPU runtime library"
                .to_string()
        })?;
    let path = PathBuf::from(path);
    if !path.is_absolute() || !path.is_file() {
        return Err(
            "ORT_DYLIB_PATH must be an absolute path to an existing ONNX Runtime library".into(),
        );
    }
    Ok(path)
}

// No runtime load here: capabilities are published on every state round
// trip, and loading belongs to worker preparation.
pub fn available() -> Option<Suppression> {
    (runtime_path().is_ok() && model_path().is_some()).then_some(Suppression::FastEnhancerBase)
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
    use super::{model_path, runtime_path};
    use litz_core::protocol::FRAME;
    use ort::{
        session::{Session, SessionInputs},
        value::{Outlet, TensorElementType, TensorRef, ValueType},
    };
    use std::{borrow::Cow, collections::VecDeque, fs, path::Path};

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
        input: String,
        output: String,
        shape: Vec<i64>,
        state: Vec<f32>,
        next: Vec<f32>,
    }

    struct FastEnhancer {
        session: Session,
        cache: Vec<Cache>,
        frame: Vec<f32>,
        pending: usize,
        remaining: usize,
        skip: usize,
        failed: bool,
    }

    fn tensor_shape(value: &Outlet) -> Result<&[i64]> {
        match value.dtype() {
            ValueType::Tensor {
                ty: TensorElementType::Float32,
                shape,
                ..
            } if !shape.is_empty() && shape.iter().all(|n| *n > 0) => Ok(shape),
            _ => Err(format!(
                "{} must be a fixed-shape float32 tensor",
                value.name()
            )),
        }
    }

    fn find_outlet<'a>(outlets: &'a [Outlet], name: &str) -> Result<&'a Outlet> {
        outlets
            .iter()
            .find(|value| value.name() == name)
            .ok_or_else(|| format!("missing ONNX tensor: {name}"))
    }

    impl FastEnhancer {
        fn from_path(path: impl AsRef<Path>) -> Result<Self> {
            let path = path.as_ref();
            let bytes = fs::read(path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            ort::init_from(runtime_path()?)
                .map_err(|error| format!("could not load ONNX Runtime: {error}"))?
                .commit();
            let mut builder = Session::builder().map_err(|e| e.to_string())?;
            builder = builder
                .with_no_environment_execution_providers()
                .map_err(|e| e.to_string())?;
            builder = builder.with_intra_threads(1).map_err(|e| e.to_string())?;
            builder = builder.with_inter_threads(1).map_err(|e| e.to_string())?;
            let session = builder
                .commit_from_memory(&bytes)
                .map_err(|e| e.to_string())?;
            let inputs = session.inputs();
            let outputs = session.outputs();
            if inputs.len() != CACHE_COUNT + 1
                || outputs.len() != inputs.len()
                || tensor_shape(find_outlet(inputs, "wav_in")?)? != [1, HOP as i64]
                || tensor_shape(find_outlet(outputs, "wav_out")?)? != [1, HOP as i64]
            {
                return Err("unexpected ONNX stream signature".into());
            }
            let mut cache = Vec::with_capacity(inputs.len() - 1);
            for index in 0..inputs.len() - 1 {
                let input = format!("cache_in_{index}");
                let output = format!("cache_out_{index}");
                let shape = tensor_shape(find_outlet(inputs, &input)?)?;
                if shape != tensor_shape(find_outlet(outputs, &output)?)?
                    || (index < 2 && shape != [1, HOP as i64])
                {
                    return Err(format!("unexpected cache shape: {input}"));
                }
                let len = shape
                    .iter()
                    .try_fold(1_usize, |n, &dim| n.checked_mul(dim as usize))
                    .ok_or_else(|| "ONNX cache is too large".to_string())?;
                cache.push(Cache {
                    input,
                    output,
                    shape: shape.to_vec(),
                    state: vec![0.0; len],
                    next: vec![0.0; len],
                });
            }
            Ok(Self {
                session,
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
            let wav =
                TensorRef::from_array_view(([1_usize, self.frame.len()], self.frame.as_slice()))
                    .map_err(|e| e.to_string())?;
            let mut inputs = Vec::with_capacity(self.cache.len() + 1);
            inputs.push((Cow::Borrowed("wav_in"), wav.into()));
            for cache in &self.cache {
                let value =
                    TensorRef::from_array_view((cache.shape.as_slice(), cache.state.as_slice()))
                        .map_err(|e| e.to_string())?;
                inputs.push((Cow::Borrowed(cache.input.as_str()), value.into()));
            }
            let results = self
                .session
                .run(SessionInputs::<0>::ValueMap(inputs))
                .map_err(|e| e.to_string())?;
            let wav = output_tensor(&results, "wav_out", self.frame.len())?;
            for cache in &mut self.cache {
                cache.next.copy_from_slice(output_tensor(
                    &results,
                    &cache.output,
                    cache.state.len(),
                )?);
            }
            let skip = self.skip.min(wav.len());
            self.skip -= skip;
            let count = (wav.len() - skip).min(self.remaining);
            output.extend_from_slice(&wav[skip..skip + count]);
            self.remaining -= count;
            self.pending = 0;
            for cache in &mut self.cache {
                std::mem::swap(&mut cache.state, &mut cache.next);
            }
            self.failed = false;
            Ok(())
        }
    }

    fn output_tensor<'a>(
        outputs: &'a ort::session::SessionOutputs<'_>,
        name: &str,
        len: usize,
    ) -> Result<&'a [f32]> {
        let (_, values) = outputs
            .get(name)
            .ok_or_else(|| format!("missing ONNX output: {name}"))?
            .try_extract_tensor::<f32>()
            .map_err(|e| e.to_string())?;
        if values.len() != len || values.iter().any(|value| !value.is_finite()) {
            return Err(format!("invalid ONNX output: {name}"));
        }
        Ok(values)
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
                eprintln!("skipping FastEnhancer adapter test: model or runtime not installed");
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
