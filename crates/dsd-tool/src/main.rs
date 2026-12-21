//! dsd-tool: offline runner for the DSD engine pipeline.
//!
//!   render   WAV -> DSF (or WAV for PCM mode) through the exact chain
//!   analyze  generate a tone, run the chain, report in-band SNR/spurs
//!   bench    real-time factor per stage on this machine
//!   filters  validate a REW room-correction profile

mod bench;
mod dsf;

use clap::{Parser, Subcommand};
use dsp_core::filter_design::FilterStyle;
use dsp_core::pipeline::{ChainConfig, OfflineChannel, OutputMode};
use dsp_core::rew::RoomProfile;
use dsp_core::sdm::ModulatorDef;
use dsp_core::spectrum;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
#[command(name = "dsd-tool", about = "Offline tools for the DSD Roon processor")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Render a WAV file to DSF (DSD modes) or WAV (PCM mode).
    Render {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value = "dsd128")]
        mode: String,
        #[arg(long, default_value = "sinc-long-lp")]
        filter: String,
        #[arg(long, default_value = "crfb7")]
        modulator: String,
        #[arg(long, default_value_t = -6.0, allow_negative_numbers = true)]
        level_db: f64,
        /// Room correction profile directory (optional).
        #[arg(long)]
        rc: Option<PathBuf>,
        #[arg(long, default_value = "modulators")]
        modulator_dir: PathBuf,
    },
    /// Generate a tone, run the full chain and analyze the DSD spectrum.
    Analyze {
        #[arg(long, default_value_t = 1000.0)]
        freq: f64,
        #[arg(long, default_value_t = -6.0, allow_negative_numbers = true)]
        level_db: f64,
        #[arg(long, default_value_t = 44100)]
        rate: u32,
        #[arg(long, default_value_t = 4.0)]
        seconds: f64,
        #[arg(long, default_value = "dsd128")]
        mode: String,
        #[arg(long, default_value = "sinc-long-lp")]
        filter: String,
        #[arg(long, default_value = "crfb7")]
        modulator: String,
        #[arg(long, default_value = "modulators")]
        modulator_dir: PathBuf,
        /// Write the averaged spectrum to a CSV for scripts/plot.py.
        #[arg(long)]
        csv: Option<PathBuf>,
        /// Analyze an existing DSF file instead of generating a tone.
        #[arg(long)]
        input: Option<PathBuf>,
    },
    /// Benchmark each stage; prints real-time factors (median over --repeat).
    Bench {
        #[arg(long, default_value_t = 44100)]
        rate: u32,
        #[arg(long, default_value = "dsd128")]
        mode: String,
        #[arg(long, default_value = "sinc-long-lp")]
        filter: String,
        #[arg(long, default_value = "crfb7")]
        modulator: String,
        #[arg(long, default_value = "modulators")]
        modulator_dir: PathBuf,
        #[arg(long, default_value_t = 4.0)]
        seconds: f64,
        /// Timed runs (after one untimed warm-up); median and min reported.
        #[arg(long, default_value_t = 5)]
        repeat: usize,
        /// Room correction profile directory (optional).
        #[arg(long)]
        rc: Option<PathBuf>,
        /// Test signal: sine (997 Hz at -8 dBFS) or silence.
        #[arg(long, default_value = "sine")]
        signal: String,
        /// Kernel selection: auto | scalar | exact.
        #[arg(long, default_value = "auto")]
        kernels: String,
        /// Also write the JSON report to this path.
        #[arg(long)]
        json_out: Option<PathBuf>,
    },
    /// Benchmark the DSD input path (unpack, DC guard, DSD-to-PCM decimator,
    /// then the PCM chain) per DSD rate; prints one JSON object per rate.
    BenchDsd {
        /// DSD rates: dsd64, dsd128, dsd256, dsd512 (comma separated).
        #[arg(long, default_value = "dsd64,dsd128,dsd256,dsd512")]
        rates: String,
        /// Final decimation filter phase: minimum | linear.
        #[arg(long, default_value = "minimum")]
        phase: String,
        /// Upsampling filter for the PCM chain after decimation.
        #[arg(long, default_value = "apodizing-mp")]
        filter: String,
        #[arg(long, default_value_t = 4.0)]
        seconds: f64,
        #[arg(long, default_value_t = 5)]
        repeat: usize,
        /// Kernel selection: auto | scalar | exact.
        #[arg(long, default_value = "auto")]
        kernels: String,
        #[arg(long)]
        json_out: Option<PathBuf>,
    },
    /// Decode a DSF file to PCM (88.2 / 96 kHz, 32-bit float WAV) with the
    /// engine's DSD-to-PCM decimator.
    Decode {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Final decimation filter phase: minimum | linear.
        #[arg(long, default_value = "minimum")]
        phase: String,
    },
    /// Write a DSF file's audio as a raw ALSA stream for tests: native DSD
    /// (dsd_u8, dsd_u16_le, dsd_u32_le, dsd_u32_be) or DoP (dop_s32_le).
    /// `--reverse-words` packs words the wrong way round (checks the
    /// engine's packing detection); `--repeat-bits N` multiplies the rate.
    Pack {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value = "dsd_u32_le")]
        format: String,
        #[arg(long, default_value_t = false)]
        reverse_words: bool,
        #[arg(long, default_value_t = 1)]
        repeat_bits: usize,
    },
    /// Validate a REW profile directory.
    Filters {
        #[arg(long)]
        profile: PathBuf,
        #[arg(long, default_value_t = 44100)]
        rate: u32,
        /// Report every supported input rate (44.1k..384k) in one JSON object.
        #[arg(long, default_value_t = false)]
        all_rates: bool,
    },
    /// Print the CPU profile (vendor, microarchitecture, dispatch tier) and,
    /// with --threads, the suggested [threads] engine.toml table.
    Cpu {
        /// Print only the suggested [threads] TOML table (for scripts).
        #[arg(long, default_value_t = false)]
        threads: bool,
        /// JSON output (profile + suggested thread layout).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

fn load_modulator(dir: &PathBuf, name: &str) -> anyhow::Result<ModulatorDef> {
    let defs = ModulatorDef::load_dir(dir)?;
    defs.into_iter()
        .find(|d| d.name == name)
        .ok_or_else(|| anyhow::anyhow!("modulator {name} not found in {}", dir.display()))
}

fn read_wav_stereo(path: &PathBuf) -> anyhow::Result<(Vec<f64>, Vec<f64>, u32)> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let ch = spec.channels as usize;
    anyhow::ensure!(ch >= 1 && ch <= 2, "need mono or stereo");
    let mut l = Vec::new();
    let mut r = Vec::new();
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => {
            for (i, s) in reader.samples::<f32>().enumerate() {
                let v = s? as f64;
                if i % ch == 0 {
                    l.push(v)
                } else {
                    r.push(v)
                }
            }
        }
        (hound::SampleFormat::Int, bits) => {
            let scale = 1.0 / (1i64 << (bits - 1)) as f64;
            for (i, s) in reader.samples::<i32>().enumerate() {
                let v = s? as f64 * scale;
                if i % ch == 0 {
                    l.push(v)
                } else {
                    r.push(v)
                }
            }
        }
        other => anyhow::bail!("unsupported wav format {other:?}"),
    }
    if ch == 1 {
        r = l.clone();
    }
    Ok((l, r, spec.sample_rate))
}

fn build_cfg(
    fs_in: u32,
    mode: &str,
    filter: &str,
    modulator: Option<ModulatorDef>,
    level_db: f64,
    room: Option<RoomProfile>,
) -> anyhow::Result<ChainConfig> {
    Ok(ChainConfig {
        fs_in,
        mode: OutputMode::from_id(mode).ok_or_else(|| anyhow::anyhow!("bad mode {mode}"))?,
        filter: FilterStyle::from_id(filter).ok_or_else(|| anyhow::anyhow!("bad filter {filter}"))?,
        level_db,
        // Offline tools render PCM at unity (no intersample-peak concern on file output).
        pcm_headroom_db: 0.0,
        modulator,
        room,
        dither_bits: 24,
        pcm_noise_shaping: true,
        pcm_mult: 8,
        conv_block: 1024,
    })
}

fn parse_phase(s: &str) -> anyhow::Result<dsp_core::dsd2pcm::DecimPhase> {
    match s {
        "minimum" => Ok(dsp_core::dsd2pcm::DecimPhase::Minimum),
        "linear" => Ok(dsp_core::dsd2pcm::DecimPhase::Linear),
        other => anyhow::bail!("bad phase {other} (minimum | linear)"),
    }
}

fn parse_dsd_rate(s: &str) -> anyhow::Result<dsp_core::dsd2pcm::DsdRate> {
    let mult = match s {
        "dsd64" => 1,
        "dsd128" => 2,
        "dsd256" => 4,
        "dsd512" => 8,
        other => anyhow::bail!("bad DSD rate {other}"),
    };
    dsp_core::dsd2pcm::DsdRate::from_bit_rate(64 * 44_100 * mult).ok_or_else(|| anyhow::anyhow!("bad rate"))
}

/// Repeat every bit of MSB-first DSD bytes `k` times (k x the DSD rate).
fn repeat_each_bit(bytes: &[u8], k: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * k);
    let (mut acc, mut nbits) = (0u8, 0);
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

/// One rate's worth of `filters` report.
fn filters_report_for(profile_dir: &PathBuf, rate: u32) -> serde_json::Value {
    match RoomProfile::load(profile_dir, rate) {
        Ok(p) => {
            let fir = |info: &Option<dsp_core::rew::FirInfo>| match info {
                Some(i) => serde_json::json!({
                    "file": i.file,
                    "file_rate": i.file_rate,
                    "taps": i.taps,
                    "resampled": i.resampled,
                    "peak_ms": (i.peak_ms * 100.0).round() / 100.0,
                }),
                None => serde_json::Value::Null,
            };
            serde_json::json!({
                "ok": true,
                "fir_l": fir(&p.fir_info_l),
                "fir_r": fir(&p.fir_info_r),
                "peq_l_bands": p.peq_l.len(),
                "peq_r_bands": p.peq_r.len(),
                "peq_l_src": p.peq_src_l,
                "peq_r_src": p.peq_src_r,
                "peak_gain_db": (p.peak_gain_db(rate as f64) * 100.0).round() / 100.0,
                "headroom_db": (p.headroom_db * 100.0).round() / 100.0,
                "notes": p.notes,
            })
        }
        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
    }
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().cmd {
        Cmd::Render {
            input,
            output,
            mode,
            filter,
            modulator,
            level_db,
            rc,
            modulator_dir,
        } => {
            let (l, r, fs) = read_wav_stereo(&input)?;
            let needs_mod = mode.starts_with("dsd");
            let md = if needs_mod {
                Some(load_modulator(&modulator_dir, &modulator)?)
            } else {
                None
            };
            let room = match rc {
                Some(dir) => Some(RoomProfile::load(&dir, fs)?),
                None => None,
            };
            let cfg = build_cfg(fs, &mode, &filter, md, level_db, room)?;
            let t0 = Instant::now();
            if cfg.mode.is_dsd() {
                let mut cl = OfflineChannel::new(&cfg, 0)?;
                let mut cr = OfflineChannel::new(&cfg, 1)?;
                let (mut bl, mut br) = (Vec::new(), Vec::new());
                std::thread::scope(|s| {
                    s.spawn(|| cl.run_dsd(&l, &mut bl));
                    s.spawn(|| cr.run_dsd(&r, &mut br));
                });
                let n = bl.len().min(br.len());
                dsf::write_dsf(&output, cfg.out_rate(), &bl[..n], &br[..n])?;
            } else {
                let mut cl = OfflineChannel::new(&cfg, 0)?;
                let mut cr = OfflineChannel::new(&cfg, 1)?;
                let (mut ol, mut or) = (Vec::new(), Vec::new());
                std::thread::scope(|s| {
                    s.spawn(|| cl.run_pcm(&l, &mut ol));
                    s.spawn(|| cr.run_pcm(&r, &mut or));
                });
                let spec = hound::WavSpec {
                    channels: 2,
                    sample_rate: cfg.out_rate(),
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Int,
                };
                let mut w = hound::WavWriter::create(&output, spec)?;
                for (a, b) in ol.iter().zip(or.iter()) {
                    w.write_sample(*a)?;
                    w.write_sample(*b)?;
                }
                w.finalize()?;
            }
            let dt = t0.elapsed().as_secs_f64();
            let audio_s = l.len() as f64 / fs as f64;
            eprintln!(
                "rendered {:.1}s in {:.1}s ({:.1}x realtime, channels in parallel)",
                audio_s,
                dt,
                audio_s / dt
            );
        }
        Cmd::Analyze {
            freq,
            level_db,
            rate,
            seconds,
            mode,
            filter,
            modulator,
            modulator_dir,
            csv,
            input,
        } => {
            let (bits, out_rate, metrics) = if let Some(path) = input {
                let (fs, lb, _rb) = dsf::read_dsf(&path)?;
                (spectrum::dsd_bits_to_f64(&lb), fs, None)
            } else {
                let md = load_modulator(&modulator_dir, &modulator)?;
                // --level-db is the source tone level in dBFS; the chain runs
                // at the engine's default -6 dB modulation mapping.
                let cfg = build_cfg(rate, &mode, &filter, Some(md), -6.0, None)?;
                let n = (seconds * rate as f64) as usize;
                let amp = 10f64.powf(level_db / 20.0);
                let tone: Vec<f64> = (0..n)
                    .map(|i| amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin())
                    .collect();
                let mut ch = OfflineChannel::new(&cfg, 0)?;
                let mut bytes = Vec::new();
                ch.run_dsd(&tone, &mut bytes);
                let metrics = ch.back.sdm_metrics();
                (spectrum::dsd_bits_to_f64(&bytes), cfg.out_rate(), metrics)
            };
            // Skip the settle, analyze the rest.
            let settle = (out_rate as usize) / 4;
            let x = &bits[settle.min(bits.len() / 4)..];
            let seg = 1usize << 20;
            let a = spectrum::analyze_tone(x, out_rate as f64, freq, (20.0, 20_000.0), seg);
            if let Some(csv_path) = csv {
                let ps = spectrum::welch(x, out_rate as f64, seg);
                let mut s = String::from("# freq_hz,power_db\n");
                for (i, p) in ps.power.iter().enumerate() {
                    s.push_str(&format!("{:.2},{:.2}\n", i as f64 * ps.bin_hz, 10.0 * p.max(1e-30).log10()));
                }
                std::fs::write(&csv_path, s)?;
            }
            let report = serde_json::json!({
                "mode": mode,
                "filter": filter,
                "modulator": modulator,
                "input_rate": rate,
                "out_rate": out_rate,
                "tone_hz": freq,
                "tone_db": level_db,
                "signal_db": a.signal_db,
                "inband_noise_db": a.noise_db,
                "snr_db": a.snr_db,
                "thd_db": a.thd_db,
                "spurs": a.spurs,
                "sdm": metrics.map(|m| serde_json::json!({
                    "overloads": m.overloads, "resets": m.resets, "limited": m.limited
                })),
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Cmd::Bench {
            rate,
            mode,
            filter,
            modulator,
            modulator_dir,
            seconds,
            repeat,
            rc,
            signal,
            kernels,
            json_out,
        } => {
            let km = dsp_core::simd::KernelMode::from_id(&kernels)
                .ok_or_else(|| anyhow::anyhow!("bad kernels {kernels}"))?;
            dsp_core::simd::set_mode(km);
            let sig = bench::Signal::from_id(&signal)
                .ok_or_else(|| anyhow::anyhow!("bad signal {signal}"))?;
            let md = if mode.starts_with("dsd") {
                Some(load_modulator(&modulator_dir, &modulator)?)
            } else {
                None
            };
            let room = match &rc {
                Some(dir) => Some(RoomProfile::load(dir, rate)?),
                None => None,
            };
            let cfg = build_cfg(rate, &mode, &filter, md, -6.0, room)?;
            let labels = serde_json::json!({
                "rate_in": rate,
                "mode": mode,
                "filter": filter,
                "modulator": if mode.starts_with("dsd") { Some(modulator.clone()) } else { None },
                "rc": rc.as_ref().map(|p| p.display().to_string()),
                "signal": signal,
                "seconds": seconds,
                "repeat": repeat,
                "kernels_requested": kernels,
            });
            bench::run(
                &cfg,
                &bench::BenchSpec {
                    seconds,
                    repeat,
                    signal: sig,
                    json_out,
                },
                labels,
            )?;
        }
        Cmd::BenchDsd {
            rates,
            phase,
            filter,
            seconds,
            repeat,
            kernels,
            json_out,
        } => {
            let km = dsp_core::simd::KernelMode::from_id(&kernels)
                .ok_or_else(|| anyhow::anyhow!("bad kernels {kernels}"))?;
            dsp_core::simd::set_mode(km);
            let phase = parse_phase(&phase)?;
            let mut reports = Vec::new();
            for name in rates.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let rate = parse_dsd_rate(name)?;
                let cfg = build_cfg(rate.pcm_rate(), "pcm", &filter, None, -6.0, None)?;
                let spec = bench::BenchSpec {
                    seconds,
                    repeat,
                    signal: bench::Signal::Sine,
                    json_out: None,
                };
                let r = bench::run_dsd(rate, phase, &cfg, &spec)?;
                println!("{}", serde_json::to_string_pretty(&r)?);
                reports.push(r);
            }
            if let Some(p) = json_out {
                std::fs::write(p, serde_json::to_string_pretty(&reports)?)?;
            }
        }
        Cmd::Decode { input, output, phase } => {
            let phase = parse_phase(&phase)?;
            let (fs, l, r) = dsf::read_dsf(&input)?;
            let rate = dsp_core::dsd2pcm::DsdRate::from_bit_rate(fs)
                .ok_or_else(|| anyhow::anyhow!("unsupported DSD rate {fs}"))?;
            let t0 = Instant::now();
            let decode = |bytes: &[u8]| {
                let mut d = dsp_core::dsd2pcm::DsdDecimator::new(
                    rate,
                    dsp_core::dsd2pcm::BitOrder::MsbFirst,
                    phase,
                );
                let mut out = Vec::with_capacity(bytes.len() / rate.bytes_per_output() + 16);
                for c in bytes.chunks((fs / 800) as usize) {
                    d.process(c, &mut out);
                }
                out
            };
            let (pl, pr) = std::thread::scope(|s| {
                let hl = s.spawn(|| decode(&l));
                let hr = s.spawn(|| decode(&r));
                (hl.join().unwrap(), hr.join().unwrap())
            });
            let dt = t0.elapsed().as_secs_f64();
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: rate.pcm_rate(),
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut w = hound::WavWriter::create(&output, spec)?;
            for (a, b) in pl.iter().zip(pr.iter()) {
                w.write_sample(*a as f32)?;
                w.write_sample(*b as f32)?;
            }
            w.finalize()?;
            let peak = pl.iter().chain(pr.iter()).fold(0.0f64, |m, &x| m.max(x.abs()));
            let audio_s = l.len() as f64 * 8.0 / fs as f64;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dsd": rate.label(),
                    "pcm_rate": rate.pcm_rate(),
                    "seconds": audio_s,
                    "peak_dbfs": 20.0 * peak.max(1e-12).log10(),
                    "decode_rt": audio_s / dt,
                }))?
            );
        }
        Cmd::Pack {
            input,
            output,
            format,
            reverse_words,
            repeat_bits,
        } => {
            let (fs, l, r) = dsf::read_dsf(&input)?;
            let (l, r) = if repeat_bits > 1 {
                (repeat_each_bit(&l, repeat_bits), repeat_each_bit(&r, repeat_bits))
            } else {
                (l, r)
            };
            let bit_rate = fs * repeat_bits as u32;
            let (alsa, word, frame_rate) = match format.as_str() {
                "dsd_u8" => ("DSD_U8", 1usize, bit_rate / 8),
                "dsd_u16_le" => ("DSD_U16_LE", 2, bit_rate / 16),
                "dsd_u32_le" => ("DSD_U32_LE", 4, bit_rate / 32),
                "dsd_u32_be" => ("DSD_U32_BE", 4, bit_rate / 32),
                "dop_s32_le" => ("S32_LE", 2, bit_rate / 16),
                other => anyhow::bail!("unknown format {other}"),
            };
            let n = l.len().min(r.len()) / word * word;
            let mut raw = Vec::with_capacity(n * 4);
            let mut marker = 0x05u8;
            for w in 0..n / word {
                for ch in [&l, &r] {
                    let b = &ch[w * word..(w + 1) * word];
                    match format.as_str() {
                        "dop_s32_le" => {
                            raw.extend_from_slice(&[0x00, b[1], b[0], marker]);
                        }
                        "dsd_u32_be" if !reverse_words => raw.extend_from_slice(b),
                        "dsd_u32_be" => raw.extend(b.iter().rev()),
                        // LE words: oldest byte most significant (highest address).
                        _ if reverse_words => raw.extend_from_slice(b),
                        _ => raw.extend(b.iter().rev()),
                    }
                }
                marker = if marker == 0x05 { 0xFA } else { 0x05 };
            }
            std::fs::write(&output, &raw)?;
            println!(
                "{} frames of {alsa} at {frame_rate} Hz ({} bit rate, words {}): aplay -t raw -f {alsa} -r {frame_rate} -c 2 {}",
                raw.len() / (2 * if format == "dop_s32_le" { 4 } else { word }),
                bit_rate,
                if reverse_words { "reversed" } else { "ALSA order" },
                output.display()
            );
        }
        Cmd::Filters {
            profile,
            rate,
            all_rates,
        } => {
            let name = profile
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "profile".into());
            let rates: Vec<u32> = if all_rates {
                dsp_core::rates::SUPPORTED_INPUT_RATES.to_vec()
            } else {
                vec![rate]
            };
            let mut by_rate = serde_json::Map::new();
            for r in rates {
                by_rate.insert(r.to_string(), filters_report_for(&profile, r));
            }
            let report = serde_json::json!({ "name": name, "rates": by_rate });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Cmd::Cpu { threads, json } => {
            use dsp_core::simd::cpu;
            let p = cpu::profile();
            let layout = cpu::suggest_threads();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "vendor": p.vendor.name(),
                        "uarch": p.uarch,
                        "model": p.brand,
                        "tier": cpu::tier().id(),
                        "max_tier": p.max_tier.id(),
                        "avx512": dsp_core::simd::have_avx512(),
                        "threads": {
                            "io_core": layout.io_core,
                            "worker_cores": layout.worker_cores,
                            "sdm_cores": layout.sdm_cores,
                        },
                    }))?
                );
            } else if threads {
                // Exactly the [threads] table (appended to engine.toml by
                // the package's postinst).
                print!("{}", layout.to_toml());
            } else {
                println!("{}", p.brand);
                println!(
                    "vendor: {}   uarch: {}   tier: {} (kernels: {})",
                    p.vendor.name(),
                    p.uarch,
                    cpu::tier().id(),
                    if dsp_core::simd::have_avx512() { "AVX-512" } else { "portable" },
                );
                println!("suggested {}", layout.to_toml().trim_end().replace('\n', "; "));
            }
        }
    }
    Ok(())
}
