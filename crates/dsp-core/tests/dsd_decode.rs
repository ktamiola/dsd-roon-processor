//! DSD-to-PCM decode gate: DSD rendered by the engine's own chain (44.1 kHz
//! tone -> crfb7 modulator) must come back at the source level with the
//! modulator's in-band SNR, at every DSD rate, through every input format
//! and packing the capture side accepts. Run with --release.

use dsp_core::dsd2pcm::{BitOrder, DecimPhase, DsdDecimator, DsdRate};
use dsp_core::dsd_input::{DcRunGuard, DopContainer, DsdStereoDecoder, NativeFormat, Packing};
use dsp_core::filter_design::FilterStyle;
use dsp_core::pipeline::{ChainConfig, OfflineChannel, OutputMode};
use dsp_core::sdm::ModulatorDef;
use dsp_core::spectrum;
use std::path::PathBuf;

const TONE_HZ: f64 = 997.0;
const TONE_DBFS: f64 = -6.0;

fn modulators_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../modulators")
}

/// One channel of DSD (MSB-first bytes): a 997 Hz tone at -6 dBFS through
/// the 44.1 kHz chain at the engine's default -6 dB modulation level, so
/// 0 dBFS PCM = 50% modulation = 0 dB SACD.
fn render(mode: OutputMode, seconds: f64, phase: f64) -> Vec<u8> {
    let md = ModulatorDef::load_dir(&modulators_dir())
        .unwrap()
        .into_iter()
        .find(|d| d.name == "crfb7")
        .unwrap();
    let cfg = ChainConfig {
        fs_in: 44_100,
        mode,
        filter: FilterStyle::ApodizingMp,
        level_db: -6.0,
        pcm_headroom_db: -3.0,
        modulator: Some(md),
        room: None,
        dither_bits: 24,
        pcm_noise_shaping: true,
        pcm_mult: 8,
        conv_block: 1024,
    };
    let amp = 10f64.powf(TONE_DBFS / 20.0);
    let n = (seconds * 44_100.0) as usize;
    let tone: Vec<f64> = (0..n)
        .map(|i| amp * (2.0 * std::f64::consts::PI * TONE_HZ * i as f64 / 44_100.0 + phase).sin())
        .collect();
    let mut ch = OfflineChannel::new(&cfg, 0).unwrap();
    let mut bytes = Vec::new();
    ch.run_dsd(&tone, &mut bytes);
    bytes
}

/// Repeat every bit `k` times: the same signal at k times the DSD rate.
fn repeat_bits(bytes: &[u8], k: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * k);
    let mut acc = 0u8;
    let mut nbits = 0;
    for &b in bytes {
        for p in 0..8 {
            let bit = (b >> (7 - p)) & 1;
            for _ in 0..k {
                acc = (acc << 1) | bit;
                nbits += 1;
                if nbits == 8 {
                    out.push(acc);
                    acc = 0;
                    nbits = 0;
                }
            }
        }
    }
    out
}

fn decode(rate: u32, bits: BitOrder, phase: DecimPhase, bytes: &[u8]) -> Vec<f64> {
    let mut d = DsdDecimator::new(DsdRate::from_bit_rate(rate).unwrap(), bits, phase);
    let mut out = Vec::new();
    // Capture-sized blocks (10 ms) with an odd tail.
    let block = (rate / 8 / 100) as usize + 3;
    for chunk in bytes.chunks(block) {
        d.process(chunk, &mut out);
    }
    out
}

fn analyze(pcm: &[f64], fs: f64) -> spectrum::ToneAnalysis {
    let settle = (fs * 0.25) as usize;
    spectrum::analyze_tone(&pcm[settle..], fs, TONE_HZ, (20.0, 20_000.0), 1 << 13)
}

#[test]
fn decode_gate_every_rate_and_phase() {
    if cfg!(debug_assertions) {
        eprintln!("skipped in debug builds; run cargo test --release");
        return;
    }
    let d64 = render(OutputMode::Dsd64, 1.5, 0.3);
    let d128 = render(OutputMode::Dsd128, 1.5, 0.3);
    // (label, bit rate, stream, SNR floor)
    let cases: Vec<(&str, u32, Vec<u8>, f64)> = vec![
        ("DSD64", 2_822_400, d64.clone(), 130.0),
        ("DSD128", 5_644_800, d128.clone(), 150.0),
        ("DSD256 (DSD128 x2)", 11_289_600, repeat_bits(&d128, 2), 150.0),
        ("DSD512 (DSD128 x4)", 22_579_200, repeat_bits(&d128, 4), 150.0),
        ("DSD512 (DSD64 x8)", 22_579_200, repeat_bits(&d64, 8), 130.0),
    ];
    for (label, rate, bytes, floor) in &cases {
        for phase in [DecimPhase::Linear, DecimPhase::Minimum] {
            let pcm = decode(*rate, BitOrder::MsbFirst, phase, bytes);
            let a = analyze(&pcm, 88_200.0);
            eprintln!(
                "{label:20} {phase:?}: signal {:+.4} dBFS, in-band noise {:.1} dB, SNR {:.1} dB",
                a.signal_db, a.noise_db, a.snr_db
            );
            assert!((a.signal_db - TONE_DBFS).abs() < 0.05, "{label} {phase:?}: level {}", a.signal_db);
            assert!(a.snr_db >= *floor, "{label} {phase:?}: SNR {:.1} < {floor}", a.snr_db);
        }
    }
}

#[test]
fn lsb_first_streams_decode_identically() {
    if cfg!(debug_assertions) {
        return;
    }
    let d = render(OutputMode::Dsd64, 0.3, 1.1);
    let flipped: Vec<u8> = d.iter().map(|b| b.reverse_bits()).collect();
    let a = decode(2_822_400, BitOrder::MsbFirst, DecimPhase::Linear, &d);
    let b = decode(2_822_400, BitOrder::LsbFirst, DecimPhase::Linear, &flipped);
    assert_eq!(a, b);
}

/// Interleave two channels of time-ordered bytes into native frames with a
/// given packing (what a source would write into the loopback).
fn pack_native(fmt: NativeFormat, p: Packing, l: &[u8], r: &[u8]) -> Vec<u8> {
    let wb = fmt.word_bytes();
    let order: Vec<usize> = match fmt {
        NativeFormat::U8 => vec![0],
        NativeFormat::U16Le => vec![1, 0],
        NativeFormat::U16Be => vec![0, 1],
        NativeFormat::U32Le => vec![3, 2, 1, 0],
        NativeFormat::U32Be => vec![0, 1, 2, 3],
    };
    let flip = |b: u8| match p.bits {
        BitOrder::MsbFirst => b,
        BitOrder::LsbFirst => b.reverse_bits(),
    };
    let n = l.len() / wb * wb;
    let mut out = vec![0u8; n * 2];
    for w in 0..n / wb {
        for t in 0..wb {
            let off = if p.reversed_words { order[wb - 1 - t] } else { order[t] };
            out[w * 2 * wb + off] = flip(l[w * wb + t]);
            out[w * 2 * wb + wb + off] = flip(r[w * wb + t]);
        }
    }
    out
}

/// Reference for the stereo decoder: DC-run guard then the decimator.
fn reference(rate: DsdRate, bytes: &[u8]) -> Vec<f64> {
    let mut g = DcRunGuard::new(rate, BitOrder::MsbFirst);
    let mut guarded = Vec::new();
    g.process(bytes, &mut guarded);
    let mut d = DsdDecimator::new(rate, BitOrder::MsbFirst, DecimPhase::Minimum);
    let mut out = Vec::new();
    d.process(&guarded, &mut out);
    out
}

#[test]
fn stereo_decoder_finds_the_packing_for_every_format() {
    if cfg!(debug_assertions) {
        return;
    }
    let l = render(OutputMode::Dsd64, 0.4, 0.2);
    let r = render(OutputMode::Dsd64, 0.4, 1.7);
    let n = l.len().min(r.len()) / 4 * 4;
    let (l, r) = (&l[..n], &r[..n]);
    let rate = DsdRate::from_bit_rate(2_822_400).unwrap();
    let ref_l = reference(rate, l);
    let ref_r = reference(rate, r);
    for fmt in [NativeFormat::U8, NativeFormat::U16Le, NativeFormat::U16Be, NativeFormat::U32Le, NativeFormat::U32Be] {
        let frame_rate = 2_822_400 / (8 * fmt.word_bytes() as u32);
        for p in Packing::candidates(fmt) {
            let raw = pack_native(fmt, p, l, r);
            let mut dec = DsdStereoDecoder::native(fmt, frame_rate, DecimPhase::Minimum).unwrap();
            let (mut ol, mut or) = (Vec::new(), Vec::new());
            let period = (frame_rate / 100) as usize * fmt.frame_bytes();
            let mut confirmed = None;
            for chunk in raw.chunks(period) {
                let rep = dec.decode(chunk, &mut ol, &mut or);
                if let Some(c) = rep.confirmed {
                    confirmed = Some(c);
                }
            }
            let c = confirmed.unwrap_or_else(|| panic!("{fmt:?} {p:?}: never confirmed"));
            eprintln!("{} written as {:?}: confirmed {:?} by {:.1} dB", fmt.name(), p, c.packing, c.margin_db);
            assert_eq!(c.packing, p, "{fmt:?}: wrong packing chosen");
            assert!(!c.assumed);
            // The first block confirmed (music from the start): the output is
            // the reference decode, bit for bit.
            assert_eq!(ol, ref_l, "{fmt:?} {p:?} left");
            assert_eq!(or, ref_r, "{fmt:?} {p:?} right");
        }
    }
}

#[test]
fn stereo_decoder_mutes_until_music_and_keeps_silence_silent() {
    if cfg!(debug_assertions) {
        return;
    }
    let music = render(OutputMode::Dsd128, 0.6, 0.4);
    let n = music.len() / 4 * 4;
    // 200 ms of ALSA DSD silence, then music, on both channels.
    let mut ch = vec![0x69u8; 5_644_800 / 8 / 5];
    ch.extend_from_slice(&music[..n]);
    let fmt = NativeFormat::U32Le;
    let raw = pack_native(fmt, Packing::ALSA, &ch, &ch);
    let frame_rate = 5_644_800 / 32;
    let mut dec = DsdStereoDecoder::native(fmt, frame_rate, DecimPhase::Minimum).unwrap();
    let (mut ol, mut or) = (Vec::new(), Vec::new());
    let mut muted_blocks = 0;
    let mut confirmed_at = None;
    for (i, chunk) in raw.chunks((frame_rate / 100) as usize * 8).enumerate() {
        let rep = dec.decode(chunk, &mut ol, &mut or);
        if rep.muted {
            muted_blocks += 1;
        }
        if rep.confirmed.is_some() {
            confirmed_at = Some(i);
        }
    }
    // Silence never confirms; the first music block does.
    assert_eq!(confirmed_at, Some(20));
    assert_eq!(muted_blocks, 20);
    assert_eq!(ol.len(), or.len());
    assert!(ol[..20 * 882].iter().all(|&x| x == 0.0));
    // The music block and everything after it is decoded, at the source level.
    let a = analyze(&ol[20 * 882..], 88_200.0);
    assert!((a.signal_db - TONE_DBFS).abs() < 0.05, "level {}", a.signal_db);
}

/// Margins of the packing check on real modulator output at every rate, for
/// choosing the confirmation threshold.
#[test]
fn packing_margins_by_rate() {
    if cfg!(debug_assertions) {
        return;
    }
    for (mode, rate, k) in [
        (OutputMode::Dsd64, 2_822_400u32, 1usize),
        (OutputMode::Dsd128, 5_644_800, 1),
        (OutputMode::Dsd128, 11_289_600, 2),
        (OutputMode::Dsd128, 22_579_200, 4),
    ] {
        let l = repeat_bits(&render(mode, 0.2, 0.5), k);
        let r = repeat_bits(&render(mode, 0.2, 2.5), k);
        let n = l.len().min(r.len()) / 4 * 4;
        let fmt = NativeFormat::U32Le;
        let frame_rate = rate / 32;
        for p in Packing::candidates(fmt) {
            let raw = pack_native(fmt, p, &l[..n], &r[..n]);
            let mut dec = DsdStereoDecoder::native(fmt, frame_rate, DecimPhase::Minimum).unwrap();
            let (mut ol, mut or) = (Vec::new(), Vec::new());
            let c = raw
                .chunks((frame_rate / 100) as usize * 8)
                .find_map(|chunk| dec.decode(chunk, &mut ol, &mut or).confirmed)
                .unwrap();
            let e: Vec<String> = dec
                .check_energies()
                .iter()
                .map(|(q, db)| format!("{}{}:{db:.1}", if q.reversed_words { "rev" } else { "fwd" }, if q.bits == BitOrder::MsbFirst { "/msb" } else { "/lsb" }))
                .collect();
            eprintln!("{rate:>9} written {}{}: margin {:.1} dB [{}]", if p.reversed_words { "rev" } else { "fwd" }, if p.bits == BitOrder::MsbFirst { "/msb" } else { "/lsb" }, c.margin_db, e.join(" "));
            assert_eq!(c.packing, p);
        }
    }
}

#[test]
fn dop_decodes_like_native() {
    if cfg!(debug_assertions) {
        return;
    }
    let l = render(OutputMode::Dsd64, 0.3, 0.9);
    let r = render(OutputMode::Dsd64, 0.3, 2.9);
    let n = l.len().min(r.len()) / 2 * 2;
    let (l, r) = (&l[..n], &r[..n]);
    let rate = DsdRate::from_bit_rate(2_822_400).unwrap();
    for c in [DopContainer::S32Le, DopContainer::S24Le, DopContainer::S24_3Le] {
        // Pack DoP frames the way a player would.
        let sb = c.sample_bytes();
        let (mk, older, newer) = match c {
            DopContainer::S32Le => (3, 2, 1),
            _ => (2, 1, 0),
        };
        let mut raw = Vec::new();
        for f in 0..n / 2 {
            let m = if f % 2 == 0 { 0x05 } else { 0xFA };
            for src in [l, r] {
                let mut s = vec![0u8; sb];
                s[mk] = m;
                s[older] = src[2 * f];
                s[newer] = src[2 * f + 1];
                raw.extend_from_slice(&s);
            }
        }
        let mut dec = DsdStereoDecoder::dop(c, 176_400, DecimPhase::Minimum).unwrap();
        let (mut ol, mut or) = (Vec::new(), Vec::new());
        for chunk in raw.chunks(1764 * c.frame_bytes()) {
            let rep = dec.decode(chunk, &mut ol, &mut or);
            assert_eq!(rep.dop_bad_run, 0);
            assert!(!rep.muted);
        }
        assert_eq!(ol, reference(rate, l), "{c:?}");
        assert_eq!(or, reference(rate, r), "{c:?}");
    }
}
