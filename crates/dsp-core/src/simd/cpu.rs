//! CPU identification and dispatch-tier selection.
//!
//! Detected once per process: the vendor (AMD / Intel / ARM / Apple), the
//! microarchitecture (Zen 4, Intel hybrid, Cortex-A76, ...), the brand
//! string, and the best *dispatch tier* the CPU supports. The tier is what
//! `cpu_dispatch!` (see `simd/mod.rs`) switches on:
//!
//! - `X86V4`: the AVX-512 subset the hand kernels use (F/DQ/VL/BW + FMA).
//!   AMD Zen 4/5 and AVX-512 Intel parts land here.
//! - `X86V3`: AVX2 + FMA (x86-64-v3). Intel 12th-gen+ desktop parts and
//!   AMD Zen 1-3 land here; fallback bodies are compiled with FMA enabled.
//! - `Base`: the build's own compiled baseline. On the packaged amd64 build
//!   that is x86-64-v2 (shown as "v2"); on aarch64 the baseline already
//!   includes NEON + FMA (shown as "neon"), so no clone is needed.
//!
//! `DSD_CPU_TIER=v4|v3|v2|neon|base` caps the tier for A/B runs the same way
//! `DSD_KERNELS` selects the kernel mode. The vendor is informational (and
//! visible to dispatch arms through `profile()`); no vendor-only rule exists:
//! an Intel CPU with the right AVX-512 subset runs the same kernels Zen 4 does.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Amd,
    Intel,
    Arm,
    Apple,
    Other,
}

impl Vendor {
    pub fn name(self) -> &'static str {
        match self {
            Vendor::Amd => "AMD",
            Vendor::Intel => "Intel",
            Vendor::Arm => "ARM",
            Vendor::Apple => "Apple",
            Vendor::Other => "unknown",
        }
    }
}

/// Dispatch tier, ordered: a CPU at tier T runs every body compiled for a
/// tier <= T of its own architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Tier {
    /// The build's compiled baseline ("v2" on x86-64 packages, "neon" on aarch64).
    Base = 0,
    /// x86-64-v3: AVX2 + FMA fallback clones.
    X86V3 = 1,
    /// x86-64-v4 subset used by the hand kernels (AVX-512 F/DQ/VL/BW + FMA).
    X86V4 = 2,
}

impl Tier {
    /// User-facing id, architecture-aware for the baseline.
    pub fn id(self) -> &'static str {
        match self {
            Tier::X86V4 => "v4",
            Tier::X86V3 => "v3",
            Tier::Base => {
                if cfg!(target_arch = "aarch64") {
                    "neon"
                } else if cfg!(target_arch = "x86_64") {
                    "v2"
                } else {
                    "base"
                }
            }
        }
    }

    /// Parse a `DSD_CPU_TIER` value. "v2", "neon" and "base" all mean the
    /// compiled baseline; unknown strings mean no cap.
    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim() {
            "v4" => Some(Tier::X86V4),
            "v3" => Some(Tier::X86V3),
            "v2" | "neon" | "base" => Some(Tier::Base),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CpuProfile {
    pub vendor: Vendor,
    /// Microarchitecture ("Zen 4", "Intel hybrid (P+E)", "Cortex-A76", ...).
    pub uarch: String,
    /// Brand string ("AMD Ryzen 5 7600X3D 6-Core Processor", ...).
    pub brand: String,
    /// Best tier the hardware supports.
    pub max_tier: Tier,
    /// Effective tier: `max_tier` capped by `DSD_CPU_TIER`.
    pub tier: Tier,
    /// AVX-512 VBMI on top of the v4 subset (Zen 4/5, Ice Lake+).
    pub avx512_vbmi: bool,
}

impl CpuProfile {
    /// One line for logs: "AMD Ryzen 5 7600X3D (Zen 4) · tier v4".
    pub fn summary(&self) -> String {
        let cap = if self.tier != self.max_tier {
            format!(" (capped by DSD_CPU_TIER from {})", self.max_tier.id())
        } else {
            String::new()
        };
        format!(
            "{} ({}) · tier {}{}",
            self.brand,
            self.uarch,
            self.tier.id(),
            cap
        )
    }
}

/// The process-wide profile, detected on first use.
pub fn profile() -> &'static CpuProfile {
    static PROFILE: OnceLock<CpuProfile> = OnceLock::new();
    PROFILE.get_or_init(|| {
        let mut p = detect();
        if let Some(cap) = std::env::var("DSD_CPU_TIER").ok().and_then(|v| Tier::from_id(&v)) {
            p.tier = p.max_tier.min(cap);
        }
        p
    })
}

/// 0 = use profile; otherwise forced tier + 1 (test support).
static FORCED: AtomicU8 = AtomicU8::new(0);

/// Test/bench support: force the dispatch tier (capped to the hardware);
/// `None` returns to the detected profile.
#[doc(hidden)]
pub fn force_tier(t: Option<Tier>) {
    FORCED.store(t.map_or(0, |t| t as u8 + 1), Ordering::Relaxed);
}

/// The effective dispatch tier (forced value, else the capped profile tier).
#[inline]
pub fn tier() -> Tier {
    match FORCED.load(Ordering::Relaxed) {
        0 => profile().tier,
        1 => Tier::Base,
        2 => Tier::X86V3.min(profile().max_tier),
        _ => Tier::X86V4.min(profile().max_tier),
    }
}

// ------------------------------------------------------------- x86 detection

/// Microarchitecture name from CPUID identity (pure; fixture-tested).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn x86_uarch(vendor: Vendor, family: u32, model: u32, hybrid: bool, avx512: bool) -> String {
    match vendor {
        Vendor::Amd => match family {
            0x17 if model >= 0x30 => "Zen 2".into(),
            0x17 => "Zen/Zen+".into(),
            0x19 => {
                // Family 19h mixes Zen 3 and Zen 4: Raphael (0x61), Genoa
                // (0x10-0x1F), Phoenix (0x70s), Bergamo/Siena (0xA0s) are Zen 4.
                if matches!(model, 0x10..=0x1F | 0x60..=0x7F | 0xA0..=0xAF) {
                    "Zen 4".into()
                } else {
                    "Zen 3".into()
                }
            }
            0x1A => "Zen 5".into(),
            f => format!("AMD family {f:#x}"),
        },
        Vendor::Intel => {
            if hybrid {
                "Intel hybrid (P+E)".into()
            } else if avx512 {
                "Intel (AVX-512)".into()
            } else {
                format!("Intel family {family} model {model:#x}")
            }
        }
        _ => format!("x86 family {family} model {model:#x}"),
    }
}

#[cfg(target_arch = "x86_64")]
fn detect() -> CpuProfile {
    use std::arch::x86_64::__cpuid;

    let l0 = unsafe { __cpuid(0) };
    let mut vendor_bytes = [0u8; 12];
    vendor_bytes[0..4].copy_from_slice(&l0.ebx.to_le_bytes());
    vendor_bytes[4..8].copy_from_slice(&l0.edx.to_le_bytes());
    vendor_bytes[8..12].copy_from_slice(&l0.ecx.to_le_bytes());
    let vendor = match &vendor_bytes {
        b"AuthenticAMD" => Vendor::Amd,
        b"GenuineIntel" => Vendor::Intel,
        _ => Vendor::Other,
    };

    let l1 = unsafe { __cpuid(1) };
    let base_f = (l1.eax >> 8) & 0xF;
    let base_m = (l1.eax >> 4) & 0xF;
    let ext_f = (l1.eax >> 20) & 0xFF;
    let ext_m = (l1.eax >> 16) & 0xF;
    let family = if base_f == 0xF { base_f + ext_f } else { base_f };
    let model = if base_f == 0xF || base_f == 6 {
        (ext_m << 4) | base_m
    } else {
        base_m
    };

    // Architectural hybrid flag (CPUID.07H:EDX[15]), Alder Lake and later.
    let hybrid = if l0.eax >= 7 {
        let l7 = unsafe { std::arch::x86_64::__cpuid_count(7, 0) };
        (l7.edx >> 15) & 1 == 1
    } else {
        false
    };

    // Brand string, leaves 0x80000002..=0x80000004.
    let max_ext = unsafe { __cpuid(0x8000_0000) }.eax;
    let brand = if max_ext >= 0x8000_0004 {
        let mut bytes = Vec::with_capacity(48);
        for leaf in 0x8000_0002u32..=0x8000_0004 {
            let r = unsafe { __cpuid(leaf) };
            for reg in [r.eax, r.ebx, r.ecx, r.edx] {
                bytes.extend_from_slice(&reg.to_le_bytes());
            }
        }
        String::from_utf8_lossy(&bytes)
            .trim_matches(['\0', ' '])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    let brand = if brand.is_empty() {
        format!("{} x86-64 CPU", vendor.name())
    } else {
        brand
    };

    // Feature detection goes through std: it also checks OS XSAVE support.
    let avx512 = std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512dq")
        && std::arch::is_x86_feature_detected!("avx512vl")
        && std::arch::is_x86_feature_detected!("avx512bw")
        && std::arch::is_x86_feature_detected!("fma");
    let avx2 = std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma");
    let max_tier = if avx512 {
        Tier::X86V4
    } else if avx2 {
        Tier::X86V3
    } else {
        Tier::Base
    };

    CpuProfile {
        vendor,
        uarch: x86_uarch(vendor, family, model, hybrid, avx512),
        brand,
        max_tier,
        tier: max_tier,
        avx512_vbmi: avx512 && std::arch::is_x86_feature_detected!("avx512vbmi"),
    }
}

// ------------------------------------------------------------- ARM detection

/// ARM core name from the MIDR implementer and part fields (pure; fixture-tested).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn arm_part_name(implementer: u32, part: u32) -> String {
    let arm = |n: &str| format!("Cortex-{n}");
    match (implementer, part) {
        (0x41, 0xd03) => arm("A53"),
        (0x41, 0xd05) => arm("A55"),
        (0x41, 0xd07) => arm("A57"),
        (0x41, 0xd08) => arm("A72"),
        (0x41, 0xd09) => arm("A73"),
        (0x41, 0xd0a) => arm("A75"),
        (0x41, 0xd0b) => arm("A76"),
        (0x41, 0xd0d) => arm("A77"),
        (0x41, 0xd41) => arm("A78"),
        (0x41, 0xd44) => arm("X1"),
        (0x41, 0xd46) => arm("A510"),
        (0x41, 0xd47) => arm("A710"),
        (0x41, 0xd48) => arm("X2"),
        (0x41, 0xd0c) => "Neoverse N1".into(),
        (0x41, 0xd40) => "Neoverse V1".into(),
        (0x41, 0xd49) => "Neoverse N2".into(),
        (0x41, 0xd4f) => "Neoverse V2".into(),
        (0x61, _) => "Apple Silicon".into(),
        (0x51, p) => format!("Qualcomm part {p:#x}"),
        (0xc0, p) => format!("Ampere part {p:#x}"),
        (0x4e, p) => format!("NVIDIA part {p:#x}"),
        (i, p) => format!("ARM implementer {i:#x} part {p:#x}"),
    }
}

/// Unique (implementer, part) pairs from /proc/cpuinfo, in first-seen order
/// (pure; fixture-tested). big.LITTLE systems report one pair per core type.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_arm_cpuinfo(text: &str) -> Vec<(u32, u32)> {
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let (mut imp, mut part): (Option<u32>, Option<u32>) = (None, None);
    let hex = |s: &str| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    let flush = |imp: &mut Option<u32>, part: &mut Option<u32>, pairs: &mut Vec<(u32, u32)>| {
        if let (Some(i), Some(p)) = (*imp, *part) {
            if !pairs.contains(&(i, p)) {
                pairs.push((i, p));
            }
            *imp = None;
            *part = None;
        }
    };
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "CPU implementer" => imp = hex(value),
            "CPU part" => part = hex(value),
            _ => continue,
        }
        flush(&mut imp, &mut part, &mut pairs);
    }
    pairs
}

#[cfg(target_arch = "aarch64")]
fn detect() -> CpuProfile {
    // NEON and scalar FMA are part of the aarch64 baseline: the plain
    // compiled body already uses them, so the tier is always Base.
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let pairs = parse_arm_cpuinfo(&text);
        let vendor = match pairs.first() {
            Some((0x61, _)) => Vendor::Apple,
            Some(_) => Vendor::Arm,
            None => Vendor::Other,
        };
        let uarch = if pairs.is_empty() {
            "aarch64".to_string()
        } else {
            pairs
                .iter()
                .map(|&(i, p)| arm_part_name(i, p))
                .collect::<Vec<_>>()
                .join(" + ")
        };
        // Board name is the closest thing to a brand string on ARM.
        let brand = std::fs::read_to_string("/proc/device-tree/model")
            .map(|s| s.trim_matches('\0').trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uarch.clone());
        return CpuProfile {
            vendor,
            uarch,
            brand,
            max_tier: Tier::Base,
            tier: Tier::Base,
            avx512_vbmi: false,
        };
    }
    #[cfg(target_os = "macos")]
    {
        // Development machine; the engine itself is Linux-only.
        let brand = std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Apple Silicon".into());
        return CpuProfile {
            vendor: Vendor::Apple,
            uarch: "Apple Silicon".into(),
            brand,
            max_tier: Tier::Base,
            tier: Tier::Base,
            avx512_vbmi: false,
        };
    }
    #[allow(unreachable_code)]
    CpuProfile {
        vendor: Vendor::Arm,
        uarch: "aarch64".into(),
        brand: "aarch64 CPU".into(),
        max_tier: Tier::Base,
        tier: Tier::Base,
        avx512_vbmi: false,
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn detect() -> CpuProfile {
    CpuProfile {
        vendor: Vendor::Other,
        uarch: std::env::consts::ARCH.into(),
        brand: format!("{} CPU", std::env::consts::ARCH),
        max_tier: Tier::Base,
        tier: Tier::Base,
        avx512_vbmi: false,
    }
}

// --------------------------------------------------------- thread suggestion

/// Suggested engine thread layout (the `[threads]` table of engine.toml).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLayout {
    pub io_core: usize,
    pub worker_cores: Vec<usize>,
    pub sdm_cores: Vec<usize>,
}

impl ThreadLayout {
    /// The engine's historical default (6-core machine, Roon on core 0).
    pub fn default_layout() -> Self {
        Self {
            io_core: 1,
            worker_cores: vec![2, 3],
            sdm_cores: vec![4, 5],
        }
    }

    /// Render as the `[threads]` TOML table.
    pub fn to_toml(&self) -> String {
        format!(
            "[threads]\nio_core = {}\nworker_cores = {:?}\nsdm_cores = {:?}\nrt = true\n",
            self.io_core, self.worker_cores, self.sdm_cores
        )
    }
}

/// Parse a sysfs cpu list ("0-5,8") into sorted CPU numbers (pure; tested).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_cpu_list(s: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in s.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                out.extend(a..=b);
            }
        } else if let Ok(v) = part.parse::<usize>() {
            out.push(v);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Assign the engine threads to the usable physical cores (pure; tested).
/// CPU 0 stays with the OS and Roon; with fewer cores the stages share.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn layout_from(mut phys: Vec<usize>) -> ThreadLayout {
    phys.sort_unstable();
    phys.dedup();
    let rem: Vec<usize> = phys.iter().copied().filter(|&c| c != 0).collect();
    match rem.len() {
        0 => {
            let c = phys.first().copied().unwrap_or(0);
            ThreadLayout {
                io_core: c,
                worker_cores: vec![c, c],
                sdm_cores: vec![c, c],
            }
        }
        1 => ThreadLayout {
            io_core: rem[0],
            worker_cores: vec![rem[0], rem[0]],
            sdm_cores: vec![rem[0], rem[0]],
        },
        2 => ThreadLayout {
            io_core: rem[0],
            worker_cores: vec![rem[1], rem[1]],
            sdm_cores: vec![rem[1], rem[1]],
        },
        3 => ThreadLayout {
            io_core: rem[0],
            worker_cores: vec![rem[1], rem[2]],
            sdm_cores: vec![rem[1], rem[2]],
        },
        4 => ThreadLayout {
            io_core: rem[0],
            worker_cores: vec![rem[1], rem[2]],
            sdm_cores: vec![rem[3], rem[3]],
        },
        _ => ThreadLayout {
            io_core: rem[0],
            worker_cores: vec![rem[1], rem[2]],
            sdm_cores: vec![rem[3], rem[4]],
        },
    }
}

/// Suggest a thread layout from the machine's topology. One thread per
/// physical core (SMT siblings skipped), Intel P-cores preferred over
/// E-cores, ARM big cores over little ones, CPU 0 left to the OS and Roon.
pub fn suggest_threads() -> ThreadLayout {
    #[cfg(target_os = "linux")]
    {
        suggest_threads_linux().unwrap_or_else(ThreadLayout::default_layout)
    }
    #[cfg(not(target_os = "linux"))]
    {
        ThreadLayout::default_layout()
    }
}

#[cfg(target_os = "linux")]
fn suggest_threads_linux() -> Option<ThreadLayout> {
    let read = |p: String| std::fs::read_to_string(p).ok();
    let online = parse_cpu_list(&read("/sys/devices/system/cpu/online".into())?);
    if online.is_empty() {
        return None;
    }

    // One CPU per physical core: keep the lowest-numbered SMT sibling.
    let mut phys: Vec<usize> = Vec::new();
    for &c in &online {
        let sib = read(format!("/sys/devices/system/cpu/cpu{c}/topology/core_cpus_list"))
            .or_else(|| read(format!("/sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list")));
        match sib {
            Some(s) => {
                let sibs = parse_cpu_list(&s);
                if sibs.first() == Some(&c) || sibs.is_empty() {
                    phys.push(c);
                }
            }
            None => phys.push(c),
        }
    }
    if phys.is_empty() {
        phys = online.clone();
    }

    // Intel hybrid: prefer P-cores when enough of them are usable.
    if let Some(pcores) = read("/sys/devices/cpu_core/cpus".into()) {
        let pset = parse_cpu_list(&pcores);
        let filtered: Vec<usize> = phys.iter().copied().filter(|c| pset.contains(c)).collect();
        if filtered.iter().filter(|&&c| c != 0).count() >= 3 {
            phys = filtered;
        }
    }

    // ARM big.LITTLE: prefer the cores with the highest capacity.
    let caps: Vec<Option<u64>> = phys
        .iter()
        .map(|&c| {
            read(format!("/sys/devices/system/cpu/cpu{c}/cpu_capacity"))
                .and_then(|s| s.trim().parse::<u64>().ok())
        })
        .collect();
    if let Some(max) = caps.iter().flatten().max().copied() {
        if caps.iter().flatten().any(|&v| v != max) {
            let filtered: Vec<usize> = phys
                .iter()
                .zip(&caps)
                .filter(|(_, cap)| **cap == Some(max))
                .map(|(&c, _)| c)
                .collect();
            if filtered.iter().filter(|&&c| c != 0).count() >= 3 {
                phys = filtered;
            }
        }
    }

    Some(layout_from(phys))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_ids_roundtrip() {
        assert_eq!(Tier::from_id("v4"), Some(Tier::X86V4));
        assert_eq!(Tier::from_id("v3"), Some(Tier::X86V3));
        for base in ["v2", "neon", "base"] {
            assert_eq!(Tier::from_id(base), Some(Tier::Base));
        }
        assert_eq!(Tier::from_id("fast"), None);
        assert!(Tier::X86V4 > Tier::X86V3 && Tier::X86V3 > Tier::Base);
    }

    #[test]
    fn x86_uarch_fixtures() {
        // (vendor, family, model, hybrid, avx512) -> name
        let cases = [
            (Vendor::Amd, 0x19, 0x61, false, true, "Zen 4"),   // Ryzen 7600X3D (Raphael)
            (Vendor::Amd, 0x19, 0x11, false, true, "Zen 4"),   // Genoa
            (Vendor::Amd, 0x19, 0x21, false, false, "Zen 3"),  // Vermeer
            (Vendor::Amd, 0x19, 0x50, false, false, "Zen 3"),  // Cezanne
            (Vendor::Amd, 0x1A, 0x44, false, true, "Zen 5"),   // Granite Ridge
            (Vendor::Amd, 0x17, 0x71, false, false, "Zen 2"),  // Matisse
            (Vendor::Amd, 0x17, 0x08, false, false, "Zen/Zen+"),
            (Vendor::Intel, 6, 0x97, true, false, "Intel hybrid (P+E)"), // Alder Lake
            (Vendor::Intel, 6, 0x6A, false, true, "Intel (AVX-512)"),    // Ice Lake-SP
        ];
        for (v, f, m, h, a, want) in cases {
            assert_eq!(x86_uarch(v, f, m, h, a), want, "family {f:#x} model {m:#x}");
        }
        assert_eq!(x86_uarch(Vendor::Intel, 6, 0x8E, false, false), "Intel family 6 model 0x8e");
    }

    #[test]
    fn arm_cpuinfo_fixtures() {
        // Raspberry Pi 5 (4x Cortex-A76).
        let pi5 = "processor\t: 0\nBogoMIPS\t: 108.00\nFeatures\t: fp asimd evtstrm aes\n\
                   CPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x4\n\
                   CPU part\t: 0xd0b\nCPU revision\t: 1\n\n\
                   processor\t: 1\nCPU implementer\t: 0x41\nCPU part\t: 0xd0b\n";
        assert_eq!(parse_arm_cpuinfo(pi5), vec![(0x41, 0xd0b)]);
        assert_eq!(arm_part_name(0x41, 0xd0b), "Cortex-A76");

        // Neoverse N1 (Ampere Altra / Graviton 2).
        let n1 = "processor : 0\nCPU implementer : 0x41\nCPU part : 0xd0c\n";
        assert_eq!(parse_arm_cpuinfo(n1), vec![(0x41, 0xd0c)]);
        assert_eq!(arm_part_name(0x41, 0xd0c), "Neoverse N1");

        // big.LITTLE: two part ids, first-seen order kept.
        let bl = "CPU implementer : 0x41\nCPU part : 0xd05\n\
                  CPU implementer : 0x41\nCPU part : 0xd0b\n";
        assert_eq!(parse_arm_cpuinfo(bl), vec![(0x41, 0xd05), (0x41, 0xd0b)]);
    }

    #[test]
    fn cpu_list_parsing() {
        assert_eq!(parse_cpu_list("0-5"), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(parse_cpu_list("0,2-3,8\n"), vec![0, 2, 3, 8]);
        assert_eq!(parse_cpu_list(""), Vec::<usize>::new());
        assert_eq!(parse_cpu_list("7"), vec![7]);
    }

    #[test]
    fn layout_assignment() {
        // 6 physical cores (the Roon server): the historical default.
        assert_eq!(layout_from(vec![0, 1, 2, 3, 4, 5]), ThreadLayout::default_layout());
        // 4 cores (a Pi 5): both modulator channels share core 3.
        let pi = layout_from(vec![0, 1, 2, 3]);
        assert_eq!((pi.io_core, pi.worker_cores, pi.sdm_cores), (1, vec![2, 3], vec![2, 3]));
        // 8 P-cores reported as 1,3,5,... after SMT dedup.
        let l = layout_from(vec![0, 2, 4, 6, 8, 10]);
        assert_eq!((l.io_core, l.worker_cores, l.sdm_cores), (2, vec![4, 6], vec![8, 10]));
        // Tiny machines still get a valid layout.
        let two = layout_from(vec![0, 1]);
        assert_eq!((two.io_core, two.worker_cores, two.sdm_cores), (1, vec![1, 1], vec![1, 1]));
        let one = layout_from(vec![0]);
        assert_eq!((one.io_core, one.worker_cores, one.sdm_cores), (0, vec![0, 0], vec![0, 0]));
    }

    #[test]
    fn profile_detects_something() {
        let p = profile();
        assert!(!p.brand.is_empty());
        assert!(!p.uarch.is_empty());
        assert!(p.tier <= p.max_tier);
        // This test suite runs on Apple Silicon (dev) and the Zen 4 server.
        #[cfg(target_arch = "aarch64")]
        assert_eq!(p.max_tier, Tier::Base);
    }
}
