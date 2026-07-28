//! Diagnostic: can Kernel-Network events tell loopback traffic apart?
//!
//! Per-process rates currently count every interface, so a download through a
//! local proxy is billed twice — once to the app (talking to 127.0.0.1) and
//! once to the proxy (talking to the internet). This checks whether the
//! `saddr`/`daddr` fields parse, and how much of the traffic they classify as
//! loopback.
//!
//! Run elevated:  cargo run --example addr_probe

use ferrisetw::parser::Parser;
use ferrisetw::provider::Provider;
use ferrisetw::schema_locator::SchemaLocator;
use ferrisetw::trace::UserTrace;
use ferrisetw::EventRecord;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const KERNEL_NETWORK_GUID: &str = "7DD42A49-5329-4832-8DFD-43D979153A88";
const SEND_IDS: [u16; 4] = [10, 26, 42, 58];
const RECV_IDS: [u16; 4] = [11, 27, 43, 59];

#[derive(Default)]
struct Stats {
    loopback_bytes: u64,
    external_bytes: u64,
    unparsed_bytes: u64,
    unparsed_events: u64,
    /// A few example rows, to eyeball what the fields actually contain.
    samples: Vec<String>,
}

fn main() {
    let stats = Arc::new(Mutex::new(Stats::default()));
    let total_events = Arc::new(AtomicU64::new(0));

    let cb_stats = stats.clone();
    let cb_events = total_events.clone();

    let provider = Provider::by_guid(KERNEL_NETWORK_GUID)
        .add_callback(move |record: &EventRecord, sl: &SchemaLocator| {
            let id = record.event_id();
            let is_send = SEND_IDS.contains(&id);
            if !is_send && !RECV_IDS.contains(&id) {
                return;
            }
            let Ok(schema) = sl.event_schema(record) else { return };
            let parser = Parser::create(record, &schema);
            let size: u32 = parser.try_parse("size").unwrap_or(0);
            if size == 0 {
                return;
            }
            cb_events.fetch_add(1, Ordering::Relaxed);

            let saddr: Result<IpAddr, _> = parser.try_parse("saddr");
            let daddr: Result<IpAddr, _> = parser.try_parse("daddr");

            let mut s = cb_stats.lock().unwrap();
            match (saddr, daddr) {
                (Ok(sa), Ok(da)) => {
                    if s.samples.len() < 12 {
                        s.samples.push(format!(
                            "  id={id:<3} {:<6} {sa} -> {da}  {size} B",
                            if is_send { "send" } else { "recv" }
                        ));
                    }
                    // Either endpoint being loopback means it never touched a NIC.
                    if sa.is_loopback() || da.is_loopback() {
                        s.loopback_bytes += size as u64;
                    } else {
                        s.external_bytes += size as u64;
                    }
                }
                _ => {
                    if s.samples.len() < 12 {
                        s.samples.push(format!("  id={id:<3} <addr fields did not parse>"));
                    }
                    s.unparsed_bytes += size as u64;
                    s.unparsed_events += 1;
                }
            }
        })
        .build();

    let _trace = match UserTrace::new()
        .named("Trafmon-AddrProbe".to_string())
        .enable(provider)
        .start_and_process()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ETW trace failed (run as Administrator): {e:?}");
            return;
        }
    };

    for i in 1..=12 {
        std::thread::sleep(Duration::from_secs(1));
        let s = stats.lock().unwrap();
        let classified = s.loopback_bytes + s.external_bytes;
        println!(
            "t={i:<3} events={:<6} loopback={:<12} external={:<12} unparsed={} ({} events)",
            total_events.load(Ordering::Relaxed),
            s.loopback_bytes,
            s.external_bytes,
            s.unparsed_bytes,
            s.unparsed_events,
        );
        if i == 12 {
            println!("\nclassified {classified} B; samples:");
            for line in &s.samples {
                println!("{line}");
            }
        }
    }
}
