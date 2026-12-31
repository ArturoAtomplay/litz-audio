# Experimental FastEnhancer Base

This branch adds an opt-in desktop denoiser, FastEnhancer Base. It is disabled
by default: release binaries, installers and packages never enable the
`fastenhancer` feature and ship no weights, and the daemon never downloads a
model or a runtime library. Everything below is for local evaluation only.

## Try it locally

Build the daemon with the feature (add `--release` to measure performance):

```sh
cargo build --locked -p litzd --features fastenhancer
```

Build the phone app from the same branch too (see *Building* in the README).
Older phone builds do not understand the `fast_enhancer_base` option, so use
matching experimental builds on the phone and the computer. Protocol v2 is
unchanged.

Provide a trusted CPU ONNX Runtime 1.24 or newer and the model files:

```sh
packaging/fetch-model.sh DIR                # DeepFilterNet, to keep it working
packaging/fetch-fastenhancer-models.sh DIR  # FastEnhancer Base weights, SHA-256 pinned
export LITZ_DATA_DIR=$PWD/DIR
export ORT_DYLIB_PATH=/absolute/path/to/libonnxruntime.so  # .dll on Windows
```

Verify the ONNX Runtime download against the publisher's checksum. CI tests
pin 1.32.0 for Linux/Windows x86_64; see
`packaging/onnxruntime-ci-requirements.txt`.

`ORT_DYLIB_PATH` must be set in the environment of the `litzd` process. The
app offers Base only when the daemon was built with the feature and both the
runtime library and `base.onnx` files are present. On NixOS,
`pkgs.onnxruntime` provides that library.

## Behavior and audit

The adapter adds 1,024 samples (21.33 ms at 48 kHz) of latency, excluding the
existing limiter, gate and transport delays. FastEnhancer has no voice-activity
output, so the pipeline runs its RNNoise detector on the delayed denoised
frame. RNNoise and DeepFilterNet remain available.

```sh
LITZ_TEST_FASTENHANCER=1 cargo test --locked -p litzd --features fastenhancer fastenhancer
cargo test --release --locked -p litzd --features fastenhancer speech_quality_matrix -- --ignored --nocapture
```

The audit writes WAV files and `report.json` under `target/audio-audit`
(or `LITZ_AUDIT_DIR`).

The weights come from public FastEnhancer checkpoints; their redistribution
license is **not cleared**. See [third-party notices](../THIRD_PARTY_NOTICES)
for provenance.
