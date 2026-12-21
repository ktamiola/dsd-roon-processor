//! What the loopback carries: PCM, native DSD (ALSA's DSD sample formats)
//! or DoP (DSD packed into 24-bit PCM frames, recognized by its markers).

use crate::loopback::CaptureFormat;
use dsp_core::dsd2pcm::DsdRate;
use dsp_core::dsd_input::{DopContainer, NativeFormat};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Pcm(CaptureFormat),
    Native(NativeFormat),
    Dop(CaptureFormat, DopContainer),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputSpec {
    pub kind: InputKind,
    /// Format and rate the cable's controls reported when the session was
    /// built; the supervisor rebuilds when either changes.
    pub ctl_format: i32,
    pub ctl_rate: u32,
    /// Negotiated frame rate of the capture side.
    pub frame_rate: u32,
}

impl InputSpec {
    /// Classify the cable's stream. `dop` is set when a PCM session on these
    /// same controls saw DoP markers.
    pub fn new(ctl_format: i32, ctl_rate: u32, frame_rate: u32, dop: bool) -> anyhow::Result<Self> {
        let kind = if let Some(n) = NativeFormat::from_alsa(ctl_format) {
            InputKind::Native(n)
        } else {
            let cf = CaptureFormat::from_raw(ctl_format)
                .ok_or_else(|| anyhow::anyhow!("unsupported capture format {ctl_format}"))?;
            match (dop, DopContainer::from_alsa(ctl_format)) {
                (true, Some(c)) => InputKind::Dop(cf, c),
                _ => InputKind::Pcm(cf),
            }
        };
        let spec = Self {
            kind,
            ctl_format,
            ctl_rate,
            frame_rate,
        };
        match spec.kind {
            InputKind::Pcm(_) => anyhow::ensure!(
                dsp_core::rates::SUPPORTED_INPUT_RATES.contains(&frame_rate),
                "unsupported rate {frame_rate}"
            ),
            InputKind::Native(n) => anyhow::ensure!(
                spec.dsd_rate().is_some(),
                "unsupported DSD rate: {} at {frame_rate} frames/s ({} bit/s)",
                n.name(),
                n.bit_rate(frame_rate)
            ),
            InputKind::Dop(_, c) => anyhow::ensure!(
                spec.dsd_rate().is_some(),
                "unsupported DoP rate {frame_rate} ({} bit/s)",
                c.bit_rate(frame_rate)
            ),
        }
        Ok(spec)
    }

    pub fn dsd_rate(&self) -> Option<DsdRate> {
        match self.kind {
            InputKind::Pcm(_) => None,
            InputKind::Native(n) => DsdRate::from_bit_rate(n.bit_rate(self.frame_rate)),
            InputKind::Dop(_, c) => DsdRate::from_bit_rate(c.bit_rate(self.frame_rate)),
        }
    }

    pub fn is_dsd(&self) -> bool {
        !matches!(self.kind, InputKind::Pcm(_))
    }

    /// Rate of the PCM the DSP chain receives.
    pub fn chain_rate(&self) -> u32 {
        self.dsd_rate().map_or(self.frame_rate, |d| d.pcm_rate())
    }

    pub fn alsa_format(&self) -> alsa::pcm::Format {
        use alsa::pcm::Format;
        match self.kind {
            InputKind::Pcm(cf) | InputKind::Dop(cf, _) => cf.alsa_format(),
            InputKind::Native(n) => match n {
                NativeFormat::U8 => Format::DSDU8,
                NativeFormat::U16Le => Format::DSDU16LE,
                NativeFormat::U32Le => Format::DSDU32LE,
                NativeFormat::U16Be => Format::DSDU16BE,
                NativeFormat::U32Be => Format::DSDU32BE,
            },
        }
    }

    pub fn format_name(&self) -> &'static str {
        match self.kind {
            InputKind::Pcm(cf) | InputKind::Dop(cf, _) => cf.name(),
            InputKind::Native(n) => n.name(),
        }
    }

    /// Bytes per stereo frame on the wire.
    pub fn frame_bytes(&self) -> usize {
        match self.kind {
            InputKind::Pcm(cf) | InputKind::Dop(cf, _) => cf.frame_bytes(),
            InputKind::Native(n) => n.frame_bytes(),
        }
    }

    pub fn transport(&self) -> &'static str {
        match self.kind {
            InputKind::Pcm(_) => "pcm",
            InputKind::Native(_) => "native",
            InputKind::Dop(..) => "dop",
        }
    }

    /// "44.1 kHz", "DSD64", "DSD128 (DoP)".
    pub fn label(&self) -> String {
        match (self.kind, self.dsd_rate()) {
            (InputKind::Native(_), Some(d)) => d.label(),
            (InputKind::Dop(..), Some(d)) => format!("{} (DoP)", d.label()),
            _ => {
                let k = self.frame_rate as f64 / 1000.0;
                if k.fract() == 0.0 {
                    format!("{k:.0} kHz")
                } else {
                    format!("{k:.1} kHz")
                }
            }
        }
    }

    pub fn json(&self) -> Value {
        json!({
            "kind": self.transport(),
            "label": self.label(),
            "format": self.format_name(),
            "frame_rate": self.frame_rate,
            "dsd_rate": self.dsd_rate().map(|d| d.bit_rate),
            "pcm_rate": self.chain_rate(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_what_roon_sends() {
        // What Roon wrote on 21 Dec 2026: DSD256 and DSD64 as DSD_U32_LE.
        let s = InputSpec::new(50, 352_800, 352_800, false).unwrap();
        assert_eq!(s.label(), "DSD256");
        assert_eq!(s.chain_rate(), 88_200);
        assert_eq!(s.dsd_rate().unwrap().bit_rate, 11_289_600);
        let s = InputSpec::new(50, 88_200, 88_200, false).unwrap();
        assert_eq!(s.label(), "DSD64");
        assert_eq!(s.transport(), "native");
        // DSD512 needs 705.6 kHz frames, which the loopback carries.
        assert_eq!(InputSpec::new(50, 705_600, 705_600, false).unwrap().label(), "DSD512");
        // PCM.
        let s = InputSpec::new(10, 44_100, 44_100, false).unwrap();
        assert_eq!(s.label(), "44.1 kHz");
        assert_eq!(s.chain_rate(), 44_100);
        assert!(!s.is_dsd());
        // DoP once markers were seen on S32_LE at 176.4 kHz.
        let s = InputSpec::new(10, 176_400, 176_400, true).unwrap();
        assert_eq!(s.label(), "DSD64 (DoP)");
        assert_eq!(s.chain_rate(), 88_200);
        // A DoP hint on a 16-bit stream cannot be DoP.
        assert_eq!(InputSpec::new(2, 176_400, 176_400, true).unwrap().transport(), "pcm");
        // 48 kHz-family DSD and other formats.
        assert_eq!(InputSpec::new(48, 384_000, 384_000, false).unwrap().label(), "DSD64x48");
        assert_eq!(InputSpec::new(52, 176_400, 176_400, false).unwrap().label(), "DSD128");
    }

    #[test]
    fn rejects_what_cannot_be_decoded() {
        assert!(InputSpec::new(10, 705_600, 705_600, false).is_err()); // PCM 705.6k
        assert!(InputSpec::new(50, 44_100, 44_100, false).is_err()); // DSD32
        assert!(InputSpec::new(99, 44_100, 44_100, false).is_err());
    }
}
