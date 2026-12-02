/// Below the voice, where handling, wind and room rumble live.
pub(super) const HIGH_PASS_HZ: f64 = 80.0;

pub(super) struct Biquad {
    pub(super) b: [f64; 3],
    pub(super) a: [f64; 2],
    pub(super) z: [f64; 2],
}
// W3C Audio EQ Cookbook designs at 48 kHz, Q = S = 1/sqrt(2).
impl Biquad {
    fn normalized(b: [f64; 3], a: [f64; 3]) -> Self {
        Self {
            b: b.map(|b| b / a[0]),
            a: [a[1] / a[0], a[2] / a[0]],
            z: [0.0; 2],
        }
    }
    fn omega(hz: f64) -> (f64, f64) {
        let omega = std::f64::consts::TAU * hz / 48000.0;
        (omega.cos(), omega.sin() / std::f64::consts::SQRT_2)
    }
    pub(super) fn high_pass(hz: f64) -> Self {
        let (cos, alpha) = Self::omega(hz);
        Self::normalized(
            [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        )
    }
    fn peak(hz: f64, db: i8) -> Self {
        let a = 10f64.powf(f64::from(db) / 40.0);
        let (cos, alpha) = Self::omega(hz);
        Self::normalized(
            [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a],
            [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a],
        )
    }
    fn low_shelf(hz: f64, db: i8) -> Self {
        let a = 10f64.powf(f64::from(db) / 40.0);
        let (cos, alpha) = Self::omega(hz);
        let k = 2.0 * a.sqrt() * alpha;
        Self::normalized(
            [
                a * ((a + 1.0) - (a - 1.0) * cos + k),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - k),
            ],
            [
                (a + 1.0) + (a - 1.0) * cos + k,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                (a + 1.0) + (a - 1.0) * cos - k,
            ],
        )
    }
    fn high_shelf(hz: f64, db: i8) -> Self {
        let a = 10f64.powf(f64::from(db) / 40.0);
        let (cos, alpha) = Self::omega(hz);
        let k = 2.0 * a.sqrt() * alpha;
        Self::normalized(
            [
                a * ((a + 1.0) + (a - 1.0) * cos + k),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - k),
            ],
            [
                (a + 1.0) - (a - 1.0) * cos + k,
                2.0 * ((a - 1.0) - (a + 1.0) * cos),
                (a + 1.0) - (a - 1.0) * cos - k,
            ],
        )
    }
    pub(super) fn process(&mut self, input: f32) -> f32 {
        let x = f64::from(input);
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y as f32
    }
    #[cfg(test)]
    pub(super) fn designed_db(&self, hz: f64) -> f64 {
        let omega = std::f64::consts::TAU * hz / 48000.0;
        let gain = |c: [f64; 3]| {
            let re = c[0] + c[1] * omega.cos() + c[2] * (2.0 * omega).cos();
            let im = c[1] * omega.sin() + c[2] * (2.0 * omega).sin();
            re.hypot(im)
        };
        20.0 * (gain(self.b) / gain([1.0, self.a[0], self.a[1]])).log10()
    }
}

pub(super) fn equalizer(db: [i8; 3]) -> [Biquad; 3] {
    [
        Biquad::low_shelf(200.0, db[0]),
        Biquad::peak(1200.0, db[1]),
        Biquad::high_shelf(5000.0, db[2]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eq_has_requested_center_gain_and_flat_bypass() {
        for db in -12..=12 {
            let mut filter = Biquad::peak(1200.0, db);
            let mut input = 0.0f64;
            let mut output = 0.0f64;
            for i in 0..48000 {
                let x = (std::f32::consts::TAU * 1200.0 * i as f32 / 48000.0).sin() * 0.05;
                let y = filter.process(x);
                if i > 24000 {
                    input += f64::from(x * x);
                    output += f64::from(y * y);
                }
            }
            assert!((10.0 * (output / input).log10() - f64::from(db)).abs() < 0.02);
        }
    }
    fn response_db(mut filter: Biquad, hz: f64) -> f64 {
        let (mut input, mut output) = (0.0f64, 0.0f64);
        for i in 0..96000 {
            let x = (std::f64::consts::TAU * hz * f64::from(i) / 48000.0).sin() as f32 * 0.05;
            let y = filter.process(x);
            if i > 48000 {
                input += f64::from(x * x);
                output += f64::from(y * y);
            }
        }
        10.0 * (output / input).log10()
    }
    #[test]
    fn high_pass_removes_rumble_and_keeps_the_voice() {
        assert!(response_db(Biquad::high_pass(HIGH_PASS_HZ), 30.0) < -15.0);
        assert!((response_db(Biquad::high_pass(HIGH_PASS_HZ), 80.0) + 3.0).abs() < 0.1);
        assert!(response_db(Biquad::high_pass(HIGH_PASS_HZ), 300.0).abs() < 0.1);
    }
    #[test]
    fn shelves_reach_their_gain_beyond_the_corner_and_leave_the_rest() {
        for db in [-12, -6, 6, 12] {
            let half = f64::from(db) / 2.0;
            assert!((response_db(Biquad::low_shelf(200.0, db), 20.0) - f64::from(db)).abs() < 0.5);
            assert!((response_db(Biquad::low_shelf(200.0, db), 200.0) - half).abs() < 0.1);
            assert!(response_db(Biquad::low_shelf(200.0, db), 5000.0).abs() < 0.1);
            assert!(
                (response_db(Biquad::high_shelf(5000.0, db), 20000.0) - f64::from(db)).abs() < 0.5
            );
            assert!((response_db(Biquad::high_shelf(5000.0, db), 5000.0) - half).abs() < 0.1);
            assert!(response_db(Biquad::high_shelf(5000.0, db), 300.0).abs() < 0.1);
        }
    }
}
