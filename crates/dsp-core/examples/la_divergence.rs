//! Diagnostic: where and how often does the look-ahead EF bitstream first
//! diverge from the sequential reference?

use dsp_core::sdm::{EfLookaheadSdm, ErrorFeedbackSdm, ModulatorDef};
use std::path::PathBuf;

fn main() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../modulators");
    let defs = ModulatorDef::load_dir(&dir).unwrap();
    for def in defs.iter().filter(|d| d.trellis.is_none()) {
        for rate in [dsp_core::rates::DSD64, dsp_core::rates::DSD128] {
            if def.coeffs_for(rate).is_none() {
                continue;
            }
            let n = (rate as f64 * 2.0) as usize;
            let x: Vec<f64> = (0..n)
                .map(|i| {
                    0.4 * def.max_input
                        * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / rate as f64).sin()
                })
                .collect();
            let mut ef = ErrorFeedbackSdm::new(def, rate).unwrap();
            let mut la = EfLookaheadSdm::new(def, rate).unwrap();
            let (mut be, mut bl) = (Vec::new(), Vec::new());
            ef.process(&x, &mut be);
            la.process(&x, &mut bl);
            let first = be.iter().zip(bl.iter()).position(|(a, b)| a != b);
            let total: u64 = be
                .iter()
                .zip(bl.iter())
                .map(|(a, b)| (a ^ b).count_ones() as u64)
                .sum();
            println!(
                "{} @ {rate}: first diff byte {:?} of {}, differing bits {} ({:.2e} of all)",
                def.name,
                first,
                be.len(),
                total,
                total as f64 / (8.0 * be.len() as f64)
            );
        }
    }
}
