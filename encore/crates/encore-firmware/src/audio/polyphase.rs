//! Sample-rate conversion for music, by a fixed ratio such as 44.1 to 48 kHz.
//!
//! Each output sample is a weighted sum of the input samples around it (a windowed sinc filter),
//! instead of a point on a straight line between two of them. Straight lines dull the treble and
//! add tones that aren't in the music. Here both stay below what 16 bit sound can hold.

use std::f64::consts::PI;

/// Input frames that shape one output frame, when the rate goes up.
const TAPS: usize = 48;
/// Shape of the Kaiser window: about 75 dB between what is kept and what is removed.
const BETA: f64 = 7.4;

pub struct Polyphase {
    /// Output and input rate without their common factor.
    up: usize,
    down: usize,
    taps: usize,
    /// `up` filters of `taps` weights, one for each position between two input frames.
    weights: Vec<f32>,
    /// Left and right input that is still needed.
    left: Vec<f32>,
    right: Vec<f32>,
    /// Which filter the next output frame uses.
    phase: usize,
}

impl Polyphase {
    pub fn new(from: u32, to: u32) -> Polyphase {
        let common = gcd(from.max(1), to.max(1));
        let (up, down) = ((to / common) as usize, (from / common) as usize);
        // Going down, everything the new rate can't hold has to go, which takes a longer filter.
        let widen = (down as f64 / up as f64).max(1.0);
        let taps = if up == down {
            1
        } else {
            ((TAPS as f64 * widen).ceil() as usize).next_multiple_of(4)
        };
        let mut p = Polyphase {
            up,
            down,
            taps,
            weights: design(up, taps, widen),
            left: Vec::new(),
            right: Vec::new(),
            phase: 0,
        };
        p.reset();
        p
    }

    /// Frames of silence that push the last real frame all the way through.
    pub fn tail(&self) -> usize {
        self.taps / 2
    }

    /// Start over, as if nothing had been played.
    pub fn reset(&mut self) {
        // Half a filter of silence, so that the first output frame is the first input frame.
        let before = (self.taps - 1) / 2;
        for side in [&mut self.left, &mut self.right] {
            side.clear();
            side.resize(before, 0.0);
        }
        self.phase = 0;
    }

    /// Adds input frames (left, right) and appends the output as full-scale `i32` pairs.
    pub fn process(&mut self, input: impl Iterator<Item = (f32, f32)>, out: &mut impl Extend<i32>) {
        for (l, r) in input {
            self.left.push(l);
            self.right.push(r);
        }
        let mut at = 0;
        while at + self.taps <= self.left.len() {
            let w = &self.weights[self.phase * self.taps..][..self.taps];
            out.extend([
                to_i32(dot(w, &self.left[at..][..self.taps])),
                to_i32(dot(w, &self.right[at..][..self.taps])),
            ]);
            self.phase += self.down;
            at += self.phase / self.up;
            self.phase %= self.up;
        }
        let used = at.min(self.left.len());
        self.left.drain(..used);
        self.right.drain(..used);
        // With a large step the next frame may start beyond what has arrived so far.
        debug_assert!(at == used, "a step is never longer than the filter");
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn to_i32(x: f32) -> i32 {
    // `as` saturates, and turns a value that isn't a number into 0.
    (x as f64 * 2_147_483_648.0) as i32
}

/// Four sums side by side, which the compiler turns into one vector instruction.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut sums = [0f32; 4];
    let (fours_a, fours_b) = (a.chunks_exact(4), b.chunks_exact(4));
    let rest: f32 = fours_a
        .remainder()
        .iter()
        .zip(fours_b.remainder())
        .map(|(x, y)| x * y)
        .sum();
    for (x, y) in fours_a.zip(fours_b) {
        for i in 0..4 {
            sums[i] += x[i] * y[i];
        }
    }
    (sums[0] + sums[1]) + (sums[2] + sums[3]) + rest
}

/// The weights of a low-pass filter, split into `up` sets that each sum to exactly 1.
fn design(up: usize, taps: usize, widen: f64) -> Vec<f32> {
    if taps == 1 {
        return vec![1.0];
    }
    // Just under half the lower rate, so that the slope ends where trouble would begin.
    let cutoff = 0.94 / widen;
    let centre = ((taps - 1) / 2) as f64;
    let half = taps as f64 / 2.0;
    let mut weights = Vec::with_capacity(up * taps);
    for phase in 0..up {
        let offset = phase as f64 / up as f64;
        let row: Vec<f64> = (0..taps)
            .map(|k| {
                let x = k as f64 - centre - offset;
                let edge = (x / half).clamp(-1.0, 1.0);
                let window = bessel(BETA * (1.0 - edge * edge).sqrt()) / bessel(BETA);
                let angle = PI * cutoff * x;
                let sinc = if angle.abs() < 1e-9 {
                    1.0
                } else {
                    angle.sin() / angle
                };
                cutoff * sinc * window
            })
            .collect();
        let sum: f64 = row.iter().sum();
        weights.extend(row.iter().map(|w| (w / sum) as f32));
    }
    weights
}

/// The modified Bessel function I0, which defines the Kaiser window.
fn bessel(x: f64) -> f64 {
    let (mut term, mut sum, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-12 {
        term *= (x / 2.0 / k) * (x / 2.0 / k);
        sum += term;
        k += 1.0;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: f64, frames: usize) -> Vec<(f32, f32)> {
        (0..frames)
            .map(|n| {
                let v = 0.5 * (2.0 * PI * hz * n as f64 / rate as f64).sin();
                (v as f32, -v as f32)
            })
            .collect()
    }

    /// How strong one tone is in the middle of the left channel, and how strong all else.
    fn measure(out: &[i32], rate: f64, hz: f64) -> (f64, f64) {
        let left: Vec<f64> = out
            .iter()
            .step_by(2)
            .map(|v| *v as f64 / i32::MAX as f64)
            .collect();
        let mid = &left[2000..left.len() - 2000];
        let n = mid.len() as f64;
        // Fit a sine and a cosine, then look at what they don't explain.
        let angle = |i: usize| 2.0 * PI * hz * i as f64 / rate;
        let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, x) in mid.iter().enumerate() {
            let (s, c) = angle(i).sin_cos();
            ss += s * s;
            cc += c * c;
            sc += s * c;
            xs += x * s;
            xc += x * c;
        }
        let det = ss * cc - sc * sc;
        let (a, b) = ((xs * cc - xc * sc) / det, (xc * ss - xs * sc) / det);
        let rest: f64 = mid
            .iter()
            .enumerate()
            .map(|(i, x)| {
                let (s, c) = angle(i).sin_cos();
                (x - a * s - b * c).powi(2)
            })
            .sum();
        ((a * a + b * b).sqrt(), (rest / n).sqrt() * 2f64.sqrt())
    }

    fn db(x: f64) -> f64 {
        20.0 * x.max(1e-12).log10()
    }

    #[test]
    fn music_passes_unchanged_and_nothing_is_added() {
        for hz in [50.0, 1000.0, 10_000.0, 16_000.0, 19_000.0] {
            let mut out = Vec::new();
            Polyphase::new(44_100, 48_000).process(tone(44_100, hz, 44_100).into_iter(), &mut out);
            let (level, rest) = measure(&out, 48_000.0, hz);
            assert!(
                db(level / 0.5).abs() < 0.1,
                "{hz} Hz came out {:.2} dB off",
                db(level / 0.5)
            );
            assert!(
                db(rest / 0.5) < -70.0,
                "{hz} Hz brought extra sound at {:.0} dB",
                db(rest / 0.5)
            );
        }
    }

    #[test]
    fn what_the_new_rate_cannot_hold_is_removed() {
        // 30 kHz in a 96 kHz recording would come back as 18 kHz.
        let mut out = Vec::new();
        Polyphase::new(96_000, 48_000)
            .process(tone(96_000, 30_000.0, 96_000).into_iter(), &mut out);
        let (level, _) = measure(&out, 48_000.0, 18_000.0);
        assert!(db(level / 0.5) < -70.0, "{:.0} dB", db(level / 0.5));
    }

    #[test]
    fn pieces_give_the_same_result_as_the_whole() {
        let input = tone(44_100, 440.0, 10_000);
        let mut whole = Vec::new();
        Polyphase::new(44_100, 48_000).process(input.iter().copied(), &mut whole);
        for size in [1, 7, 147, 4096] {
            let (mut p, mut out) = (Polyphase::new(44_100, 48_000), Vec::new());
            for piece in input.chunks(size) {
                p.process(piece.iter().copied(), &mut out);
            }
            assert_eq!(out, whole, "pieces of {size}");
        }
    }

    #[test]
    fn lengths_match_and_the_first_frame_stays_first() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 48_000),
            (22_050, 48_000),
            (32_000, 48_000),
            (88_200, 48_000),
            (192_000, 48_000),
            (8_000, 48_000),
        ] {
            let mut p = Polyphase::new(from, to);
            let mut out = Vec::new();
            let mut click = vec![(0.0, 0.0); from as usize / 10];
            click[0] = (0.9, 0.9);
            p.process(click.into_iter(), &mut out);
            p.process((0..p.tail()).map(|_| (0.0, 0.0)), &mut out);
            let frames = out.len() / 2;
            assert!(
                frames.abs_diff(to as usize / 10) <= 1,
                "{from} to {to}: {frames} frames"
            );
            let loudest = (0..frames).max_by_key(|i| out[i * 2].unsigned_abs());
            assert_eq!(loudest, Some(0), "{from} to {to}");
        }
    }

    #[test]
    fn extreme_values_stay_in_range() {
        let mut p = Polyphase::new(48_000, 48_000);
        let mut out = Vec::new();
        let input = [(1.0, -1.0), (9.0, f32::NEG_INFINITY), (f32::NAN, 0.0)];
        p.process(input.into_iter(), &mut out);
        assert_eq!(out, [i32::MAX, i32::MIN, i32::MAX, i32::MIN, 0, 0]);
    }

    #[test]
    fn reset_forgets_the_past() {
        let mut p = Polyphase::new(44_100, 48_000);
        let mut out = Vec::new();
        p.process((0..500).map(|_| (0.8, 0.8)), &mut out);
        p.reset();
        out.clear();
        p.process((0..500).map(|_| (0.0, 0.0)), &mut out);
        assert!(out.iter().all(|v| *v == 0));
    }
}
