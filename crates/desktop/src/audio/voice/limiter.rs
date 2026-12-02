const CEILING: f32 = 0.95;
/// Five milliseconds, the delay the limiter adds.
pub(super) const LOOKAHEAD: usize = 240;
const WINDOW: usize = LOOKAHEAD + 1;
/// About 100 ms at 48 kHz.
const RELEASE: f32 = 0.0002;

/// A peak limiter that sees `LOOKAHEAD` samples ahead and lowers the gain
/// along a straight line to what each peak needs, so peaks are held at the
/// ceiling without the distortion of an instant gain change.
///
/// The gain each sample needs is held at its minimum over the window, and a
/// moving average over the same window turns each step down into a ramp that
/// arrives as the sample leaves the delay line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Limiter {
    delayed: [f32; LOOKAHEAD],
    delayed_cursor: usize,
    /// Increasing required gains and when they arrived, oldest first.
    minimum: [(f32, u32); WINDOW],
    minimum_head: usize,
    minimum_len: usize,
    held: [f32; WINDOW],
    held_cursor: usize,
    held_sum: f64,
    now: u32,
    gain: f32,
}
impl Default for Limiter {
    fn default() -> Self {
        Self {
            delayed: [0.0; LOOKAHEAD],
            delayed_cursor: 0,
            minimum: [(1.0, 0); WINDOW],
            minimum_head: 0,
            minimum_len: 0,
            held: [1.0; WINDOW],
            held_cursor: 0,
            held_sum: WINDOW as f64,
            now: 0,
            gain: 1.0,
        }
    }
}
impl Limiter {
    pub(super) fn process(&mut self, input: f32) -> f32 {
        let required = CEILING / input.abs().max(CEILING);
        while self.minimum_len > 0
            && self.now.wrapping_sub(self.minimum[self.minimum_head].1) > LOOKAHEAD as u32
        {
            self.minimum_head = (self.minimum_head + 1) % WINDOW;
            self.minimum_len -= 1;
        }
        while self.minimum_len > 0 {
            let newest = (self.minimum_head + self.minimum_len - 1) % WINDOW;
            if self.minimum[newest].0 < required {
                break;
            }
            self.minimum_len -= 1;
        }
        debug_assert!(self.minimum_len < WINDOW);
        self.minimum[(self.minimum_head + self.minimum_len) % WINDOW] = (required, self.now);
        self.minimum_len += 1;
        self.now = self.now.wrapping_add(1);

        let held = self.minimum[self.minimum_head].0;
        self.held_sum += f64::from(held) - f64::from(self.held[self.held_cursor]);
        self.held[self.held_cursor] = held;
        self.held_cursor = (self.held_cursor + 1) % WINDOW;
        let target = (self.held_sum / WINDOW as f64) as f32;

        let output = self.delayed[self.delayed_cursor];
        self.delayed[self.delayed_cursor] = input;
        self.delayed_cursor = (self.delayed_cursor + 1) % LOOKAHEAD;
        self.gain = target.min(self.gain + (1.0 - self.gain) * RELEASE);
        output * self.gain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limiter_stays_under_the_ceiling_through_falling_and_random_peaks() {
        let mut limiter = Limiter::default();
        let mut seed = 5u32;
        let input: Vec<f32> = (0..20_000)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = seed as i32 as f32 / i32::MAX as f32;
                if i < 2000 {
                    4.0 * (2000 - i) as f32 / 2000.0
                } else {
                    noise * if i % 700 < 30 { 3.0 } else { 0.5 }
                }
            })
            .collect();
        let output: Vec<f32> = input.iter().map(|x| limiter.process(*x)).collect();
        assert!(output.iter().all(|x| x.abs() <= CEILING + 1e-6));
        let mut previous = None;
        for i in LOOKAHEAD..input.len() {
            if input[i - LOOKAHEAD].abs() < 0.05 {
                continue;
            }
            let gain = output[i] / input[i - LOOKAHEAD];
            if let Some(previous) = previous {
                let step: f32 = gain - previous;
                assert!(step.abs() < 0.01, "gain jumped by {step} at {i}");
            }
            previous = Some(gain);
        }
    }
}
