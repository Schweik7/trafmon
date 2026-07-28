//! Diagnostic for uneven rate display. Samples both data sources every 200 ms
//! and prints them side by side:
//!
//!   * `nic_rx`  — sysinfo's NIC byte counter delta (what the main widget shows)
//!   * `etw_rx`  — bytes from ETW recv events that *arrived* in this slot
//!   * `lag`     — min/max age of those events (now - event timestamp), in ms
//!
//! If `nic_rx` is smooth but `etw_rx` arrives in multi-second bursts, ETW
//! real-time delivery is batching and `lag` tells us how far behind the data is.
//!
//! Run elevated (ETW needs admin):
//!   cargo build --example rate_probe && target\debug\examples\rate_probe.exe [iface-substring]

use ferrisetw::parser::Parser;
use ferrisetw::provider::Provider;
use ferrisetw::schema_locator::SchemaLocator;
use ferrisetw::trace::UserTrace;
use ferrisetw::EventRecord;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::Networks;

const KERNEL_NETWORK_GUID: &str = "7DD42A49-5329-4832-8DFD-43D979153A88";
const RECV_IDS: [u16; 4] = [11, 27, 43, 59];

/// 100 ns ticks between the FILETIME epoch (1601) and the Unix epoch (1970).
const FILETIME_UNIX_DELTA: u64 = 11_644_473_600 * 10_000_000;

fn now_filetime() -> u64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    FILETIME_UNIX_DELTA + d.as_nanos() as u64 / 100
}

/// Bytes and event-age samples accumulated since the last drain.
#[derive(Default)]
struct Slot {
    bytes: u64,
    events: u64,
    lag_min_ms: i64,
    lag_max_ms: i64,
}

fn main() {
    let filter = std::env::args().nth(1).unwrap_or_default().to_lowercase();

    let slot: Arc<Mutex<Slot>> = Arc::new(Mutex::new(Slot::default()));
    let cb_slot = slot.clone();

    let provider = Provider::by_guid(KERNEL_NETWORK_GUID)
        .add_callback(move |record: &EventRecord, sl: &SchemaLocator| {
            if !RECV_IDS.contains(&record.event_id()) {
                return;
            }
            let Ok(schema) = sl.event_schema(record) else { return };
            let parser = Parser::create(record, &schema);
            let size: u32 = parser.try_parse("size").unwrap_or(0);
            if size == 0 {
                return;
            }
            let lag_ms =
                (now_filetime() as i64 - record.raw_timestamp()) / 10_000;

            let mut s = cb_slot.lock().unwrap();
            if s.events == 0 {
                s.lag_min_ms = lag_ms;
                s.lag_max_ms = lag_ms;
            } else {
                s.lag_min_ms = s.lag_min_ms.min(lag_ms);
                s.lag_max_ms = s.lag_max_ms.max(lag_ms);
            }
            s.bytes += size as u64;
            s.events += 1;
        })
        .build();

    let _trace = match UserTrace::new()
        .named("Trafmon-RateProbe".to_string())
        .enable(provider)
        .start_and_process()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ETW trace failed (run as Administrator): {e:?}");
            return;
        }
    };

    let mut networks = Networks::new_with_refreshed_list();
    networks.refresh(true);

    println!("interfaces: {:?}", networks.iter().map(|(n, _)| n).collect::<Vec<_>>());

    // Pick by user-supplied substring, else the busiest interface over a short
    // warm-up (a machine can have several up-but-idle adapters).
    let name = match networks
        .iter()
        .map(|(n, _)| n.clone())
        .find(|n| !filter.is_empty() && n.to_lowercase().contains(&filter))
    {
        Some(n) => n,
        None => {
            let before: Vec<(String, u64)> = networks
                .iter()
                .map(|(n, d)| (n.clone(), d.total_received()))
                .collect();
            println!("probing for the busiest interface (2 s)...");
            std::thread::sleep(Duration::from_secs(2));
            networks.refresh(true);
            let after: std::collections::HashMap<String, u64> = networks
                .iter()
                .map(|(n, d)| (n.clone(), d.total_received()))
                .collect();
            before
                .iter()
                .max_by_key(|(n, rx0)| {
                    after.get(n).copied().unwrap_or(*rx0).saturating_sub(*rx0)
                })
                .map(|(n, _)| n.clone())
                .expect("no interface")
        }
    };

    println!("watching: {name}   (Ctrl+C to stop)\n");
    println!("  t(s)   nic_rx(B)   etw_rx(B)  events  lag_min  lag_max");

    let started = Instant::now();
    let mut prev_rx = 0u64;
    let mut first = true;

    loop {
        std::thread::sleep(Duration::from_millis(200));

        networks.refresh(true);
        let rx = networks
            .iter()
            .find(|(n, _)| **n == name)
            .map(|(_, d)| d.total_received())
            .unwrap_or(0);
        let nic_delta = rx.saturating_sub(prev_rx);
        prev_rx = rx;

        let s = std::mem::take(&mut *slot.lock().unwrap());

        if !first {
            println!(
                "{:6.1} {:11} {:11} {:7} {:8} {:8}",
                started.elapsed().as_secs_f64(),
                nic_delta,
                s.bytes,
                s.events,
                if s.events > 0 { s.lag_min_ms.to_string() } else { "-".into() },
                if s.events > 0 { s.lag_max_ms.to_string() } else { "-".into() },
            );
        }
        first = false;
    }
}
