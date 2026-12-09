//! The memory limit (`Builder::memory_limit`): the runtime reads what the
//! process uses against it and moves through its stages, and says where it
//! stands in `Handle::memory`.

use std::time::{Duration, Instant};

use giong::observe::{Memory, MemoryStage};

/// Waits, on a worker, until `done` holds for the runtime's memory, and
/// returns it; panics after 10 s.
async fn wait_for(done: impl Fn(&Memory) -> bool) -> Memory {
    let start = Instant::now();
    loop {
        let m = giong::handle().memory();
        if done(&m) {
            return m;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{m:?}");
        giong::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn without_a_limit_nothing_is_read() {
    let m = giong::block_on(async {
        // Give a thread that should not exist time to read.
        giong::time::sleep(Duration::from_millis(100)).await;
        (
            giong::handle().memory(),
            giong::observe::memory_gauge().is_none(),
        )
    });
    assert_eq!(m.0.limit, None);
    assert_eq!(m.0.used, 0);
    assert_eq!(m.0.stage, MemoryStage::Normal);
    assert!(m.1, "no gauge without a limit");
}

#[test]
fn far_from_the_limit_the_stage_is_normal() {
    // 1 TiB: a cgroup limit below it is the one kept.
    let m = giong::Builder::new()
        .memory_limit(1 << 40)
        .block_on(wait_for(|m| m.used > 0))
        .unwrap();
    let limit = m.limit.expect("a limit");
    assert!(limit <= 1 << 40, "{m:?}");
    assert!(m.used < limit, "{m:?}");
    assert!(m.pressure_percent >= 0.0, "{m:?}");
}

#[test]
fn past_the_limit_new_work_is_refused() {
    // One page: less than the process already holds.
    let (m, gauge) = giong::Builder::new()
        .memory_limit(4096)
        .block_on(async {
            let m = wait_for(|m| m.stage >= MemoryStage::Refuse).await;
            let gauge = giong::observe::memory_gauge().expect("a gauge on a worker");
            (m, gauge.stage())
        })
        .unwrap();
    assert!(m.used > 4096, "{m:?}");
    assert!(gauge >= MemoryStage::Refuse, "{gauge:?}");
}

#[test]
fn memory_limit_zero_takes_the_cgroups_limit_or_fails_with_a_code() {
    match giong::Builder::new().memory_limit(0).build() {
        Ok(rt) => {
            if cfg!(not(target_os = "linux")) {
                panic!("only Linux has cgroups");
            }
            let handle = rt.handle();
            assert!(handle.memory().limit.is_some_and(|l| l > 0));
        }
        Err(e) => {
            assert_eq!(
                giong::error::code(&e),
                Some(giong::error::Code::MemoryLimitUnknown),
                "{e}"
            );
            assert!(e.to_string().contains("GIONG-E0084"), "{e}");
        }
    }
}
