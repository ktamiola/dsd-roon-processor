//! dsp-core: pure DSP for the DSD Roon processor.
//!
//! No I/O, no threads: everything here is deterministic and testable offline.
//! The `engine` crate wires these blocks to ALSA; `dsd-tool` runs them on files.

pub mod biquad;
pub mod convolution;
pub mod declick;
pub mod dither;
pub mod dop;
pub mod dsd2pcm;
pub mod dsd_input;
pub mod filter_design;
pub mod fir;
pub mod halfband;
pub mod pipeline;
pub mod rates;
pub mod rew;
pub mod sdm;
pub mod simd;
pub mod spectrum;
