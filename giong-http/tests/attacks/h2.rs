//! HTTP/2 attacks on `Server` (RFC 9113): the denial-of-service classes of
//! 2019 (CVE-2019-9511 to 9518), rapid reset (CVE-2023-44487), CONTINUATION
//! floods (VU#421644, 2024), MadeYouReset (CVE-2025-8671), empty DATA
//! frames (RUSTSEC-2026-0258), flow-control windows pushed past their
//! limit (nginx CVE-2026-123007) and HPACK bombs.

use std::time::{Duration, Instant};

use giong_http::Server;

use crate::attack::{KIB, MIB};
use crate::h2wire::*;
use crate::Target;

const MS: Duration = Duration::from_millis(1);

/// Opens `n` streams that wait (`/wait`) and resets each at once: the
/// rapid reset of CVE-2023-44487 (RUSTSEC-2023-0034 in h2). A server
/// that keeps working on cancelled streams, or keeps accepting them, does
/// unbounded work for the client.
#[test]
fn rapid_reset_cve_2023_44487() {
    let target = Target::start(Server::new());
    let mut ids = Ids::default();
    let mut out = Vec::new();
    for _ in 0..100_000 {
        let id = ids.next();
        headers(&mut out, id, &request("GET", "/wait"), true);
        rst(&mut out, id, CANCEL);
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    let end = c
        .flood(&out)
        .unwrap_or_else(|| c.end(Duration::from_secs(10)));
    assert_goaway(&end, ENHANCE_YOUR_CALM, "GIONG-E1116", "rapid reset");
    target.wait_idle();
    assert!(
        target.started() <= 300,
        "{} handlers started",
        target.started()
    );
    target.heap_within(&mark, 2 * MIB, "rapid reset");
    target.cpu_within(&mark, 300 * MS, "rapid reset");
}

/// MadeYouReset (CVE-2025-8671): the client never sends RST_STREAM, but
/// makes the server reset each stream it opens by breaking a rule of the
/// stream, which skips a reset budget that counts only the client's
/// resets. Three ways: a WINDOW_UPDATE of 0, DATA after the stream's end,
/// and a stream that depends on itself.
#[test]
fn made_you_reset_cve_2025_8671() {
    type Breaker = fn(&mut Vec<u8>, u32);
    let ways: [(&str, Breaker); 3] = [
        ("WINDOW_UPDATE of 0", |out, id| window_update(out, id, 0)),
        ("DATA after END_STREAM", |out, id| {
            frame(out, DATA, 0, id, b"x");
        }),
        ("PRIORITY on itself", |out, id| {
            let mut payload = id.to_be_bytes().to_vec();
            payload.push(16);
            frame(out, PRIORITY, 0, id, &payload);
        }),
    ];
    for (name, breaker) in ways {
        let target = Target::start(Server::new());
        let mut ids = Ids::default();
        let mut out = Vec::new();
        for _ in 0..50_000 {
            let id = ids.next();
            headers(&mut out, id, &request("GET", "/wait"), true);
            breaker(&mut out, id);
        }
        let mut c = Conn::open(target.connect(), &[]);
        c.ack();
        c.continue_from(ids);
        let mark = target.measure();
        let end = c
            .flood(&out)
            .unwrap_or_else(|| c.end(Duration::from_secs(10)));
        assert_goaway(&end, ENHANCE_YOUR_CALM, "GIONG-E1116", name);
        target.wait_idle();
        assert!(
            target.started() <= 300,
            "{name}: {} handlers",
            target.started()
        );
        target.heap_within(&mark, 2 * MIB, name);
        target.cpu_within(&mark, 300 * MS, name);
    }
}

/// A header block that never ends: HEADERS without END_HEADERS, then
/// CONTINUATION frames full of bytes (CVE-2024-27316 in Apache httpd,
/// CVE-2024-27983 in Node.js, CVE-2024-28182 in nghttp2, and the h2
/// crate's RUSTSEC-2024-0332). A server that buffers the block until it
/// ends holds whatever the client sends.
#[test]
fn continuation_flood_of_bytes_cve_2024_27316() {
    let target = Target::start(Server::new());
    let mut ids = Ids::default();
    let mut out = Vec::new();
    let id = ids.next();
    frame(&mut out, HEADERS, 0, id, &request("GET", "/"));
    let mut filler = Vec::new();
    while filler.len() + 120 < 16 * 1024 {
        literal(&mut filler, b"x-filler", &[b'a'; 100]);
    }
    for _ in 0..4_000 {
        frame(&mut out, CONTINUATION, 0, id, &filler);
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    let end = c
        .flood(&out)
        .unwrap_or_else(|| c.end(Duration::from_secs(10)));
    assert_goaway(
        &end,
        ENHANCE_YOUR_CALM,
        "GIONG-E1118",
        "CONTINUATION of bytes",
    );
    assert_eq!(target.started(), 0);
    target.heap_within(&mark, MIB, "CONTINUATION of bytes");
    target.cpu_within(&mark, 100 * MS, "CONTINUATION of bytes");
}

/// The same with empty CONTINUATION frames, which never grow the block:
/// only a limit on frames that do no work ends it (CVE-2024-27919 in
/// Envoy, CVE-2024-2758 in Tempesta).
#[test]
fn continuation_flood_of_empty_frames_vu_421644() {
    let target = Target::start(Server::new());
    let mut ids = Ids::default();
    let mut out = Vec::new();
    let id = ids.next();
    frame(&mut out, HEADERS, 0, id, &request("GET", "/"));
    for _ in 0..1_000_000 {
        frame(&mut out, CONTINUATION, 0, id, &[]);
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    let end = c
        .flood(&out)
        .unwrap_or_else(|| c.end(Duration::from_secs(10)));
    assert_goaway(&end, ENHANCE_YOUR_CALM, "GIONG-E1117", "empty CONTINUATION");
    assert_eq!(target.started(), 0);
    target.heap_within(&mark, MIB, "empty CONTINUATION");
    target.cpu_within(&mark, 100 * MS, "empty CONTINUATION");
}

/// An HPACK bomb (CVE-2016-6581, and the decompression-bomb class of
/// HPACK and QPACK): one large field enters the dynamic table, then a
/// small header block names it thousands of times, each reference two
/// bytes on the wire and 4 KB once decoded. The decoded fields are bound
/// by `max_head_size`, not by the size of the block.
#[test]
fn hpack_bomb() {
    let target = Target::start(Server::new());
    let mut ids = Ids::default();
    let mut out = Vec::new();
    // The table's default size is 4,096 bytes: an entry of 32 + 6 + 4,000.
    let id = ids.next();
    let mut block = request("GET", "/");
    literal_indexed(&mut block, b"x-bomb", &[b'b'; 4000]);
    headers(&mut out, id, &block, true);
    for _ in 0..200 {
        let id = ids.next();
        let mut block = request("GET", "/");
        for _ in 0..7_000 {
            indexed(&mut block, 62);
        }
        // 7,000 references of 2 bytes: one 14 KB frame, 28 MB of fields.
        headers(&mut out, id, &block, true);
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    // 2.8 MB, written while the server answers each bomb with a few bytes.
    c.send(&out);
    let refused = |frames: &[Frame]| {
        frames
            .iter()
            .filter(|f| (f.kind == HEADERS || f.kind == RST_STREAM) && f.stream > 1)
            .count()
    };
    let ended = |frames: &[Frame]| frames.iter().any(|f| f.kind == GOAWAY);
    let frames = c.frames_until(|f| refused(f) >= 200 || ended(f));
    // The first request, whose fields fit, is answered; no handler sees a
    // bomb, and each bomb is refused (431, or its stream reset).
    assert!(target.started() <= 1, "{} handlers", target.started());
    let (refused, ended) = (refused(&frames), ended(&frames));
    assert!(refused >= 200 || ended, "{refused} bombs refused of 200");
    target.heap_within(&mark, MIB, "HPACK bomb");
    target.cpu_within(&mark, 300 * MS, "HPACK bomb");
}

/// Empty DATA frames, which carry nothing and cost nothing under flow
/// control (CVE-2019-9518, and the h2 crate's RUSTSEC-2026-0258 of August
/// 2026, where they were queued without limit).
#[test]
fn empty_data_frames_rustsec_2026_0258() {
    let target = Target::start(Server::new());
    let mut ids = Ids::default();
    let mut out = Vec::new();
    let id = ids.next();
    headers(&mut out, id, &request("POST", "/echo"), false);
    for _ in 0..1_000_000 {
        frame(&mut out, DATA, 0, id, &[]);
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    let end = c
        .flood(&out)
        .unwrap_or_else(|| c.end(Duration::from_secs(10)));
    assert_goaway(&end, ENHANCE_YOUR_CALM, "GIONG-E1117", "empty DATA");
    target.heap_within(&mark, MIB, "empty DATA");
    target.cpu_within(&mark, 100 * MS, "empty DATA");
}

/// Floods of frames that each ask for little or no work: PING
/// (CVE-2019-9512), SETTINGS (CVE-2019-9515), PRIORITY (CVE-2019-9513),
/// WINDOW_UPDATE with nothing to send, RST_STREAM for closed streams and
/// frames of unknown types. The server answers PING and SETTINGS, so a
/// client that does not read would make it queue answers.
#[test]
fn control_frame_floods_cve_2019_9512_9513_9515() {
    type Writer = fn(&mut Vec<u8>);
    let floods: [(&str, Writer); 6] = [
        ("PING", ping),
        ("SETTINGS", |out| settings(out, &[])),
        ("PRIORITY", |out| {
            frame(out, PRIORITY, 0, 1001, &[0, 0, 0, 3, 16])
        }),
        ("WINDOW_UPDATE", |out| window_update(out, 0, 1)),
        ("RST_STREAM on closed stream", |out| rst(out, 1, CANCEL)),
        ("unknown type", |out| frame(out, 0xfa, 0, 0, b"unknown")),
    ];
    for (name, write) in floods {
        let target = Target::start(Server::new());
        let mut out = Vec::new();
        if name.starts_with("RST") {
            headers(&mut out, 1, &request("GET", "/"), true);
        }
        for _ in 0..1_000_000 {
            write(&mut out);
        }
        let mut c = Conn::open(target.connect(), &[]);
        c.ack();
        let mark = target.measure();
        let end = c
            .flood(&out)
            .unwrap_or_else(|| c.end(Duration::from_secs(10)));
        assert_goaway(&end, ENHANCE_YOUR_CALM, "GIONG-E1117", name);
        target.heap_within(&mark, MIB, name);
        target.cpu_within(&mark, 100 * MS, name);
    }
}

/// The same PING flood from a client that never reads: what the server
/// writes back piles up in its own buffer unless something stops it
/// (CVE-2019-9512's queue of PING acknowledgements).
#[test]
fn ping_flood_from_a_client_that_does_not_read() {
    let target = Target::start(Server::new());
    let mut out = Vec::new();
    for _ in 0..1_000_000 {
        ping(&mut out);
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    let mark = target.measure();
    // Written without reading, until the server stops taking it.
    c.stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let _ = c.send(&out);
    let end = c.end(Duration::from_secs(10));
    assert_goaway(&end, ENHANCE_YOUR_CALM, "GIONG-E1117", "unread PING flood");
    target.heap_within(&mark, MIB, "unread PING flood");
    target.cpu_within(&mark, 100 * MS, "unread PING flood");
}

/// SETTINGS frames full of INITIAL_WINDOW_SIZE entries (2,730 fit in one
/// frame) while many streams are open: a server that moves every stream
/// window for every entry does streams x entries of work per frame.
#[test]
fn settings_entries_times_open_streams() {
    // The streams' request deadline is pushed out of the way: under
    // ThreadSanitizer on CI the server took longer than 30 s to work
    // through the entries, the open streams timed out waiting for their
    // bodies, and the connection, with no stream left (so no work per entry
    // and nothing to refuse), ended idle with GOAWAY NO_ERROR. That defence
    // is not the one this attack tests.
    let target = Target::start(Server::new().request_timeout(Duration::from_secs(600)));
    let mut ids = Ids::default();
    let mut out = Vec::new();
    for _ in 0..100 {
        let id = ids.next();
        headers(&mut out, id, &request("POST", "/echo"), false);
    }
    // Under the sanitizers a frame of 2,730 entries takes the server longer
    // than the budget for frames that do no work refills (500 a second), so
    // it never refuses them, rightly; frames of one entry, more of them,
    // still test that budget there. The cost of many entries per frame is
    // the CPU bound, which the sanitizers do not check.
    let (entries, frames) = if cfg!(any(giong_tsan, giong_asan)) {
        (1, 30_000)
    } else {
        (2_730, 3_000)
    };
    let pairs: Vec<(u16, u32)> = (0..entries)
        .map(|i| (INITIAL_WINDOW_SIZE, if i % 2 == 0 { 1 } else { 65_535 }))
        .collect();
    for i in 0..frames {
        if entries == 1 {
            // One entry a frame: alternate between frames instead.
            let window = if i % 2 == 0 { 1 } else { 65_535 };
            settings(&mut out, &[(INITIAL_WINDOW_SIZE, window)]);
        } else {
            settings(&mut out, &pairs);
        }
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    let started = Instant::now();
    // The server may still be reading the entries when the last byte is
    // sent: wait for its answer, not a window sized for a fast build.
    let within = if cfg!(any(giong_tsan, giong_asan)) {
        WAIT * 4
    } else {
        WAIT
    };
    // Its SETTINGS ack for the preface's, then one for each of ours.
    let all_acked = |c: &Conn| c.settings_acks > frames;
    let end = c
        .flood(&out)
        .unwrap_or_else(|| c.end_unless(within, all_acked));
    if matches!(end, End::Open) && all_acked(&c) {
        // Every frame answered and none refused: the budget refills at
        // 500 frames a second after a burst of 1,000, so that is right only
        // for a server that took at least that long over them.
        let took = started.elapsed();
        let refill = Duration::from_millis((frames as u64 - 1_000) * 1_000 / 500);
        eprintln!("attack cost: SETTINGS entries: all {frames} frames answered in {took:?}");
        assert!(
            took >= refill,
            "SETTINGS entries: {frames} frames taken in {took:?}, faster than the budget refills ({refill:?})"
        );
    } else {
        assert_goaway(&end, ENHANCE_YOUR_CALM, "GIONG-E1117", "SETTINGS entries");
    }
    target.heap_within(&mark, 2 * MIB, "SETTINGS entries");
    target.cpu_within(&mark, 300 * MS, "SETTINGS entries");
}

/// Flow-control windows pushed past 2^31-1 (RFC 9113, section 6.9.1),
/// the class of nginx's CVE-2026-123007 (November 2026: a flood of
/// WINDOW_UPDATE frames grew nginx's send window past its limit, and a
/// later subtraction underflowed into a heap overflow). Each way must end
/// in FLOW_CONTROL_ERROR, never in a window that wraps.
#[test]
fn flow_control_windows_past_the_limit_nginx_cve_2026_123007() {
    // The connection window: one increment of 2^31-1 on top of 65,535.
    let target = Target::start(Server::new());
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    let mut out = Vec::new();
    window_update(&mut out, 0, 0x7fff_ffff);
    c.send(&out);
    let end = c.end(Duration::from_secs(10));
    assert_goaway(&end, FLOW_CONTROL_ERROR, "GIONG-E1115", "connection window");

    // The connection window again, by many small increments as in a
    // flood: the sum passes the limit long before the flood budget ends.
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    let mut out = Vec::new();
    for _ in 0..600 {
        window_update(&mut out, 0, 1 << 22);
    }
    c.send(&out);
    let end = c.end(Duration::from_secs(10));
    assert_goaway(
        &end,
        FLOW_CONTROL_ERROR,
        "GIONG-E1115",
        "connection window, flood",
    );

    // A stream window: a stream error, after which the connection serves on.
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    let mut out = Vec::new();
    let id = c.new_stream();
    headers(&mut out, id, &request("GET", "/wait"), true);
    window_update(&mut out, id, 0x7fff_ffff);
    let next = c.new_stream();
    headers(&mut out, next, &request("GET", "/"), true);
    c.send(&out);
    let reset = |f: &Frame| {
        f.kind == RST_STREAM && f.stream == id && f.payload == FLOW_CONTROL_ERROR.to_be_bytes()
    };
    let answered = |f: &Frame| f.kind == HEADERS && f.stream == next;
    let frames = c.frames_until(|frames| frames.iter().any(reset) && frames.iter().any(answered));
    assert!(
        frames.iter().any(|f| f.kind == RST_STREAM
            && f.stream == id
            && f.payload == FLOW_CONTROL_ERROR.to_be_bytes()),
        "no FLOW_CONTROL_ERROR reset: {frames:?}"
    );
    assert!(
        frames.iter().any(|f| f.kind == HEADERS && f.stream == next),
        "the next stream was not answered"
    );

    // SETTINGS_INITIAL_WINDOW_SIZE above 2^31-1.
    let mut c = Conn::open(target.connect(), &[(INITIAL_WINDOW_SIZE, 0x8000_0000)]);
    let end = c.end(Duration::from_secs(10));
    assert_goaway(&end, FLOW_CONTROL_ERROR, "GIONG-E1115", "initial window");

    // A stream window grown by WINDOW_UPDATE, then by a new initial window:
    // each step alone is within the limit, both together are not.
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    let mut out = Vec::new();
    let id = c.new_stream();
    headers(&mut out, id, &request("GET", "/wait"), true);
    window_update(&mut out, id, 0x7fff_0000);
    settings(&mut out, &[(INITIAL_WINDOW_SIZE, 0x7fff_ffff)]);
    c.send(&out);
    let end = c.end(Duration::from_secs(10));
    assert_goaway(
        &end,
        FLOW_CONTROL_ERROR,
        "GIONG-E1115",
        "window update then settings",
    );
}

/// The path nginx's CVE-2026-123007 took past the limit (November 2026):
/// a stream cancelled with DATA still queued gave the connection's send
/// window back credit it never spent, without checking the result against
/// 2^31-1, and a later WINDOW_UPDATE's check wrapped. Here the server has
/// spent the connection window on streams with small windows and holds
/// more of their responses; the client then fills the connection window to
/// exactly 2^31-1 and resets every stream. Nothing the streams held may
/// come back to the connection window: the connection serves on, and a
/// WINDOW_UPDATE of 1 is then past the limit.
#[test]
fn credit_of_reset_streams_stays_spent_nginx_cve_2026_123007() {
    const STREAMS: u32 = 10;
    const STREAM_WINDOW: u32 = 1_000;
    let target = Target::start(Server::new());
    let mut c = Conn::open(target.connect(), &[(INITIAL_WINDOW_SIZE, STREAM_WINDOW)]);
    c.ack();
    let mut out = Vec::new();
    let ids: Vec<u32> = (0..STREAMS).map(|_| c.new_stream()).collect();
    for &id in &ids {
        headers(&mut out, id, &request("GET", "/bytes?n=100000"), true);
    }
    c.send(&out);
    // Each stream's window spent, and as much of the connection's.
    let mut sent = 0;
    let frames = c.frames_until(|frames| {
        sent = frames
            .iter()
            .filter(|f| f.kind == DATA)
            .map(|f| f.payload.len())
            .sum::<usize>();
        sent >= (STREAMS * STREAM_WINDOW) as usize
    });
    assert_eq!(
        sent,
        (STREAMS * STREAM_WINDOW) as usize,
        "the server sent past the stream windows: {} frames",
        frames.len()
    );
    // The connection window to its maximum, exactly, then every stream
    // reset while the server holds the rest of its response.
    let left = 65_535 - sent as u32;
    let mut out = Vec::new();
    window_update(&mut out, 0, 0x7fff_ffff - left);
    for &id in &ids {
        rst(&mut out, id, CANCEL);
    }
    c.send(&out);
    // Still serving: nothing passed the limit so far.
    let id = c.new_stream();
    let mut out = Vec::new();
    headers(&mut out, id, &request("GET", "/"), true);
    c.send(&out);
    let frames = c.frames_until(|frames| frames.iter().any(|f| f.stream == id && f.kind == DATA));
    assert!(
        !frames.iter().any(|f| f.kind == GOAWAY),
        "a window at its maximum was refused: {frames:?}"
    );
    assert!(
        frames.iter().any(|f| f.stream == id && f.kind == DATA),
        "the connection stopped serving: {frames:?}"
    );
    // `ok` took two bytes of the window: two more bring it back to the
    // maximum, which a window holding credit of the reset streams would
    // pass. Then one more is past it.
    let mut out = Vec::new();
    window_update(&mut out, 0, 2);
    let id = c.new_stream();
    headers(&mut out, id, &request("GET", "/bytes?n=0"), true);
    c.send(&out);
    let frames =
        c.frames_until(|frames| frames.iter().any(|f| f.stream == id && f.kind == HEADERS));
    assert!(
        !frames.iter().any(|f| f.kind == GOAWAY)
            && frames.iter().any(|f| f.stream == id && f.kind == HEADERS),
        "the reset streams gave credit back to the connection window: {frames:?}"
    );
    let mut out = Vec::new();
    window_update(&mut out, 0, 1);
    c.send(&out);
    let end = c.end(Duration::from_secs(10));
    assert_goaway(
        &end,
        FLOW_CONTROL_ERROR,
        "GIONG-E1115",
        "credit of reset streams",
    );
}

/// A window made negative by a smaller SETTINGS_INITIAL_WINDOW_SIZE while
/// a response is half sent (legal: RFC 9113, section 6.9.2), then opened
/// wide: the response must come out whole and exact, the arithmetic
/// neither wrapping nor losing bytes.
#[test]
fn a_negative_window_opened_wide_sends_the_response_exactly() {
    let target = Target::start(Server::new());
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    let mut out = Vec::new();
    let id = c.new_stream();
    headers(&mut out, id, &request("GET", "/bytes?n=200000"), true);
    c.send(&out);
    // Read until the first window (65,535 bytes) is used up.
    let mut body = 0;
    while body < 65_535 {
        let f = c.read_frame().expect("the response");
        if f.kind == DATA && f.stream == id {
            body += f.payload.len();
        }
    }
    let mut out = Vec::new();
    settings(&mut out, &[(INITIAL_WINDOW_SIZE, 0)]);
    window_update(&mut out, id, 0x7fff_ffff);
    window_update(&mut out, 0, 0x7fff_0000);
    c.send(&out);
    let mut ended = false;
    while !ended {
        let f = c.read_frame().expect("the rest of the response");
        if f.kind == DATA && f.stream == id {
            body += f.payload.len();
            ended = f.flags & END_STREAM != 0;
        }
        assert!(
            !(f.kind == GOAWAY || f.kind == RST_STREAM),
            "the server gave up: {f:?}"
        );
    }
    assert_eq!(body, 200_000);
}

/// A client that asks for large responses and never opens its windows
/// (CVE-2019-9511 "data dribble" and CVE-2019-9517 "internal data
/// buffering"): the answers the server holds are bounded by its budget
/// for unsent responses, not by what was asked.
#[test]
fn slow_read_of_large_responses_cve_2019_9511_9517() {
    let target = Target::start(Server::new());
    let mut conns = Vec::new();
    let mark = target.measure();
    for _ in 0..4 {
        let mut c = Conn::open(target.connect(), &[(INITIAL_WINDOW_SIZE, 1)]);
        c.ack();
        let mut out = Vec::new();
        for _ in 0..100 {
            let id = c.new_stream();
            headers(&mut out, id, &request("GET", "/bytes?n=1000000"), true);
        }
        c.send(&out);
        conns.push(c);
    }
    std::thread::sleep(Duration::from_secs(2));
    // 4 connections x 100 streams x 1 MB asked for: 400 MB. Each
    // connection's budget is 16 MiB.
    target.heap_within(&mark, 4 * 20 * MIB, "slow read of large responses");
    target.cpu_within(&mark, 2_000 * MS, "slow read");
    drop(conns);
}

/// Opens `conns` connections with SETTINGS_INITIAL_WINDOW_SIZE at exactly
/// 0 and asks for 1 MB on 100 streams of each, then waits for the server
/// to do what it will.
fn zero_window_conns(target: &Target, conns: usize) -> Vec<Conn> {
    let conns: Vec<Conn> = (0..conns)
        .map(|_| {
            let mut c = Conn::open(target.connect(), &[(INITIAL_WINDOW_SIZE, 0)]);
            c.ack();
            let mut out = Vec::new();
            for _ in 0..100 {
                let id = c.new_stream();
                headers(&mut out, id, &request("GET", "/bytes?n=1000000"), true);
            }
            c.send(&out);
            c
        })
        .collect();
    std::thread::sleep(Duration::from_secs(2));
    conns
}

/// A client that sets SETTINGS_INITIAL_WINDOW_SIZE to exactly 0, asks for
/// a large response on every stream it may open and never opens a window
/// ("HTTP2Crash", Okta, August 2026; CVE-2026-59762 and four more). No
/// frame is malformed: RFC 9113 allows the value and asks for no bound
/// on what waits. A server that builds every response and keeps it until
/// the client takes it holds all that was asked for, then frees it in
/// one burst when the connection closes. Here handlers wait once a
/// connection holds its budget of unsent bytes, not one body byte goes
/// out, and closing the connections costs little and leaves nothing
/// behind.
#[test]
fn zero_initial_window_http2crash() {
    let target = Target::start(Server::new());
    let before = target.measure();
    let mut conns = zero_window_conns(&target, 4);
    // 4 connections x 100 streams x 1 MB asked for: 400 MB. Each
    // connection may hold 1 MiB of responses not sent yet (the larger of
    // `max_body_size` and 1 MiB), so two handlers of 1 MB ran on each.
    target.heap_within(&before, 4 * 4 * MIB, "zero window, large responses");
    target.cpu_within(&before, 500 * MS, "zero window, large responses");
    let started = target.started();
    assert!(started <= 4 * 4, "{started} handlers ran for 400 requests");
    for c in &mut conns {
        // What the server sent so far: response heads at most.
        c.stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        while let Some(f) = c.read_frame() {
            assert!(
                !(f.kind == DATA && !f.payload.is_empty()),
                "{} body bytes into a window of 0",
                f.payload.len()
            );
            assert!(f.kind != GOAWAY, "the server gave up: {f:?}");
        }
    }

    // The close: everything held goes at once.
    let close = target.measure();
    drop(conns);
    let until = Instant::now() + Duration::from_secs(20);
    while target.held_since(&before) > (64 * KIB) as i64 {
        assert!(
            Instant::now() < until,
            "{} bytes still held after the connections closed",
            target.held_since(&before)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    target.wait_idle();
    target.heap_within(&close, MIB, "zero window, the close");
    target.cpu_within(&close, 50 * MS, "zero window, the close");
}

/// The same client, which then closes its side only and goes on reading.
/// Its requests were complete, so the ones that waited still run, as
/// many at a time as the budget lets, and each answer is reset as soon
/// as flow control blocks it, since no WINDOW_UPDATE can come any more:
/// the server holds no more than before while it works through them,
/// then ends the connection without an error. That work is what the 400
/// requests cost when a client reads them, not more.
#[test]
fn zero_initial_window_then_a_half_close_http2crash() {
    let target = Target::start(Server::new());
    let before = target.measure();
    let mut conns = zero_window_conns(&target, 4);
    let close = target.measure();
    for c in &conns {
        c.stream.shutdown(std::net::Shutdown::Write).unwrap();
    }
    let asked = Instant::now();
    for c in &mut conns {
        match c.end(Duration::from_secs(30)) {
            End::GoAway(0, _) => {}
            other => panic!("the server ended the connection with {other:?}"),
        }
        // Then the resets of its streams, until the server closes: within
        // the 30 s read timeout `end` set, between two frames. Not a bound
        // on the whole: under ThreadSanitizer, beside the other attacks of
        // this suite, the four connections took 9 s on x86 and over 25 s on
        // the arm64 runner (#940), where alone they take 1 s.
        loop {
            match c.try_read_frame() {
                Ok(Some(f)) => assert!(
                    !(f.kind == DATA && !f.payload.is_empty()),
                    "{} body bytes into a window of 0",
                    f.payload.len()
                ),
                Ok(None) => break,
                Err(e) => panic!("the server kept a half-closed connection open: {e}"),
            }
        }
    }
    target.wait_idle();
    eprintln!(
        "attack cost: zero window, the half close: {} handlers ran in {:?}",
        target.started(),
        asked.elapsed()
    );
    target.heap_within(&close, MIB, "zero window, the half close");
    target.cpu_within(&close, 400 * MS, "zero window, the half close");
    drop(conns);
    let until = Instant::now() + Duration::from_secs(20);
    while target.held_since(&before) > (64 * KIB) as i64 {
        assert!(
            Instant::now() < until,
            "{} bytes still held after the connections closed",
            target.held_since(&before)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Streams beyond SETTINGS_MAX_CONCURRENT_STREAMS once the client has
/// acknowledged it: refused, and never more handlers at once than the
/// limit.
#[test]
fn streams_beyond_the_concurrency_limit() {
    let target = Target::start(Server::new());
    let mut ids = Ids::default();
    let mut out = Vec::new();
    for _ in 0..10_000 {
        let id = ids.next();
        headers(&mut out, id, &request("GET", "/wait"), true);
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    let _ = c.flood(&out);
    let _ = c.end(Duration::from_secs(2));
    let most = target
        .seen
        .most_running
        .load(std::sync::atomic::Ordering::SeqCst);
    assert!(most <= 100, "{most} handlers at once");
    target.heap_within(&mark, 4 * MIB, "streams over the limit");
    target.cpu_within(&mark, 300 * MS, "streams over the limit");
}

/// Thousands of small fields in one request (cookie crumbs, RFC 9113
/// section 8.2.3 lets a client split `cookie` into many): bound by
/// `max_head_size` decoded, whatever HPACK made of them on the wire.
#[test]
fn thousands_of_cookie_crumbs() {
    let target = Target::start(Server::new());
    let mut ids = Ids::default();
    let mut out = Vec::new();
    // `cookie` enters the dynamic table once; then each crumb is one byte.
    let id = ids.next();
    let mut block = request("GET", "/");
    literal_indexed(&mut block, b"cookie", b"a=b");
    for _ in 0..14_000 {
        indexed(&mut block, 62);
    }
    let mut first = true;
    for piece in block.chunks(16 * 1024 - 9) {
        let kind = if first { HEADERS } else { CONTINUATION };
        let last = piece.as_ptr_range().end == block.as_ptr_range().end;
        let flags = if last { END_HEADERS } else { 0 } | if first { END_STREAM } else { 0 };
        frame(&mut out, kind, flags, id, piece);
        first = false;
    }
    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    c.continue_from(ids);
    let mark = target.measure();
    // The request is refused: 431, its stream reset, or the connection
    // ended (which the flood itself may already have seen).
    let ended = c.flood(&out);
    let frames = match ended {
        Some(_) => Vec::new(),
        None => c.frames_until(|frames| {
            frames
                .iter()
                .any(|f| matches!(f.kind, HEADERS | RST_STREAM | GOAWAY))
        }),
    };
    assert_eq!(target.started(), 0, "a handler saw 14,000 cookies");
    // A server that closes while the flood is still arriving resets the
    // connection, and a reset can discard its GOAWAY before the client
    // reads it: a closed connection is an answer too.
    assert!(
        ended.is_some() || !frames.is_empty() || !matches!(c.end(WAIT), End::Open),
        "no answer at all"
    );
    target.heap_within(&mark, MIB, "cookie crumbs");
    target.cpu_within(&mark, 100 * MS, "cookie crumbs");
}

/// A client that announces a huge SETTINGS_HEADER_TABLE_SIZE (2^32-1):
/// the server's encoder must not grow its table to it, and a header
/// block that raises the server's own table past what it announced is a
/// COMPRESSION_ERROR (RFC 7541, section 6.3).
#[test]
fn header_table_sizes_beyond_any_limit() {
    let target = Target::start(Server::new());
    let mut out = Vec::new();
    let mut c = Conn::open(target.connect(), &[(1, u32::MAX)]);
    c.ack();
    let mark = target.measure();
    for _ in 0..50 {
        let id = c.new_stream();
        headers(&mut out, id, &request("GET", "/bytes?n=10"), true);
    }
    c.send(&out);
    let answers = |frames: &[Frame]| frames.iter().filter(|f| f.kind == HEADERS).count();
    let frames = c.frames_until(|frames| answers(frames) >= 50);
    assert!(answers(&frames) >= 50, "not every request was answered");
    target.heap_within(&mark, MIB, "huge header table");

    let mut c = Conn::open(target.connect(), &[]);
    c.ack();
    let mut out = Vec::new();
    let mut block = Vec::new();
    // A dynamic table size update to 1 MiB, past the 4,096 announced.
    integer(&mut block, 0x20, 5, 1 << 20);
    block.extend_from_slice(&request("GET", "/"));
    headers(&mut out, 1, &block, true);
    c.send(&out);
    let end = c.end(Duration::from_secs(10));
    assert_goaway(
        &end,
        COMPRESSION_ERROR,
        "",
        "table size update past the limit",
    );
    let _ = KIB;
}

/// One connection of an HTTP/2 Bomb: SETTINGS_INITIAL_WINDOW_SIZE of 0,
/// one entry (`name`, `value`) put into the HPACK dynamic table by the
/// first request, then `streams` requests for `path` whose blocks name
/// that entry `refs` times, one byte on the wire each. Returns the
/// connection and the bytes its requests took on the wire. (The client
/// also sets SETTINGS_HEADER_TABLE_SIZE to 0, so that every answer spells
/// its status out and the test can read it without an HPACK decoder.)
fn bomb_conn(
    target: &Target,
    (name, value): (&[u8], &[u8]),
    refs: usize,
    streams: usize,
    (method, path): (&str, &str),
    end_stream: bool,
) -> (Conn, usize) {
    const HEADER_TABLE_SIZE: u16 = 1;
    let mut c = Conn::open(
        target.connect(),
        &[(INITIAL_WINDOW_SIZE, 0), (HEADER_TABLE_SIZE, 0)],
    );
    c.ack();
    let mut out = Vec::new();
    for i in 0..streams {
        let id = c.new_stream();
        let mut block = request(method, path);
        if i == 0 {
            literal_indexed(&mut block, name, value);
        } else {
            indexed(&mut block, 62);
        }
        for _ in 1..refs {
            indexed(&mut block, 62);
        }
        headers(&mut out, id, &block, end_stream);
    }
    c.send(&out);
    (c, out.len())
}

/// The status a response block starts with, from a server whose encoder
/// has no dynamic table: a static entry (200, 204, 206, 304, 400, 404,
/// 500) or a literal with the name `:status` and three digits not
/// Huffman-coded.
fn status_of(mut block: &[u8]) -> Option<u16> {
    // A dynamic table size update to 0 comes first, once.
    if block.first() == Some(&0x20) {
        block = &block[1..];
    }
    match *block.first()? {
        0x88 => Some(200),
        0x89 => Some(204),
        0x8a => Some(206),
        0x8b => Some(304),
        0x8c => Some(400),
        0x8d => Some(404),
        0x8e => Some(500),
        // Without indexing or never indexed, name 8 to 14 (`:status`).
        0x08..=0x0e | 0x18..=0x1e if block.get(1) == Some(&3) => {
            std::str::from_utf8(block.get(2..5)?).ok()?.parse().ok()
        }
        _ => None,
    }
}

/// Waits until the server's worker holds at most `bytes` above `mark`,
/// for 30 s at most.
fn held_falls_to(target: &Target, mark: &crate::TargetMark, bytes: u64, what: &str) {
    let until = Instant::now() + Duration::from_secs(30);
    while target.held_since(mark) > bytes as i64 {
        assert!(
            Instant::now() < until,
            "{what}: {} bytes still held",
            target.held_since(mark)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The HTTP/2 Bomb (Calif, June 2026; CVE-2026-47774 in Envoy,
/// CVE-2026-49160 in IIS; nginx 1.29.8 added `max_headers` against it), in
/// the numbers it was reported with: SETTINGS_INITIAL_WINDOW_SIZE of 0, so
/// that no response body can leave, then streams of 2,000 near-empty
/// fields each, every field one byte on the wire (a reference to one
/// HPACK entry). A server that keeps each decoded field in a structure of
/// its own, for as long as the window keeps the stream open, holds far
/// more than it was sent.
///
/// Here a field counts its name, its value and 32 bytes against
/// `max_head_size` as it is decoded, so 2,000 fields of one byte are over
/// the default 64 KiB: each stream is answered with 431 at once, in a
/// HEADERS frame that ends it (no body for the window to hold back),
/// nothing of the block is kept, and no handler runs.
#[test]
fn http2_bomb_of_near_empty_fields_behind_a_zero_window() {
    const CONNS: usize = 4;
    const STREAMS: usize = 128;
    let target = Target::start(Server::new());
    let before = target.measure();
    let mut conns = Vec::new();
    let mut sent = 0;
    for _ in 0..CONNS {
        let request = ("GET", "/bytes?n=1000000");
        let (c, n) = bomb_conn(&target, (b"a", b""), 2_000, STREAMS, request, true);
        sent += n;
        conns.push(c);
    }
    for c in &mut conns {
        let answered = |frames: &[Frame]| frames.iter().filter(|f| f.kind == HEADERS).count();
        let ended = |frames: &[Frame]| frames.iter().any(|f| f.kind == GOAWAY);
        let frames = c.frames_until(|f| answered(f) >= STREAMS || ended(f));
        assert!(!ended(&frames), "the server gave up: {frames:?}");
        assert_eq!(answered(&frames), STREAMS, "streams answered");
        for f in frames.iter().filter(|f| f.kind == HEADERS) {
            assert_eq!(status_of(&f.payload), Some(431), "stream {}", f.stream);
            assert!(
                f.flags & END_STREAM != 0,
                "a 431 the window can hold open on stream {}",
                f.stream
            );
        }
    }
    assert_eq!(target.started(), 0, "a handler saw a bomb");
    // 512 streams of 2,000 fields: a million fields in a megabyte of frames.
    let peak = target.heap_within(&before, MIB, "HTTP/2 Bomb, 2,000 fields a stream");
    target.cpu_within(&before, 300 * MS, "HTTP/2 Bomb, 2,000 fields a stream");
    eprintln!(
        "attack cost: HTTP/2 Bomb, 2,000 fields a stream: {sent} B sent, {peak} B held at most"
    );
    // Nothing waits for the window: the connections hold what idle ones do.
    held_falls_to(&target, &before, 256 * KIB, "HTTP/2 Bomb, answered");
    drop(conns);
    // What a closed connection leaves is its buffers, which the worker
    // keeps for the next connection: the one it read into and two for its
    // output (one of them being written), 16 KiB each at most (a larger one
    // is freed). How far each grew depends on how much of the flood one
    // read and one write took, so on the machine: 37 to 84 KB measured.
    const POOLED: u64 = CONNS as u64 * 3 * 16 * KIB;
    held_falls_to(&target, &before, POOLED + 64 * KIB, "HTTP/2 Bomb, closed");
}

/// The same bomb from a client that knows the limit: every stream stays
/// just under `max_head_size`, so that its request is accepted and kept,
/// and is then held open, by a body that never comes or by the window of
/// 0. Two blocks: 1,980 fields of one byte (what the server keeps of a
/// field is five bytes, `a: ` and the line's end), and 16 references to
/// one field of 4 KB (the HPACK bomb, cut to fit: 16 bytes on the wire
/// are 64 KB of head, on each of 100 streams, on every connection).
///
/// What bounds it: each head by `max_head_size`, a connection's by its
/// streams, and all the heads a worker holds, past 4 KiB each, by its
/// budget for requests (`max_buffered_request_bytes`), which refuses the
/// streams that do not fit with REFUSED_STREAM. Until this test found it
/// (December 2026) heads did not count against that budget over HTTP/2:
/// 16 connections sending 13 KB each held 104 MB, 507 bytes for each byte
/// sent, and each further connection 6.5 MB more. The requests are held
/// for `request_timeout` (the body that never comes) or `write_timeout`
/// (the window), not longer.
#[test]
fn http2_bomb_just_under_the_head_limit() {
    const CONNS: usize = 4;
    const STREAMS: usize = 100;
    const BUDGET: u64 = 4 * MIB;
    let big = [b'b'; 4000];
    type Field<'a> = (&'a [u8], &'a [u8]);
    let blocks: [(&str, Field<'_>, usize); 2] = [
        ("1,980 one-byte fields", (b"a", b""), 1_980),
        ("16 references to 4 KB", (b"x-bomb", &big), 16),
    ];
    let holds = [
        ("a body that never comes", ("POST", "/echo"), false),
        ("a window of 0", ("GET", "/bytes?n=1000000"), true),
    ];
    for (block, entry, refs) in blocks {
        for (hold, request, end_stream) in holds {
            let what = format!("HTTP/2 Bomb, {block}, {hold}");
            let server = Server::new()
                .max_buffered_request_bytes(BUDGET as usize)
                .request_timeout(Duration::from_secs(3));
            let target = Target::start(server);
            let before = target.measure();
            let mut conns = Vec::new();
            let mut sent = 0;
            for _ in 0..CONNS {
                let (c, n) = bomb_conn(&target, entry, refs, STREAMS, request, end_stream);
                sent += n;
                conns.push(c);
            }
            // Every stream is answered, refused or waiting once the server
            // has read them all: the last one's fate is not known to the
            // client, so the test waits for the heap to stop growing.
            std::thread::sleep(Duration::from_secs(1));
            // The budget; 4 KiB of each head, which do not count; and for
            // the window of 0, the responses a connection may hold unsent
            // (4 MiB, as in `zero_initial_window_http2crash`); then what
            // 400 streams cost on their own.
            let free = (CONNS * STREAMS) as u64 * 4 * KIB;
            let responses = if end_stream {
                CONNS as u64 * 4 * MIB
            } else {
                0
            };
            let bound = BUDGET + free + responses + MIB;
            let peak = target.heap_within(&before, bound, &what);
            target.cpu_within(&before, 500 * MS, &what);
            eprintln!(
                "attack cost: {what}: {sent} B sent, {peak} B held at most, {:.0} held for each sent",
                peak as f64 / sent as f64
            );
            if !end_stream {
                // No handler ran, and the requests go when their time is
                // up, while the connections stay open.
                assert_eq!(target.started(), 0, "{what}");
                held_falls_to(&target, &before, 512 * KIB, &what);
            }
            for c in &mut conns {
                c.stream
                    .set_read_timeout(Some(Duration::from_millis(50)))
                    .unwrap();
                while let Some(f) = c.read_frame() {
                    assert!(
                        !(f.kind == DATA && !f.payload.is_empty()),
                        "{what}: {} body bytes into a window of 0",
                        f.payload.len()
                    );
                    assert!(f.kind != GOAWAY, "{what}: the server gave up: {f:?}");
                }
            }
            // What stays is the worker's own (its caches of buffers and of
            // task memory), not the connections'.
            drop(conns);
            held_falls_to(&target, &before, 256 * KIB, &what);
            target.wait_idle();
        }
    }
}
