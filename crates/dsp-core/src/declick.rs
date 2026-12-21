//! Fades around the splices Roon leaves in the captured stream.
//!
//! Roon's endpoint keeps the loopback running across a seek or a track skip:
//! the old stream stops dead, digital silence follows, and the new stream
//! starts at full level. A DAC whose USB stream stops mutes through that, but
//! the MA3 behind the engine is fed continuously, so both hard edges would
//! reach the speakers as clicks. The declicker delays the audio by a few
//! milliseconds; when both channels go to exact zero it fades out the audio
//! leading into the silence, and it fades in whatever follows.

use std::f64::consts::PI;

/// Fade over the audio leading into a gap. It only touches audio the listener
/// is leaving, so it can be longer than the fade-in.
const FADE_OUT_MS: f64 = 10.0;
/// Fade after a gap. Tracks that start out of digital silence pass through it
/// too, so it stays short.
const FADE_IN_MS: f64 = 5.0;
/// Run of exact zeros on both channels that counts as a gap. Roon's gaps last
/// tens of milliseconds; music never holds both channels at exact zero.
const GAP_MS: f64 = 2.0;

fn ms_to_frames(rate: u32, ms: f64) -> usize {
    ((rate as f64 * ms / 1000.0).round() as usize).max(8)
}

/// Raised-cosine gains rising from just above 0 to just below 1.
fn ramp_up(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (PI * (i + 1) as f64 / (n + 1) as f64).cos())
        .collect()
}

pub struct Declicker {
    /// Delay line, `gap_len + fade_out.len()` frames.
    hist_l: Vec<f64>,
    hist_r: Vec<f64>,
    /// Slot of the oldest held frame, the next one out.
    pos: usize,
    detect_gaps: bool,
    gap_len: usize,
    /// Gains for the frames before a gap, oldest first.
    fade_out: Vec<f64>,
    fade_in: Vec<f64>,
    zero_run: usize,
    in_gap: bool,
    /// Next fade-in gain; `fade_in.len()` when no fade-in is running.
    fade_in_at: usize,
    gaps: u64,
}

impl Declicker {
    /// Starts as if after a gap, so the first audio fades in. With
    /// `detect_gaps` off the stream is untouched apart from that fade-in and
    /// the fade-out in `drain` (bit-exact passthrough).
    pub fn new(rate: u32, detect_gaps: bool) -> Self {
        let gap_len = ms_to_frames(rate, GAP_MS);
        let mut fade_out = ramp_up(ms_to_frames(rate, FADE_OUT_MS));
        fade_out.reverse();
        let fade_in = ramp_up(ms_to_frames(rate, FADE_IN_MS));
        let delay = gap_len + fade_out.len();
        Self {
            hist_l: vec![0.0; delay],
            hist_r: vec![0.0; delay],
            pos: 0,
            detect_gaps,
            gap_len,
            fade_out,
            fade_in_at: fade_in.len(),
            fade_in,
            zero_run: 0,
            in_gap: true,
            gaps: 0,
        }
    }

    /// Delay added to the stream, in frames.
    pub fn latency(&self) -> usize {
        self.hist_l.len()
    }

    /// Gaps faded so far.
    pub fn gaps(&self) -> u64 {
        self.gaps
    }

    /// Run frames through the delay line in place.
    pub fn process(&mut self, l: &mut [f64], r: &mut [f64]) {
        debug_assert_eq!(l.len(), r.len());
        let delay = self.hist_l.len();
        for (xl, xr) in l.iter_mut().zip(r.iter_mut()) {
            let (mut a, mut b) = (*xl, *xr);
            if a == 0.0 && b == 0.0 {
                self.zero_run += 1;
            } else {
                self.zero_run = 0;
                if self.in_gap {
                    self.in_gap = false;
                    self.fade_in_at = 0;
                }
            }
            if self.fade_in_at < self.fade_in.len() {
                let g = self.fade_in[self.fade_in_at];
                a *= g;
                b *= g;
                self.fade_in_at += 1;
            }
            *xl = self.hist_l[self.pos];
            *xr = self.hist_r[self.pos];
            self.hist_l[self.pos] = a;
            self.hist_r[self.pos] = b;
            self.pos += 1;
            if self.pos == delay {
                self.pos = 0;
            }
            if self.detect_gaps && !self.in_gap && self.zero_run == self.gap_len {
                // The gap began gap_len frames ago; the delay line still
                // holds the fade_out.len() frames before it.
                self.fade_out_ending(self.gap_len);
                self.in_gap = true;
                self.fade_in_at = self.fade_in.len();
                self.gaps += 1;
            }
        }
    }

    /// Samples were lost (capture overrun): fade out the audio before the
    /// hole and fade in the audio after it.
    pub fn splice(&mut self) {
        self.fade_out_ending(0);
        self.zero_run = 0;
        self.in_gap = true;
        self.fade_in_at = self.fade_in.len();
    }

    /// Append the held frames faded to silence; the next audio fades in.
    pub fn drain(&mut self, out_l: &mut Vec<f64>, out_r: &mut Vec<f64>) {
        let delay = self.hist_l.len();
        for k in 0..delay {
            let slot = (self.pos + k) % delay;
            let g = 0.5 + 0.5 * (PI * (k + 1) as f64 / (delay + 1) as f64).cos();
            out_l.push(self.hist_l[slot] * g);
            out_r.push(self.hist_r[slot] * g);
            self.hist_l[slot] = 0.0;
            self.hist_r[slot] = 0.0;
        }
        self.zero_run = 0;
        self.in_gap = true;
        self.fade_in_at = self.fade_in.len();
    }

    /// Apply the fade-out to the held frames ending `back` frames before the
    /// newest one (0 = the newest).
    fn fade_out_ending(&mut self, back: usize) {
        let delay = self.hist_l.len();
        let newest = (self.pos + delay - 1) % delay;
        for (k, &g) in self.fade_out.iter().rev().enumerate() {
            let slot = (newest + delay - (back + k)) % delay;
            self.hist_l[slot] *= g;
            self.hist_r[slot] *= g;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: u32 = 44_100;

    /// Stereo tone that never has both channels at exact zero.
    fn tone(n: usize, freq: f64, amp: f64, phase: f64) -> (Vec<f64>, Vec<f64>) {
        let w = 2.0 * PI * freq / FS as f64;
        let l = (0..n).map(|i| amp * (w * i as f64 + phase).sin()).collect();
        let r = (0..n).map(|i| amp * (w * i as f64 + phase).cos()).collect();
        (l, r)
    }

    fn run(d: &mut Declicker, l: &[f64], r: &[f64], block: usize) -> (Vec<f64>, Vec<f64>) {
        let (mut ol, mut or) = (l.to_vec(), r.to_vec());
        for (cl, cr) in ol.chunks_mut(block).zip(or.chunks_mut(block)) {
            d.process(cl, cr);
        }
        (ol, or)
    }

    fn max_step(x: &[f64]) -> f64 {
        x.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f64::max)
    }

    /// Roon-style seek: music cut dead, 40 ms of digital silence, new music
    /// entering at full level mid-waveform.
    fn seek_input() -> (Vec<f64>, Vec<f64>) {
        let (mut l, mut r) = tone(22_050, 220.0, 0.5, 0.3);
        let cut = l.len();
        l.resize(cut + 1_764, 0.0);
        r.resize(cut + 1_764, 0.0);
        let (l2, r2) = tone(22_050, 220.0, 0.5, 2.0);
        l.extend(l2);
        r.extend(r2);
        (l, r)
    }

    #[test]
    fn continuous_audio_is_delayed_bit_exactly() {
        let mut d = Declicker::new(FS, true);
        let (l, r) = tone(20_000, 997.0, 0.7, 0.1);
        let (ol, or) = run(&mut d, &l, &r, 441);
        let lat = d.latency();
        assert_eq!(lat, 88 + 441);
        let settled = lat + d.fade_in.len();
        for i in settled..l.len() {
            assert_eq!(ol[i], l[i - lat]);
            assert_eq!(or[i], r[i - lat]);
        }
        assert!(ol[..lat].iter().all(|&x| x == 0.0));
        assert_eq!(d.gaps(), 0);
    }

    #[test]
    fn seek_gap_is_faded_on_both_sides() {
        let (l, r) = seek_input();
        // The hard edges are there before the declicker.
        assert!(max_step(&l) > 0.4);
        let mut d = Declicker::new(FS, true);
        let (ol, or) = run(&mut d, &l, &r, 441);
        assert_eq!(d.gaps(), 1);
        // A 220 Hz tone at 0.5 moves at most 0.016 per sample; the fades
        // add only a few thousandths on top.
        let natural = 2.0 * PI * 220.0 * 0.5 / FS as f64;
        for x in [&ol, &or] {
            let s = max_step(x);
            assert!(s < natural + 0.004, "step {s} vs natural {natural}");
        }
        // The silence itself is untouched.
        let lat = d.latency();
        assert!(ol[22_050 + lat..22_050 + 1_764 + lat].iter().all(|&x| x == 0.0));
        // Away from the edges the audio is unchanged.
        let mid = 11_000;
        assert_eq!(ol[mid + lat], l[mid]);
        let after = 22_050 + 1_764 + 2_000;
        assert_eq!(or[after + lat], r[after]);
    }

    #[test]
    fn block_size_does_not_change_the_output() {
        let (l, r) = seek_input();
        let (a_l, a_r) = run(&mut Declicker::new(FS, true), &l, &r, 441);
        for block in [1, 64, 1000, 4096] {
            let (b_l, b_r) = run(&mut Declicker::new(FS, true), &l, &r, block);
            assert_eq!(a_l, b_l, "block {block}");
            assert_eq!(a_r, b_r, "block {block}");
        }
    }

    #[test]
    fn short_zero_runs_and_one_channel_silence_pass_untouched() {
        let (mut l, mut r) = tone(20_000, 330.0, 0.4, 0.2);
        // 1.5 ms of exact zeros on both channels: shorter than a gap.
        for i in 8_000..8_066 {
            l[i] = 0.0;
            r[i] = 0.0;
        }
        // 50 ms of a silent right channel only.
        for x in &mut r[12_000..14_205] {
            *x = 0.0;
        }
        let mut d = Declicker::new(FS, true);
        let (ol, or) = run(&mut d, &l, &r, 441);
        assert_eq!(d.gaps(), 0);
        let lat = d.latency();
        for i in lat + d.fade_in.len()..l.len() {
            assert_eq!(ol[i], l[i - lat]);
            assert_eq!(or[i], r[i - lat]);
        }
    }

    #[test]
    fn passthrough_mode_leaves_gaps_alone() {
        let (l, r) = seek_input();
        let mut d = Declicker::new(FS, false);
        let (ol, _) = run(&mut d, &l, &r, 441);
        assert_eq!(d.gaps(), 0);
        let lat = d.latency();
        for i in lat + d.fade_in.len()..l.len() {
            assert_eq!(ol[i], l[i - lat]);
        }
    }

    #[test]
    fn drain_fades_to_silence() {
        let (l, r) = tone(10_000, 220.0, 0.5, 0.3);
        let mut d = Declicker::new(FS, true);
        let (mut ol, mut or) = run(&mut d, &l, &r, 441);
        d.drain(&mut ol, &mut or);
        assert_eq!(ol.len(), l.len() + d.latency());
        let natural = 2.0 * PI * 220.0 * 0.5 / FS as f64;
        assert!(max_step(&ol) < natural + 0.004);
        assert!(ol.last().unwrap().abs() < 1e-4);
        // Whatever comes next fades in from silence again.
        let (l2, r2) = tone(2_000, 220.0, 0.5, 1.0);
        let (ol2, _) = run(&mut d, &l2, &r2, 441);
        assert!(ol2[..d.latency()].iter().all(|&x| x == 0.0));
        assert!(max_step(&ol2) < natural + 0.004);
    }

    #[test]
    fn splice_fades_both_sides_of_a_hole() {
        let (l1, r1) = tone(5_000, 220.0, 0.5, 0.3);
        let (l2, r2) = tone(5_000, 220.0, 0.5, 2.5);
        let mut d = Declicker::new(FS, true);
        let (mut ol, mut or) = run(&mut d, &l1, &r1, 441);
        d.splice();
        let (b_l, b_r) = run(&mut d, &l2, &r2, 441);
        ol.extend(b_l);
        or.extend(b_r);
        let natural = 2.0 * PI * 220.0 * 0.5 / FS as f64;
        assert!(max_step(&ol) < natural + 0.004);
        assert!(max_step(&or) < natural + 0.004);
        assert_eq!(d.gaps(), 0);
    }

    #[test]
    fn delay_scales_with_rate() {
        assert_eq!(Declicker::new(96_000, true).latency(), 192 + 960);
        assert_eq!(Declicker::new(352_800, true).latency(), 706 + 3_528);
    }
}
