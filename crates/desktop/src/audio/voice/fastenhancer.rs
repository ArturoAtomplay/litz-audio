//! Experimental Base-only CPU inference. Adapted from RemakeLive/nnnoiseless
//! src/fastenhancer.rs at 20d949d6ea34a265ed72dc2f0b03970623849e4b.
//! BSD-3-Clause; see THIRD_PARTY_NOTICES and licenses/fastenhancer-backend.txt.

use super::worker::Result;

use ort::{
    session::Session,
    value::{Outlet, TensorElementType, TensorRef, ValueType},
};
use sha2::{Digest, Sha256};

const HOP: usize = 512;
const CACHE_COUNT: usize = 5;
const BASE_SHA256: [u8; 32] = [
    0x18, 0x75, 0x88, 0x4b, 0x96, 0x43, 0xd5, 0xe4, 0x10, 0x24, 0xcd, 0x10, 0x8c, 0xf1, 0x80, 0xa6,
    0x22, 0x3e, 0x7a, 0x49, 0x9d, 0x32, 0x52, 0xf0, 0x3f, 0xd9, 0xaf, 0xa9, 0xd8, 0xea, 0x70, 0x3d,
];

use litz_core::protocol::{FRAME, Suppression};
use std::{
    collections::VecDeque,
    fmt, fs,
    path::{Path, PathBuf},
};

use super::suppression::FASTENHANCER_LATENCY as LATENCY;

// The aligned streaming API first emits after two 512-sample hops.
// A fixed 1024-sample prefill keeps every Litz frame exactly 480 samples
// without dropping or duplicating output on hop boundaries.

const CAPACITY: usize = LATENCY + FRAME + HOP;

fn model_path() -> Option<PathBuf> {
    super::suppression::model_file("base.onnx")
}

// Presence check only. Expensive model hashing and runtime loading belong to
// worker preparation; never initialize a model while publishing capabilities.
pub(super) fn installed() -> impl Iterator<Item = Suppression> {
    let runtime = std::env::var_os("ORT_DYLIB_PATH")
        .map(PathBuf::from)
        .is_some_and(|path| path.is_absolute() && path.is_file());
    std::iter::once(Suppression::FastEnhancerBase)
        .filter(move |_| runtime && model_path().is_some())
}

pub(super) struct Processor {
    model: FastEnhancer,
    pending: VecDeque<f32>,
    output: Vec<f32>,
}

impl Processor {
    pub(super) fn try_new(algorithm: Suppression) -> Result<Self> {
        if algorithm != Suppression::FastEnhancerBase {
            return Err("Unsupported FastEnhancer preset".into());
        }
        let path = model_path().ok_or("FastEnhancer model not installed")?;
        let model = FastEnhancer::from_path(path).map_err(|error| error.to_string())?;
        let mut processor = Self {
            model,
            pending: VecDeque::with_capacity(CAPACITY),
            output: Vec::with_capacity(FRAME + HOP),
        };
        processor.reset();
        Ok(processor)
    }

    pub(super) fn matches(&self, algorithm: Suppression) -> bool {
        algorithm == Suppression::FastEnhancerBase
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

/// A model, runtime, or stream error from FastEnhancer.
#[derive(Debug)]
struct FastEnhancerError(String);

impl FastEnhancerError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for FastEnhancerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FastEnhancerError {}

impl From<ort::Error> for FastEnhancerError {
    fn from(error: ort::Error) -> Self {
        Self::new(error.to_string())
    }
}

struct Cache {
    input: String,
    output: String,
    shape: Vec<i64>,
    state: Vec<f32>,
    next: Vec<f32>,
}

/// A single causal FastEnhancer stream consuming normalized mono 48 kHz samples.
///
/// Unlike RNNoise, this API expects normalized floating-point PCM (nominally
/// -1 to 1). Output is not clipped or limited. Each instance owns its inference
/// session, fresh recurrent state, and buffering. Use one instance per stream.
struct FastEnhancer {
    session: Session,
    cache: Vec<Cache>,
    frame: Vec<f32>,
    pending: usize,
    remaining: usize,
    skip: usize,
    #[cfg(test)]
    finished: bool,
    failed: bool,
}

fn tensor_shape(outlet: &Outlet) -> std::result::Result<&[i64], FastEnhancerError> {
    match outlet.dtype() {
        ValueType::Tensor {
            ty: TensorElementType::Float32,
            shape,
            ..
        } if !shape.is_empty() && shape.iter().all(|n| *n > 0) => Ok(shape),
        _ => Err(FastEnhancerError::new(format!(
            "{} must be a fixed-shape float32 tensor",
            outlet.name()
        ))),
    }
}

fn outlet<'a>(
    outlets: &'a [Outlet],
    name: &str,
) -> std::result::Result<&'a Outlet, FastEnhancerError> {
    outlets
        .iter()
        .find(|value| value.name() == name)
        .ok_or_else(|| FastEnhancerError::new(format!("missing ONNX tensor: {name}")))
}

fn runtime() -> std::result::Result<(), FastEnhancerError> {
    let path = std::env::var_os("ORT_DYLIB_PATH")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| FastEnhancerError::new(
            "FastEnhancer requires ONNX Runtime 1.24 or later; set ORT_DYLIB_PATH to the CPU runtime library",
        ))?;
    let path = Path::new(&path);
    if !path.is_absolute() || !path.is_file() {
        return Err(FastEnhancerError::new(
            "ORT_DYLIB_PATH must be an absolute path to an existing ONNX Runtime library",
        ));
    }
    ort::init_from(path)
        .map_err(|error| FastEnhancerError::new(format!("could not load ONNX Runtime: {error}")))?
        .commit();
    Ok(())
}

impl FastEnhancer {
    /// Load a pinned ONNX preset from a local file and start a fresh stream.
    ///
    /// Set ORT_DYLIB_PATH to the absolute path to a trusted ONNX Runtime CPU
    /// library (version 1.24 or later) before initializing ONNX Runtime in this
    /// process. No libraries or weights are downloaded automatically.
    pub fn from_path(path: impl AsRef<Path>) -> std::result::Result<Self, FastEnhancerError> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|error| {
            FastEnhancerError::new(format!("could not read {}: {error}", path.display()))
        })?;
        if Sha256::digest(&bytes).as_slice() != BASE_SHA256 {
            return Err(FastEnhancerError::new(format!(
                "SHA-256 mismatch for the Base preset: {}",
                path.display()
            )));
        }
        runtime()?;
        let session = Session::builder()?
            .with_no_environment_execution_providers()
            .map_err(|e| FastEnhancerError::new(e.to_string()))?;
        let session = session
            .with_intra_threads(1)
            .map_err(|e| FastEnhancerError::new(e.to_string()))?;
        let mut session = session
            .with_inter_threads(1)
            .map_err(|e| FastEnhancerError::new(e.to_string()))?;
        let session = session.commit_from_memory(&bytes)?;
        let inputs = session.inputs();
        let outputs = session.outputs();
        let hop = HOP;
        if inputs.len() != CACHE_COUNT + 1
            || outputs.len() != inputs.len()
            || tensor_shape(outlet(inputs, "wav_in")?)? != [1, hop as i64]
            || tensor_shape(outlet(outputs, "wav_out")?)? != [1, hop as i64]
        {
            return Err(FastEnhancerError::new("unexpected ONNX stream signature"));
        }
        let mut cache = Vec::with_capacity(inputs.len() - 1);
        for index in 0..inputs.len() - 1 {
            let input = format!("cache_in_{index}");
            let output = format!("cache_out_{index}");
            let shape = tensor_shape(outlet(inputs, &input)?)?;
            if shape != tensor_shape(outlet(outputs, &output)?)?
                || (index < 2 && shape != [1, HOP as i64])
            {
                return Err(FastEnhancerError::new(format!(
                    "unexpected cache shape: {input}"
                )));
            }
            let len = shape
                .iter()
                .try_fold(1_usize, |n, &dim| n.checked_mul(dim as usize))
                .ok_or_else(|| FastEnhancerError::new("ONNX cache is too large"))?;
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
            frame: vec![0.0; hop],
            pending: 0,
            remaining: 0,
            skip: HOP,
            #[cfg(test)]
            finished: false,
            failed: false,
        })
    }

    /// Clear the recurrent state and discard buffered audio without reloading the model.
    pub fn reset(&mut self) {
        for cache in &mut self.cache {
            cache.state.fill(0.0);
        }
        self.pending = 0;
        self.remaining = 0;
        self.skip = HOP;
        #[cfg(test)]
        {
            self.finished = false;
        }
        self.failed = false;
    }

    /// Accept a chunk of any length and append the available aligned audio to output.
    ///
    /// A new stream may produce nothing until enough samples have arrived.
    /// If the runtime returns an error, earlier successful hops may already
    /// have appended samples. Call reset before using that stream again.
    pub fn process(
        &mut self,
        mut input: &[f32],
        output: &mut Vec<f32>,
    ) -> std::result::Result<(), FastEnhancerError> {
        #[cfg(test)]
        if self.finished {
            return Err(FastEnhancerError::new(
                "reset the finished FastEnhancer stream",
            ));
        }
        if self.failed {
            return Err(FastEnhancerError::new(
                "reset the FastEnhancer stream before processing again",
            ));
        }
        if input.iter().any(|value| !value.is_finite()) {
            return Err(FastEnhancerError::new(
                "FastEnhancer input contains non-finite samples",
            ));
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

    /// Zero-pad and drain only the delayed input samples, preserving exact duration.
    ///
    /// Calling finish again is a no-op. Call reset before starting another stream.
    #[cfg(test)]
    pub fn finish(&mut self, output: &mut Vec<f32>) -> std::result::Result<(), FastEnhancerError> {
        if self.failed {
            return Err(FastEnhancerError::new(
                "reset the failed FastEnhancer stream",
            ));
        }
        while self.remaining > 0 {
            self.frame[self.pending..].fill(0.0);
            self.emit(output)?;
        }
        self.finished = true;
        Ok(())
    }

    fn emit(&mut self, output: &mut Vec<f32>) -> std::result::Result<(), FastEnhancerError> {
        self.failed = true;
        let wav = TensorRef::from_array_view(([1_usize, self.frame.len()], self.frame.as_slice()))?;
        let mut inputs = Vec::with_capacity(self.cache.len() + 1);
        inputs.push(("wav_in", wav));
        for cache in &self.cache {
            let value =
                TensorRef::from_array_view((cache.shape.as_slice(), cache.state.as_slice()))?;
            inputs.push((cache.input.as_str(), value));
        }
        let results = self.session.run(inputs)?;
        let wav = result(&results, "wav_out", self.frame.len())?;
        for cache in &mut self.cache {
            cache
                .next
                .copy_from_slice(result(&results, &cache.output, cache.state.len())?);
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

fn result<'a>(
    outputs: &'a ort::session::SessionOutputs<'_>,
    name: &str,
    len: usize,
) -> std::result::Result<&'a [f32], FastEnhancerError> {
    let (_, values) = outputs
        .get(name)
        .ok_or_else(|| FastEnhancerError::new(format!("missing ONNX output: {name}")))?
        .try_extract_tensor::<f32>()?;
    if values.len() != len || values.iter().any(|value| !value.is_finite()) {
        return Err(FastEnhancerError::new(format!(
            "invalid ONNX output: {name}"
        )));
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fastenhancer_frame_adapter_matches_aligned_stream_and_resets() {
        let algorithms: Vec<_> = installed().collect();
        if std::env::var_os("LITZ_TEST_FASTENHANCER").is_some() {
            assert_eq!(algorithms.len(), 1, "the Base test model must be installed");
        }
        for algorithm in algorithms {
            let path = model_path().unwrap();
            let mut reference = FastEnhancer::from_path(path).unwrap();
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
                super::super::suppression::Processor::try_new(Suppression::FastEnhancerBase)
                    .unwrap();
            processor.reset(Suppression::None).unwrap();
            assert!(matches!(
                processor,
                super::super::suppression::Processor::None
            ));
        }
    }
}
