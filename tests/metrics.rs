//! `giong::metrics`: counting from workers, the runtime's and the process's
//! families, and the text formats.

use std::collections::HashMap;

use giong::metrics::{Format, Registry, HTTP_BUCKETS};

/// The value of the sample line `name` (the whole text before the value,
/// labels included), or `None`.
fn sample(text: &str, name: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
        .and_then(|v| v.parse().ok())
}

#[test]
fn workers_count_into_one_series() {
    let registry = Registry::new();
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let registry_in = registry.clone();
    rt.run(move |_| {
        let registry = registry_in.clone();
        async move {
            let hits = registry.counter("hits_total", "Hits.", &[("route", "/a")]);
            let latency = registry.histogram("latency_seconds", "Latency.", &[], HTTP_BUCKETS);
            for _ in 0..1000 {
                hits.inc();
                latency.observe(0.003);
                giong::yield_now().await;
            }
        }
    })
    .unwrap();
    let text = registry.encode();
    assert_eq!(
        sample(&text, "hits_total{route=\"/a\"}"),
        Some(2000.0),
        "{text}"
    );
    assert_eq!(
        sample(&text, "latency_seconds_count"),
        Some(2000.0),
        "{text}"
    );
    assert_eq!(
        sample(&text, "latency_seconds_bucket{le=\"0.005\"}"),
        Some(2000.0),
        "{text}"
    );
}

#[test]
fn the_runtime_and_the_process_report_themselves() {
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let registry = Registry::new().with_runtime(&rt.handle());
    let registry_in = registry.clone();
    let out = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let out_in = out.clone();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    rt.run(move |w| {
        let (registry, out, done) = (registry_in.clone(), out_in.clone(), done.clone());
        async move {
            for _ in 0..10 {
                giong::spawn(async {}).await.unwrap();
            }
            done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if w == 0 {
                // Wait for worker 1's tasks too (a minute at most).
                for _ in 0..60_000 {
                    if done.load(std::sync::atomic::Ordering::SeqCst) == 2 {
                        break;
                    }
                    giong::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                *out.lock().unwrap() = registry.encode();
            }
        }
    })
    .unwrap();
    let text = out.lock().unwrap().clone();
    for w in 0..2 {
        let spawned = sample(
            &text,
            &format!("giong_worker_tasks_spawned_total{{worker=\"{w}\"}}"),
        );
        assert!(spawned.is_some_and(|n| n >= 10.0), "{text}");
        let polls = sample(
            &text,
            &format!("giong_worker_polls_total{{worker=\"{w}\"}}"),
        );
        assert!(polls.is_some_and(|n| n >= 10.0), "{text}");
    }
    // Worker 0 is encoding: it runs.
    assert_eq!(
        sample(&text, "giong_worker_running{worker=\"0\"}"),
        Some(1.0),
        "{text}"
    );
    if cfg!(target_os = "linux") {
        assert!(sample(&text, "process_resident_memory_bytes").is_some_and(|b| b > 1e5));
        assert!(sample(&text, "process_threads").is_some_and(|t| t >= 2.0));
        assert!(sample(&text, "process_open_fds").is_some_and(|f| f >= 3.0));
        assert!(sample(&text, "process_cpu_seconds_total").is_some_and(|c| c >= 0.0));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let start = sample(&text, "process_start_time_seconds").unwrap();
        assert!(
            start <= now + 2.0 && start > now - 86_400.0 * 365.0,
            "{start}"
        );
    }
}

/// Every family in both formats: `# TYPE` once per family, before its
/// samples, every sample belonging to the family above it, OpenMetrics
/// ending with `# EOF` and the older format without it.
#[test]
fn both_formats_are_well_formed() {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let registry = Registry::new().with_runtime(&rt.handle());
    registry
        .counter("jobs", "Jobs \"done\".", &[("queue", "a")])
        .inc();
    registry.gauge("depth", "Depth.", &[]).set(-3);
    registry
        .histogram("size_bytes", "Sizes.", &[("kind", "x")], &[10.0, 100.0])
        .observe(50.0);
    for format in [Format::OpenMetrics, Format::Prometheus] {
        let text = registry.encode_as(format);
        assert_eq!(text.ends_with("# EOF\n"), format == Format::OpenMetrics);
        let mut types: HashMap<String, String> = HashMap::new();
        let mut current: Option<(String, String)> = None;
        for line in text.lines() {
            if line == "# EOF" {
                continue;
            }
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let (name, kind) = rest.split_once(' ').unwrap();
                assert!(
                    types.insert(name.into(), kind.into()).is_none(),
                    "{name} twice"
                );
                current = Some((name.into(), kind.into()));
                continue;
            }
            if line.starts_with("# HELP ") {
                continue;
            }
            let (family, kind) = current.clone().expect("a sample before any # TYPE");
            let name = line.split(['{', ' ']).next().unwrap();
            let ok = match (kind.as_str(), format) {
                ("counter", Format::OpenMetrics) => name == format!("{family}_total"),
                ("histogram", _) => ["_bucket", "_count", "_sum"]
                    .iter()
                    .any(|s| name == format!("{family}{s}")),
                _ => name == family,
            };
            assert!(ok, "{name} under family {family} ({kind}) in {format:?}");
            let value = line.rsplit(' ').next().unwrap();
            assert!(
                value.parse::<f64>().is_ok() || value == "+Inf",
                "bad value in {line}"
            );
        }
        assert!(types.contains_key("depth"));
        assert_eq!(
            types.get("size_bytes").map(String::as_str),
            Some("histogram")
        );
    }
}
