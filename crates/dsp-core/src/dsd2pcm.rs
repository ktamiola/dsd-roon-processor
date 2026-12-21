//! DSD to PCM: decimate a 1-bit stream (DSD64 to DSD512, 44.1 kHz and 48 kHz
//! families) to twice the family base rate (88.2 / 96 kHz).
//!
//! Three stages:
//!
//! - A, byte table (/8): a 128-tap linear-phase low-pass at the DSD rate,
//!   evaluated one input byte at a time. Each group of 8 taps maps a byte to
//!   its partial sum through a 256-entry table, so an output costs 16 table
//!   reads and no multiplies. The tables hold Q60 integers: their sum is
//!   exact in any order, so every kernel is bit-identical by construction.
//! - B, halfbands (/2 each) down to 4x the base rate (176.4 / 192 kHz).
//! - C, final low-pass (/2) to 2x the base rate: flat to 20 kHz, -6 dB at
//!   30 kHz for DSD64 (whose modulator noise rises from ~25 kHz) and at
//!   40 kHz above. Minimum phase when the selected upsampling filter is.
//!   The conventional +6 dB DSD-to-PCM gain (50% modulation = 0 dBFS) is
//!   folded into its taps.
//!
//! Every stage keeps aliases out of 0..base Hz by >= 160 dB (designed for
//! 170 dB).
//!
//! The decimator also snaps DSD idle patterns to exact digital silence: an
//! output whose whole input span is one repeated DC-free byte (0x69, the
//! ALSA DSD silence, or any other byte with four ones) decodes to a constant
//! of order 1e-8 and is replaced by 0.0, so the capture declicker sees
//! Roon's seek and skip gaps the way it sees them in PCM.

use crate::filter_design::{halfband, kaiser_beta, kaiser_length, lowpass_kaiser, minimum_phase};

/// Taps of the byte-table stage (16 groups of 8).
pub const STAGE_A_TAPS: usize = 128;
const GROUPS: usize = STAGE_A_TAPS / 8;
/// Bytes of history the byte-table stage keeps.
const HIST: usize = GROUPS - 1;
/// Lanes per padded table row (8 zero lanes, 16 groups, 8 zero lanes).
pub const ROW: usize = 32;
const Q: f64 = (1u64 << 60) as f64;
/// 2^-60: exact, so the integer-to-float conversion is the only rounding.
const INV_Q: f64 = 1.0 / Q;
/// Design attenuation of every stage, dB.
const ATTEN_DB: f64 = 170.0;

/// A DSD bit rate: 64 x base x mult, base 44.1 or 48 kHz, mult 1..8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DsdRate {
    pub bit_rate: u32,
    pub base: u32,
    pub mult: u32,
}

impl DsdRate {
    pub fn from_bit_rate(bit_rate: u32) -> Option<Self> {
        for base in [44_100u32, 48_000] {
            for mult in [1u32, 2, 4, 8] {
                if bit_rate == 64 * base * mult {
                    return Some(Self { bit_rate, base, mult });
                }
            }
        }
        None
    }

    /// "DSD64" ... "DSD512"; the 48 kHz family gets an "x48" suffix.
    pub fn label(&self) -> String {
        let n = 64 * self.mult;
        if self.base == 48_000 {
            format!("DSD{n}x48")
        } else {
            format!("DSD{n}")
        }
    }

    /// PCM rate the decimator produces (2x the family base).
    pub fn pcm_rate(&self) -> u32 {
        2 * self.base
    }

    /// Input bytes (per channel) per output sample.
    pub fn bytes_per_output(&self) -> usize {
        (self.bit_rate / 8 / self.pcm_rate()) as usize
    }

    /// Halfband stages between the byte-table output and the final stage.
    fn halfband_stages(&self) -> usize {
        self.mult.trailing_zeros() as usize + 1
    }
}

/// Order of the 8 DSD samples inside a byte. ALSA's DSD formats and DoP put
/// the oldest sample in the most significant bit; DSF files use the least.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitOrder {
    MsbFirst,
    LsbFirst,
}

impl BitOrder {
    /// ALSA's DSD silence pattern (01101001 in time order) in this order.
    pub fn silence_byte(self) -> u8 {
        match self {
            BitOrder::MsbFirst => 0x69,
            BitOrder::LsbFirst => 0x96,
        }
    }
}

/// Phase of the final low-pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecimPhase {
    Linear,
    Minimum,
}

/// Design of the byte-table stage for a DSD rate: 128 taps, DC gain 1.
pub fn design_stage_a(rate: DsdRate) -> Vec<f64> {
    let fs = rate.bit_rate as f64;
    let pass = rate.base as f64;
    let stop = (8 * rate.base * rate.mult) as f64 - pass;
    lowpass_kaiser(STAGE_A_TAPS, (pass + stop) / 2.0 / fs, kaiser_beta(ATTEN_DB))
}

/// Decimating halfband for an input rate `fs_in` that must keep 0..`protect`
/// Hz free of aliases: length 3 mod 4, DC gain 1 (center tap 0.5).
pub fn design_decim_halfband(fs_in: f64, protect: f64) -> Vec<f64> {
    let fs_out = fs_in / 2.0;
    let width = fs_out - 2.0 * protect;
    let mut n = kaiser_length(ATTEN_DB, width, fs_in);
    while n % 4 != 3 {
        n += 1;
    }
    let mut taps = halfband(n, kaiser_beta(ATTEN_DB));
    for t in taps.iter_mut() {
        *t *= 0.5;
    }
    taps
}

/// Passband / stopband edges of the final stage, Hz.
pub fn final_band(rate: DsdRate) -> (f64, f64) {
    if rate.mult == 1 {
        (20_000.0, 40_000.0)
    } else {
        (36_000.0, 44_100.0)
    }
}

/// Final low-pass at 4x base, odd length, DC gain 2 (+6.02 dB).
pub fn design_final(rate: DsdRate, phase: DecimPhase) -> Vec<f64> {
    let fs_in = (4 * rate.base) as f64;
    let (pass, stop) = final_band(rate);
    let mut n = kaiser_length(ATTEN_DB, stop - pass, fs_in);
    if n % 2 == 0 {
        n += 1;
    }
    let mut taps = lowpass_kaiser(n, (pass + stop) / 2.0 / fs_in, kaiser_beta(ATTEN_DB));
    for t in taps.iter_mut() {
        *t *= 2.0;
    }
    match phase {
        DecimPhase::Linear => taps,
        DecimPhase::Minimum => minimum_phase(&taps, -190.0),
    }
}

/// Q60 partial sums of each 8-tap group for every byte value.
/// `t[k * 256 + b]`: group k covers taps 8k..8k+7 and applies to the byte k
/// positions before the newest one (k = 0 is the newest byte).
pub fn byte_tables(h: &[f64], bits: BitOrder) -> Vec<i64> {
    assert_eq!(h.len(), STAGE_A_TAPS);
    let mut t = vec![0i64; GROUPS * 256];
    for k in 0..GROUPS {
        for b in 0..256usize {
            // Tap 8k+q multiplies the sample q positions before the byte's
            // newest one, i.e. time position 7-q (0 = oldest).
            let mut s = 0.0f64;
            for q in 0..8 {
                let pos = 7 - q;
                let bit = match bits {
                    BitOrder::MsbFirst => (b >> (7 - pos)) & 1,
                    BitOrder::LsbFirst => (b >> pos) & 1,
                };
                let sign = if bit == 1 { 1.0 } else { -1.0 };
                s += h[8 * k + q] * sign;
            }
            t[k * 256 + b] = (s * Q).round() as i64;
        }
    }
    t
}

/// 64-byte aligned group of 8 integers (one AVX-512 vector).
#[repr(C, align(64))]
#[derive(Debug, Clone, Copy, Default)]
pub struct I64x8(pub [i64; 8]);

/// The byte tables laid out for the AVX-512 kernel: one padded row of 32
/// lanes per byte value, `rows[b * 32 + 8 + k] = t[k * 256 + b]`, zeros in
/// lanes 0..7 and 24..31. Eight consecutive outputs read one contiguous
/// 8-lane window per input byte, at an offset given by the byte's age.
pub fn padded_rows(t: &[i64]) -> Vec<I64x8> {
    let mut rows = vec![I64x8::default(); 256 * ROW / 8];
    for b in 0..256usize {
        for k in 0..GROUPS {
            let lane = b * ROW + 8 + k;
            rows[lane / 8].0[lane % 8] = t[k * 256 + b];
        }
    }
    rows
}

/// Byte tables of one DSD rate and bit order, in both layouts.
pub struct ByteTables {
    t: Vec<i64>,
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    rows: Vec<I64x8>,
    bits: BitOrder,
}

/// Shared handle: both channels (and every packing candidate with the same
/// bit order) read one copy, so the stage keeps a single 96 KB footprint in
/// L2.
#[derive(Clone)]
pub struct ByteTablesRef(std::sync::Arc<ByteTables>);

impl ByteTablesRef {
    pub fn new(rate: DsdRate, bits: BitOrder) -> Self {
        let t = byte_tables(&design_stage_a(rate), bits);
        let rows = padded_rows(&t);
        Self(std::sync::Arc::new(ByteTables { t, rows, bits }))
    }

    pub fn bits(&self) -> BitOrder {
        self.0.bits
    }
}

/// Stage A: one output per input byte.
struct ByteStage {
    tables: ByteTablesRef,
    /// HIST history bytes followed by the bytes being processed.
    buf: Vec<u8>,
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    simd: bool,
}

impl ByteStage {
    fn new(tables: ByteTablesRef) -> Self {
        // Start from DSD silence: the decoder settles at ~0 instead of on a
        // step from the -1.0 an all-zero history would mean.
        let mut buf = Vec::with_capacity(1 << 16);
        buf.resize(HIST, tables.bits().silence_byte());
        Self {
            tables,
            buf,
            simd: crate::simd::simd_enabled(),
        }
    }

    fn process(&mut self, bytes: &[u8], out: &mut Vec<f64>) {
        self.buf.extend_from_slice(bytes);
        let n = bytes.len();
        out.reserve(n);
        #[allow(unused_mut)]
        let mut i = 0usize;
        #[cfg(target_arch = "x86_64")]
        if self.simd && n >= 8 {
            let octets = n / 8 * 8;
            unsafe {
                let dst = out.as_mut_ptr().add(out.len());
                crate::simd::dsd512::byte_stage(
                    self.tables.0.rows.as_ptr() as *const i64,
                    self.buf.as_ptr(),
                    octets,
                    dst,
                );
                out.set_len(out.len() + octets);
            }
            i = octets;
        }
        let t = &self.tables.0.t;
        for i in i..n {
            out.push(byte_stage_one(t, &self.buf[i..i + GROUPS]));
        }
        let len = self.buf.len();
        self.buf.copy_within(len - HIST..len, 0);
        self.buf.truncate(HIST);
    }
}

/// Scalar reference for one byte-table output; `win` holds 16 bytes, the
/// newest last.
#[inline]
pub fn byte_stage_one(t: &[i64], win: &[u8]) -> f64 {
    let mut acc = 0i64;
    for k in 0..GROUPS {
        acc += t[k * 256 + win[GROUPS - 1 - k] as usize];
    }
    acc as f64 * INV_Q
}

enum Dec2Kind {
    /// y[n] = 0.5 o[n-P] + sum_j g[j] (e[n-P+j+1] + e[n-P-j])
    Halfband { g: Vec<f64> },
    /// y[n] = sum_i h[i] x[2n-i]
    Fir { h: Vec<f64> },
}

/// x2 decimator over an even/odd split of its input history, e[k] = x[2k]
/// and o[k] = x[2k+1], so eight consecutive outputs read contiguous lanes.
/// Output n is produced when x[2n] arrives.
struct Dec2 {
    kind: Dec2Kind,
    /// Even and odd histories, both starting at global index `base`
    /// (negative at first: zero-prefilled history).
    e: Vec<f64>,
    o: Vec<f64>,
    base: i64,
    next_n: i64,
    next_odd: bool,
    /// Even / odd taps (history depth needed behind e[n] and o[n-1]).
    te: usize,
    to: usize,
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    simd: bool,
}

impl Dec2 {
    fn new(kind: Dec2Kind) -> Self {
        let n_taps = match &kind {
            Dec2Kind::Halfband { g } => 4 * g.len() - 1,
            Dec2Kind::Fir { h } => h.len(),
        };
        let te = n_taps.div_ceil(2);
        let to = n_taps / 2;
        let depth = (te - 1).max(to);
        Self {
            kind,
            e: vec![0.0; depth],
            o: vec![0.0; depth],
            base: -(depth as i64),
            next_n: 0,
            next_odd: false,
            te,
            to,
            simd: crate::simd::simd_enabled(),
        }
    }

    fn halfband(taps: &[f64]) -> Self {
        let c = (taps.len() - 1) / 2;
        let p = (taps.len() + 1) / 4;
        let g = (0..p).map(|j| taps[c + 2 * j + 1]).collect();
        Self::new(Dec2Kind::Halfband { g })
    }

    fn fir(taps: &[f64]) -> Self {
        Self::new(Dec2Kind::Fir { h: taps.to_vec() })
    }

    fn process(&mut self, input: &[f64], out: &mut Vec<f64>) {
        self.split(input);
        // Outputs n with e[n] present.
        let end = self.base + self.e.len() as i64;
        let count = (end - self.next_n).max(0) as usize;
        out.reserve(count);
        let ei = (self.next_n - self.base) as usize; // index of e[next_n]
        #[allow(unused_mut)]
        let mut done = 0usize;
        #[cfg(target_arch = "x86_64")]
        if self.simd && count >= 8 {
            let octets = count / 8 * 8;
            unsafe {
                let dst = out.as_mut_ptr().add(out.len());
                match &self.kind {
                    Dec2Kind::Halfband { g } => crate::simd::dsd512::halfband_dec2(
                        g,
                        self.e.as_ptr().add(ei),
                        self.o.as_ptr().add(ei),
                        octets,
                        dst,
                    ),
                    Dec2Kind::Fir { h } => crate::simd::dsd512::fir_dec2(
                        h,
                        self.e.as_ptr().add(ei),
                        self.o.as_ptr().add(ei - 1),
                        octets,
                        dst,
                    ),
                }
                out.set_len(out.len() + octets);
            }
            done = octets;
        }
        dec2_tail(&self.kind, &self.e, &self.o, ei, done, count, out);
        self.next_n += count as i64;
        // Compact: keep the history the next output needs.
        let keep_from = self.next_n - (self.te - 1).max(self.to) as i64;
        let drop = (keep_from - self.base).max(0) as usize;
        if drop >= 4096 {
            let d = drop.min(self.o.len());
            self.e.drain(..d);
            self.o.drain(..d);
            self.base += d as i64;
        }
    }
}

impl Dec2 {
    /// Append the input to the even / odd histories.
    fn split(&mut self, input: &[f64]) {
        let mut x = input;
        if self.next_odd && !x.is_empty() {
            self.o.push(x[0]);
            x = &x[1..];
            self.next_odd = false;
        }
        #[allow(unused_mut)]
        let mut simd_done = false;
        #[cfg(target_arch = "x86_64")]
        if self.simd {
            let pairs = x.len() / 2;
            self.e.reserve(pairs + 1);
            self.o.reserve(pairs);
            let (e0, o0) = (self.e.len(), self.o.len());
            unsafe {
                crate::simd::dsd512::deinterleave(
                    x.as_ptr(),
                    pairs,
                    self.e.as_mut_ptr().add(e0),
                    self.o.as_mut_ptr().add(o0),
                );
                self.e.set_len(e0 + pairs);
                self.o.set_len(o0 + pairs);
            }
            simd_done = true;
        }
        if !simd_done {
            for p in x.chunks_exact(2) {
                self.e.push(p[0]);
                self.o.push(p[1]);
            }
        }
        if x.len() % 2 == 1 {
            self.e.push(x[x.len() - 1]);
            self.next_odd = true;
        }
    }
}

crate::simd::cpu_dispatch! {
    /// Portable decimator outputs `from..count`, compiled per CPU tier
    /// (hardware FMA on x86 v3/v4, NEON baseline on ARM); the AVX-512 kernels
    /// cover whole octets first. An AVX2 / NEON kernel would slot in here as
    /// an `x86_v3 =>` / `neon =>` arm.
    fn dec2_tail(
        kind: &Dec2Kind,
        e: &[f64],
        o: &[f64],
        ei: usize,
        from: usize,
        count: usize,
        out: &mut Vec<f64>,
    ) {
        _ => {
            for k in from..count {
                let y = match kind {
                    Dec2Kind::Halfband { g } => halfband_one(g, e, o, ei + k),
                    Dec2Kind::Fir { h } => fir_one(h, e, o, ei + k),
                };
                out.push(y);
            }
        }
    }
}

/// Scalar halfband output; `ei` indexes e[n] in the history arrays.
/// `inline(always)`: embedded in the per-tier clones of `dec2_tail`.
#[inline(always)]
fn halfband_one(g: &[f64], e: &[f64], o: &[f64], ei: usize) -> f64 {
    let p = g.len();
    let mut acc = 0.5 * o[ei - p];
    for (j, &gj) in g.iter().enumerate() {
        let s = e[ei - p + j + 1] + e[ei - p - j];
        acc = gj.mul_add(s, acc);
    }
    acc
}

/// Scalar FIR output, taps in order: h[2t] x e[n-t], h[2t+1] x o[n-t-1].
/// `inline(always)`: embedded in the per-tier clones of `dec2_tail`.
#[inline(always)]
fn fir_one(h: &[f64], e: &[f64], o: &[f64], ei: usize) -> f64 {
    let mut acc = 0.0f64;
    for (i, &hi) in h.iter().enumerate() {
        let t = i / 2;
        let x = if i % 2 == 0 { e[ei - t] } else { o[ei - 1 - t] };
        acc = hi.mul_add(x, acc);
    }
    acc
}

/// Streaming DSD-to-PCM decimator for one channel.
pub struct DsdDecimator {
    rate: DsdRate,
    a: ByteStage,
    hbs: Vec<Dec2>,
    c: Dec2,
    s0: Vec<f64>,
    s1: Vec<f64>,
    /// Input span of one output, bytes (idle snapping).
    span: usize,
    run_byte: u8,
    run_len: usize,
    /// Global index of the next input byte.
    pos: u64,
    snap: Vec<bool>,
    delay_out: f64,
}

impl DsdDecimator {
    pub fn new(rate: DsdRate, bits: BitOrder, phase: DecimPhase) -> Self {
        Self::with_tables(rate, ByteTablesRef::new(rate, bits), phase)
    }

    /// Build on shared byte tables (made for the same rate).
    pub fn with_tables(rate: DsdRate, tables: ByteTablesRef, phase: DecimPhase) -> Self {
        let mut hbs = Vec::new();
        let mut span = STAGE_A_TAPS / 8 + 1;
        // Linear-phase delay accumulated in byte-table output samples.
        let mut delay = (STAGE_A_TAPS - 1) as f64 / 2.0 / 8.0;
        let mut fs = (rate.bit_rate / 8) as f64;
        let mut step = 1usize; // input bytes per sample at this stage
        for _ in 0..rate.halfband_stages() {
            let taps = design_decim_halfband(fs, rate.base as f64);
            span += taps.len() * step;
            delay += (taps.len() - 1) as f64 / 2.0 * step as f64;
            hbs.push(Dec2::halfband(&taps));
            fs /= 2.0;
            step *= 2;
        }
        let c_taps = design_final(rate, phase);
        span += c_taps.len() * step;
        delay += (c_taps.len() - 1) as f64 / 2.0 * step as f64;
        let d = rate.bytes_per_output();
        Self {
            rate,
            a: ByteStage::new(tables),
            hbs,
            c: Dec2::fir(&c_taps),
            s0: Vec::with_capacity(1 << 16),
            s1: Vec::with_capacity(1 << 16),
            span,
            run_byte: 0x69,
            run_len: 0,
            pos: 0,
            snap: Vec::new(),
            delay_out: delay / d as f64,
        }
    }

    pub fn rate(&self) -> DsdRate {
        self.rate
    }

    /// Bytes of input that one output depends on.
    pub fn span_bytes(&self) -> usize {
        self.span
    }

    /// Group delay of the linear-phase cascade, in output samples.
    pub fn delay_out(&self) -> f64 {
        self.delay_out
    }

    /// Test/bench support: force the AVX-512 kernels on or off (the output
    /// is bit-identical either way).
    #[doc(hidden)]
    pub fn force_kernel(&mut self, simd: bool) {
        let s = simd && crate::simd::have_avx512();
        self.a.simd = s;
        for h in self.hbs.iter_mut() {
            h.simd = s;
        }
        self.c.simd = s;
    }

    /// Decode MSB- or LSB-first bytes (time order) of one channel, appending
    /// PCM at `rate().pcm_rate()`.
    pub fn process(&mut self, bytes: &[u8], out: &mut Vec<f64>) {
        self.mark_idle(bytes);
        let start = out.len();
        self.s0.clear();
        self.a.process(bytes, &mut self.s0);
        for h in self.hbs.iter_mut() {
            self.s1.clear();
            h.process(&self.s0, &mut self.s1);
            std::mem::swap(&mut self.s0, &mut self.s1);
        }
        self.c.process(&self.s0, out);
        debug_assert_eq!(out.len() - start, self.snap.len());
        for (y, &z) in out[start..].iter_mut().zip(self.snap.iter()) {
            if z {
                *y = 0.0;
            }
        }
    }

    /// For each output this block produces (one per input byte at a multiple
    /// of bytes_per_output), whether its whole span is one idle byte. Works a
    /// segment at a time (the bytes up to and including each output's
    /// newest byte): only the segment's trailing run matters, and on real
    /// DSD that run ends after a byte or two.
    fn mark_idle(&mut self, bytes: &[u8]) {
        let mask = self.rate.bytes_per_output() as u64 - 1; // power of two
        self.snap.clear();
        let mut i = 0usize;
        while i < bytes.len() {
            // Segment end: the next byte whose position is a multiple of d.
            let to_mark = ((mask + 1 - (self.pos & mask)) & mask) as usize;
            let end = i + to_mark + 1;
            let seg = &bytes[i..end.min(bytes.len())];
            let last = seg[seg.len() - 1];
            let trail = seg.iter().rev().take_while(|&&b| b == last).count();
            if trail == seg.len() && last == self.run_byte {
                self.run_len += trail;
            } else {
                self.run_byte = last;
                self.run_len = trail;
            }
            self.pos += seg.len() as u64;
            if end <= bytes.len() {
                self.snap
                    .push(self.run_len >= self.span && self.run_byte.count_ones() == 4);
            }
            i += seg.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter_design::{freqz, magnitude_db};

    fn rates() -> Vec<DsdRate> {
        [2_822_400u32, 5_644_800, 11_289_600, 22_579_200, 3_072_000, 24_576_000]
            .iter()
            .map(|&r| DsdRate::from_bit_rate(r).unwrap())
            .collect()
    }

    #[test]
    fn rate_parsing_and_labels() {
        assert_eq!(DsdRate::from_bit_rate(2_822_400).unwrap().label(), "DSD64");
        assert_eq!(DsdRate::from_bit_rate(22_579_200).unwrap().label(), "DSD512");
        assert_eq!(DsdRate::from_bit_rate(6_144_000).unwrap().label(), "DSD128x48");
        assert_eq!(DsdRate::from_bit_rate(44_100), None);
        let r = DsdRate::from_bit_rate(11_289_600).unwrap();
        assert_eq!(r.pcm_rate(), 88_200);
        assert_eq!(r.bytes_per_output(), 16);
        assert_eq!(r.halfband_stages(), 3);
    }

    /// (min, max) response in dB re `gain` over [f0, f1] at fs, fine steps.
    fn range_db(taps: &[f64], fs: f64, f0: f64, f1: f64, gain: f64) -> (f64, f64) {
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let steps = 400;
        for i in 0..=steps {
            let f = f0 + (f1 - f0) * i as f64 / steps as f64;
            let db = magnitude_db(taps, f / fs) - 20.0 * gain.log10();
            lo = lo.min(db);
            hi = hi.max(db);
        }
        (lo, hi)
    }

    /// Worst (highest) response in dB over [f0, f1].
    fn worst_db(taps: &[f64], fs: f64, f0: f64, f1: f64, gain: f64) -> f64 {
        range_db(taps, fs, f0, f1, gain).1
    }

    #[test]
    fn stage_a_rejects_every_alias_band() {
        for r in rates() {
            let h = design_stage_a(r);
            let fs = r.bit_rate as f64;
            let r1 = (r.bit_rate / 8) as f64;
            let b = r.base as f64;
            for m in 1..=4 {
                let c = m as f64 * r1;
                let lo = c - b;
                let hi = (c + b).min(fs / 2.0);
                let w = worst_db(&h, fs, lo, hi, 1.0);
                assert!(w < -160.0, "{}: alias band {m}: {w:.1} dB", r.label());
            }
            let p = worst_db(&h, fs, 0.0, 40_000.0, 1.0);
            assert!(p.abs() < 1e-4, "{} passband {p}", r.label());
        }
    }

    #[test]
    fn halfbands_reject_alias_bands() {
        for r in rates() {
            let mut fs = (r.bit_rate / 8) as f64;
            for _ in 0..r.halfband_stages() {
                let h = design_decim_halfband(fs, r.base as f64);
                let fo = fs / 2.0;
                let w = worst_db(&h, fs, fo - r.base as f64, fo, 1.0);
                assert!(w < -160.0, "{} hb at {fs}: {w:.1} dB", r.label());
                let p = worst_db(&h, fs, 0.0, 40_000.0, 1.0);
                assert!(p.abs() < 1e-4, "{} hb pass {p}", r.label());
                fs = fo;
            }
        }
    }

    #[test]
    fn final_stage_shape() {
        for r in rates() {
            for phase in [DecimPhase::Linear, DecimPhase::Minimum] {
                let h = design_final(r, phase);
                let fs = (4 * r.base) as f64;
                let (_, stop) = final_band(r);
                let (lo, hi) = range_db(&h, fs, 0.0, 20_000.0, 2.0);
                assert!(lo > -0.001 && hi < 0.001, "{} {phase:?} passband {lo}..{hi}", r.label());
                let alias = worst_db(&h, fs, stop, fs / 2.0, 2.0);
                assert!(alias < -160.0, "{} {phase:?} stopband {alias:.1}", r.label());
                let (re, im) = freqz(&h, 0.0);
                assert!(((re * re + im * im).sqrt() - 2.0).abs() < 1e-9, "gain");
            }
        }
        // -6 dB points: 30 kHz for DSD64, 40 kHz above.
        let at = |r: u32, f: f64| {
            let r = DsdRate::from_bit_rate(r).unwrap();
            let h = design_final(r, DecimPhase::Linear);
            magnitude_db(&h, f / (4 * r.base) as f64) - 20.0 * 2.0f64.log10()
        };
        assert!((at(2_822_400, 30_000.0) + 6.02).abs() < 0.1);
        assert!((at(5_644_800, 40_050.0) + 6.02).abs() < 0.1);
    }

    #[test]
    fn tables_match_direct_convolution() {
        let r = DsdRate::from_bit_rate(2_822_400).unwrap();
        let h = design_stage_a(r);
        let mut seed = 12345u64;
        let bytes: Vec<u8> = (0..64)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 56) as u8
            })
            .collect();
        for bits in [BitOrder::MsbFirst, BitOrder::LsbFirst] {
            let t = byte_tables(&h, bits);
            // Expand to +-1 samples in time order.
            let mut s = Vec::new();
            for &b in &bytes {
                for p in 0..8 {
                    let bit = match bits {
                        BitOrder::MsbFirst => (b >> (7 - p)) & 1,
                        BitOrder::LsbFirst => (b >> p) & 1,
                    };
                    s.push(if bit == 1 { 1.0 } else { -1.0 });
                }
            }
            for n in GROUPS..bytes.len() {
                let newest = 8 * n + 7;
                let direct: f64 = (0..STAGE_A_TAPS).map(|i| h[i] * s[newest - i]).sum();
                let lut = byte_stage_one(&t, &bytes[n + 1 - GROUPS..=n]);
                assert!((direct - lut).abs() < 1e-14, "{bits:?} n={n}: {direct} vs {lut}");
            }
        }
    }

    #[test]
    fn padded_rows_layout() {
        let t: Vec<i64> = (0..(GROUPS * 256) as i64).collect();
        let rows = padded_rows(&t);
        let flat: Vec<i64> = rows.iter().flat_map(|r| r.0).collect();
        for b in 0..256 {
            for lane in 0..ROW {
                let v = flat[b * ROW + lane];
                if (8..8 + GROUPS).contains(&lane) {
                    assert_eq!(v, t[(lane - 8) * 256 + b]);
                } else {
                    assert_eq!(v, 0);
                }
            }
        }
        assert_eq!(rows.as_ptr() as usize % 64, 0);
    }

    #[test]
    fn output_count_matches_bytes() {
        for r in rates() {
            let mut d = DsdDecimator::new(r, BitOrder::MsbFirst, DecimPhase::Linear);
            let mut out = Vec::new();
            let mut total = 0usize;
            for chunk in [1usize, 3, 64, 1000, 4097, 77, 8192] {
                d.process(&vec![0x69u8; chunk], &mut out);
                total += chunk;
            }
            let per = r.bytes_per_output();
            assert_eq!(out.len(), total.div_ceil(per), "{}", r.label());
        }
    }

    #[test]
    fn idle_pattern_snaps_to_exact_zero() {
        let r = DsdRate::from_bit_rate(5_644_800).unwrap();
        let mut d = DsdDecimator::new(r, BitOrder::MsbFirst, DecimPhase::Linear);
        let mut out = Vec::new();
        d.process(&vec![0x69u8; 40_000], &mut out);
        let span_out = d.span_bytes() / r.bytes_per_output() + 1;
        assert!(out[span_out..].iter().all(|&y| y == 0.0));
        // Before snapping the idle pattern decodes to a tiny constant.
        assert!(out.iter().all(|y| y.abs() < 1e-6));
        // A run of a byte with DC is not silence and is never snapped.
        let mut d = DsdDecimator::new(r, BitOrder::MsbFirst, DecimPhase::Linear);
        let mut out = Vec::new();
        d.process(&vec![0x6Bu8; 40_000], &mut out);
        assert!(out[span_out..].iter().all(|&y| (y - 0.5).abs() < 1e-6), "{}", out[span_out]);
    }
}
