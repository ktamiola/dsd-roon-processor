//! dsd-engine: realtime daemon between the ALSA loopback (fed by Roon) and
//! the Meitner MA3 (DoP DSD). Linux only.

// The status JSON literal in control.rs is large.
#![recursion_limit = "256"]

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod clock;
#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod control;
#[cfg(target_os = "linux")]
mod engine;
#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod loopback;
#[cfg(target_os = "linux")]
mod metrics;
#[cfg(target_os = "linux")]
mod rt;
#[cfg(target_os = "linux")]
mod session;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("dsd-engine only runs on Linux (ALSA)");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    engine::run()
}
