use litz_core::protocol::FRAME;

// A denoiser or linear predictor can mistake a sustained voiced vowel for
// stationary noise or a room reflection. Compare each frame with recent input
// at plausible pitch periods before allowing strong attenuation.
//
// 100–600 Hz @ 48 kHz (lags 80–480).
pub(super) fn periodicity(previous: &[f32; FRAME], current: &[f32; FRAME]) -> f32 {
    let count = FRAME as f64;
    let mut signal = [0.0; 2 * FRAME];
    signal[..FRAME].copy_from_slice(previous);
    signal[FRAME..].copy_from_slice(current);
    let mut sums = [(0.0f64, 0.0f64); 2 * FRAME + 1];
    for (i, x) in signal.iter().enumerate() {
        let x = f64::from(*x);
        sums[i + 1] = (sums[i].0 + x, sums[i].1 + x * x);
    }
    let window = |start: usize| {
        let (head, tail) = (sums[start], sums[start + FRAME]);
        (tail.0 - head.0, tail.1 - head.1)
    };
    let (sum, energy) = window(FRAME);
    let energy = energy - sum * sum / count;
    if energy < 1e-6 {
        return 0.0;
    }
    let mut strongest = 0.0f64;
    for lag in (80..=480).step_by(4) {
        let (delayed_sum, delayed_energy) = window(FRAME - lag);
        let variance = delayed_energy - delayed_sum * delayed_sum / count;
        if variance > 1e-6 {
            let dot = f64::from(dot(current, &signal[FRAME - lag..2 * FRAME - lag]));
            strongest =
                strongest.max((dot - sum * delayed_sum / count) / (energy * variance).sqrt());
        }
    }
    strongest.clamp(0.0, 1.0) as f32
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0.0f32; 8];
    for (a, b) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        for lane in 0..8 {
            lanes[lane] += a[lane] * b[lane];
        }
    }
    lanes.iter().sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn periodicity_detects_high_female_voice_fundamentals() {
        let mut previous = [0.0f32; FRAME];
        let current: [f32; FRAME] = std::array::from_fn(|i| {
            (i as f32 * std::f32::consts::TAU * 500.0 / 48000.0).sin() * 0.1
        });
        let p = periodicity(&previous, &current);
        assert!(p > 0.8, "500 Hz pure tone not detected as periodic: {p:.3}");

        previous = std::array::from_fn(|i| {
            ((i + FRAME) as f32 * std::f32::consts::TAU * 500.0 / 48000.0).sin() * 0.1
        });
        let p2 = periodicity(&previous, &current);
        assert!(
            p2 > 0.8,
            "500 Hz with primed previous not periodic: {p2:.3}"
        );
    }
}
