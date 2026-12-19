//! The 1/3-octave bands behind the HD ANALYZER's bars: 31 band-pass filters, each two cascaded
//! biquads. The filters run in f64, coefficients and state alike: a 25 Hz band at 192 kHz has a
//! pole too close to 1 for f32 to hold.

use std::f64::consts::{LN_2, TAU};

/// Bands on the 1/3-octave axis, 20 Hz to 20 kHz.
pub(crate) const BANDS: usize = 31;

/// Nominal centres in Hz, for the bars' labels.
#[allow(dead_code, reason = "labels the HD ANALYZER page's bars (Task 4)")]
pub(crate) const CENTRES: [f32; BANDS] = [
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0, 630.0, 800.0,
    1000.0, 1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0, 8000.0, 10000.0, 12500.0, 16000.0,
    20000.0,
];

/// The level a band reads when nothing reached it: the same floor as the meters.
const FLOOR_DB: f32 = -120.0;
/// Bandwidth of one band in octaves: a third.
const BANDWIDTH_OCTAVES: f64 = 1.0 / 3.0;
/// Biquads cascaded per band.
const STAGES: usize = 2;
/// A band whose upper edge is above this share of the sample rate is not run and reads the floor.
const EDGE_SHARE: f64 = 0.45;
/// Ratio between a band's centre and its upper edge: half a third-octave step is 2^(1/6).
const UPPER_EDGE: f64 = 1.122_462_048_309_373;

/// One band: its coefficients, two cascaded direct-form-II-transposed stages and the energy since
/// the last take.
#[derive(Clone, Copy)]
struct Filter {
    /// Whether the band lies below the rate's usable range.
    active: bool,
    /// Feed-forward gain; the zero at the second tap is `-b0`, and the first is zero.
    b0: f64,
    a1: f64,
    a2: f64,
    /// Per stage, the two state registers.
    state: [[f64; 2]; STAGES],
    /// Sum of the squared outputs since the last take.
    energy: f64,
}

impl Filter {
    const INERT: Self = Self { active: false, b0: 0.0, a1: 0.0, a2: 0.0, state: [[0.0; 2]; STAGES], energy: 0.0 };

    /// A constant 0 dB peak-gain band-pass at `centre` Hz (RBJ cookbook). Alpha comes from the
    /// bandwidth in octaves, not a fixed Q: the bilinear transform warps frequency, so a fixed Q
    /// narrows the band as the centre nears Nyquist (the 16 kHz band at 44.1 kHz came out about
    /// 2.9 times too narrow). The RBJ form pre-warps the bandwidth with w0 / sin(w0). At low centres
    /// it reduces to Q of about 4.318.
    fn design(centre: f64, rate: f64) -> Self {
        let w0 = TAU * centre / rate;
        let sin = w0.sin();
        let alpha = sin * (LN_2 / 2.0 * BANDWIDTH_OCTAVES * w0 / sin).sinh();
        let a0 = 1.0 + alpha;
        Self {
            active: true,
            b0: alpha / a0,
            a1: -2.0 * w0.cos() / a0,
            a2: (1.0 - alpha) / a0,
            ..Self::INERT
        }
    }

    /// Runs one sample through both stages and returns the output.
    fn run(&mut self, x: f64) -> f64 {
        let (b0, a1, a2) = (self.b0, self.a1, self.a2);
        let mut sample = x;
        for [z1, z2] in &mut self.state {
            let y = b0 * sample + *z1;
            *z1 = -a1 * y + *z2;
            *z2 = -b0 * sample - a2 * y;
            sample = y;
        }
        sample
    }
}

/// The 31 band-pass filters and the frames they have run since the last take.
pub(crate) struct Bands {
    filters: [Filter; BANDS],
    frames: f64,
}

impl Bands {
    /// Filters for `rate`. Bands whose upper edge is above [`EDGE_SHARE`] of the rate stay inactive.
    pub(crate) fn new(rate: f32) -> Self {
        let rate = f64::from(rate);
        let mut filters = [Filter::INERT; BANDS];
        for (index, filter) in filters.iter_mut().enumerate() {
            let centre = centre_hz(index);
            if centre * UPPER_EDGE <= EDGE_SHARE * rate {
                *filter = Filter::design(centre, rate);
            }
        }
        Self { filters, frames: 0.0 }
    }

    /// Runs one sample through every active band.
    pub(crate) fn process(&mut self, sample: f32) {
        let x = f64::from(sample);
        self.frames += 1.0;
        for filter in self.filters.iter_mut().filter(|filter| filter.active) {
            let y = filter.run(x);
            filter.energy += y * y;
        }
    }

    /// Clears the filter state and the energy, as on a change of input.
    pub(crate) fn reset(&mut self) {
        for filter in &mut self.filters {
            filter.state = [[0.0; 2]; STAGES];
            filter.energy = 0.0;
        }
        self.frames = 0.0;
    }

    /// Whether any frame was processed since the last take.
    pub(crate) fn processed(&self) -> bool {
        self.frames > 0.0
    }

    /// The RMS level of each band in dB since the last call. A band with no frames since then, or
    /// one that is inactive at this rate, reads the floor.
    pub(crate) fn take_levels_db(&mut self) -> [f32; BANDS] {
        let frames = self.frames;
        let mut levels = [FLOOR_DB; BANDS];
        for (level, filter) in levels.iter_mut().zip(&mut self.filters) {
            if filter.active && frames > 0.0 {
                let power = filter.energy / frames;
                #[allow(clippy::cast_possible_truncation, reason = "the level is within the f32 range, at most 0 dB")]
                let db = (10.0 * (power + 1e-12).log10()).max(f64::from(FLOOR_DB)) as f32;
                *level = db;
            }
            filter.energy = 0.0;
        }
        self.frames = 0.0;
        levels
    }
}

/// The exact centre of band `index`: 1000 Hz times 10^(k/10), with k from -17 to 13.
#[allow(clippy::cast_precision_loss, reason = "band indices are below 31")]
fn centre_hz(index: usize) -> f64 {
    let exponent = index as f64 - 17.0;
    1000.0 * 10f64.powf(exponent / 10.0)
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;

    /// Runs `seconds` of a sine at `hz` and amplitude `amp` through `bands`, continuing from frame `from`.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test frame counts and sample values stay far below their limits"
    )]
    fn run_tone(bands: &mut Bands, rate: f64, hz: f64, amp: f64, from: &mut usize, seconds: f64) {
        for _ in 0..(seconds * rate) as usize {
            let t = *from as f64 / rate;
            bands.process((amp * (TAU * hz * t).sin()) as f32);
            *from += 1;
        }
    }

    /// The steady band levels for a tone: two seconds to settle, then one measured second.
    fn steady(rate: f32, hz: f64, amp: f64) -> [f32; BANDS] {
        let mut bands = Bands::new(rate);
        let mut from = 0;
        run_tone(&mut bands, f64::from(rate), hz, amp, &mut from, 2.0);
        bands.take_levels_db();
        run_tone(&mut bands, f64::from(rate), hz, amp, &mut from, 1.0);
        bands.take_levels_db()
    }

    /// The level of the band whose nominal centre is `hz`.
    fn band_at(levels: &[f32; BANDS], hz: f32) -> f32 {
        let index = CENTRES.iter().position(|&c| (c - hz).abs() < 0.01).expect("a nominal band centre");
        levels[index]
    }

    #[test]
    fn a_tone_lights_its_own_band() {
        let levels = steady(48_000.0, 1000.0, 1.0);
        let own = band_at(&levels, 1000.0);
        assert!((own - -3.01).abs() < 1.0, "the 1 kHz band reads {own} dB");
        for hz in [500.0, 2000.0] {
            let other = band_at(&levels, hz);
            assert!(other <= own - 20.0, "the {hz} Hz band reads {other} dB, not 20 dB under {own}");
        }
    }

    #[test]
    fn the_low_bands_are_accurate() {
        let levels = steady(48_000.0, 25.0, 1.0);
        let own = band_at(&levels, 25.0);
        assert!((own - -3.01).abs() < 1.0, "the 25 Hz band reads {own} dB");
        for hz in [20.0, 31.5] {
            let neighbour = band_at(&levels, hz);
            assert!(own >= neighbour + 6.0, "the {hz} Hz band reads {neighbour} dB against {own} dB");
        }
    }

    #[test]
    fn the_top_bands_are_accurate() {
        // A 15 kHz tone sits 5.6 % under the 16 kHz band's exact centre. The analog band-pass of Q 4.318,
        // two cascaded stages, gives |H| = 1 / (1 + Q^2 x^2) at offset x; the tone's RMS is -3.01 dB.
        const ANALOG_Q: f64 = 4.318;
        let levels = steady(44_100.0, 15_000.0, 1.0);
        let centre = centre_hz(29);
        let x = 15_000.0 / centre - centre / 15_000.0;
        let expected = -3.01 - 20.0 * (1.0 + ANALOG_Q * ANALOG_Q * x * x).log10();
        let level = band_at(&levels, 16_000.0);
        assert!(
            (f64::from(level) - expected).abs() < 3.0,
            "the 16 kHz band reads {level} dB for a 15 kHz tone at 44.1 kHz, expected {expected} dB"
        );
    }

    #[test]
    fn bands_above_nyquist_read_the_floor() {
        let levels = steady(44_100.0, 15_000.0, 1.0);
        let lit = band_at(&levels, 16_000.0);
        assert!(lit > -30.0, "the 16 kHz band reads {lit} dB for a 15 kHz tone at 44.1 kHz");
        assert_eq!(band_at(&levels, 20_000.0), -120.0, "the 20 kHz band at 44.1 kHz");
    }
}
