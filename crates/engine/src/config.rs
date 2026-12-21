//! Engine configuration: /etc/dsd-engine/engine.toml plus the runtime state
//! overlay (settings changed from the Roon extension survive restarts).

use dsp_core::filter_design::FilterStyle;
use dsp_core::pipeline::OutputMode;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub devices: Devices,
    pub output: Output,
    pub upsampling: Upsampling,
    pub modulator: Modulator,
    pub room_correction: RoomCorrection,
    pub pcm: Pcm,
    pub clock: Clock,
    pub alsa: Alsa,
    pub threads: Threads,
    pub control: Control,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            devices: Devices::default(),
            output: Output::default(),
            upsampling: Upsampling::default(),
            modulator: Modulator::default(),
            room_correction: RoomCorrection::default(),
            pcm: Pcm::default(),
            clock: Clock::default(),
            alsa: Alsa::default(),
            threads: Threads::default(),
            control: Control::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Devices {
    pub capture: String,
    pub playback: String,
    /// Display name for the playback DAC in the extension and dashboard
    /// ("Meitner MA3"). Empty = the ALSA card name of `playback`.
    pub dac_name: String,
    /// Card holding the loopback cable controls.
    pub loopback_ctl: String,
    /// Ctl device index describing our cable. snd-aloop attaches the cable
    /// controls to the device whose CAPTURE side belongs to the cable: Roon
    /// plays hw:Loopback,0,0 (cable 0), we capture hw:Loopback,1,0, and the
    /// matching "PCM Slave *" / "PCM Rate Shift" controls carry device=1.
    pub loopback_cable: u32,
}

impl Default for Devices {
    fn default() -> Self {
        Self {
            capture: "hw:Loopback,1,0".into(),
            playback: "hw:CARD=Decoder,DEV=0".into(),
            dac_name: String::new(),
            loopback_ctl: "hw:Loopback".into(),
            loopback_cable: 1,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Output {
    pub mode: String,
    pub level_db: f64,
    /// Headroom in PCM mode (intersample peaks through the upsampler).
    pub pcm_headroom_db: f64,
    /// PCM output rate over the source family base: "x8" (352.8/384 kHz) or
    /// "x4" (176.4/192 kHz, for DACs that stop at 192 kHz).
    pub pcm_rate: String,
    pub keep_dac_open: bool,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            mode: "pcm".into(),
            level_db: -6.0,
            pcm_headroom_db: -3.0,
            pcm_rate: "x8".into(),
            keep_dac_open: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Upsampling {
    pub filter: String,
}

impl Default for Upsampling {
    fn default() -> Self {
        Self {
            filter: "apodizing-mp".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Modulator {
    pub name: String,
    pub dir: PathBuf,
}

impl Default for Modulator {
    fn default() -> Self {
        Self {
            name: "crfb7".into(),
            dir: "/etc/dsd-engine/modulators".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RoomCorrection {
    pub profile: String,
    pub dir: PathBuf,
}

impl Default for RoomCorrection {
    fn default() -> Self {
        Self {
            profile: "off".into(),
            dir: "/etc/dsd-engine/filters".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Pcm {
    pub dither_bits: u32,
}

impl Default for Pcm {
    fn default() -> Self {
        Self { dither_bits: 24 }
    }
}

/// Loopback clock trim (see clock.rs). Keys of the earlier PI (kp, ki,
/// max_shift, target_extra_ms) are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Clock {
    /// Settling time of the trim (critically damped), seconds.
    pub time_constant_s: f64,
    /// Trim range, ppm.
    pub max_ppm: f64,
    /// Period over which the queued audio is averaged per trim update, ms.
    pub update_ms: u64,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            time_constant_s: 300.0,
            max_ppm: 300.0,
            update_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Alsa {
    pub out_period_frames: u32,
    pub out_periods: u32,
    pub in_period_ms: u32,
}

impl Default for Alsa {
    fn default() -> Self {
        Self {
            out_period_frames: 2048,
            out_periods: 4,
            in_period_ms: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Threads {
    pub io_core: usize,
    pub worker_cores: Vec<usize>,
    pub sdm_cores: Vec<usize>,
    pub rt: bool,
}

impl Default for Threads {
    fn default() -> Self {
        Self {
            io_core: 1,
            worker_cores: vec![2, 3],
            sdm_cores: vec![4, 5],
            rt: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Control {
    pub socket: PathBuf,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            socket: "/run/dsd-engine/control.sock".into(),
        }
    }
}

fn default_pcm_headroom() -> f64 {
    -3.0
}

fn default_dither_bits() -> u32 {
    24
}

fn default_true() -> bool {
    true
}

fn default_manual_headroom() -> f64 {
    -6.0
}

fn default_kernels() -> String {
    "auto".into()
}

/// PCM output rate as a multiplier over the source family base
/// (x8 -> 352.8/384 kHz, x4 -> 176.4/192 kHz).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PcmRate {
    #[default]
    X8,
    X4,
}

impl PcmRate {
    pub fn id(&self) -> &'static str {
        match self {
            PcmRate::X8 => "x8",
            PcmRate::X4 => "x4",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "x8" => Some(PcmRate::X8),
            "x4" => Some(PcmRate::X4),
            _ => None,
        }
    }

    pub fn mult(&self) -> u32 {
        match self {
            PcmRate::X8 => 8,
            PcmRate::X4 => 4,
        }
    }
}

/// Room-correction headroom source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HeadroomMode {
    #[default]
    Auto,
    Manual,
}

impl HeadroomMode {
    pub fn id(&self) -> &'static str {
        match self {
            HeadroomMode::Auto => "auto",
            HeadroomMode::Manual => "manual",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(HeadroomMode::Auto),
            "manual" => Some(HeadroomMode::Manual),
            _ => None,
        }
    }
}

/// Settings adjustable at runtime (persisted to state.json).
/// All post-0.2 fields default, so older state files still load.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeSettings {
    pub mode: OutputMode,
    pub filter: FilterStyle,
    pub modulator: String,
    pub rc_profile: String,
    /// Level-matched A/B: profile headroom applied, correction skipped.
    #[serde(default)]
    pub rc_bypass: bool,
    #[serde(default)]
    pub rc_headroom_mode: HeadroomMode,
    /// Manual room-correction headroom (dB), used when mode is manual.
    #[serde(default = "default_manual_headroom")]
    pub rc_headroom_db: f64,
    pub level_db: f64,
    /// Older state files predate this field.
    #[serde(default = "default_pcm_headroom")]
    pub pcm_headroom_db: f64,
    #[serde(default = "default_dither_bits")]
    pub pcm_dither_bits: u32,
    #[serde(default = "default_true")]
    pub pcm_noise_shaping: bool,
    #[serde(default)]
    pub pcm_rate: PcmRate,
    /// DSP kernel mode: auto | exact | scalar. The DSD_KERNELS environment
    /// variable (systemd unit) takes precedence when set.
    #[serde(default = "default_kernels")]
    pub kernels: String,
    pub keep_dac_open: bool,
}

impl RuntimeSettings {
    pub fn from_config(cfg: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            mode: OutputMode::from_id(&cfg.output.mode)
                .ok_or_else(|| anyhow::anyhow!("bad output.mode {}", cfg.output.mode))?,
            filter: FilterStyle::from_id(&cfg.upsampling.filter)
                .ok_or_else(|| anyhow::anyhow!("bad upsampling.filter {}", cfg.upsampling.filter))?,
            modulator: cfg.modulator.name.clone(),
            rc_profile: cfg.room_correction.profile.clone(),
            rc_bypass: false,
            rc_headroom_mode: HeadroomMode::Auto,
            rc_headroom_db: default_manual_headroom(),
            level_db: cfg.output.level_db,
            pcm_headroom_db: cfg.output.pcm_headroom_db,
            pcm_dither_bits: cfg.pcm.dither_bits,
            pcm_noise_shaping: true,
            pcm_rate: PcmRate::from_id(&cfg.output.pcm_rate)
                .ok_or_else(|| anyhow::anyhow!("bad output.pcm_rate {} (x8 or x4)", cfg.output.pcm_rate))?,
            kernels: default_kernels(),
            keep_dac_open: cfg.output.keep_dac_open,
        })
    }
}

pub fn load_config(path: &Path) -> anyhow::Result<Config> {
    if path.exists() {
        let s = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&s)?)
    } else {
        tracing::warn!("config {} missing, using defaults", path.display());
        Ok(Config::default())
    }
}

pub fn state_file() -> PathBuf {
    std::env::var_os("STATE_DIRECTORY")
        .map(|d| PathBuf::from(d).join("state.json"))
        .unwrap_or_else(|| "/var/lib/dsd-engine/state.json".into())
}

/// A room-correction profile is a single visible directory name inside the
/// filters dir: no separators, no leading dot (staging/trash areas) and
/// nothing `Path::join` could turn into a path outside it ("..", absolute
/// paths, NUL). "off" is handled by the callers before this check.
pub fn is_plain_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
}

pub fn load_state(cfg: &Config) -> anyhow::Result<RuntimeSettings> {
    let mut s = RuntimeSettings::from_config(cfg)?;
    let sf = state_file();
    if sf.exists() {
        match std::fs::read_to_string(&sf).map_err(anyhow::Error::from).and_then(|t| {
            serde_json::from_str::<RuntimeSettings>(&t).map_err(anyhow::Error::from)
        }) {
            Ok(saved) => s = saved,
            Err(e) => tracing::warn!("ignoring bad state file {}: {e}", sf.display()),
        }
    }
    // Migration: the old pseudo-profile "bypass" (DSP-wise identical to
    // "off") is replaced by the per-profile rc_bypass toggle.
    if s.rc_profile == "bypass" {
        s.rc_profile = "off".into();
    }
    // A persisted profile name that could point outside the filters dir is
    // never loaded (the control socket refuses such names too).
    if s.rc_profile != "off" && !is_plain_profile_name(&s.rc_profile) {
        tracing::warn!("ignoring invalid persisted profile name {:?}", s.rc_profile);
        s.rc_profile = "off".into();
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::is_plain_profile_name;

    #[test]
    fn profile_names_are_single_plain_components() {
        for ok in ["living-room", "Living Room 1", "a", &"x".repeat(64)] {
            assert!(is_plain_profile_name(ok), "{ok:?} should be accepted");
        }
        for bad in [
            "",
            ".",
            "..",
            ".trash",
            ".staging-abc",
            "a/b",
            "../b",
            "a/../..",
            "/etc",
            "/srv/dsd-engine/inbox/x",
            "a\\b",
            "a\0b",
            &"x".repeat(65),
        ] {
            assert!(!is_plain_profile_name(bad), "{bad:?} should be rejected");
        }
    }
}

pub fn save_state(s: &RuntimeSettings) {
    let sf = state_file();
    if let Some(dir) = sf.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match serde_json::to_string_pretty(s) {
        Ok(j) => {
            if let Err(e) = std::fs::write(&sf, j) {
                tracing::warn!("could not persist state to {}: {e}", sf.display());
            }
        }
        Err(e) => tracing::warn!("state serialize: {e}"),
    }
}
