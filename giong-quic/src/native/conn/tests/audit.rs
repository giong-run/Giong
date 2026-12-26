//! What always holds inside a connection, whatever came: looked at by the
//! simulation (`native/torture.rs`) after every step.

use std::collections::HashSet;

use super::*;

/// `Err` with `what` unless `ok`.
fn check(ok: bool, what: impl FnOnce() -> String) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(what())
    }
}

impl Connection {
    /// Checks the connection's books against each other.
    pub(crate) fn audit(&self) -> Result<(), String> {
        if self.has_ended() {
            return Ok(());
        }
        let path = self.data_path();
        let (mut here, mut before) = (0u64, 0u64);
        let mut tokens = HashSet::new();
        for i in 0..3 {
            for p in self.spaces[i].sent() {
                tokens.insert(p.token);
                if !p.in_flight {
                    continue;
                }
                if p.path == self.spaces[i].path {
                    here += u64::from(p.size);
                } else if self.prev_path.as_ref().is_some_and(|o| o.path == p.path) {
                    before += u64::from(p.size);
                }
            }
        }
        check(here == self.in_flight, || {
            format!("{} bytes in flight, counted {here}", self.in_flight)
        })?;
        if let Some(prev) = self.prev_path.as_ref().filter(|p| p.path != path) {
            check(before == prev.in_flight, || {
                format!("{} in flight on the last path: {before}", prev.in_flight)
            })?;
        }
        if let Some(t) = self.retx.keys().find(|t| !tokens.contains(t)) {
            return Err(format!("records {t} of a packet no longer sent"));
        }
        let mut queued = HashSet::new();
        for id in self.send_queue.iter() {
            check(queued.insert(id), || format!("{id:?} queued twice"))?;
        }
        let mut buffered = 0;
        let mut sent = 0;
        for (id, s) in &self.streams {
            let Some(send) = &s.send else { continue };
            if send.reset.is_none() {
                buffered += send.buf.unacked();
                sent += send.buf.next_offset();
            }
            check(!send.queued || queued.contains(id), || {
                format!("{id:?} says it is queued")
            })?;
            check(send.queued || !self.stream_has_data(send), || {
                format!("{id:?} has something to send and is not queued: {send:?}")
            })?;
            check(send.buf.next_offset() <= send.max_data, || {
                format!("{id:?} sent past its limit")
            })?;
        }
        check(buffered == self.buffered, || {
            format!("{} bytes held, counted {buffered}", self.buffered)
        })?;
        check(self.flow.sent <= self.flow.send_max, || {
            format!("sent {} of {}", self.flow.sent, self.flow.send_max)
        })?;
        check(sent <= self.flow.sent, || {
            format!("streams sent {sent}, the connection {}", self.flow.sent)
        })?;
        check(self.flow.received <= self.flow.recv_max, || {
            "received past the connection's limit".to_string()
        })?;
        for (queue, bytes) in [
            (&self.datagrams_in, self.datagrams_in_bytes),
            (&self.datagrams_out, self.datagrams_out_bytes),
        ] {
            let n: usize = queue.iter().map(queued_size).sum();
            check(n == bytes, || {
                format!("datagrams of {n} bytes, not {bytes}")
            })?;
        }
        if !self.remote_cids.is_empty() {
            let used = self.remote_cids.get(&self.remote_seq).map(|c| c.0);
            check(used == Some(self.remote_cid), || {
                format!("sends to {:?}, not one held", self.remote_cid)
            })?;
        }
        check(
            self.local_cids.values().any(|(c, _)| *c == self.local_cid),
            || "its own ID is not one of its IDs".to_string(),
        )
    }

    /// Whether something was sent that an ACK or a timer has yet to settle.
    pub(crate) fn under_way(&self) -> bool {
        self.loss_timer().is_some()
    }

    /// Checks that nothing is left of the streams: both sides are done and
    /// everything was acknowledged.
    pub(crate) fn audit_quiet(&self) -> Result<(), String> {
        check(self.streams.is_empty(), || {
            format!("streams left: {:?}", self.streams)
        })?;
        check(self.buffered == 0, || {
            format!("{} bytes held", self.buffered)
        })?;
        check(self.send_queue.is_empty(), || "streams queued".to_string())?;
        check(self.accept_queue.is_empty(), || "not accepted".to_string())?;
        // Every byte received was read or thrown away, so the whole window
        // is the peer's again.
        check(self.flow.received == self.flow.consumed, || {
            format!(
                "received {} and consumed {}",
                self.flow.received, self.flow.consumed
            )
        })?;
        for l in [&self.bidi, &self.uni] {
            check(l.remote_opened == l.remote_closed, || {
                format!(
                    "{} streams opened, {} closed",
                    l.remote_opened, l.remote_closed
                )
            })?;
        }
        Ok(())
    }

    /// `payload` as the frames of the next 1-RTT packet of the peer's.
    pub(crate) fn takes_frames(&mut self, now: Instant, payload: &[u8]) {
        let pn = self.spaces[2].largest_received().map_or(0, |l| l + 1);
        self.handle_payload(now, SpaceId::Data, Kind::Short, pn, payload)
            .expect("frames a peer may send");
    }

    /// Whether a packet of the peer's came with the 1-RTT keys in use, or
    /// they are the first.
    pub(crate) fn heard_with_these_keys(&self) -> bool {
        self.key_updates == 0 || self.phase_first_received.is_some()
    }

    /// The Source Connection ID of the client that a server's connection
    /// was made for, and the state of its recovery, for a failure's report.
    pub(crate) fn describe(&self) -> String {
        format!(
            "{:?} confirmed={} remote={:?} validated={} challenge={} bytes={}/{} \
             in_flight={} cwnd={} pto_count={} probes={:?} buffered={} streams={} queue={:?} flow={:?} rtt={:?} \
             mtu={} keys={:?} phase={}/{} unacked={} idle={:?} timer={:?} paced={:?} due=[max_data {} \
             resets {:?} stops {:?} windows {:?}] {}",
            self.state,
            self.confirmed,
            self.remote,
            self.validated,
            self.challenge.is_some(),
            self.bytes_in,
            self.bytes_out,
            self.in_flight,
            self.cc.window(),
            self.pto_count,
            self.probes,
            self.buffered,
            self.streams.len(),
            self.send_queue.iter().collect::<Vec<_>>(),
            self.flow,
            self.rtt.smoothed,
            self.mtu.current(),
            self.keys.each_ref().map(|k| k.is_some()),
            self.key_updates,
            self.phase_acked,
            self.spaces[2].sent().count(),
            self.idle_deadline,
            self.loss_timer(),
            self.paced_until,
            self.flow.max_data_due,
            self.resets_due,
            self.stops_due,
            self.windows_due,
            self.streams
                .iter()
                .map(|(id, s)| {
                    let send = s.send.as_ref().map(|s| (s.buf.end(), s.max_data));
                    let recv = s.recv.as_ref();
                    let recv = recv.map(|r| (r.highest(), r.max_data, r.max_data_due));
                    format!("{}: {send:?} {recv:?}, ", id.0)
                })
                .collect::<String>(),
        )
    }
}
