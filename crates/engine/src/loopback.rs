//! ALSA loopback cable state (what Roon is playing) and the rate-shift
//! control used for clock synchronization.

use alsa::ctl::{Ctl, ElemId, ElemIface, ElemValue};
use std::ffi::CString;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlaveState {
    pub active: bool,
    pub rate: u32,
    /// Raw snd_pcm_format_t value.
    pub format: i32,
    pub channels: u32,
}

pub struct LoopbackCtl {
    ctl: Ctl,
    cable: u32,
}

impl LoopbackCtl {
    pub fn new(card: &str, cable: u32) -> anyhow::Result<Self> {
        let ctl = Ctl::new(card, false)?;
        Ok(Self { ctl, cable })
    }

    fn read_int(&self, name: &str) -> anyhow::Result<i64> {
        let cname = CString::new(name)?;
        let mut id = ElemId::new(ElemIface::PCM);
        id.set_name(&cname);
        id.set_device(self.cable);
        id.set_index(0);
        let mut val = ElemValue::new(alsa::ctl::ElemType::Integer)?;
        val.set_id(&id);
        self.ctl.elem_read(&mut val)?;
        val.get_integer(0)
            .map(|v| v as i64)
            .ok_or_else(|| anyhow::anyhow!("{name}: not an integer"))
    }

    fn read_bool(&self, name: &str) -> anyhow::Result<bool> {
        let cname = CString::new(name)?;
        let mut id = ElemId::new(ElemIface::PCM);
        id.set_name(&cname);
        id.set_device(self.cable);
        id.set_index(0);
        let mut val = ElemValue::new(alsa::ctl::ElemType::Boolean)?;
        val.set_id(&id);
        self.ctl.elem_read(&mut val)?;
        val.get_boolean(0)
            .ok_or_else(|| anyhow::anyhow!("{name}: not a boolean"))
    }

    pub fn slave_state(&self) -> anyhow::Result<SlaveState> {
        Ok(SlaveState {
            active: self.read_bool("PCM Slave Active")?,
            rate: self.read_int("PCM Slave Rate")? as u32,
            format: self.read_int("PCM Slave Format")? as i32,
            channels: self.read_int("PCM Slave Channels")? as u32,
        })
    }

    /// Set the cable rate shift; 100000 = nominal.
    pub fn set_rate_shift(&self, value: i64) -> anyhow::Result<()> {
        let cname = CString::new("PCM Rate Shift 100000")?;
        let mut id = ElemId::new(ElemIface::PCM);
        id.set_name(&cname);
        id.set_device(self.cable);
        id.set_index(0);
        let mut val = ElemValue::new(alsa::ctl::ElemType::Integer)?;
        val.set_id(&id);
        val.set_integer(0, value as i32);
        self.ctl.elem_write(&val)?;
        Ok(())
    }
}

/// Probe the true negotiated capture rate. The "PCM Slave Rate" control is
/// declared with max=192000 in snd-aloop even though the PCM side accepts
/// 768 kHz, so for high-rate material the control may clamp; opening the
/// capture side (whose rate is constrained to the running playback side)
/// reveals the real rate.
pub fn probe_capture_rate(device: &str, hint: u32) -> anyhow::Result<u32> {
    use alsa::pcm::{HwParams, PCM};
    let pcm = PCM::new(device, alsa::Direction::Capture, false)?;
    let hwp = HwParams::any(&pcm)?;
    hwp.set_channels(2)?;
    hwp.set_rate(hint.max(8000), alsa::ValueOr::Nearest)?;
    Ok(hwp.get_rate()?)
}

/// Map raw snd_pcm_format_t values Roon may use to a sample converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureFormat {
    S16le,
    S24le, // 24-bit LSB-justified in 32-bit container
    S32le,
    FloatLe,
}

impl CaptureFormat {
    pub fn from_raw(raw: i32) -> Option<Self> {
        match raw {
            2 => Some(CaptureFormat::S16le),
            6 => Some(CaptureFormat::S24le),
            10 => Some(CaptureFormat::S32le),
            14 => Some(CaptureFormat::FloatLe),
            _ => None,
        }
    }

    pub fn alsa_format(&self) -> alsa::pcm::Format {
        match self {
            CaptureFormat::S16le => alsa::pcm::Format::S16LE,
            CaptureFormat::S24le => alsa::pcm::Format::S24LE,
            CaptureFormat::S32le => alsa::pcm::Format::S32LE,
            CaptureFormat::FloatLe => alsa::pcm::Format::FloatLE,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            CaptureFormat::S16le => "S16_LE",
            CaptureFormat::S24le => "S24_LE",
            CaptureFormat::S32le => "S32_LE",
            CaptureFormat::FloatLe => "FLOAT_LE",
        }
    }
}
