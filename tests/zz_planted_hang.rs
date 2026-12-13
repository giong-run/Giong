//! Planted for the demonstration of scripts/ci-watch.py (issue #911): a test
//! that blocks for ever, with a child process that ignores SIGTERM. Not for
//! main.

#[test]
fn planted_hang_waits_in_a_runtime_for_ever() {
    let _child = std::process::Command::new("sh")
        .args(["-c", "trap '' TERM; sleep 100000"])
        .spawn()
        .unwrap();
    giong::block_on(std::future::pending::<()>());
}

#[test]
fn planted_test_that_passes() {}
