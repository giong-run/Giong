//! Metrics for Prometheus, Grafana and any other scraper, in the
//! [OpenMetrics 1.0](https://prometheus.io/docs/specs/om/open_metrics_spec/)
//! text format.
//!
//! A [`Registry`] holds the program's own counters, gauges and histograms,
//! and, with [`Registry::with_runtime`], the runtime's: each worker's
//! counters (read with [`Handle::pulse`](crate::Handle::pulse), so a stuck
//! worker still reports and none is disturbed) and the process's CPU time,
//! memory, threads and open descriptors (Linux). [`Registry::encode`] writes
//! all of it as OpenMetrics text, which a `/metrics` route serves:
//! `giong-web` has the route and a middleware that times every request.
//!
//! Nothing here runs or costs anything until a program makes a registry.
//!
//! ```
//! use giong::metrics::Registry;
//!
//! let registry = Registry::new();
//! let orders = registry.counter("orders_created_total", "Orders created.", &[]);
//! let emails = registry.counter("emails_sent_total", "Emails sent.", &[("kind", "welcome")]);
//! orders.inc();
//! emails.add(2);
//! let text = registry.encode();
//! assert!(text.contains("orders_created_total 1\n"));
//! assert!(text.contains("emails_sent_total{kind=\"welcome\"} 2\n"));
//! assert!(text.ends_with("# EOF\n"));
//! ```
//!
//! # Cost
//!
//! A [`Counter`] or a [`Histogram`] keeps one set of cells per CPU, made the
//! first time a thread on that CPU's slot writes to it, each on cache lines
//! of its own: workers never write to the same line, so counting from every
//! worker at once costs what counting on one does, an uncontended atomic
//! add (a few nanoseconds). Reading sums the cells. A [`Gauge`] is one
//! atomic value: it is for numbers set from one place, such as a queue's
//! length.
//!
//! # Names
//!
//! Names follow Prometheus: letters, digits, `_` and `:`, not starting with
//! a digit; label names the same without `:`, and not starting with `__`.
//! A counter's name may end in `_total` or not; it is exported with it. A
//! name that breaks these rules, a family asked for again with another type,
//! other label names or other buckets, or a name the runtime's families use
//! (`giong_worker_*`, `process_*`) is a mistake in the program: it panics
//! with `GIONG-E0300`.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::error::{Code, Error};
use crate::observe::WorkerState;
use crate::Handle;

/// The bucket bounds, in seconds, that OpenTelemetry advises for
/// `http.server.request.duration`: 5 ms to 10 s.
pub const HTTP_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// The most buckets a histogram takes. Each costs 8 bytes per CPU slot
/// written to, and a line per series in every scrape.
const MAX_BUCKETS: usize = 64;

/// The most cell slots a counter or histogram has: one per CPU, up to this.
const MAX_SLOTS: usize = 256;

/// The output format of [`Registry::encode_as`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Format {
    /// OpenMetrics 1.0 text, content type
    /// `application/openmetrics-text; version=1.0.0; charset=utf-8`.
    OpenMetrics,
    /// Prometheus' older text format 0.0.4, content type
    /// `text/plain; version=0.0.4; charset=utf-8`, for scrapers that do not
    /// ask for OpenMetrics.
    Prometheus,
}

impl Format {
    /// The `Content-Type` of an answer in this format.
    pub fn content_type(self) -> &'static str {
        match self {
            Format::OpenMetrics => "application/openmetrics-text; version=1.0.0; charset=utf-8",
            Format::Prometheus => "text/plain; version=0.0.4; charset=utf-8",
        }
    }

    /// The format a scraper asks for in its `Accept` header: OpenMetrics if
    /// it names `application/openmetrics-text`, the older text format
    /// otherwise (or without the header).
    pub fn from_accept(accept: Option<&str>) -> Format {
        match accept {
            Some(a) if a.contains("application/openmetrics-text") => Format::OpenMetrics,
            _ => Format::Prometheus,
        }
    }
}

/// A set of metrics, written out by [`encode`](Self::encode).
///
/// Cheap to clone and shared between threads: make one before the runtime
/// starts and give each worker a clone, so that every worker counts into
/// the same metrics.
#[derive(Clone, Default)]
pub struct Registry {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    families: Mutex<Vec<Family>>,
    runtime: OnceLock<Handle>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Counter => "counter",
            Kind::Gauge => "gauge",
            Kind::Histogram => "histogram",
        }
    }
}

struct Family {
    /// Without `_total` for a counter.
    name: String,
    help: String,
    kind: Kind,
    label_names: Vec<String>,
    buckets: Arc<[f64]>,
    series: Vec<Series>,
}

struct Series {
    label_values: Vec<String>,
    value: Value,
}

enum Value {
    Counter(Arc<Slots<AtomicU64>>),
    Gauge(Arc<AtomicI64>),
    Histogram(Arc<HistogramCells>),
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let families = self.inner.families.lock().map(|f| f.len()).unwrap_or(0);
        f.debug_struct("Registry")
            .field("families", &families)
            .field("runtime", &self.inner.runtime.get().is_some())
            .finish()
    }
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Registry {
        Registry::default()
    }

    /// Adds the runtime's families to every [`encode`](Self::encode): per
    /// worker (label `worker`), from [`Handle::pulse`](crate::Handle::pulse),
    /// `giong_worker_polls_total`, `giong_worker_ticks_total`,
    /// `giong_worker_parks_total`, `giong_worker_idle_seconds_total`,
    /// `giong_worker_tasks_spawned_total`, `giong_worker_tasks`,
    /// `giong_worker_runnable_tasks` and `giong_worker_running` (1 while it
    /// runs tasks, 0 while asleep or stopped); and, on Linux, the process
    /// families Prometheus' own client libraries export, so that existing
    /// dashboards work: `process_cpu_seconds_total`,
    /// `process_resident_memory_bytes`, `process_virtual_memory_bytes`,
    /// `process_open_fds`, `process_max_fds`, `process_threads` and
    /// `process_start_time_seconds`.
    ///
    /// A registry follows one runtime: a second call keeps the first one.
    pub fn with_runtime(self, handle: &Handle) -> Registry {
        let _ = self.inner.runtime.set(handle.clone());
        self
    }

    /// The counter `name` with these labels, made the first time it is
    /// asked for. Every call with the same name and label values returns
    /// the same counter.
    ///
    /// # Panics
    ///
    /// With `GIONG-E0300` for a name or label that breaks the rules in the
    /// [module documentation](self), or a family already made with another
    /// type or other label names.
    #[track_caller]
    pub fn counter(&self, name: &str, help: &str, labels: &[(&str, &str)]) -> Counter {
        let name = name.strip_suffix("_total").unwrap_or(name);
        match self.series(name, help, Kind::Counter, labels, &[], || {
            Value::Counter(Arc::new(Slots::new()))
        }) {
            Value::Counter(cells) => Counter { cells },
            _ => unreachable!("the family's kind was checked"),
        }
    }

    /// The gauge `name` with these labels, made the first time it is asked
    /// for, starting at 0.
    ///
    /// # Panics
    ///
    /// As [`counter`](Self::counter).
    #[track_caller]
    pub fn gauge(&self, name: &str, help: &str, labels: &[(&str, &str)]) -> Gauge {
        match self.series(name, help, Kind::Gauge, labels, &[], || {
            Value::Gauge(Arc::new(AtomicI64::new(0)))
        }) {
            Value::Gauge(value) => Gauge { value },
            _ => unreachable!("the family's kind was checked"),
        }
    }

    /// The histogram `name` with these labels and bucket upper bounds, made
    /// the first time it is asked for. `buckets` are finite, increasing,
    /// and at most 64; the `+Inf` bucket is added. For durations in
    /// seconds, [`HTTP_BUCKETS`] is a good start.
    ///
    /// # Panics
    ///
    /// As [`counter`](Self::counter), and also for buckets that are empty,
    /// not finite, not increasing, more than 64, or other than the ones the
    /// family was made with.
    #[track_caller]
    pub fn histogram(
        &self,
        name: &str,
        help: &str,
        labels: &[(&str, &str)],
        buckets: &[f64],
    ) -> Histogram {
        check_buckets(name, buckets);
        let n = buckets.len();
        match self.series(name, help, Kind::Histogram, labels, buckets, || {
            Value::Histogram(Arc::new(HistogramCells::new(n)))
        }) {
            Value::Histogram(cells) => Histogram {
                cells,
                bounds: self.bounds_of(name),
            },
            _ => unreachable!("the family's kind was checked"),
        }
    }

    fn bounds_of(&self, name: &str) -> Arc<[f64]> {
        let families = lock(&self.inner.families);
        families
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.buckets.clone())
            .unwrap_or_else(|| Arc::from(Vec::new()))
    }

    #[track_caller]
    fn series(
        &self,
        name: &str,
        help: &str,
        kind: Kind,
        labels: &[(&str, &str)],
        buckets: &[f64],
        make: impl FnOnce() -> Value,
    ) -> Value {
        check_name(name, kind);
        for (i, (label, _)) in labels.iter().enumerate() {
            check_label(name, label, kind);
            if labels[..i].iter().any(|(l, _)| l == label) {
                bad(format!(
                    "metric {name:?} was given the label {label:?} twice"
                ));
            }
        }
        let mut families = lock(&self.inner.families);
        let family = match families.iter().position(|f| f.name == name) {
            Some(i) => {
                let family = &mut families[i];
                if family.kind != kind {
                    bad(format!(
                        "metric {name:?} is already a {}, and was asked for as a {}",
                        family.kind.name(),
                        kind.name()
                    ));
                }
                let names_match = family.label_names.len() == labels.len()
                    && family
                        .label_names
                        .iter()
                        .zip(labels)
                        .all(|(have, (want, _))| have == want);
                if !names_match {
                    bad(format!(
                        "metric {name:?} has the labels {:?}, and was asked for with {:?}",
                        family.label_names,
                        labels.iter().map(|(l, _)| *l).collect::<Vec<_>>()
                    ));
                }
                if kind == Kind::Histogram && *family.buckets != *buckets {
                    bad(format!(
                        "histogram {name:?} has the buckets {:?}, and was asked for with {buckets:?}",
                        &*family.buckets
                    ));
                }
                family
            }
            None => {
                families.push(Family {
                    name: name.to_owned(),
                    help: help.to_owned(),
                    kind,
                    label_names: labels.iter().map(|(l, _)| (*l).to_owned()).collect(),
                    buckets: Arc::from(buckets.to_vec()),
                    series: Vec::new(),
                });
                families.last_mut().expect("just pushed")
            }
        };
        if let Some(series) = family
            .series
            .iter()
            .find(|s| s.label_values.iter().zip(labels).all(|(v, (_, w))| v == w))
        {
            return series.value.clone_handle();
        }
        let value = make();
        let handle = value.clone_handle();
        family.series.push(Series {
            label_values: labels.iter().map(|(_, v)| (*v).to_owned()).collect(),
            value,
        });
        handle
    }

    /// Every metric of the registry, the runtime's included, as OpenMetrics
    /// 1.0 text, ending with `# EOF`.
    pub fn encode(&self) -> String {
        self.encode_as(Format::OpenMetrics)
    }

    /// Every metric of the registry in `format`: see [`Format::from_accept`]
    /// for choosing it from a scraper's request.
    pub fn encode_as(&self, format: Format) -> String {
        let mut out = String::with_capacity(4096);
        if let Some(handle) = self.inner.runtime.get() {
            encode_runtime(&mut out, handle, format);
            #[cfg(target_os = "linux")]
            encode_process(&mut out, format);
        }
        let families = lock(&self.inner.families);
        for family in families.iter() {
            encode_family(&mut out, family, format);
        }
        if format == Format::OpenMetrics {
            out.push_str("# EOF\n");
        }
        out
    }
}

impl Value {
    fn clone_handle(&self) -> Value {
        match self {
            Value::Counter(c) => Value::Counter(c.clone()),
            Value::Gauge(g) => Value::Gauge(g.clone()),
            Value::Histogram(h) => Value::Histogram(h.clone()),
        }
    }
}

/// A count that only goes up, such as requests served: see
/// [`Registry::counter`]. Cheap to clone; clones count into the same
/// series.
#[derive(Clone)]
pub struct Counter {
    cells: Arc<Slots<AtomicU64>>,
}

impl std::fmt::Debug for Counter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Counter")
            .field("value", &self.value())
            .finish()
    }
}

impl Counter {
    /// Adds one.
    pub fn inc(&self) {
        self.add(1);
    }

    /// Adds `n`.
    pub fn add(&self, n: u64) {
        self.cells.mine().fetch_add(n, Ordering::Relaxed);
    }

    /// The count so far, summed over every thread's cells.
    pub fn value(&self) -> u64 {
        self.cells
            .each()
            .fold(0u64, |sum, c| sum.wrapping_add(c.load(Ordering::Relaxed)))
    }
}

/// A number that goes up and down, such as a queue's length: see
/// [`Registry::gauge`]. One atomic value shared by every thread, for
/// numbers set from one place; a count that every worker moves on every
/// request is cheaper as two counters. Cheap to clone; clones are the same
/// gauge.
#[derive(Clone)]
pub struct Gauge {
    value: Arc<AtomicI64>,
}

impl std::fmt::Debug for Gauge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gauge").field("value", &self.get()).finish()
    }
}

impl Gauge {
    /// Sets the value.
    pub fn set(&self, v: i64) {
        self.value.store(v, Ordering::Relaxed);
    }

    /// Adds `n`.
    pub fn add(&self, n: i64) {
        self.value.fetch_add(n, Ordering::Relaxed);
    }

    /// Subtracts `n`.
    pub fn sub(&self, n: i64) {
        self.value.fetch_sub(n, Ordering::Relaxed);
    }

    /// The value now.
    pub fn get(&self) -> i64 {
        self.value.load(Ordering::Relaxed)
    }
}

/// How values spread over buckets, such as request durations: see
/// [`Registry::histogram`]. Cheap to clone; clones count into the same
/// series.
#[derive(Clone)]
pub struct Histogram {
    cells: Arc<HistogramCells>,
    bounds: Arc<[f64]>,
}

impl std::fmt::Debug for Histogram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (count, sum, _) = self.cells.read(self.bounds.len());
        f.debug_struct("Histogram")
            .field("count", &count)
            .field("sum", &sum)
            .finish()
    }
}

impl Histogram {
    /// Counts `v` in the first bucket whose bound is `v` or more (the
    /// `+Inf` one if none is), and adds it to the sum. NaN is ignored.
    pub fn observe(&self, v: f64) {
        if v.is_nan() {
            return;
        }
        let bucket = self
            .bounds
            .iter()
            .position(|&b| v <= b)
            .unwrap_or(self.bounds.len());
        self.cells.add(bucket, v);
    }

    /// Counts a duration, in seconds.
    pub fn observe_duration(&self, d: Duration) {
        self.observe(d.as_secs_f64());
    }

    /// How many values were counted so far.
    pub fn count(&self) -> u64 {
        self.cells.read(self.bounds.len()).0
    }

    /// The sum of the values counted so far.
    pub fn sum(&self) -> f64 {
        self.cells.read(self.bounds.len()).1
    }
}

// ----------------------------------------------------------------- cells

/// One `T` per slot, on cache lines of its own, made the first time a
/// thread of the slot writes.
struct Slots<T> {
    slots: Box<[OnceLock<Box<Padded<T>>>]>,
}

/// Keeps what it holds on cache lines no other slot shares (128 bytes:
/// two lines, as adjacent-line prefetching pairs them on x86).
#[repr(align(128))]
#[derive(Default)]
struct Padded<T>(T);

/// How many slots a counter or histogram has: one per CPU the process may
/// use, plus one for threads outside any runtime, up to [`MAX_SLOTS`].
fn slot_count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        (cpus + 1).min(MAX_SLOTS)
    })
}

/// The slot of the current thread: its worker's index, wrapped to the
/// slots (two workers that share one still count right, through atomic
/// adds), or the last slot outside a runtime.
fn my_slot(slots: usize) -> usize {
    match crate::try_worker_id() {
        Some(w) if slots > 1 => w % (slots - 1),
        _ => slots - 1,
    }
}

impl<T: Default> Slots<T> {
    fn new() -> Self {
        Self {
            slots: (0..slot_count()).map(|_| OnceLock::new()).collect(),
        }
    }

    fn mine(&self) -> &T {
        let slot = &self.slots[my_slot(self.slots.len())];
        &slot.get_or_init(|| Box::new(Padded(T::default()))).0
    }

    fn each(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().filter_map(|s| s.get().map(|p| &p.0))
    }
}

/// A histogram's cells: per slot, the count of each bucket (the last is
/// `+Inf`) and the sum as `f64` bits.
struct HistogramCells {
    buckets: usize,
    slots: Box<[OnceLock<Box<Padded<HistogramSlot>>>]>,
}

struct HistogramSlot {
    sum: AtomicU64,
    counts: Box<[AtomicU64]>,
}

impl HistogramCells {
    fn new(bounds: usize) -> Self {
        Self {
            buckets: bounds + 1,
            slots: (0..slot_count()).map(|_| OnceLock::new()).collect(),
        }
    }

    fn add(&self, bucket: usize, v: f64) {
        let slot = &self.slots[my_slot(self.slots.len())];
        let cells = &slot
            .get_or_init(|| {
                Box::new(Padded(HistogramSlot {
                    sum: AtomicU64::new(0f64.to_bits()),
                    counts: (0..self.buckets).map(|_| AtomicU64::new(0)).collect(),
                }))
            })
            .0;
        cells.counts[bucket].fetch_add(1, Ordering::Relaxed);
        // Uncontended unless two threads share the slot. A loop rather than
        // `fetch_update`, which newer compilers deprecate and 1.80 lacks
        // `try_update` for.
        let mut bits = cells.sum.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(bits) + v).to_bits();
            match cells
                .sum
                .compare_exchange_weak(bits, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(seen) => bits = seen,
            }
        }
    }

    /// Count, sum and the per-bucket counts (not cumulative), summed over
    /// the slots.
    fn read(&self, bounds: usize) -> (u64, f64, Vec<u64>) {
        let mut counts = vec![0u64; bounds + 1];
        let mut sum = 0.0;
        for slot in self.slots.iter().filter_map(|s| s.get()) {
            for (total, c) in counts.iter_mut().zip(slot.0.counts.iter()) {
                *total = total.wrapping_add(c.load(Ordering::Relaxed));
            }
            sum += f64::from_bits(slot.0.sum.load(Ordering::Relaxed));
        }
        // A reader may see a count without its sum yet (relaxed): harmless.
        (
            counts.iter().fold(0, |a, &c| a.wrapping_add(c)),
            sum,
            counts,
        )
    }
}

// ----------------------------------------------------------------- checks

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A panic while holding the lock (a bad name) leaves the data whole.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[track_caller]
fn bad(what: String) -> ! {
    panic!(
        "{}",
        Error::new(
            Code::MetricsMisuse,
            what,
            "metric names are letters, digits, '_' and ':' (not starting with a digit); \
             label names the same without ':' and not starting with \"__\"; ask for a \
             family always with the same type, label names and buckets.",
        )
    )
}

fn valid_name(name: &str, colon: bool) -> bool {
    let mut chars = name.chars();
    let ok_first = |c: char| c.is_ascii_alphabetic() || c == '_' || (colon && c == ':');
    match chars.next() {
        Some(c) if ok_first(c) => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || (colon && c == ':'))
}

#[track_caller]
fn check_name(name: &str, kind: Kind) {
    if !valid_name(name, true) {
        bad(format!("{name:?} is not a valid metric name"));
    }
    if name.starts_with("giong_worker_") || name.starts_with("process_") {
        bad(format!(
            "{name:?} starts like the runtime's own families (giong_worker_*, process_*); \
             give it another name"
        ));
    }
    if kind == Kind::Histogram
        && ["_bucket", "_count", "_sum"]
            .iter()
            .any(|s| name.ends_with(s))
    {
        bad(format!(
            "histogram {name:?} ends in a suffix its samples get (_bucket, _count, _sum)"
        ));
    }
}

#[track_caller]
fn check_label(metric: &str, label: &str, kind: Kind) {
    if !valid_name(label, false) || label.starts_with("__") {
        bad(format!(
            "metric {metric:?} was given {label:?}, which is not a valid label name"
        ));
    }
    if kind == Kind::Histogram && label == "le" {
        bad(format!(
            "histogram {metric:?} was given the label \"le\", which its buckets use"
        ));
    }
}

#[track_caller]
fn check_buckets(name: &str, buckets: &[f64]) {
    if buckets.is_empty() || buckets.len() > MAX_BUCKETS {
        bad(format!(
            "histogram {name:?} was given {} buckets; give 1 to {MAX_BUCKETS}",
            buckets.len()
        ));
    }
    if buckets.iter().any(|b| !b.is_finite()) || buckets.windows(2).any(|w| w[0] >= w[1]) {
        bad(format!(
            "histogram {name:?} was given the buckets {buckets:?}; they must be finite and \
             increasing (+Inf is added)"
        ));
    }
}

// --------------------------------------------------------------- encoding

/// Writes `# TYPE` and `# HELP` for a family.
fn header(out: &mut String, name: &str, kind: Kind, help: &str, format: Format) {
    // Prometheus' text format names a counter family with its `_total`.
    let total = if kind == Kind::Counter && format == Format::Prometheus {
        "_total"
    } else {
        ""
    };
    let _ = writeln!(out, "# TYPE {name}{total} {}", kind.name());
    if !help.is_empty() {
        let _ = write!(out, "# HELP {name}{total} ");
        escape(out, help, format == Format::OpenMetrics);
        out.push('\n');
    }
}

/// Escapes a help text or label value: `\`, a line break, and in label
/// values (and OpenMetrics help texts) `"`.
fn escape(out: &mut String, s: &str, quotes: bool) {
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '"' if quotes => out.push_str("\\\""),
            c => out.push(c),
        }
    }
}

/// Writes `{a="1",b="2"}` (with `extra` last), or nothing without labels.
fn labels(out: &mut String, names: &[String], values: &[String], extra: Option<(&str, &str)>) {
    if names.is_empty() && extra.is_none() {
        return;
    }
    out.push('{');
    let mut first = true;
    for (n, v) in names.iter().zip(values) {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(n);
        out.push_str("=\"");
        escape(out, v, true);
        out.push('"');
    }
    if let Some((n, v)) = extra {
        if !first {
            out.push(',');
        }
        out.push_str(n);
        out.push_str("=\"");
        out.push_str(v);
        out.push('"');
    }
    out.push('}');
}

/// A number as both formats write it: integers with `.0` (the canonical
/// form OpenMetrics asks for in `le`), `+Inf`, `-Inf`, `NaN`.
fn number(out: &mut String, v: f64) {
    if v.is_nan() {
        out.push_str("NaN");
    } else if v.is_infinite() {
        out.push_str(if v > 0.0 { "+Inf" } else { "-Inf" });
    } else if v.fract() == 0.0 && v.abs() < 1e15 {
        let _ = write!(out, "{v:.1}");
    } else {
        let _ = write!(out, "{v}");
    }
}

fn encode_family(out: &mut String, family: &Family, format: Format) {
    if family.series.is_empty() {
        return;
    }
    header(out, &family.name, family.kind, &family.help, format);
    let name = &family.name;
    for series in &family.series {
        match &series.value {
            Value::Counter(cells) => {
                let value = Counter {
                    cells: cells.clone(),
                }
                .value();
                let _ = write!(out, "{name}_total");
                labels(out, &family.label_names, &series.label_values, None);
                let _ = writeln!(out, " {value}");
            }
            Value::Gauge(g) => {
                out.push_str(name);
                labels(out, &family.label_names, &series.label_values, None);
                let _ = writeln!(out, " {}", g.load(Ordering::Relaxed));
            }
            Value::Histogram(cells) => {
                let (count, sum, counts) = cells.read(family.buckets.len());
                let mut cumulative = 0u64;
                let mut le = String::new();
                for (i, c) in counts.iter().enumerate() {
                    cumulative = cumulative.wrapping_add(*c);
                    le.clear();
                    number(
                        &mut le,
                        family.buckets.get(i).copied().unwrap_or(f64::INFINITY),
                    );
                    let _ = write!(out, "{name}_bucket");
                    labels(
                        out,
                        &family.label_names,
                        &series.label_values,
                        Some(("le", &le)),
                    );
                    let _ = writeln!(out, " {cumulative}");
                }
                let _ = write!(out, "{name}_count");
                labels(out, &family.label_names, &series.label_values, None);
                let _ = writeln!(out, " {count}");
                let _ = write!(out, "{name}_sum");
                labels(out, &family.label_names, &series.label_values, None);
                out.push(' ');
                number(out, sum);
                out.push('\n');
            }
        }
    }
}

/// One family of the runtime's: a line per worker.
fn runtime_family(
    out: &mut String,
    format: Format,
    name: &str,
    kind: Kind,
    help: &str,
    values: &[String],
) {
    header(out, name, kind, help, format);
    let suffix = if kind == Kind::Counter { "_total" } else { "" };
    for (w, v) in values.iter().enumerate() {
        let _ = writeln!(out, "{name}{suffix}{{worker=\"{w}\"}} {v}");
    }
}

fn encode_runtime(out: &mut String, handle: &Handle, format: Format) {
    let pulses: Vec<_> = (0..handle.workers()).map(|w| handle.pulse(w)).collect();
    let column = |f: &dyn Fn(&crate::observe::Pulse) -> String| -> Vec<String> {
        pulses.iter().map(f).collect()
    };
    runtime_family(
        out,
        format,
        "giong_worker_polls",
        Kind::Counter,
        "Task polls, the worker's main future included.",
        &column(&|p| p.polls.to_string()),
    );
    runtime_family(
        out,
        format,
        "giong_worker_ticks",
        Kind::Counter,
        "Turns of the worker's event loop.",
        &column(&|p| p.ticks.to_string()),
    );
    runtime_family(
        out,
        format,
        "giong_worker_parks",
        Kind::Counter,
        "Times the worker went to sleep in the kernel.",
        &column(&|p| p.parks.to_string()),
    );
    runtime_family(
        out,
        format,
        "giong_worker_idle_seconds",
        Kind::Counter,
        "Time the worker spent asleep in the kernel.",
        &column(&|p| {
            let mut s = String::new();
            number(&mut s, p.idle.as_secs_f64());
            s
        }),
    );
    runtime_family(
        out,
        format,
        "giong_worker_tasks_spawned",
        Kind::Counter,
        "Tasks spawned on the worker.",
        &column(&|p| p.spawned.to_string()),
    );
    runtime_family(
        out,
        format,
        "giong_worker_tasks",
        Kind::Gauge,
        "Live tasks on the worker, as of its last batch.",
        &column(&|p| p.tasks.to_string()),
    );
    runtime_family(
        out,
        format,
        "giong_worker_runnable_tasks",
        Kind::Gauge,
        "Tasks waiting in the worker's run queue, as of its last batch.",
        &column(&|p| p.runnable.to_string()),
    );
    runtime_family(
        out,
        format,
        "giong_worker_running",
        Kind::Gauge,
        "1 while the worker runs tasks, 0 while it sleeps or after it stopped.",
        &column(&|p| u8::from(p.state == WorkerState::Running).to_string()),
    );
}

/// The process families, from `/proc/self`. A file that cannot be read
/// leaves its families out.
#[cfg(target_os = "linux")]
fn encode_process(out: &mut String, format: Format) {
    let mut one = |name: &str, kind: Kind, help: &str, value: f64| {
        header(out, name, kind, help, format);
        let suffix = if kind == Kind::Counter { "_total" } else { "" };
        let _ = write!(out, "{name}{suffix} ");
        number(out, value);
        out.push('\n');
    };
    if let Some(stat) = proc_stat() {
        one(
            "process_cpu_seconds",
            Kind::Counter,
            "User and system CPU time the process used.",
            stat.cpu_seconds,
        );
        one(
            "process_resident_memory_bytes",
            Kind::Gauge,
            "Resident memory size.",
            stat.rss_bytes,
        );
        one(
            "process_virtual_memory_bytes",
            Kind::Gauge,
            "Virtual memory size.",
            stat.vsize_bytes,
        );
        one(
            "process_threads",
            Kind::Gauge,
            "Threads of the process.",
            stat.threads,
        );
        if let Some(start) = stat.start_time {
            one(
                "process_start_time_seconds",
                Kind::Gauge,
                "When the process started, in seconds since the Unix epoch.",
                start,
            );
        }
    }
    if let Some(open) = crate::observe::open_fds() {
        one(
            "process_open_fds",
            Kind::Gauge,
            "Open file descriptors.",
            open as f64,
        );
    }
    if let Some(max) = max_fds() {
        one(
            "process_max_fds",
            Kind::Gauge,
            "The soft limit on open file descriptors.",
            max,
        );
    }
}

#[cfg(target_os = "linux")]
struct ProcStat {
    cpu_seconds: f64,
    rss_bytes: f64,
    vsize_bytes: f64,
    threads: f64,
    start_time: Option<f64>,
}

/// USER_HZ: the unit of the times in `/proc/self/stat`. 100 on every
/// architecture Linux supports; asked for anyway.
#[cfg(target_os = "linux")]
fn clock_ticks() -> f64 {
    // SAFETY: sysconf only reads a configuration value.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz > 0 {
        hz as f64
    } else {
        100.0
    }
}

#[cfg(target_os = "linux")]
fn page_size() -> f64 {
    // SAFETY: sysconf only reads a configuration value.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 {
        size as f64
    } else {
        4096.0
    }
}

#[cfg(target_os = "linux")]
fn proc_stat() -> Option<ProcStat> {
    let stat = crate::observe::read_file("/proc/self/stat".as_ref()).ok()?;
    parse_proc_stat(&stat, clock_ticks(), page_size(), boot_time())
}

/// Parses `/proc/self/stat`: fields 14 and 15 (user and system time), 20
/// (threads), 22 (start time after boot), 23 (virtual size) and 24
/// (resident pages). The command name, field 2, is in parentheses and may
/// hold spaces and parentheses itself: the fields start after the last `)`.
#[cfg(target_os = "linux")]
fn parse_proc_stat(stat: &str, hz: f64, page: f64, boot: Option<f64>) -> Option<ProcStat> {
    let after = &stat[stat.rfind(')')? + 1..];
    // `after` starts with field 3.
    let fields: Vec<&str> = after.split_whitespace().collect();
    let field = |n: usize| -> Option<f64> { fields.get(n - 3)?.parse().ok() };
    Some(ProcStat {
        cpu_seconds: (field(14)? + field(15)?) / hz,
        threads: field(20)?,
        start_time: boot.zip(field(22)).map(|(b, s)| b + s / hz),
        vsize_bytes: field(23)?,
        rss_bytes: field(24)? * page,
    })
}

/// When the machine booted, in seconds since the Unix epoch: what `btime` in
/// `/proc/stat` is, without the file. Always the same for a process, also
/// when the clock is set later.
#[cfg(target_os = "linux")]
fn boot_time() -> Option<f64> {
    static BOOT: OnceLock<Option<f64>> = OnceLock::new();
    *BOOT.get_or_init(|| {
        let now = std::time::SystemTime::now();
        let mut up = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `up` is a writable `timespec`.
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut up) } != 0 {
            return None;
        }
        let now = now.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(now.as_secs_f64() - up.tv_sec as f64 - up.tv_nsec as f64 / 1e9)
    })
}

#[cfg(target_os = "linux")]
fn max_fds() -> Option<f64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    (rc == 0 && limit.rlim_cur != libc::RLIM_INFINITY).then_some(limit.rlim_cur as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "reads /proc")]
    fn the_boot_time_is_the_kernels() {
        let stat = std::fs::read_to_string("/proc/stat").unwrap();
        let btime = stat.lines().find_map(|l| l.strip_prefix("btime "));
        let btime: f64 = btime.unwrap().parse().unwrap();
        let boot = boot_time().unwrap();
        assert!((boot - btime).abs() < 2.0, "{boot} {btime}");
    }

    #[test]
    fn numbers_are_written_in_canonical_form() {
        let mut s = String::new();
        for v in [0.005, 1.0, 10.0, 2.5, f64::INFINITY, -0.25, 1e20] {
            number(&mut s, v);
            s.push(' ');
        }
        assert_eq!(s, "0.005 1.0 10.0 2.5 +Inf -0.25 100000000000000000000 ");
    }

    #[test]
    fn label_values_are_escaped() {
        let r = Registry::new();
        r.counter(
            "odd_total",
            "Help with \\ and\nline.",
            &[("v", "a\"b\\c\nd")],
        )
        .inc();
        let text = r.encode();
        assert!(
            text.contains("odd_total{v=\"a\\\"b\\\\c\\nd\"} 1\n"),
            "{text}"
        );
        assert!(
            text.contains("# HELP odd Help with \\\\ and\\nline.\n"),
            "{text}"
        );
    }

    #[test]
    fn same_name_and_labels_give_the_same_series() {
        let r = Registry::new();
        let a = r.counter("hits_total", "", &[("route", "/a")]);
        let a2 = r.counter("hits", "", &[("route", "/a")]);
        let b = r.counter("hits_total", "", &[("route", "/b")]);
        a.inc();
        a2.inc();
        b.add(5);
        assert_eq!(a.value(), 2);
        let text = r.encode();
        assert!(text.contains("# TYPE hits counter\n"), "{text}");
        assert!(text.contains("hits_total{route=\"/a\"} 2\n"), "{text}");
        assert!(text.contains("hits_total{route=\"/b\"} 5\n"), "{text}");
        assert_eq!(text.matches("# TYPE").count(), 1);
    }

    #[test]
    fn histograms_are_cumulative() {
        let r = Registry::new();
        let h = r.histogram("latency_seconds", "Latency.", &[], &[0.1, 1.0]);
        h.observe(0.05);
        h.observe(0.1);
        h.observe(0.5);
        h.observe(3.0);
        h.observe(f64::NAN);
        let text = r.encode();
        for line in [
            "latency_seconds_bucket{le=\"0.1\"} 2\n",
            "latency_seconds_bucket{le=\"1.0\"} 3\n",
            "latency_seconds_bucket{le=\"+Inf\"} 4\n",
            "latency_seconds_count 4\n",
            "latency_seconds_sum 3.65\n",
        ] {
            assert!(text.contains(line), "{line} missing in\n{text}");
        }
    }

    #[test]
    fn prometheus_text_names_counter_families_with_total() {
        let r = Registry::new();
        r.counter("jobs_total", "Jobs.", &[]).inc();
        let text = r.encode_as(Format::Prometheus);
        assert!(text.starts_with("# TYPE jobs_total counter\n# HELP jobs_total Jobs.\n"));
        assert!(!text.contains("# EOF"));
    }

    #[test]
    fn counts_from_many_threads_add_up() {
        let r = Registry::new();
        let c = r.counter("n_total", "", &[]);
        let h = r.histogram("h", "", &[], &[1.0]);
        // Miri interleaves the threads one step at a time, so a few hundred
        // increments each still race there; 10 000 took minutes.
        let each: u32 = if cfg!(miri) { 300 } else { 10_000 };
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (c, h) = (c.clone(), h.clone());
                std::thread::spawn(move || {
                    for _ in 0..each {
                        c.inc();
                        h.observe(0.5);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(c.value(), u64::from(8 * each));
        assert_eq!(h.count(), u64::from(8 * each));
        assert_eq!(h.sum(), f64::from(4 * each));
    }

    #[test]
    #[should_panic(expected = "GIONG-E0300")]
    fn a_family_cannot_change_type() {
        let r = Registry::new();
        r.counter("x_total", "", &[]);
        r.gauge("x", "", &[]);
    }

    #[test]
    #[should_panic(expected = "GIONG-E0300")]
    fn a_family_cannot_change_labels() {
        let r = Registry::new();
        r.counter("x", "", &[("a", "1")]);
        r.counter("x", "", &[("b", "1")]);
    }

    #[test]
    #[should_panic(expected = "GIONG-E0300")]
    fn bad_names_panic() {
        Registry::new().gauge("1abc", "", &[]);
    }

    #[test]
    #[should_panic(expected = "GIONG-E0300")]
    fn runtime_names_are_reserved() {
        Registry::new().gauge("process_open_fds", "", &[]);
    }

    #[test]
    #[should_panic(expected = "GIONG-E0300")]
    fn buckets_must_increase() {
        Registry::new().histogram("h", "", &[], &[1.0, 0.5]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_survives_parentheses_in_the_command_name() {
        let line = "1234 (we (ird) name) S 1 1234 1234 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 \
                    7 0 1000 104857600 2560 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 \
                    3 0 0 0 0 0";
        let s = parse_proc_stat(line, 100.0, 4096.0, Some(1_700_000_000.0)).unwrap();
        assert_eq!(s.cpu_seconds, 3.0);
        assert_eq!(s.threads, 7.0);
        assert_eq!(s.start_time, Some(1_700_000_010.0));
        assert_eq!(s.vsize_bytes, 104_857_600.0);
        assert_eq!(s.rss_bytes, 2560.0 * 4096.0);
    }
}
