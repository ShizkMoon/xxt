//! 进程内 Prometheus 指标服务：无外部依赖，标签基数固定。
//!
//! 指标实例按数据库路径注册（[`register_metrics_for_path`]），内核各写路径只需
//! [`metrics_for_path`] 取回同一实例；HTTP 入口直接持有同一 `Arc`。这样不同数据目录 /
//! 集成测试之间互不串数据，而未注册路径返回 `None`（记录端静默跳过）。
//! 任何标签都不包含 profile id、run id、手机号、路径或密钥。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// HTTP / outbox / events 等待的通用延迟桶（秒）。
const LATENCY_BUCKETS: &[(&str, f64)] = &[
    ("0.005", 0.005),
    ("0.01", 0.01),
    ("0.025", 0.025),
    ("0.05", 0.05),
    ("0.1", 0.1),
    ("0.25", 0.25),
    ("0.5", 0.5),
    ("1", 1.0),
    ("2.5", 2.5),
    ("5", 5.0),
    ("10", 10.0),
    ("30", 30.0),
];
/// Gate 等待秒数桶：覆盖秒级到 30 分钟退避。
const GATE_WAIT_BUCKETS: &[(&str, f64)] = &[
    ("0.1", 0.1),
    ("0.25", 0.25),
    ("0.5", 0.5),
    ("1", 1.0),
    ("2", 2.0),
    ("5", 5.0),
    ("10", 10.0),
    ("30", 30.0),
    ("60", 60.0),
    ("300", 300.0),
    ("1800", 1800.0),
];

/// 按数据库路径索引的进程内指标注册表（弱引用，实例释放后自动失效）。
fn registry() -> &'static Mutex<BTreeMap<PathBuf, Weak<Metrics>>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Metrics>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn path_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 将一个指标实例登记到数据库路径（后登记的覆盖同名路径）。
pub fn register_metrics_for_path(path: &Path, metrics: &Arc<Metrics>) {
    let key = path_key(path);
    let mut map = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(key, Arc::downgrade(metrics));
}

/// 取该数据库路径对应的共享指标实例；未登记或已释放时返回 `None`。
pub fn metrics_for_path(path: &Path) -> Option<Arc<Metrics>> {
    let key = path_key(path);
    let mut map = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        let key: Labels = labels
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        let mut series = self
            .series
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = series
            .entry(key)
            .or_insert_with(|| HistogramData::new(self.bounds.len()));
        data.observe(self.bounds, value);
    }

    fn render(&self, out: &mut String) {
        out.push_str(&format!("# HELP {} {}\n", self.name, self.help));
        out.push_str(&format!("# TYPE {} histogram\n", self.name));
        let series = self
            .series
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (labels, data) in series.iter() {
            let rendered = render_label_pairs(labels, None);
            for (index, (le, _)) in self.bounds.iter().enumerate() {
                let labels_with_le = render_label_pairs(labels, Some(("le", le)));
                out.push_str(&format!(
                    "{}_bucket{} {}\n",
                    self.name, labels_with_le, data.buckets[index]
                ));
            }
            let inf_labels = render_label_pairs(labels, Some(("le", "+Inf")));
            out.push_str(&format!(
                "{}_bucket{} {}\n",
                self.name, inf_labels, data.count
            ));
            out.push_str(&format!(
                "{}_sum{} {}\n",
                self.name,
                rendered,
                format_prom_float(data.sum)
            ));
            out.push_str(&format!("{}_count{} {}\n", self.name, rendered, data.count));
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
        let key: Labels = labels
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        let mut series = self
            .series
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = series.entry(key).or_insert(0);
        *count = count.saturating_add(1);
    }

    fn render(&self, out: &mut String) {
        out.push_str(&format!("# HELP {} {}\n", self.name, self.help));
        out.push_str(&format!("# TYPE {} counter\n", self.name));
        let series = self
            .series
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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

fn render_label_pairs(labels: &Labels, extra: Option<(&str, &str)>) -> String {
    let mut pairs: Vec<(&str, &str)> = labels
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    if let Some((name, value)) = extra {
        pairs.push((name, value));
    }
    if pairs.is_empty() {
        return String::new();
    }
    let rendered: Vec<String> = pairs
        .into_iter()
        .map(|(name, value)| format!("{}=\"{}\"", name, escape_label_value(value)))
        .collect();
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
    let mut text = format!("{value:.6}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text.is_empty() || text == "-0" {
        "0".to_string()
    } else {
        text
    }
}

/// 一次性 scrape 的 runs 状态计数。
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

/// 进程内共享指标：旧的固定计数器 + 新增直方图 / 低基数标签计数器。
pub struct Metrics {
    start: Instant,
    requests: std::sync::atomic::AtomicU64,
    errors: std::sync::atomic::AtomicU64,
    rate_limited: std::sync::atomic::AtomicU64,
    commands: std::sync::atomic::AtomicU64,
    active_connections: std::sync::atomic::AtomicU64,
    outbox_retries: std::sync::atomic::AtomicU64,
    run_lease_takeovers: std::sync::atomic::AtomicU64,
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

impl Metrics {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            requests: std::sync::atomic::AtomicU64::new(0),
            errors: std::sync::atomic::AtomicU64::new(0),
            rate_limited: std::sync::atomic::AtomicU64::new(0),
            commands: std::sync::atomic::AtomicU64::new(0),
            active_connections: std::sync::atomic::AtomicU64::new(0),
            outbox_retries: std::sync::atomic::AtomicU64::new(0),
            run_lease_takeovers: std::sync::atomic::AtomicU64::new(0),
            http_latency: HistogramMetric::new(
                "xxt_http_request_duration_seconds",
                "HTTP request duration in seconds.",
                LATENCY_BUCKETS,
            ),
            http_requests: CounterMetric::new(
                "xxt_http_requests_total",
                "HTTP requests by method, route class and status class.",
            ),
            gate_wait: HistogramMetric::new(
                "xxt_gate_wait_seconds",
                "Gate-required wait duration in seconds.",
                GATE_WAIT_BUCKETS,
            ),
            gate_waits: CounterMetric::new("xxt_gate_waits_total", "Gate wait events by reason."),
            outbox_delivery: HistogramMetric::new(
                "xxt_outbox_delivery_seconds",
                "Outbox delivery attempt duration in seconds.",
                LATENCY_BUCKETS,
            ),
            outbox_deliveries: CounterMetric::new(
                "xxt_outbox_deliveries_total",
                "Outbox delivery attempts by outcome.",
            ),
            events_wait: HistogramMetric::new(
                "xxt_events_wait_seconds",
                "events.wait duration in seconds.",
                LATENCY_BUCKETS,
            ),
            events_waits: CounterMetric::new(
                "xxt_events_waits_total",
                "events.wait completions by outcome.",
            ),
        }
    }

    fn bump(counter: &std::sync::atomic::AtomicU64) {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
        self.active_connections
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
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

    /// 渲染 Prometheus 文本格式；`runs` 是 scrape 时读取的 runs 状态计数。
    pub fn render(&self, ready: bool, runs: &RunStateCounts) -> String {
        use std::sync::atomic::Ordering::Relaxed;
        let uptime = self.start.elapsed().as_secs();
        let ready_value = u8::from(ready);
        let mut out = String::new();
        out.push_str(&format!(
            "# HELP xxt_uptime_seconds Process uptime in seconds.\n\
             # TYPE xxt_uptime_seconds gauge\n\
             xxt_uptime_seconds {uptime}\n\
             # HELP xxt_ready Whether serve startup self-check completed.\n\
             # TYPE xxt_ready gauge\n\
             xxt_ready {ready_value}\n\
             # HELP xxt_requests_total HTTP requests handled.\n\
             # TYPE xxt_requests_total counter\n\
             xxt_requests_total {}\n\
             # HELP xxt_errors_total HTTP responses with 4xx/5xx status.\n\
             # TYPE xxt_errors_total counter\n\
             xxt_errors_total {}\n\
             # HELP xxt_rate_limited_total Requests rejected by per-key token bucket.\n\
             # TYPE xxt_rate_limited_total counter\n\
             xxt_rate_limited_total {}\n\
             # HELP xxt_commands_total POST /v1/commands invocations.\n\
             # TYPE xxt_commands_total counter\n\
             xxt_commands_total {}\n\
             # HELP xxt_active_connections Active HTTP connections.\n\
             # TYPE xxt_active_connections gauge\n\
             xxt_active_connections {}\n",
            self.requests.load(Relaxed),
            self.errors.load(Relaxed),
            self.rate_limited.load(Relaxed),
            self.commands.load(Relaxed),
            self.active_connections.load(Relaxed),
        ));
        self.http_latency.render(&mut out);
        self.http_requests.render(&mut out);
        self.gate_wait.render(&mut out);
        self.gate_waits.render(&mut out);
        out.push_str(
            "# HELP xxt_outbox_retries_total Outbox delivery failures scheduled for retry.\n\
             # TYPE xxt_outbox_retries_total counter\n",
        );
        out.push_str(&format!(
            "xxt_outbox_retries_total {}\n",
            self.outbox_retries.load(Relaxed)
        ));
        self.outbox_delivery.render(&mut out);
        self.outbox_deliveries.render(&mut out);
        self.events_wait.render(&mut out);
        self.events_waits.render(&mut out);
        out.push_str(
            "# HELP xxt_run_lease_takeovers_total Expired run leases taken over.\n\
             # TYPE xxt_run_lease_takeovers_total counter\n",
        );
        out.push_str(&format!(
            "xxt_run_lease_takeovers_total {}\n",
            self.run_lease_takeovers.load(Relaxed)
        ));
        out.push_str(
            "# HELP xxt_runs Current number of runs by state.\n\
             # TYPE xxt_runs gauge\n",
        );
        for (state, count) in runs.entries() {
            out.push_str(&format!("xxt_runs{{state=\"{state}\"}} {count}\n"));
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
        assert!(text.contains("# TYPE xxt_http_request_duration_seconds histogram"));
        assert!(text.contains(
            "xxt_http_request_duration_seconds_bucket{method=\"GET\",route=\"healthz\",status_class=\"2xx\",le=\"0.025\"} 1"
        ));
        assert!(text.contains(
            "xxt_http_request_duration_seconds_bucket{method=\"GET\",route=\"healthz\",status_class=\"2xx\",le=\"+Inf\"} 1"
        ));
        assert!(text.contains(
            "xxt_http_request_duration_seconds_count{method=\"GET\",route=\"healthz\",status_class=\"2xx\"} 1"
        ));
        assert!(text.contains(
            "xxt_http_requests_total{method=\"GET\",route=\"healthz\",status_class=\"5xx\"} 1"
        ));
        assert!(text.contains("xxt_runs{state=\"waiting\"} 2"));
        assert!(text.contains("xxt_runs{state=\"running\"} 0"));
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
