//! Diagnostic: drive the real `MonitorState` sampling path once a second and
//! print what the widget and the popup would show. Use it to check that rates
//! stay steady under a steady transfer — the failure mode this guards against
//! is a reading that alternates between near-zero and a multi-second spike.
//!
//! Run elevated (per-process rates need ETW):
//!   cargo run --example proc_rates

use std::time::{Duration, Instant};
use trafmon_lib::monitor::MonitorState;

fn kb(bps: u64) -> String {
    format!("{:.1}K", bps as f64 / 1024.0)
}

fn main() {
    // `--loopback` counts traffic that never reached a NIC, matching the tray
    // entry of the same name.
    let loopback = std::env::args().any(|a| a == "--loopback");

    let mut state = MonitorState::new();
    state.set_include_loopback(loopback);
    println!(
        "interface: {}   loopback: {}\n",
        state.current_interface(),
        if loopback { "counted" } else { "excluded" }
    );
    println!("  t(s)   nic_down    nic_up   top processes (down/up)");

    let started = Instant::now();
    loop {
        let deadline = Instant::now() + Duration::from_secs(1);

        let stats = state.refresh_net();
        let procs = state.refresh_net_processes();

        let top: Vec<String> = procs
            .procs
            .iter()
            .take(3)
            .map(|p| format!("{} {}/{}", p.name, kb(p.down_bps), kb(p.up_bps)))
            .collect();

        println!(
            "{:6.1} {:>10} {:>9}   {}",
            started.elapsed().as_secs_f64(),
            kb(stats.download_bps),
            kb(stats.upload_bps),
            if procs.available {
                top.join("  |  ")
            } else {
                "(ETW unavailable — run as Administrator)".into()
            },
        );

        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
}
