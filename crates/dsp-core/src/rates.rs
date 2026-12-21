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
/// 2.8224/5.6448 MHz DSD), so stage-1 lands on 352.8 kHz regardless of
/// `pcm_mult`.
/// PCM output keeps the source family and scales the family base rate by
/// `pcm_mult` (8 -> 352.8/384 kHz, 4 -> 176.4/192 kHz). Inputs already at or
/// above the target keep their own rate: audio is never downsampled.
pub fn stage1_target(fs_in: u32, pcm_mode: bool, pcm_mult: u32) -> u32 {
    if !pcm_mode {
        return 352_800;
    }
    let base = if is_44k1_family(fs_in) { 44_100 } else { 48_000 };
    (base * pcm_mult.max(1)).max(fs_in)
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

    #[test]
    fn stage1_targets() {
        // DSD modes always land on 352.8k whatever the multiplier.
        assert_eq!(stage1_target(44_100, false, 8), 352_800);
        assert_eq!(stage1_target(96_000, false, 4), 352_800);
        // PCM x8 keeps today's behaviour.
        assert_eq!(stage1_target(44_100, true, 8), 352_800);
        assert_eq!(stage1_target(48_000, true, 8), 384_000);
        assert_eq!(stage1_target(96_000, true, 8), 384_000);
        assert_eq!(stage1_target(352_800, true, 8), 352_800);
        // PCM x4 halves the target.
        assert_eq!(stage1_target(44_100, true, 4), 176_400);
        assert_eq!(stage1_target(48_000, true, 4), 192_000);
        assert_eq!(stage1_target(96_000, true, 4), 192_000);
        assert_eq!(stage1_target(176_400, true, 4), 176_400);
        // Inputs above the x4 target are never downsampled.
        assert_eq!(stage1_target(352_800, true, 4), 352_800);
        assert_eq!(stage1_target(384_000, true, 4), 384_000);
        assert_eq!(stage1_target(192_000, true, 4), 192_000);
    }
}
