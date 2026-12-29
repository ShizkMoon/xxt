//! 进程指标注册：按数据目录关联计数器与运行状态分布。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

macro_rules! buckets {
    ($($label:literal => $value:literal),* $(,)?) => {
        &[$(($label, $value)),*]
    };
}

const LATENCY_BUCKETS: &[(&str, f64)] = buckets! {
    "0.005" => 0.005, "0.01" => 0.01, "0.025" => 0.025, "0.05" => 0.05,
    "0.1" => 0.1, "0.25" => 0.25, "0.5" => 0.5, "1" => 1.0,
    "2.5" => 2.5, "5" => 5.0, "10" => 10.0, "30" => 30.0,
};
const GATE_WAIT_BUCKETS: &[(&str, f64)] = buckets! {
    "0.1" => 0.1, "0.25" => 0.25, "0.5" => 0.5, "1" => 1.0, "2" => 2.0,
    "5" => 5.0, "10" => 10.0, "30" => 30.0, "60" => 60.0, "300" => 300.0, "1800" => 1800.0,
};

fn registry() -> &'static Mutex<BTreeMap<PathBuf, Weak<Metrics>>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Metrics>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn path_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register_metrics_for_path(path: &Path, metrics: &Arc<Metrics>) {
    let key = path_key(path);
    let mut map = lock(registry());
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(key, Arc::downgrade(metrics));
}

pub fn metrics_for_path(path: &Path) -> Option<Arc<Metrics>> {
    let key = path_key(path);
    let mut map = lock(registry());
    let weak = map.get(&key)?;
    let upgraded = weak.upgrade();
    if upgraded.is_none() {
        map.remove(&key);
    }
    upgraded
}

type Labels = Vec<(String, String)>;

struct HistogramData {
    buckets: Vec<u64>,
    sum: f64,
    count: u64,
}

impl HistogramData {
    fn new(bucket_count: usize) -> Self {
        Self {
            buckets: vec![0; bucket_count],
            sum: 0.0,
            count: 0,
        }
    }

    fn observe(&mut self, bounds: &[(&str, f64)], value: f64) {
        let value = if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        };
        for (index, (_, upper)) in bounds.iter().enumerate() {
            if value <= *upper {
                self.buckets[index] = self.buckets[index].saturating_add(1);
            }
        }
        self.sum += value;
        self.count = self.count.saturating_add(1);
    }
}

struct HistogramMetric {
    name: &'static str,
    help: &'static str,
    bounds: &'static [(&'static str, f64)],
    series: Mutex<BTreeMap<Labels, HistogramData>>,
}

impl HistogramMetric {
    fn new(name: &'static str, help: &'static str, bounds: &'static [(&'static str, f64)]) -> Self {
        Self {
            name,
            help,
            bounds,
            series: Mutex::new(BTreeMap::new()),
        }
    }

    fn observe(&self, labels: &[(&str, &str)], value: f64) {
        let mut series = lock(&self.series);
        let data = series
            .entry(label_key(labels))
            .or_insert_with(|| HistogramData::new(self.bounds.len()));
        data.observe(self.bounds, value);
    }

    fn render(&self, out: &mut String) {
        out.push_str(&format!("# HELP {} {}\n", self.name, self.help));
        out.push_str(&format!("# TYPE {} histogram\n", self.name));
        let series = lock(&self.series);
        for (labels, data) in series.iter() {
            let rendered = render_label_pairs(labels, None);
            for (index, (le, _)) in self.bounds.iter().enumerate() {
                let labels_with_le = render_label_pairs(labels, Some(("le", le)));
                let _ = writeln!(
                    out,
                    "{}_bucket{} {}",
                    self.name, labels_with_le, data.buckets[index]
                );
            }
            let inf_labels = render_label_pairs(labels, Some(("le", "+Inf")));
            let _ = writeln!(out, "{}_bucket{} {}", self.name, inf_labels, data.count);
            let _ = writeln!(
                out,
                "{}_sum{} {}",
                self.name,
                rendered,
                format_prom_float(data.sum)
            );
            let _ = writeln!(out, "{}_count{} {}", self.name, rendered, data.count);
        }
    }
}

struct CounterMetric {
    name: &'static str,
    help: &'static str,
    series: Mutex<BTreeMap<Labels, u64>>,
}

impl CounterMetric {
    fn new(name: &'static str, help: &'static str) -> Self {
        Self {
            name,
            help,
            series: Mutex::new(BTreeMap::new()),
        }
    }

    fn inc(&self, labels: &[(&str, &str)]) {
        let mut series = lock(&self.series);
        let count = series.entry(label_key(labels)).or_insert(0);
        *count = count.saturating_add(1);
    }

    fn render(&self, out: &mut String) {
        out.push_str(&format!("# HELP {} {}\n", self.name, self.help));
        out.push_str(&format!("# TYPE {} counter\n", self.name));
        let series = lock(&self.series);
        for (labels, count) in series.iter() {
            out.push_str(&format!(
                "{}{} {}\n",
                self.name,
                render_label_pairs(labels, None),
                count
            ));
        }
    }
}

fn label_key(labels: &[(&str, &str)]) -> Labels {
    labels
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

fn render_label_pairs(labels: &Labels, extra: Option<(&str, &str)>) -> String {
    let render = |name: &str, value: &str| format!("{name}=\"{}\"", escape_label_value(value));
    let mut rendered: Vec<String> = labels
        .iter()
        .map(|(name, value)| render(name, value))
        .collect();
    if let Some((name, value)) = extra {
        rendered.push(render(name, value));
    }
    if rendered.is_empty() {
        return String::new();
    }
    format!("{{{}}}", rendered.join(","))
}

fn escape_label_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

fn format_prom_float(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let text = format!("{value:.6}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunStateCounts {
    pub waiting: u64,
    pub running: u64,
    pub failed: u64,
    pub done: u64,
    pub dead: u64,
    pub cancelled: u64,
}

impl RunStateCounts {
    pub fn add(&mut self, state: &str, count: u64) {
        let slot = match state {
            "waiting" => &mut self.waiting,
            "running" => &mut self.running,
            "failed" => &mut self.failed,
            "done" => &mut self.done,
            "dead" => &mut self.dead,
            "cancelled" => &mut self.cancelled,
            _ => return,
        };
        *slot = slot.saturating_add(count);
    }

    fn entries(self) -> [(&'static str, u64); 6] {
        [
            ("waiting", self.waiting),
            ("running", self.running),
            ("failed", self.failed),
            ("done", self.done),
            ("dead", self.dead),
            ("cancelled", self.cancelled),
        ]
    }
}

pub struct Metrics {
    start: Instant,
    requests: AtomicU64,
    errors: AtomicU64,
    rate_limited: AtomicU64,
    commands: AtomicU64,
    active_connections: AtomicU64,
    outbox_retries: AtomicU64,
    run_lease_takeovers: AtomicU64,
    http_latency: HistogramMetric,
    http_requests: CounterMetric,
    gate_wait: HistogramMetric,
    gate_waits: CounterMetric,
    outbox_delivery: HistogramMetric,
    outbox_deliveries: CounterMetric,
    events_wait: HistogramMetric,
    events_waits: CounterMetric,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics")
            .field("start", &self.start)
            .field("requests", &self.requests)
            .field("errors", &self.errors)
            .finish_non_exhaustive()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

macro_rules! metric_line {
    ($out:expr; $kind:literal; $name:literal; $help:literal; $value:expr) => {
        let _ = writeln!(
            $out,
            "# HELP {} {}\n# TYPE {} {}\n{} {}",
            $name, $help, $name, $kind, $name, $value
        );
    };
}

macro_rules! hist {
    ($name:expr, $help:expr, $bounds:expr) => {
        HistogramMetric::new($name, $help, $bounds)
    };
}

macro_rules! counter {
    ($name:expr, $help:expr) => {
        CounterMetric::new($name, $help)
    };
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            rate_limited: AtomicU64::new(0),
            commands: AtomicU64::new(0),
            active_connections: AtomicU64::new(0),
            outbox_retries: AtomicU64::new(0),
            run_lease_takeovers: AtomicU64::new(0),
            http_latency: hist! { "xxt_http_request_duration_seconds", "HTTP request duration in seconds.", LATENCY_BUCKETS },
            http_requests: counter! { "xxt_http_requests_total", "HTTP requests by method, route class and status class." },
            gate_wait: hist! { "xxt_gate_wait_seconds", "Gate-required wait duration in seconds.", GATE_WAIT_BUCKETS },
            gate_waits: counter! { "xxt_gate_waits_total", "Gate wait events by reason." },
            outbox_delivery: hist! { "xxt_outbox_delivery_seconds", "Outbox delivery attempt duration in seconds.", LATENCY_BUCKETS },
            outbox_deliveries: counter! { "xxt_outbox_deliveries_total", "Outbox delivery attempts by outcome." },
            events_wait: hist! { "xxt_events_wait_seconds", "events.wait duration in seconds.", LATENCY_BUCKETS },
            events_waits: counter! { "xxt_events_waits_total", "events.wait completions by outcome." },
        }
    }

    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_errors(&self) {
        Self::bump(&self.errors);
    }

    pub fn inc_rate_limited(&self) {
        Self::bump(&self.rate_limited);
    }

    pub fn inc_command(&self) {
        Self::bump(&self.commands);
    }

    pub fn connection_opened(&self) {
        Self::bump(&self.active_connections);
    }

    pub fn connection_closed(&self) {
        self.active_connections.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn record_http_request(&self, method: &str, route: &str, status: u16, duration: Duration) {
        Self::bump(&self.requests);
        if status >= 400 {
            Self::bump(&self.errors);
        }
        let method = match method {
            "GET" => "GET",
            "POST" => "POST",
            "PUT" => "PUT",
            "DELETE" => "DELETE",
            _ => "OTHER",
        };
        let status_class = match status {
            100..=199 => "1xx",
            200..=299 => "2xx",
            300..=399 => "3xx",
            400..=499 => "4xx",
            _ => "5xx",
        };
        let labels = [
            ("method", method),
            ("route", route),
            ("status_class", status_class),
        ];
        self.http_latency.observe(&labels, duration.as_secs_f64());
        self.http_requests.inc(&labels);
    }

    pub fn record_gate_wait(&self, reason: &'static str, wait_secs: f64) {
        let labels = [("reason", reason)];
        self.gate_wait.observe(&labels, wait_secs);
        self.gate_waits.inc(&labels);
    }

    pub fn record_outbox_delivery(&self, outcome: &'static str, duration_secs: f64) {
        let labels = [("outcome", outcome)];
        self.outbox_delivery.observe(&labels, duration_secs);
        self.outbox_deliveries.inc(&labels);
        if outcome == "retry" {
            Self::bump(&self.outbox_retries);
        }
    }

    pub fn record_events_wait(&self, outcome: &'static str, duration_secs: f64) {
        let labels = [("outcome", outcome)];
        self.events_wait.observe(&labels, duration_secs);
        self.events_waits.inc(&labels);
    }

    pub fn inc_run_lease_takeover(&self) {
        Self::bump(&self.run_lease_takeovers);
    }

    pub fn render(&self, ready: bool, runs: &RunStateCounts) -> String {
        use std::sync::atomic::Ordering::Relaxed;
        let uptime = self.start.elapsed().as_secs();
        let ready_value = u8::from(ready);
        let mut out = String::new();
        metric_line!(out; "gauge"; "xxt_uptime_seconds"; "Process uptime in seconds."; uptime);
        metric_line!(out; "gauge"; "xxt_ready"; "Whether serve startup self-check completed."; ready_value);
        metric_line!(out; "counter"; "xxt_requests_total"; "HTTP requests handled."; self.requests.load(Relaxed));
        metric_line!(out; "counter"; "xxt_errors_total"; "HTTP responses with 4xx/5xx status."; self.errors.load(Relaxed));
        metric_line!(out; "counter"; "xxt_rate_limited_total"; "Requests rejected by per-key token bucket."; self.rate_limited.load(Relaxed));
        metric_line!(out; "counter"; "xxt_commands_total"; "POST /v1/commands invocations."; self.commands.load(Relaxed));
        metric_line!(out; "gauge"; "xxt_active_connections"; "Active HTTP connections."; self.active_connections.load(Relaxed));
        self.http_latency.render(&mut out);
        self.http_requests.render(&mut out);
        self.gate_wait.render(&mut out);
        self.gate_waits.render(&mut out);
        metric_line!(out; "counter"; "xxt_outbox_retries_total"; "Outbox delivery failures scheduled for retry."; self.outbox_retries.load(Relaxed));
        self.outbox_delivery.render(&mut out);
        self.outbox_deliveries.render(&mut out);
        self.events_wait.render(&mut out);
        self.events_waits.render(&mut out);
        metric_line!(out; "counter"; "xxt_run_lease_takeovers_total"; "Expired run leases taken over."; self.run_lease_takeovers.load(Relaxed));
        let _ = writeln!(
            out,
            "# HELP xxt_runs Current number of runs by state.\n# TYPE xxt_runs gauge"
        );
        for (state, count) in runs.entries() {
            let _ = writeln!(out, "xxt_runs{{state=\"{state}\"}} {count}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn histogram_renders_cumulative_buckets_sum_and_count() {
        let metrics = Metrics::new();
        metrics.record_http_request("GET", "healthz", 200, Duration::from_millis(20));
        metrics.record_http_request("GET", "healthz", 500, Duration::from_millis(300));
        let mut runs = RunStateCounts::default();
        runs.add("waiting", 2);
        let text = metrics.render(true, &runs);
        for expected in [
            "# TYPE xxt_http_request_duration_seconds histogram",
            "xxt_http_request_duration_seconds_bucket{method=\"GET\",route=\"healthz\",status_class=\"2xx\",le=\"0.025\"} 1",
            "xxt_http_request_duration_seconds_bucket{method=\"GET\",route=\"healthz\",status_class=\"2xx\",le=\"+Inf\"} 1",
            "xxt_http_request_duration_seconds_count{method=\"GET\",route=\"healthz\",status_class=\"2xx\"} 1",
            "xxt_http_requests_total{method=\"GET\",route=\"healthz\",status_class=\"5xx\"} 1",
            "xxt_runs{state=\"waiting\"} 2",
            "xxt_runs{state=\"running\"} 0",
        ] {
            assert!(text.contains(expected), "缺少 {expected}");
        }
    }
    #[test]
    fn registry_returns_same_instance_and_prunes_dead_weak() {
        let dir = std::env::temp_dir().join(format!(
            "xxt-metrics-registry-{}-{}",
            std::process::id(),
            crate::kernel::random_hex(4)
        ));
        let path = dir.join("xxt.db");
        let metrics = Arc::new(Metrics::new());
        register_metrics_for_path(&path, &metrics);
        let looked = metrics_for_path(&path).expect("registered");
        assert!(Arc::ptr_eq(&metrics, &looked));
        drop(looked);
        drop(metrics);
        assert!(metrics_for_path(&path).is_none());
    }
}
