//! DoP (DSD over PCM) framing, and DSD silence.
//!
//! Each 24-bit PCM frame carries 16 DSD bits per channel plus an alternating
//! marker 0x05/0xFA. In a 32-bit ALSA sample the 24-bit word is left-justified:
//! marker in bits 31:24, DSD payload in bits 23:8 (older byte in 23:16, next
//! byte in 15:8), bits 7:0 zero. Within a byte the MSB is the oldest DSD bit.

/// Standard DSD idle pattern (alternating 01101001...), DC-free.
pub const DSD_SILENCE_BYTE: u8 = 0x69;

pub const DOP_MARKER_A: u8 = 0x05;
pub const DOP_MARKER_B: u8 = 0xFA;

pub struct DopPacker {
    use_b: bool,
}

impl Default for DopPacker {
    fn default() -> Self {
        Self::new()
    }
}

impl DopPacker {
    pub fn new() -> Self {
        Self { use_b: false }
    }

    #[inline]
    fn next_marker(&mut self) -> u32 {
        let m = if self.use_b { DOP_MARKER_B } else { DOP_MARKER_A };
        self.use_b = !self.use_b;
        m as u32
    }

    /// Pack per-channel DSD byte streams into interleaved stereo S32 frames.
    /// `l` and `r` must have equal, even lengths. Two bytes per channel are
    /// consumed per output frame.
    pub fn pack(&mut self, l: &[u8], r: &[u8], out: &mut Vec<i32>) {
        assert_eq!(l.len(), r.len());
        assert_eq!(l.len() % 2, 0);
        for f in 0..l.len() / 2 {
            let m = self.next_marker() << 24;
            let lw = m | ((l[2 * f] as u32) << 16) | ((l[2 * f + 1] as u32) << 8);
            let rw = m | ((r[2 * f] as u32) << 16) | ((r[2 * f + 1] as u32) << 8);
            out.push(lw as i32);
            out.push(rw as i32);
        }
    }

    /// Generate `frames` stereo frames of DoP-wrapped DSD silence.
    pub fn silence(&mut self, frames: usize, out: &mut Vec<i32>) {
        let payload = ((DSD_SILENCE_BYTE as u32) << 16) | ((DSD_SILENCE_BYTE as u32) << 8);
        for _ in 0..frames {
            let w = ((self.next_marker() << 24) | payload) as i32;
            out.push(w);
            out.push(w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout() {
        let mut p = DopPacker::new();
        let mut out = Vec::new();
        // L: bits 1010_1010 0101_0101 ; R: 1111_0000 0000_1111
        p.pack(&[0xAA, 0x55], &[0xF0, 0x0F], &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0] as u32, 0x05AA5500);
        assert_eq!(out[1] as u32, 0x05F00F00);
        // Next frame flips the marker.
        p.pack(&[0x00, 0x00], &[0xFF, 0xFF], &mut out);
        assert_eq!(out[2] as u32, 0xFA000000);
        assert_eq!(out[3] as u32, 0xFAFFFF00);
    }

    #[test]
    fn silence_alternates_markers() {
        let mut p = DopPacker::new();
        let mut out = Vec::new();
        p.silence(3, &mut out);
        assert_eq!(out[0] as u32, 0x05696900);
        assert_eq!(out[2] as u32, 0xFA696900);
        assert_eq!(out[4] as u32, 0x05696900);
        // L and R identical
        assert_eq!(out[1], out[0]);
    }
}
