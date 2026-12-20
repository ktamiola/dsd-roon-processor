//! Sample-rate families and stage-1 conversion ratios.

pub const DSD64: u32 = 2_822_400;
pub const DSD128: u32 = 5_644_800;

/// PCM rates the chain accepts from Roon via the loopback.
pub const SUPPORTED_INPUT_RATES: [u32; 8] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];

pub fn is_44k1_family(rate: u32) -> bool {
    rate % 44_100 == 0 || rate % 11_025 == 0
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// Rational ratio (l, m) with fs_out = fs_in * l / m in lowest terms.
pub fn ratio(fs_in: u32, fs_out: u32) -> (usize, usize) {
    let g = gcd(fs_out as u64, fs_in as u64);
    ((fs_out as u64 / g) as usize, (fs_in as u64 / g) as usize)
}

/// The PCM rate the stage-1 upsampler targets for a given output base.
/// DSD is always produced in the 44.1k family (the MA3 only advertises
/// 2.8224/5.6448 MHz DSD), so stage-1 lands on 352.8 kHz.
/// PCM output keeps the source family: 44.1k family -> 352.8k, 48k -> 384k.
pub fn stage1_target(fs_in: u32, pcm_mode: bool) -> u32 {
    if pcm_mode && !is_44k1_family(fs_in) {
        384_000
    } else {
        352_800
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratios() {
        assert_eq!(ratio(44_100, 352_800), (8, 1));
        assert_eq!(ratio(88_200, 352_800), (4, 1));
        assert_eq!(ratio(176_400, 352_800), (2, 1));
        assert_eq!(ratio(352_800, 352_800), (1, 1));
        assert_eq!(ratio(48_000, 352_800), (147, 20));
        assert_eq!(ratio(96_000, 352_800), (147, 40));
        assert_eq!(ratio(192_000, 352_800), (147, 80));
        assert_eq!(ratio(384_000, 352_800), (147, 160));
        assert_eq!(ratio(48_000, 384_000), (8, 1));
        assert_eq!(ratio(96_000, 384_000), (4, 1));
    }

    #[test]
    fn families() {
        assert!(is_44k1_family(44_100));
        assert!(is_44k1_family(352_800));
        assert!(!is_44k1_family(48_000));
        assert!(!is_44k1_family(384_000));
    }
}
