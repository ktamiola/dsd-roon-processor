//! Capture-side DSD: unpack ALSA's native DSD formats and DoP into
//! per-channel byte streams, guard against DC runs, decode to PCM with
//! `DsdDecimator`, and confirm the stream's packing before any of it plays.
//!
//! ALSA's DSD_U16/U32 formats hold the oldest 8 samples in the word's most
//! significant byte, most significant bit first; the _LE/_BE suffix only
//! says how the word is stored (MPD's Dsd32 converter, the reference
//! implementation, builds words that way). A source that packed the other
//! way round would decode to loud noise, so the decoder runs every
//! plausible packing side by side until the first non-silent block and
//! keeps the one whose 20.5-24 kHz guard band is quiet: correctly packed DSD
//! leaves it nearly empty (-121 dBFS from DSD128 up, -56 dBFS for the
//! engine's own aggressive DSD64 modulator), while any misreading folds the
//! modulator noise into it (-31 to -51 dBFS). Until then it outputs silence.

use crate::dsd2pcm::{BitOrder, ByteTablesRef, DecimPhase, DsdDecimator, DsdRate};

/// ALSA's native DSD formats (snd_pcm_format_t 48..52).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFormat {
    U8,
    U16Le,
    U32Le,
    U16Be,
    U32Be,
}

impl NativeFormat {
    pub fn from_alsa(raw: i32) -> Option<Self> {
        match raw {
            48 => Some(Self::U8),
            49 => Some(Self::U16Le),
            50 => Some(Self::U32Le),
            51 => Some(Self::U16Be),
            52 => Some(Self::U32Be),
            _ => None,
        }
    }

    pub fn alsa_raw(&self) -> i32 {
        match self {
            Self::U8 => 48,
            Self::U16Le => 49,
            Self::U32Le => 50,
            Self::U16Be => 51,
            Self::U32Be => 52,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::U8 => "DSD_U8",
            Self::U16Le => "DSD_U16_LE",
            Self::U32Le => "DSD_U32_LE",
            Self::U16Be => "DSD_U16_BE",
            Self::U32Be => "DSD_U32_BE",
        }
    }

    /// Bytes per channel per frame.
    pub fn word_bytes(&self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16Le | Self::U16Be => 2,
            Self::U32Le | Self::U32Be => 4,
        }
    }

    pub fn frame_bytes(&self) -> usize {
        2 * self.word_bytes()
    }

    /// DSD bit rate for a frame rate.
    pub fn bit_rate(&self, frame_rate: u32) -> u32 {
        frame_rate * 8 * self.word_bytes() as u32
    }

    /// Memory offsets of a word's bytes, oldest first (ALSA convention).
    fn time_order(&self) -> &'static [usize] {
        match self {
            Self::U8 => &[0],
            Self::U16Le => &[1, 0],
            Self::U16Be => &[0, 1],
            Self::U32Le => &[3, 2, 1, 0],
            Self::U32Be => &[0, 1, 2, 3],
        }
    }
}

/// How the decoder reads the stream: byte order inside a word and bit order
/// inside a byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packing {
    pub reversed_words: bool,
    pub bits: BitOrder,
}

impl Packing {
    /// ALSA's convention.
    pub const ALSA: Packing = Packing {
        reversed_words: false,
        bits: BitOrder::MsbFirst,
    };

    pub fn label(&self) -> &'static str {
        match (self.reversed_words, self.bits) {
            (false, BitOrder::MsbFirst) => "ALSA order (oldest byte most significant, MSB first)",
            (true, BitOrder::MsbFirst) => "reversed byte order, MSB first",
            (false, BitOrder::LsbFirst) => "ALSA byte order, LSB first",
            (true, BitOrder::LsbFirst) => "reversed byte order, LSB first",
        }
    }

    /// Packings worth trying for a format (ALSA's first).
    pub fn candidates(fmt: NativeFormat) -> Vec<Packing> {
        let mut v = vec![Packing::ALSA];
        if fmt.word_bytes() > 1 {
            v.push(Packing {
                reversed_words: true,
                bits: BitOrder::MsbFirst,
            });
        }
        v.push(Packing {
            reversed_words: false,
            bits: BitOrder::LsbFirst,
        });
        if fmt.word_bytes() > 1 {
            v.push(Packing {
                reversed_words: true,
                bits: BitOrder::LsbFirst,
            });
        }
        v
    }
}

/// 64-entry byte permutation turning 64 interleaved bytes into 32 left
/// bytes then 32 right bytes, each in time order.
fn unpack_perm(fmt: NativeFormat, reversed: bool) -> [u8; 64] {
    let wb = fmt.word_bytes();
    let order = fmt.time_order();
    let mut perm = [0u8; 64];
    for (p, slot) in perm.iter_mut().enumerate() {
        let ch = p / 32;
        let q = p % 32;
        let word = q / wb;
        let t = q % wb;
        let off = if reversed { order[wb - 1 - t] } else { order[t] };
        *slot = (word * 2 * wb + ch * wb + off) as u8;
    }
    perm
}

/// Unpack interleaved stereo frames into time-ordered per-channel bytes.
pub struct NativeUnpacker {
    fmt: NativeFormat,
    perm: [u8; 64],
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    vbmi: bool,
}

impl NativeUnpacker {
    pub fn new(fmt: NativeFormat, reversed: bool) -> Self {
        Self {
            fmt,
            perm: unpack_perm(fmt, reversed),
            vbmi: crate::simd::simd_enabled() && crate::simd::have_avx512_vbmi(),
        }
    }

    #[doc(hidden)]
    pub fn force_kernel(&mut self, simd: bool) {
        self.vbmi = simd && crate::simd::have_avx512_vbmi();
    }

    pub fn unpack(&self, raw: &[u8], l: &mut Vec<u8>, r: &mut Vec<u8>) {
        let fb = self.fmt.frame_bytes();
        debug_assert_eq!(raw.len() % fb, 0);
        let n = raw.len() / 2;
        l.reserve(n);
        r.reserve(n);
        #[allow(unused_mut)]
        let mut done = 0usize;
        #[cfg(target_arch = "x86_64")]
        if self.vbmi && raw.len() >= 64 {
            let blocks = raw.len() / 64;
            unsafe {
                let lp = l.as_mut_ptr().add(l.len());
                let rp = r.as_mut_ptr().add(r.len());
                crate::simd::dsd512::unpack_vbmi(&self.perm, raw.as_ptr(), blocks, lp, rp);
                l.set_len(l.len() + 32 * blocks);
                r.set_len(r.len() + 32 * blocks);
            }
            done = 64 * blocks;
        }
        // 64-byte blocks always hold whole frames (frame sizes 2, 4, 8), and
        // a block's first frame uses the first word of each half of `perm`.
        let wb = fb / 2;
        for frame in raw[done..].chunks_exact(fb) {
            for p in 0..wb {
                l.push(frame[self.perm[p] as usize]);
            }
            for p in 0..wb {
                r.push(frame[self.perm[32 + p] as usize]);
            }
        }
    }
}

/// DoP container formats the capture side may see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DopContainer {
    /// 24-bit DoP left-justified in 32 bits: marker in bits 31..24.
    S32Le,
    /// 24-bit DoP right-justified in 32 bits (ALSA S24_LE): bits 23..16.
    S24Le,
    /// Packed 3-byte samples (ALSA S24_3LE).
    S24_3Le,
}

impl DopContainer {
    pub fn from_alsa(raw: i32) -> Option<Self> {
        match raw {
            10 => Some(Self::S32Le),
            6 => Some(Self::S24Le),
            32 => Some(Self::S24_3Le),
            _ => None,
        }
    }

    pub fn sample_bytes(&self) -> usize {
        match self {
            Self::S32Le | Self::S24Le => 4,
            Self::S24_3Le => 3,
        }
    }

    pub fn frame_bytes(&self) -> usize {
        2 * self.sample_bytes()
    }

    /// Byte offsets of the marker, the older data byte and the newer one.
    fn layout(&self) -> (usize, usize, usize) {
        match self {
            Self::S32Le => (3, 2, 1),
            Self::S24Le | Self::S24_3Le => (2, 1, 0),
        }
    }

    /// DSD bit rate for a frame rate (16 DSD bits per channel per frame).
    pub fn bit_rate(&self, frame_rate: u32) -> u32 {
        frame_rate * 16
    }
}

pub const DOP_MARKER_A: u8 = 0x05;
pub const DOP_MARKER_B: u8 = 0xFA;
/// Frames of alternating markers that identify DoP (the DoP spec's count).
pub const DOP_DETECT_FRAMES: usize = 32;

/// Longest run of frames carrying valid, alternating DoP markers (equal on
/// both channels) in a block of PCM frames.
pub fn dop_marker_run(c: DopContainer, raw: &[u8]) -> usize {
    let (mk, _, _) = c.layout();
    let sb = c.sample_bytes();
    let mut best = 0usize;
    let mut run = 0usize;
    let mut prev = 0u8;
    for f in raw.chunks_exact(2 * sb) {
        let ml = f[mk];
        let ok = (ml == DOP_MARKER_A || ml == DOP_MARKER_B) && f[sb + mk] == ml && (run == 0 || ml != prev);
        if ok {
            run += 1;
        } else if ml == DOP_MARKER_A || ml == DOP_MARKER_B {
            run = usize::from(f[sb + mk] == ml);
        } else {
            run = 0;
        }
        prev = ml;
        best = best.max(run);
    }
    best
}

/// Frames of alternating markers that already mark a frame as DoP rather
/// than PCM (a PCM stream matches by chance with probability ~1e-17).
pub const DOP_MUTE_FRAMES: usize = 4;

/// Watches a PCM stream for DoP. Frames in runs of DOP_MUTE_FRAMES or more
/// valid, alternating markers are silenced in place, so the first DoP frames
/// never play as PCM (an ultrasonic burst at about -28 dBFS) before
/// DOP_DETECT_FRAMES confirm the switch. Runs continue across blocks.
pub struct DopWatch {
    c: DopContainer,
    run: usize,
    prev: u8,
}

impl DopWatch {
    pub fn new(c: DopContainer) -> Self {
        Self { c, run: 0, prev: 0 }
    }

    /// Scan (and patch) one block of frames; true once a run reaches
    /// DOP_DETECT_FRAMES.
    pub fn scan(&mut self, raw: &mut [u8]) -> bool {
        let (mk, _, _) = self.c.layout();
        let sb = self.c.sample_bytes();
        let fb = 2 * sb;
        let mut detected = false;
        let frames = raw.len() / fb;
        for f in 0..frames {
            let ml = raw[f * fb + mk];
            let marker = (ml == DOP_MARKER_A || ml == DOP_MARKER_B) && raw[f * fb + sb + mk] == ml;
            self.run = match (marker, self.run > 0 && ml != self.prev) {
                (true, true) => self.run + 1,
                (true, false) => 1,
                (false, _) => 0,
            };
            self.prev = ml;
            if self.run == DOP_MUTE_FRAMES {
                // The run's earlier frames in this block too.
                let first = (f + 1).saturating_sub(DOP_MUTE_FRAMES);
                raw[first * fb..(f + 1) * fb].fill(0);
            } else if self.run > DOP_MUTE_FRAMES {
                raw[f * fb..(f + 1) * fb].fill(0);
            }
            detected |= self.run >= DOP_DETECT_FRAMES;
        }
        detected
    }
}

/// DoP frames to per-channel DSD bytes. Frames without valid markers become
/// DSD silence; non-zero ones are counted (all-zero frames are a player's or
/// the loopback's digital silence, not evidence that DoP ended).
pub struct DopUnpacker {
    c: DopContainer,
    prev: Option<u8>,
    /// Consecutive non-zero frames without valid markers (at block end).
    pub bad_run: usize,
    pub bad_total: u64,
}

impl DopUnpacker {
    pub fn new(c: DopContainer) -> Self {
        Self {
            c,
            prev: None,
            bad_run: 0,
            bad_total: 0,
        }
    }

    pub fn unpack(&mut self, raw: &[u8], l: &mut Vec<u8>, r: &mut Vec<u8>) {
        let (mk, older, newer) = self.c.layout();
        let sb = self.c.sample_bytes();
        for f in raw.chunks_exact(2 * sb) {
            let ml = f[mk];
            let ok = (ml == DOP_MARKER_A || ml == DOP_MARKER_B)
                && f[sb + mk] == ml
                && self.prev != Some(ml);
            if ok {
                l.push(f[older]);
                l.push(f[newer]);
                r.push(f[sb + older]);
                r.push(f[sb + newer]);
                self.bad_run = 0;
                self.prev = Some(ml);
            } else {
                l.extend_from_slice(&[0x69, 0x69]);
                r.extend_from_slice(&[0x69, 0x69]);
                if f.iter().any(|&b| b != 0) {
                    self.bad_run += 1;
                    self.bad_total += 1;
                }
                self.prev = None;
            }
        }
    }
}

/// Replaces runs of all-zero or all-one bytes (a DC level, not DSD) with DSD
/// silence. A run qualifies at 64 x mult bits (22.7 us at any DSD rate),
/// far longer than any SACD-legal modulator output; the line delays the
/// stream by one run so the whole run, its start included, is replaced.
pub struct DcRunGuard {
    /// The last min_run-1 bytes (not yet output), then the block being
    /// processed.
    buf: Vec<u8>,
    /// Byte and length of the trailing run of 0x00 or 0xFF (length 0: none).
    run_byte: u8,
    run_len: usize,
    min_run: usize,
    silence: u8,
    pub replaced: u64,
}

impl DcRunGuard {
    pub fn new(rate: DsdRate, bits: BitOrder) -> Self {
        let min_run = 8 * rate.mult as usize;
        let silence = bits.silence_byte();
        let mut buf = Vec::with_capacity(1 << 15);
        buf.resize(min_run - 1, silence);
        Self {
            buf,
            run_byte: 0,
            run_len: 0,
            min_run,
            silence,
            replaced: 0,
        }
    }

    pub fn process(&mut self, input: &[u8], out: &mut Vec<u8>) {
        let delay = self.min_run - 1;
        self.buf.extend_from_slice(input);
        let n = self.buf.len();
        let mut i = delay;
        while i < n {
            // Outside a run, skip eight bytes at a time while none of them is
            // 0x00 or 0xFF: real DSD rarely holds such bytes.
            if self.run_len == 0 && i + 8 <= n {
                let w = u64::from_le_bytes(self.buf[i..i + 8].try_into().unwrap());
                if !has_byte_00_or_ff(w) {
                    i += 8;
                    continue;
                }
            }
            let b = self.buf[i];
            if b == 0x00 || b == 0xFF {
                if self.run_len > 0 && b == self.run_byte {
                    self.run_len += 1;
                } else {
                    self.run_byte = b;
                    self.run_len = 1;
                }
                if self.run_len == self.min_run {
                    // The whole run is still in the buffer (delay = min_run-1).
                    self.buf[i + 1 - self.min_run..=i].fill(self.silence);
                    self.replaced += self.min_run as u64;
                } else if self.run_len > self.min_run {
                    self.buf[i] = self.silence;
                    self.replaced += 1;
                }
            } else {
                self.run_len = 0;
            }
            i += 1;
        }
        out.extend_from_slice(&self.buf[..n - delay]);
        self.buf.copy_within(n - delay.., 0);
        self.buf.truncate(delay);
    }
}

/// True if any byte of `w` is 0x00 or 0xFF (SWAR zero-byte test on w, !w).
#[inline]
fn has_byte_00_or_ff(w: u64) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let zero = |v: u64| v.wrapping_sub(LO) & !v & HI != 0;
    zero(w) || zero(!w)
}

/// Guard band 20.5..24 kHz: 4th-order Butterworth high-pass and low-pass
/// (RBJ sections, DF2T). Just above the audio band and below where DSD64's
/// own modulator noise rises, so correctly packed DSD leaves it nearly empty
/// while any misreading folds its modulator noise into it.
#[derive(Clone)]
struct GuardBand {
    c: [[f64; 5]; 4],
    s: [[f64; 2]; 4],
}

impl GuardBand {
    fn new(fs: f64) -> Self {
        const Q: [f64; 2] = [0.541_196_100_146_197, 1.306_562_964_876_376_5];
        let section = |fc: f64, q: f64, high: bool| {
            let w0 = 2.0 * std::f64::consts::PI * fc / fs;
            let (sn, cs) = w0.sin_cos();
            let alpha = sn / (2.0 * q);
            let a0 = 1.0 + alpha;
            let (b0, b1) = if high {
                ((1.0 + cs) / 2.0, -(1.0 + cs))
            } else {
                ((1.0 - cs) / 2.0, 1.0 - cs)
            };
            [b0 / a0, b1 / a0, b0 / a0, -2.0 * cs / a0, (1.0 - alpha) / a0]
        };
        Self {
            c: [
                section(20_500.0, Q[0], true),
                section(20_500.0, Q[1], true),
                section(24_000.0, Q[0], false),
                section(24_000.0, Q[1], false),
            ],
            s: [[0.0; 2]; 4],
        }
    }

    /// Mean square of the band-passed block.
    fn energy(&mut self, x: &[f64]) -> f64 {
        let mut e = 0.0;
        for &v in x {
            let mut y = v;
            for (c, s) in self.c.iter().zip(self.s.iter_mut()) {
                let out = c[0] * y + s[0];
                s[0] = c[1] * y - c[3] * out + s[1];
                s[1] = c[2] * y - c[4] * out;
                y = out;
            }
            e += y * y;
        }
        e / x.len().max(1) as f64
    }
}

enum Source {
    Native(Vec<NativeUnpacker>),
    Dop(DopUnpacker),
}

struct Candidate {
    packing: Packing,
    guard: [DcRunGuard; 2],
    dec: [DsdDecimator; 2],
    hp: [GuardBand; 2],
    bl: Vec<u8>,
    br: Vec<u8>,
    gl: Vec<u8>,
    gr: Vec<u8>,
    pl: Vec<f64>,
    pr: Vec<f64>,
}

/// Result of the packing check.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Confirmation {
    pub packing: Packing,
    /// Guard-band energy of the next-best packing over the chosen one, dB
    /// (infinite when there was nothing to compare against).
    pub margin_db: f64,
    /// No packing stood out within the time limit; ALSA's was assumed.
    pub assumed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DecodeReport {
    /// Set on the block where the packing check concluded.
    pub confirmed: Option<Confirmation>,
    /// DoP: consecutive frames without markers at the end of the block.
    pub dop_bad_run: usize,
    /// The block was replaced by silence (packing check pending).
    pub muted: bool,
}

/// Blocks of loud but ambiguous audio before the ALSA packing is assumed.
const MAX_AMBIGUOUS_BLOCKS: usize = 50;
/// Below this peak level every packing decodes the block to silence.
const SILENT_PEAK: f64 = 1e-5;
/// The chosen packing must leave 12 dB less guard-band energy than any other.
/// Misreadings measure -31 to -51 dBFS there; correct packing -121 dBFS from
/// DSD128 up and -56 dBFS for the engine's own (aggressive) DSD64 modulator,
/// the tightest case at 21 dB. Garbage input keeps every packing within a
/// couple of dB of the others and never confirms.
const CONFIRM_RATIO: f64 = 0.063;

/// Stereo DSD decoder for the capture thread: raw ALSA frames in, PCM at
/// `pcm_rate()` out.
pub struct DsdStereoDecoder {
    rate: DsdRate,
    frame_bytes: usize,
    source: Source,
    cands: Vec<Candidate>,
    confirmed: Option<Confirmation>,
    ambiguous: usize,
    /// Guard-band energy (dBFS) of every packing in the last checked block.
    energies: Vec<(Packing, f64)>,
}

impl DsdStereoDecoder {
    /// Native DSD frames at `frame_rate`.
    pub fn native(fmt: NativeFormat, frame_rate: u32, phase: DecimPhase) -> Option<Self> {
        let rate = DsdRate::from_bit_rate(fmt.bit_rate(frame_rate))?;
        let packings = Packing::candidates(fmt);
        let unpackers = packings
            .iter()
            .map(|p| NativeUnpacker::new(fmt, p.reversed_words))
            .collect();
        Some(Self::build(rate, fmt.frame_bytes(), Source::Native(unpackers), &packings, phase))
    }

    /// DoP frames at `frame_rate` (the PCM carrier rate).
    pub fn dop(c: DopContainer, frame_rate: u32, phase: DecimPhase) -> Option<Self> {
        let rate = DsdRate::from_bit_rate(c.bit_rate(frame_rate))?;
        let mut d = Self::build(rate, c.frame_bytes(), Source::Dop(DopUnpacker::new(c)), &[Packing::ALSA], phase);
        // DoP fixes the packing; there is nothing to check.
        d.confirmed = Some(Confirmation {
            packing: Packing::ALSA,
            margin_db: f64::INFINITY,
            assumed: false,
        });
        Some(d)
    }

    fn build(rate: DsdRate, frame_bytes: usize, source: Source, packings: &[Packing], phase: DecimPhase) -> Self {
        let msb = ByteTablesRef::new(rate, BitOrder::MsbFirst);
        let lsb = packings
            .iter()
            .any(|p| p.bits == BitOrder::LsbFirst)
            .then(|| ByteTablesRef::new(rate, BitOrder::LsbFirst));
        let fs = rate.pcm_rate() as f64;
        let cands = packings
            .iter()
            .map(|&packing| {
                let tables = match packing.bits {
                    BitOrder::MsbFirst => msb.clone(),
                    BitOrder::LsbFirst => lsb.clone().unwrap(),
                };
                Candidate {
                    packing,
                    guard: [DcRunGuard::new(rate, packing.bits), DcRunGuard::new(rate, packing.bits)],
                    dec: [
                        DsdDecimator::with_tables(rate, tables.clone(), phase),
                        DsdDecimator::with_tables(rate, tables, phase),
                    ],
                    hp: [GuardBand::new(fs), GuardBand::new(fs)],
                    bl: Vec::with_capacity(1 << 15),
                    br: Vec::with_capacity(1 << 15),
                    gl: Vec::with_capacity(1 << 15),
                    gr: Vec::with_capacity(1 << 15),
                    pl: Vec::with_capacity(1 << 13),
                    pr: Vec::with_capacity(1 << 13),
                }
            })
            .collect();
        Self {
            rate,
            frame_bytes,
            source,
            cands,
            confirmed: None,
            ambiguous: 0,
            energies: Vec::new(),
        }
    }

    /// Guard-band energy of every packing in the last block the check
    /// looked at, dB re full scale.
    pub fn check_energies(&self) -> &[(Packing, f64)] {
        &self.energies
    }

    pub fn rate(&self) -> DsdRate {
        self.rate
    }

    pub fn pcm_rate(&self) -> u32 {
        self.rate.pcm_rate()
    }

    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// The packing in use once confirmed.
    pub fn confirmation(&self) -> Option<Confirmation> {
        self.confirmed
    }

    /// Bytes replaced by the DC-run guard so far (chosen packing).
    pub fn dc_bytes_replaced(&self) -> u64 {
        self.cands.first().map_or(0, |c| c.guard[0].replaced + c.guard[1].replaced)
    }

    /// Test/bench support: force the SIMD kernels on or off.
    #[doc(hidden)]
    pub fn force_kernel(&mut self, simd: bool) {
        if let Source::Native(us) = &mut self.source {
            for u in us.iter_mut() {
                u.force_kernel(simd);
            }
        }
        for c in self.cands.iter_mut() {
            for d in c.dec.iter_mut() {
                d.force_kernel(simd);
            }
        }
    }

    /// Decode whole frames; appends the same number of samples to `l` and
    /// `r`.
    pub fn decode(&mut self, raw: &[u8], l: &mut Vec<f64>, r: &mut Vec<f64>) -> DecodeReport {
        debug_assert_eq!(raw.len() % self.frame_bytes, 0);
        let mut report = DecodeReport::default();
        // Unpack per candidate (native) or once (DoP).
        match &mut self.source {
            Source::Native(us) => {
                for (c, u) in self.cands.iter_mut().zip(us.iter()) {
                    c.bl.clear();
                    c.br.clear();
                    u.unpack(raw, &mut c.bl, &mut c.br);
                }
            }
            Source::Dop(u) => {
                let c = &mut self.cands[0];
                c.bl.clear();
                c.br.clear();
                u.unpack(raw, &mut c.bl, &mut c.br);
                report.dop_bad_run = u.bad_run;
            }
        }
        for c in self.cands.iter_mut() {
            c.gl.clear();
            c.gr.clear();
            c.guard[0].process(&c.bl, &mut c.gl);
            c.guard[1].process(&c.br, &mut c.gr);
            c.pl.clear();
            c.pr.clear();
            c.dec[0].process(&c.gl, &mut c.pl);
            c.dec[1].process(&c.gr, &mut c.pr);
        }
        if self.confirmed.is_some() {
            let c = &self.cands[0];
            l.extend_from_slice(&c.pl);
            r.extend_from_slice(&c.pr);
            return report;
        }
        // Packing check.
        let n = self.cands[0].pl.len();
        let peak = self
            .cands
            .iter()
            .flat_map(|c| c.pl.iter().chain(c.pr.iter()))
            .fold(0.0f64, |m, &x| m.max(x.abs()));
        let mut chosen: Option<(usize, f64, bool)> = None;
        if peak >= SILENT_PEAK {
            let energies: Vec<f64> = self
                .cands
                .iter_mut()
                .map(|c| {
                    let el = c.hp[0].energy(&c.pl);
                    let er = c.hp[1].energy(&c.pr);
                    0.5 * (el + er)
                })
                .collect();
            self.energies = self
                .cands
                .iter()
                .zip(energies.iter())
                .map(|(c, &e)| (c.packing, 10.0 * e.max(1e-300).log10()))
                .collect();
            let best = (0..energies.len())
                .min_by(|&a, &b| energies[a].partial_cmp(&energies[b]).unwrap())
                .unwrap();
            let second = energies
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != best)
                .map(|(_, &e)| e)
                .fold(f64::INFINITY, f64::min);
            if energies.len() == 1 || energies[best] <= second * CONFIRM_RATIO {
                let margin = 10.0 * (second / energies[best].max(1e-300)).log10();
                chosen = Some((best, margin, false));
            } else {
                self.ambiguous += 1;
                if self.ambiguous >= MAX_AMBIGUOUS_BLOCKS {
                    let margin = 10.0 * (second / energies[0].max(1e-300)).log10();
                    chosen = Some((0, margin, true));
                }
            }
        } else {
            // Keep the guard filters primed on silence too.
            for c in self.cands.iter_mut() {
                c.hp[0].energy(&c.pl);
                c.hp[1].energy(&c.pr);
            }
        }
        match chosen {
            Some((i, margin_db, assumed)) => {
                let keep = self.cands.swap_remove(i);
                self.cands.clear();
                self.cands.push(keep);
                if let Source::Native(us) = &mut self.source {
                    let u = us.swap_remove(i);
                    us.clear();
                    us.push(u);
                }
                let c = &self.cands[0];
                l.extend_from_slice(&c.pl);
                r.extend_from_slice(&c.pr);
                let conf = Confirmation {
                    packing: c.packing,
                    margin_db,
                    assumed,
                };
                self.confirmed = Some(conf);
                report.confirmed = Some(conf);
            }
            None => {
                l.resize(l.len() + n, 0.0);
                r.resize(r.len() + n, 0.0);
                report.muted = true;
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Interleave per-channel time-ordered bytes into native frames using a
    /// given packing (what a source would write into the loopback).
    pub fn pack_native(fmt: NativeFormat, p: Packing, l: &[u8], r: &[u8]) -> Vec<u8> {
        let wb = fmt.word_bytes();
        let order = fmt.time_order();
        let flip = |b: u8| match p.bits {
            BitOrder::MsbFirst => b,
            BitOrder::LsbFirst => b.reverse_bits(),
        };
        let mut out = vec![0u8; l.len() * 2];
        for (w, (lw, rw)) in l.chunks(wb).zip(r.chunks(wb)).enumerate() {
            for t in 0..wb {
                let off = if p.reversed_words { order[wb - 1 - t] } else { order[t] };
                out[w * 2 * wb + off] = flip(lw[t]);
                out[w * 2 * wb + wb + off] = flip(rw[t]);
            }
        }
        out
    }

    fn pseudo(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (s >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn unpack_inverts_pack_for_every_format_and_packing() {
        for fmt in [NativeFormat::U8, NativeFormat::U16Le, NativeFormat::U16Be, NativeFormat::U32Le, NativeFormat::U32Be] {
            for p in Packing::candidates(fmt) {
                let l = pseudo(4096, 1);
                let r = pseudo(4096, 2);
                let raw = pack_native(fmt, p, &l, &r);
                for simd in [false, true] {
                    let mut u = NativeUnpacker::new(fmt, p.reversed_words);
                    u.force_kernel(simd);
                    let (mut ul, mut ur) = (Vec::new(), Vec::new());
                    // Odd chunking exercises the scalar tail.
                    for chunk in raw.chunks(fmt.frame_bytes() * 37) {
                        u.unpack(chunk, &mut ul, &mut ur);
                    }
                    let fix = |v: Vec<u8>| -> Vec<u8> {
                        match p.bits {
                            BitOrder::MsbFirst => v,
                            BitOrder::LsbFirst => v.into_iter().map(|b| b.reverse_bits()).collect(),
                        }
                    };
                    assert_eq!(fix(ul), l, "{fmt:?} {p:?} simd={simd}");
                    assert_eq!(fix(ur), r, "{fmt:?} {p:?} simd={simd}");
                }
            }
        }
    }

    #[test]
    fn alsa_u32_le_layout() {
        // Oldest byte in the word's most significant byte: memory [d c b a].
        let raw = [0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55];
        let u = NativeUnpacker::new(NativeFormat::U32Le, false);
        let (mut l, mut r) = (Vec::new(), Vec::new());
        u.unpack(&raw, &mut l, &mut r);
        assert_eq!(l, [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(r, [0x55, 0x66, 0x77, 0x88]);
    }

    #[test]
    fn dop_markers_detected_and_unpacked() {
        for c in [DopContainer::S32Le, DopContainer::S24Le, DopContainer::S24_3Le] {
            let (mk, older, newer) = c.layout();
            let sb = c.sample_bytes();
            let l = pseudo(200, 3);
            let r = pseudo(200, 4);
            let mut raw = Vec::new();
            for f in 0..100 {
                let m = if f % 2 == 0 { DOP_MARKER_A } else { DOP_MARKER_B };
                for (ch, src) in [&l, &r].iter().enumerate() {
                    let mut s = vec![0u8; sb];
                    s[mk] = m;
                    s[older] = src[2 * f];
                    s[newer] = src[2 * f + 1];
                    let _ = ch;
                    raw.extend_from_slice(&s);
                }
            }
            assert_eq!(dop_marker_run(c, &raw), 100, "{c:?}");
            let mut u = DopUnpacker::new(c);
            let (mut ul, mut ur) = (Vec::new(), Vec::new());
            u.unpack(&raw, &mut ul, &mut ur);
            assert_eq!(ul, l);
            assert_eq!(ur, r);
            assert_eq!(u.bad_total, 0);
            // A broken alternation is caught.
            let mut bad = raw.clone();
            bad[2 * sb * 10 + mk] = bad[2 * sb * 9 + mk];
            bad[2 * sb * 10 + sb + mk] = bad[2 * sb * 9 + sb + mk];
            assert!(dop_marker_run(c, &bad) < 100);
        }
        // Ordinary PCM never looks like DoP.
        let pcm = pseudo(8 * 4096, 9);
        assert!(dop_marker_run(DopContainer::S32Le, &pcm) < 4);
    }

    #[test]
    fn dop_watch_mutes_dop_frames_inside_pcm_and_detects_across_blocks() {
        let c = DopContainer::S32Le;
        // 100 frames of PCM, then DoP frames.
        let mut raw = pseudo(8 * 100, 11);
        for f in 0..60 {
            let m = if f % 2 == 0 { DOP_MARKER_A } else { DOP_MARKER_B };
            raw.extend_from_slice(&[0x00, 0x12, 0x34, m, 0x00, 0x56, 0x78, m]);
        }
        let pcm_part = raw[..800].to_vec();
        let mut w = DopWatch::new(c);
        // Split the DoP run across blocks: 20 DoP frames end the first.
        let (a, b) = raw.split_at_mut(8 * 120);
        assert!(!w.scan(a));
        assert_eq!(&a[..800], &pcm_part[..]);
        assert!(a[800..].iter().all(|&x| x == 0), "DoP frames muted");
        assert!(w.scan(b));
        assert!(b.iter().all(|&x| x == 0));
        // PCM alone is never touched.
        let mut pcm = pseudo(8 * 8192, 12);
        let orig = pcm.clone();
        let mut w = DopWatch::new(c);
        assert!(!w.scan(&mut pcm));
        assert_eq!(pcm, orig);
    }

    #[test]
    fn dc_runs_become_silence_without_touching_dsd() {
        let rate = DsdRate::from_bit_rate(2_822_400).unwrap();
        let mut g = DcRunGuard::new(rate, BitOrder::MsbFirst);
        let music = pseudo(1000, 5);
        let mut input = music.clone();
        input.extend(std::iter::repeat(0x00).take(100));
        input.extend_from_slice(&music);
        let mut out = Vec::new();
        for chunk in input.chunks(13) {
            g.process(chunk, &mut out);
        }
        let delay = 7;
        assert_eq!(out.len(), input.len());
        // Delayed copy everywhere except the zero run.
        assert!(out[..delay].iter().all(|&b| b == 0x69));
        assert_eq!(&out[delay..delay + 1000], &input[..1000]);
        assert!(out[delay + 1000..delay + 1100].iter().all(|&b| b == 0x69));
        assert_eq!(g.replaced, 100);
        // Short runs (< 8 bytes at DSD64) pass untouched.
        let mut g = DcRunGuard::new(rate, BitOrder::MsbFirst);
        let mut short = vec![0x12u8; 4];
        short.extend([0xFFu8; 7]);
        short.extend([0x34u8; 16]);
        let mut out = Vec::new();
        g.process(&short, &mut out);
        assert_eq!(&out[delay..], &short[..short.len() - delay]);
        assert_eq!(g.replaced, 0);
    }
}
