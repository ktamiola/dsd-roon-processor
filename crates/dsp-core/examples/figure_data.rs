//! Dump the stage-1 upsampling filters as JSON for the README figures.
//!
//!   cargo run --release -p dsp-core --example figure_data > figure_data.json
//!
//! Output: { "fs_in": 44100, "l": 8, "filters": [ { "id", "taps" }, ... ] }
//! Taps are the real production designs (44.1 kHz input, x8), DC gain = 8,
//! at the 352.8 kHz output rate. scripts/readme_figures.py turns them into
//! docs/images/upsampling.svg and docs/images/filters.svg.

use dsp_core::filter_design::FilterStyle;

fn main() {
    let fs_in = 44_100.0_f64;
    let l = 8_usize;
    let mut out = String::from("{\n");
    out.push_str(&format!("  \"fs_in\": {},\n  \"l\": {},\n  \"filters\": [\n", fs_in, l));
    for (i, style) in FilterStyle::ALL.iter().enumerate() {
        let taps = style.design_stage1(fs_in, l);
        out.push_str(&format!(
            "    {{ \"id\": \"{}\", \"minimum_phase\": {}, \"taps\": [",
            style.id(),
            style.is_minimum_phase()
        ));
        for (j, t) in taps.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push_str(&format!("{:e}", t));
        }
        out.push_str("] }");
        if i + 1 < FilterStyle::ALL.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("  ]\n}\n");
    println!("{out}");
}
