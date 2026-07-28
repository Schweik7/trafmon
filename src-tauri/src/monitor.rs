use crate::netproc::{self, NetProc};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use sysinfo::{Networks, Pid, ProcessesToUpdate, System};

const WIFI_KEYWORDS: [&str; 5] = ["wi-fi", "wifi", "wlan", "wireless", "wi_fi"];
const LOOPBACK_NAMES: [&str; 2] = ["lo", "Loopback Pseudo-Interface 1"];

// ETW heartbeat: after long uptimes Microsoft-Windows-Kernel-Network sometimes
// stops emitting events while the kernel counters keep moving. Watch the event
// rate against sysinfo throughput, and rebuild the session when starved.
const ETW_STARVE_BYTES_PER_SEC: u64 = 10_000;
const ETW_STARVE_SAMPLES: u32 = 5;
const ETW_WARMUP: Duration = Duration::from_secs(5);
const ETW_REBUILD_COOLDOWN: Duration = Duration::from_secs(30);

/// How far behind real time the per-process rate window sits, giving ETW's
/// batched delivery time to land. `examples/rate_probe.rs` measured one flush
/// per second carrying events up to ~1.01 s old; 1.25 s leaves headroom without
/// making the popup feel stale.
const DELIVERY_LAG_MS: u64 = 1250;

/// Averaging window for per-process rates. One second matches what the widget
/// shows and is long enough that a single large RSC-coalesced event (~17 KB)
/// doesn't dominate.
const RATE_WINDOW_MS: u64 = 1000;

#[derive(Serialize, Clone)]
pub struct NetStats {
    pub interface: String,
    pub upload_bps: u64,
    pub download_bps: u64,
    pub interfaces: Vec<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct NetProcEntry {
    pub name: String,
    pub up_bps: u64,
    pub down_bps: u64,
}

#[derive(Serialize, Clone)]
pub struct NetProcInfo {
    pub available: bool,
    pub interface: String,
    pub procs: Vec<NetProcEntry>,
}

pub struct MonitorState {
    system: System,
    networks: Networks,
    selected_iface: String,
    prev_rx: HashMap<String, u64>,
    prev_tx: HashMap<String, u64>,
    netproc: NetProc,
    last_net_sample: Instant,
    /// Whether per-process rates include traffic that never left the machine.
    /// Off by default: the popup is headed by the selected NIC, and counting
    /// loopback bills a proxied download to both the app and the proxy.
    include_loopback: bool,
    /// Combined up + down bps on the selected interface, captured by the most
    /// recent `refresh_net`. Used by the ETW heartbeat to decide whether
    /// "no events" means the network is idle or the trace has died.
    last_iface_bps: u64,
    netproc_started_at: Instant,
    last_etw_restart: Instant,
    prev_events_seen: u64,
    consec_starved: u32,
}

impl MonitorState {
    pub fn new() -> Self {
        let mut networks = Networks::new_with_refreshed_list();
        networks.refresh(true);

        let names: Vec<String> = networks.iter().map(|(n, _)| n.clone()).collect();
        let selected = pick_default_iface(&names).unwrap_or_default();

        let mut prev_rx = HashMap::new();
        let mut prev_tx = HashMap::new();
        for (name, data) in networks.iter() {
            prev_rx.insert(name.clone(), data.total_received());
            prev_tx.insert(name.clone(), data.total_transmitted());
        }

        let now = Instant::now();
        Self {
            system: System::new(),
            networks,
            selected_iface: selected,
            prev_rx,
            prev_tx,
            netproc: netproc::start(),
            last_net_sample: now,
            include_loopback: false,
            last_iface_bps: 0,
            netproc_started_at: now,
            last_etw_restart: now,
            prev_events_seen: 0,
            consec_starved: 0,
        }
    }

    pub fn refresh_net(&mut self) -> NetStats {
        self.networks.refresh(true);

        // Normalise the counter delta by the interval actually elapsed. The
        // sampler aims for one second, but a slow process scan can stretch it,
        // and a raw byte delta would then read as a spike.
        let now = Instant::now();
        let dt = (now - self.last_net_sample).as_secs_f64().max(0.2);
        self.last_net_sample = now;

        let interfaces: Vec<String> = self.networks.iter().map(|(n, _)| n.clone()).collect();

        let (upload_bps, download_bps) = self
            .networks
            .iter()
            .find(|(name, _)| *name == &self.selected_iface)
            .map(|(name, data)| {
                let rx = data.total_received();
                let tx = data.total_transmitted();
                let up = bps_delta(*self.prev_tx.get(name).unwrap_or(&tx), tx);
                let down = bps_delta(*self.prev_rx.get(name).unwrap_or(&rx), rx);
                self.prev_rx.insert(name.clone(), rx);
                self.prev_tx.insert(name.clone(), tx);
                (per_sec(up, dt), per_sec(down, dt))
            })
            .unwrap_or((0, 0));

        self.last_iface_bps = upload_bps.saturating_add(download_bps);

        NetStats {
            interface: self.selected_iface.clone(),
            upload_bps,
            download_bps,
            interfaces,
        }
    }

    pub fn refresh_net_processes(&mut self) -> NetProcInfo {
        // ETW heartbeat: if the trace died (sysinfo sees traffic but the
        // callback never fires), tear it down and start a new one. Cooldown
        // prevents bouncing during legitimate idle periods.
        self.maybe_rebuild_etw();

        if !self.netproc.available() {
            return NetProcInfo {
                available: false,
                interface: self.selected_iface.clone(),
                procs: Vec::new(),
            };
        }

        // Refresh the live PID set *before* reading the rings, and prune with
        // it first. The ring map would otherwise grow with every transient
        // process that ever sent a packet; after long uptime the per-sample
        // sweep got slow enough — while holding the ring mutex — to back up
        // the IPC pipeline and starve the ETW callback (visible as a frozen
        // tooltip on hover). Pruning first keeps the lock-held work bounded.
        self.system
            .refresh_processes(ProcessesToUpdate::All, true);
        let live: HashSet<u32> = self.system.processes().keys().map(|p| p.as_u32()).collect();
        self.netproc.retain_pids(&live);

        // Sum a fixed window of wall-clock time, held back far enough that
        // ETW has delivered it. Because bytes are bucketed by event timestamp,
        // this window covers the same real second no matter when the batch
        // carrying it happened to arrive.
        let window = RATE_WINDOW_MS / netproc::BUCKET_MS;
        let to = netproc::now_bucket().saturating_sub(DELIVERY_LAG_MS / netproc::BUCKET_MS);
        let totals =
            self.netproc
                .totals_in(to.saturating_sub(window), to, self.include_loopback);
        let dt = (window * netproc::BUCKET_MS) as f64 / 1000.0;

        let mut entries: Vec<NetProcEntry> = Vec::new();
        for (&pid, &(sent, recv)) in &totals {
            let up = per_sec(sent, dt);
            let down = per_sec(recv, dt);
            if up == 0 && down == 0 {
                continue;
            }
            let name = self
                .system
                .process(Pid::from_u32(pid))
                .map(|p| p.name().to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("PID {pid}"));
            entries.push(NetProcEntry { name, up_bps: up, down_bps: down });
        }

        NetProcInfo {
            available: true,
            interface: self.selected_iface.clone(),
            procs: top_net_procs(entries, 5),
        }
    }

    /// Tear down and restart the ETW trace if it has gone quiet despite real
    /// traffic. Called once per `refresh_net_processes`.
    fn maybe_rebuild_etw(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.netproc_started_at) < ETW_WARMUP {
            return;
        }

        let events = self.netproc.events_seen();
        let new_events = events.saturating_sub(self.prev_events_seen);
        self.prev_events_seen = events;

        let starved = self.netproc.available()
            && new_events == 0
            && self.last_iface_bps >= ETW_STARVE_BYTES_PER_SEC;
        if starved {
            self.consec_starved += 1;
        } else {
            self.consec_starved = 0;
        }

        if self.consec_starved >= ETW_STARVE_SAMPLES
            && now.duration_since(self.last_etw_restart) > ETW_REBUILD_COOLDOWN
        {
            eprintln!(
                "[trafmon] ETW session starved ({} s of traffic, 0 events); rebuilding",
                self.consec_starved
            );
            self.netproc.shutdown();
            self.netproc = netproc::start();
            self.netproc_started_at = now;
            self.last_etw_restart = now;
            self.prev_events_seen = 0;
            self.consec_starved = 0;
        }
    }

    pub fn set_interface(&mut self, name: String) {
        self.selected_iface = name;
    }

    pub fn set_include_loopback(&mut self, include: bool) {
        self.include_loopback = include;
    }

    pub fn interface_list(&self) -> Vec<String> {
        self.networks.iter().map(|(n, _)| n.clone()).collect()
    }

    pub fn current_interface(&self) -> String {
        self.selected_iface.clone()
    }
}

// ── Pure helpers (unit-tested below) ──

/// Bytes transferred since last sample. `saturating_sub` guards counter resets.
fn bps_delta(prev: u64, current: u64) -> u64 {
    current.saturating_sub(prev)
}

/// Turn a byte delta observed over `dt` seconds into bytes per second.
fn per_sec(bytes: u64, dt: f64) -> u64 {
    (bytes as f64 / dt).round() as u64
}

/// Pick the default interface: prefer Wi-Fi, then first non-loopback, then first.
fn pick_default_iface(names: &[String]) -> Option<String> {
    if let Some(n) = names.iter().find(|n| {
        let lower = n.to_lowercase();
        WIFI_KEYWORDS.iter().any(|kw| lower.contains(kw))
    }) {
        return Some(n.clone());
    }
    if let Some(n) = names.iter().find(|n| !LOOPBACK_NAMES.contains(&n.as_str())) {
        return Some(n.clone());
    }
    names.first().cloned()
}

/// Sort by combined throughput descending and keep the top `n`.
fn top_net_procs(mut entries: Vec<NetProcEntry>, n: usize) -> Vec<NetProcEntry> {
    entries.sort_by_key(|e| Reverse(e.up_bps + e.down_bps));
    entries.truncate(n);
    entries
}

pub type SharedState = Mutex<MonitorState>;

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[test]
    fn bps_delta_normal() {
        assert_eq!(bps_delta(1000, 1500), 500);
    }

    #[test]
    fn bps_delta_handles_counter_reset() {
        assert_eq!(bps_delta(2000, 100), 0);
    }

    #[test]
    fn per_sec_normalises_the_interval() {
        assert_eq!(per_sec(1000, 1.0), 1000);
        // A stretched sample must not read as a spike.
        assert_eq!(per_sec(2000, 2.0), 1000);
        // Nor a short one as a burst.
        assert_eq!(per_sec(500, 0.5), 1000);
    }

    #[test]
    fn picks_wifi_interface() {
        let names = vec![s("Ethernet"), s("Wi-Fi"), s("lo")];
        assert_eq!(pick_default_iface(&names), Some(s("Wi-Fi")));
    }

    #[test]
    fn picks_wifi_case_insensitive_and_variants() {
        let names = vec![s("eth0"), s("WLAN-Adapter")];
        assert_eq!(pick_default_iface(&names), Some(s("WLAN-Adapter")));
    }

    #[test]
    fn falls_back_to_first_non_loopback() {
        let names = vec![s("lo"), s("Ethernet0")];
        assert_eq!(pick_default_iface(&names), Some(s("Ethernet0")));
    }

    #[test]
    fn falls_back_to_first_when_only_loopback() {
        let names = vec![s("lo")];
        assert_eq!(pick_default_iface(&names), Some(s("lo")));
    }

    #[test]
    fn empty_interface_list_returns_none() {
        assert_eq!(pick_default_iface(&[]), None);
    }

    #[test]
    fn top_net_procs_sorts_by_total_and_truncates() {
        let entries = vec![
            NetProcEntry { name: s("a"), up_bps: 10, down_bps: 0 },
            NetProcEntry { name: s("b"), up_bps: 0, down_bps: 500 },
            NetProcEntry { name: s("c"), up_bps: 100, down_bps: 100 },
        ];
        let top = top_net_procs(entries, 2);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].name, "b"); // 500 total
        assert_eq!(top[1].name, "c"); // 200 total
    }

    #[test]
    fn top_net_procs_handles_fewer_than_n() {
        let entries = vec![NetProcEntry { name: s("x"), up_bps: 1, down_bps: 1 }];
        assert_eq!(top_net_procs(entries, 5).len(), 1);
    }
}
