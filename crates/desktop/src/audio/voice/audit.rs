//! Reproducible offline quality/performance audit. Run in release, serially.
use super::filter::{Biquad, HIGH_PASS_HZ, equalizer};
use super::limiter::LOOKAHEAD;
use super::pipeline::Pipeline;
use super::suppression;
use litz_core::protocol::{FRAME, InputSensitivity, Suppression, VoiceSettings};
use std::fs;
use std::path::Path;
use std::time::Instant;

pub(super) fn speech() -> Vec<f32> {
    include_bytes!("../../../tests/fixtures/speech.pcm")
        .chunks_exact(2)
        .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0)
        .collect()
}
fn wav(path: &Path, samples: &[f32]) {
    let bytes = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(bytes as usize + 44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(bytes + 36).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    out.extend_from_slice(&48000u32.to_le_bytes());
    out.extend_from_slice(&96000u32.to_le_bytes());
    out.extend_from_slice(b"\x02\0\x10\0data");
    out.extend_from_slice(&bytes.to_le_bytes());
    for x in samples {
        out.extend_from_slice(&((x.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
    }
    fs::write(path, out).unwrap();
}
fn score(clean: &[f32], output: &[f32], delay: usize) -> f64 {
    let n = clean.len().min(output.len().saturating_sub(delay));
    let (mut signal, mut error) = (0.0f64, 0.0f64);
    for (x, y) in clean[..n].iter().zip(&output[delay..delay + n]) {
        signal += f64::from(*x).powi(2);
        error += f64::from(*x - *y).powi(2);
    }
    10.0 * (signal.max(1e-20) / error.max(1e-20)).log10()
}

/// The clean speech of `scenario` and the input the microphone would hear.
fn signals(original: &[f32], scenario: &str) -> (Vec<f32>, Vec<f32>) {
    let gain = if scenario == "quiet" { 0.1 } else { 1.0 };
    let mut clean = vec![0.0; 48000];
    clean.extend(original.iter().map(|x| x * gain));
    clean.resize((clean.len() / FRAME + 101) * FRAME, 0.0);
    let mut input = clean.clone();
    let mut seed = 73u32;
    for (i, x) in input.iter_mut().enumerate() {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let noise = seed as i32 as f32 / i32::MAX as f32;
        if scenario == "noise" || scenario == "quiet" {
            *x += noise * 0.025;
        }
        if scenario == "impulses" && i % 12000 < 48 {
            *x += noise * 0.2;
        }
        if scenario == "room" && i >= 2400 {
            *x += clean[i - 2400] * 0.4;
        }
    }
    (clean, input)
}

/// Runs `input` through a pipeline frame by frame. Returns the output and
/// each frame's processing time in milliseconds, sorted.
fn process(settings: VoiceSettings, input: &[f32]) -> (Vec<f32>, Vec<f64>) {
    let mut pipeline = Pipeline::try_new(settings).unwrap();
    let mut output = Vec::with_capacity(input.len());
    let mut times = Vec::new();
    for block in input.as_chunks::<FRAME>().0 {
        let mut frame = *block;
        let start = Instant::now();
        pipeline.process(&mut frame).unwrap();
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        assert!(frame.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        output.extend_from_slice(&frame);
    }
    times.sort_by(f64::total_cmp);
    (output, times)
}

#[test]
#[ignore = "offline WAV and timing audit; run --release --ignored --nocapture"]
fn speech_quality_matrix() {
    let directory = std::env::var_os("LITZ_AUDIT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("../../target/audio-audit"));
    fs::create_dir_all(&directory).unwrap();
    let original = speech();
    let mut report = Vec::new();
    for scenario in ["clean", "noise", "quiet", "room", "impulses"] {
        if std::env::var("LITZ_AUDIT_SCENARIO").is_ok_and(|selected| selected != scenario) {
            continue;
        }
        let (clean, input) = signals(&original, scenario);
        wav(&directory.join(format!("{scenario}-input.wav")), &input);
        wav(&directory.join(format!("{scenario}-clean.wav")), &clean);
        for algorithm in [
            Suppression::None,
            Suppression::Rnnoise,
            Suppression::DeepFilterNet,
        ]
        .into_iter()
        .chain(suppression::available_fastenhancer())
        {
            for level in [false, true] {
                let settings = VoiceSettings {
                    suppression: algorithm,
                    auto_level: level,
                    ..Default::default()
                };
                let (output, times) = process(settings, &input);
                let delay = match algorithm {
                    Suppression::None => 0,
                    Suppression::Rnnoise => FRAME,
                    Suppression::DeepFilterNet => 3 * FRAME,
                    Suppression::FastEnhancerNano
                    | Suppression::FastEnhancerBase
                    | Suppression::FastEnhancerSmall => suppression::FASTENHANCER_LATENCY,
                } + if settings.enabled() { LOOKAHEAD } else { 0 };
                let label = format!("{scenario}-{algorithm:?}-level{level}");
                wav(&directory.join(format!("{label}.wav")), &output);
                let mut high_pass = Biquad::high_pass(HIGH_PASS_HZ);
                let reference: Vec<f32> = if settings.enabled() {
                    clean.iter().map(|x| high_pass.process(*x)).collect()
                } else {
                    clean.clone()
                };
                let snr = score(&reference, &output, delay);
                let row = serde_json::json!({"case": label, "delay_samples": delay, "input_snr_db": score(&clean, &input, 0), "output_snr_db": snr, "p50_ms": times[times.len()/2], "p99_ms": times[times.len()*99/100], "max_ms": times.last(), "over_10ms": times.iter().filter(|t| **t > 10.0).count()});
                eprintln!("{row}");
                report.push(row);
            }
        }
    }
    fs::write(
        directory.join("report.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
}

#[test]
fn every_voice_combination_accepts_real_speech_and_resets_cleanly() {
    let speech = speech();
    for algorithm in [Suppression::None, Suppression::Rnnoise] {
        for level in [false, true] {
            let settings = VoiceSettings {
                suppression: algorithm,
                auto_level: level,
                ..Default::default()
            };
            let mut pipeline = Pipeline::try_new(settings).unwrap();
            for block in speech.as_chunks::<FRAME>().0.iter().take(100) {
                let mut frame = *block;
                pipeline.process(&mut frame).unwrap();
                assert!(frame.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
            }
            pipeline.reset(settings).unwrap();
            let mut silent = [0.0; FRAME];
            pipeline.process(&mut silent).unwrap();
            assert!(silent.iter().all(|x| x.abs() < 1e-6), "{settings:?}");
        }
    }
}

#[test]
fn deep_filter_net_accepts_real_speech_and_resets_cleanly() {
    let speech = speech();
    for level in [false, true] {
        let settings = VoiceSettings {
            suppression: Suppression::DeepFilterNet,
            auto_level: level,
            ..Default::default()
        };
        let Some(mut pipeline) = Pipeline::try_new(settings).ok() else {
            return;
        };
        for block in speech.as_chunks::<FRAME>().0.iter().take(100) {
            let mut frame = *block;
            pipeline.process(&mut frame).unwrap();
            assert!(frame.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        }
        pipeline.reset(settings).unwrap();
        let mut silent = [0.0; FRAME];
        pipeline.process(&mut silent).unwrap();
        assert!(silent.iter().all(|x| x.abs() < 1e-6), "{settings:?}");
    }
}

#[test]
#[ignore = "parameter comparison; run explicitly with --ignored --nocapture"]
fn compare_deepfilter_attenuation_on_speech() {
    let speech = speech();
    for noise in [0.0, 0.025, 0.08] {
        for attenuation in [24.0, 100.0] {
            let mut processor =
                suppression::Processor::try_new(Suppression::DeepFilterNet).unwrap();
            if let suppression::Processor::DeepFilterNet { active, .. } = &mut processor {
                active.set_atten_lim(attenuation);
            }
            let mut clean = vec![0.0; 48000];
            clean.extend_from_slice(&speech);
            clean.resize((clean.len() / FRAME + 101) * FRAME, 0.0);
            let mut output = Vec::new();
            let mut seed = 73u32;
            for block in clean.as_chunks::<FRAME>().0 {
                let mut frame = std::array::from_fn(|i| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    block[i] + seed as i32 as f32 / i32::MAX as f32 * noise
                });
                processor.process(&mut frame).unwrap();
                output.extend_from_slice(&frame);
            }
            eprintln!(
                "DFN noise={noise} attenuation={attenuation} aligned_snr={:.3}",
                score(&clean, &output, 3 * FRAME)
            );
        }
    }
}

#[test]
fn automatic_level_brings_real_speech_to_one_level_without_raising_pauses() {
    let original = speech();
    let power_db = |x: &[f32]| {
        10.0 * (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32)
            .max(1e-12)
            .log10()
    };
    let speech_end = 48000 + original.len();
    for scale in [0.1, 0.3, 1.0, 3.0] {
        let input: Vec<f32> = original.iter().map(|x| x * scale).collect();
        let (clean, _) = signals(&input, "clean");
        let settings = VoiceSettings {
            auto_level: true,
            ..Default::default()
        };
        let (output, _) = process(settings, &clean);
        let speech_db = power_db(&output[48000 + 96000..speech_end]);
        assert!(
            scale > 1.0 || output.iter().all(|x| x.abs() < 0.9),
            "{scale}: reached the limiter"
        );
        assert!((speech_db + 19.0).abs() < 1.5, "{scale}: {speech_db}");
    }
    let (_, noisy) = signals(&original, "quiet");
    let settings = VoiceSettings {
        suppression: Suppression::Rnnoise,
        auto_level: true,
        ..Default::default()
    };
    let (output, _) = process(settings, &noisy);
    let pause_db = power_db(&output[speech_end + 4800..]);
    assert!(pause_db < -50.0, "{pause_db}");
}

/// Real speech over white noise of `noise_rms`, with the clean speech.
fn speech_in_noise(noise_rms: f32) -> (Vec<f32>, Vec<f32>) {
    let mut clean = vec![0.0; 48000];
    clean.extend_from_slice(&speech());
    clean.resize((clean.len() / FRAME + 101) * FRAME, 0.0);
    let mut seed = 73u32;
    let input = clean
        .iter()
        .map(|x| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            x + seed as i32 as f32 / i32::MAX as f32 * noise_rms * 3f32.sqrt()
        })
        .collect();
    (clean, input)
}

#[test]
fn gate_keeps_every_audible_word_and_mutes_the_room_in_between() {
    let power = |x: &[f32]| x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32;
    for noise_db in [-70.0f32, -60.0, -47.0, -37.0] {
        let noise_rms = 10f32.powf(noise_db / 20.0);
        let (clean, input) = speech_in_noise(noise_rms);
        let peak = clean
            .as_chunks::<FRAME>()
            .0
            .iter()
            .map(|f| power(f))
            .fold(0.0, f32::max);
        for sensitivity in [InputSensitivity::Automatic, InputSensitivity::Manual(-40)] {
            let settings = VoiceSettings {
                input_sensitivity: sensitivity,
                ..Default::default()
            };
            let (output, _) = process(settings, &input);
            let audible = match sensitivity {
                InputSensitivity::Manual(db) => 10f32.powf(f32::from(db) / 10.0),
                // Words, not the breath and room tone before the first one.
                _ => (noise_rms * noise_rms * 16.0).max(1e-3 * peak),
            };
            let frames = clean.as_chunks::<FRAME>().0.len();
            for i in 0..frames - 2 {
                let speech = power(&clean[i * FRAME..(i + 1) * FRAME]);
                if speech < audible {
                    continue;
                }
                let dry = power(&input[i * FRAME..(i + 1) * FRAME]);
                let start = (i + 2) * FRAME + LOOKAHEAD;
                let gated = power(&output[start..start + FRAME]);
                let kept_db = 10.0 * (gated / dry).log10();
                assert!(
                    kept_db > -3.0,
                    "{noise_db} dB {sensitivity:?}: frame {i} lost {kept_db:.1} dB"
                );
            }
            let opens_on_noise =
                matches!(sensitivity, InputSensitivity::Manual(db) if f32::from(db) < noise_db);
            if !opens_on_noise {
                let pause = power(&output[24000..47000]);
                assert!(pause < 1e-6, "{noise_db} dB {sensitivity:?}: pause {pause}");
            }
        }
    }
}

#[test]
fn eq_on_real_speech_matches_the_designed_curve_without_distortion() {
    let bin = |signal: &[f32], hz: f64| {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (n, s) in signal.iter().enumerate() {
            let phase = std::f64::consts::TAU * hz * n as f64 / 48000.0;
            re += f64::from(*s) * phase.cos();
            im -= f64::from(*s) * phase.sin();
        }
        re.hypot(im)
    };
    let (_, input) = speech_in_noise(1e-4);
    for eq_db in [[6, -6, 6], [-12, 12, -12], [12, -12, 12]] {
        let settings = VoiceSettings {
            eq_db,
            ..Default::default()
        };
        let (output, _) = process(settings, &input);
        assert!(output.iter().all(|x| x.abs() <= 0.95 + 1e-6));
        let mut high_pass = Biquad::high_pass(HIGH_PASS_HZ);
        let mut bands = equalizer(eq_db);
        let overloads = input.iter().any(|x| {
            let mut y = high_pass.process(*x);
            for band in &mut bands {
                y = band.process(y);
            }
            y.abs() > 0.95
        });
        for hz in [100.0, 200.0, 500.0, 1200.0, 3000.0, 8000.0, 12000.0] {
            let designed = Biquad::high_pass(HIGH_PASS_HZ).designed_db(hz)
                + equalizer(eq_db)
                    .iter()
                    .map(|filter| filter.designed_db(hz))
                    .sum::<f64>();
            let measured = 20.0 * (bin(&output, hz) / bin(&input, hz)).log10();
            let error = measured - designed;
            if overloads {
                assert!(
                    error < 2.5,
                    "{eq_db:?} at {hz} Hz: limiting added {error:.2} dB of distortion"
                );
            } else {
                assert!(error.abs() < 0.3, "{eq_db:?} at {hz} Hz: {error:.2} dB off");
            }
        }
    }
}

#[cfg(feature = "fastenhancer")]
#[test]
fn fastenhancer_pipeline_with_level_and_gate_accepts_speech_and_resets() {
    let algorithms = suppression::available_fastenhancer();
    if std::env::var_os("LITZ_TEST_FASTENHANCER").is_some() {
        assert_eq!(algorithms.len(), 3);
    }
    let speech = speech();
    for suppression in algorithms {
        for auto_level in [false, true] {
            for input_sensitivity in [InputSensitivity::Off, InputSensitivity::Automatic] {
                let settings = VoiceSettings {
                    suppression,
                    auto_level,
                    input_sensitivity,
                    ..Default::default()
                };
                let mut pipeline = Pipeline::try_new(settings).unwrap();
                let mut heard = false;
                for block in speech.as_chunks::<FRAME>().0 {
                    let mut frame = *block;
                    pipeline.process(&mut frame).unwrap();
                    assert!(frame.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
                    heard |= frame.iter().any(|x| x.abs() > 1e-4);
                }
                assert!(heard, "no audible speech: {settings:?}");
                pipeline.reset(settings).unwrap();
                for _ in 0..4 {
                    let mut silent = [0.0; FRAME];
                    pipeline.process(&mut silent).unwrap();
                    assert!(silent.iter().all(|x| x.abs() < 1e-6), "{settings:?}");
                }
            }
        }
    }
}
