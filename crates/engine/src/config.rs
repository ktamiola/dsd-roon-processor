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
    pub keep_dac_open: bool,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            mode: "pcm".into(),
            level_db: -6.0,
            pcm_headroom_db: -3.0,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Clock {
    /// Proportional gain: rate-shift units per frame of fill error.
    pub kp: f64,
    /// Integral gain per second.
    pub ki: f64,
    /// Clamp for the rate shift, in units of 1/100000.
    pub max_shift: i32,
    /// Target queued audio beyond the DAC buffer midpoint, ms.
    pub target_extra_ms: f64,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            kp: 0.002,
            ki: 0.01,
            max_shift: 500,
            target_extra_ms: 60.0,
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

/// Settings adjustable at runtime (persisted to state.json).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeSettings {
    pub mode: OutputMode,
    pub filter: FilterStyle,
    pub modulator: String,
    pub rc_profile: String,
    pub level_db: f64,
    /// Older state files predate this field.
    #[serde(default = "default_pcm_headroom")]
    pub pcm_headroom_db: f64,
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
            level_db: cfg.output.level_db,
            pcm_headroom_db: cfg.output.pcm_headroom_db,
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
    Ok(s)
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
