//! When to renew, when to ask the authority about it, and how long to wait
//! after a failure. Only arithmetic: no clock, no I/O.

use std::hash::{BuildHasher, RandomState};
use std::ops::RangeInclusive;
use std::time::{Duration, SystemTime};

use giong_tls::sibling::acme::utc;

const MINUTE: Duration = Duration::from_secs(60);
pub(super) const HOUR: Duration = Duration::from_secs(3600);
pub(super) const DAY: Duration = Duration::from_secs(24 * 3600);

/// The time a certificate lives; nothing if its dates are the wrong way
/// round.
pub(super) fn lifetime(not_before: SystemTime, not_after: SystemTime) -> Duration {
    not_after.duration_since(not_before).unwrap_or_default()
}

/// When to renew if the authority does not say: with a third of the life
/// left, or a half of one under ten days (what Let's Encrypt asks for).
pub(super) fn without_advice(not_before: SystemTime, not_after: SystemTime) -> SystemTime {
    let life = lifetime(not_before, not_after);
    let left = life / if life < 10 * DAY { 2 } else { 3 };
    not_after.checked_sub(left).unwrap_or(not_before)
}

/// With a sixth of the life left a certificate is renewed whatever the
/// authority's advice, and failures are reported as urgent.
pub(super) fn latest(not_before: SystemTime, not_after: SystemTime) -> SystemTime {
    let left = lifetime(not_before, not_after) / 6;
    not_after.checked_sub(left).unwrap_or(not_before)
}

/// A random moment in `window` (RFC 9773, 4.2): certificates issued on the
/// same day are then not renewed at the same moment.
pub(super) fn moment_in(window: &RangeInclusive<SystemTime>) -> SystemTime {
    let length = window
        .end()
        .duration_since(*window.start())
        .unwrap_or_default();
    *window.start() + Duration::from_secs(length.mul_f64(random()).as_secs())
}

/// A number from 0 to 1.
fn random() -> f64 {
    (RandomState::new().hash_one(()) >> 11) as f64 / (1u64 << 53) as f64
}

/// How long to wait after the `failures`th failure in a row, for a
/// certificate that lives for `life`: 1, 10 and 100 minutes, then a day, or
/// a twentieth of a short life. Never less than the authority asked for
/// with Retry-After, up to a day.
pub(super) fn backoff(failures: u32, life: Duration, retry_after: Option<Duration>) -> Duration {
    let longest = (life / 20).clamp(10 * MINUTE, DAY);
    let wait = match failures {
        0 | 1 => MINUTE,
        2 => 10 * MINUTE,
        3 => 100 * MINUTE,
        _ => DAY,
    };
    let wait = wait.min(longest).max(retry_after.unwrap_or_default());
    // Up to a tenth more, so that servers that failed together do not come
    // back together.
    let wait = wait.min(DAY).mul_f64(1.0 + random() / 10.0);
    Duration::from_secs(wait.as_secs())
}

/// When to ask for the authority's advice again: when it said, but at
/// least twice a day and at most once a minute.
pub(super) fn next_check(retry_after: Option<Duration>) -> Duration {
    retry_after.unwrap_or(6 * HOUR).clamp(MINUTE, 12 * HOUR)
}

/// A Retry-After header: seconds, or the date of an HTTP date.
pub(super) fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u32>() {
        return Some(Duration::from_secs(secs.into()));
    }
    // "Sun, 06 Nov 1994 08:49:37 GMT", the one form servers may send.
    let mut parts = value.split(' ').skip(1);
    let day = parts.next()?.parse().ok()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let name = parts.next()?;
    let month = month.iter().position(|m| *m == name)? as u8 + 1;
    let year = parts.next()?.parse().ok()?;
    let mut time = parts.next()?.splitn(3, ':').map(|n| n.parse::<u8>().ok());
    let time = [time.next()??, time.next()??, time.next()??];
    let at = utc(year, [month, day, time[0], time[1], time[2]])?;
    (parts.next() == Some("GMT")).then(|| at.duration_since(now).unwrap_or_default())
}

/// An RFC 3339 time, to the second.
pub(super) fn rfc3339(text: &str) -> Option<SystemTime> {
    let digits = |at: RangeInclusive<usize>| {
        let part = text.get(at)?;
        let plain = part.bytes().all(|b| b.is_ascii_digit());
        plain.then(|| part.parse::<i64>().ok())?
    };
    let byte = |at: usize| text.as_bytes().get(at).copied();
    if [byte(4), byte(7), byte(13), byte(16)] != b"--::".map(Some)
        || !matches!(byte(10), Some(b'T' | b't' | b' '))
    {
        return None;
    }
    let part = |at| digits(at).and_then(|n| u8::try_from(n).ok());
    let at = utc(
        digits(0..=3)?,
        [
            part(5..=6)?,
            part(8..=9)?,
            part(11..=12)?,
            part(14..=15)?,
            part(17..=18)?,
        ],
    )?;
    let rest = text.get(19..)?;
    let zone = match rest.strip_prefix('.') {
        Some(fraction) => fraction.trim_start_matches(|c: char| c.is_ascii_digit()),
        None => rest,
    };
    if matches!(zone, "Z" | "z") {
        return Some(at);
    }
    // An offset: "+07:00" is seven hours ahead of UTC.
    let zone = zone.is_ascii().then_some(zone)?;
    let (sign, offset) = zone.split_at_checked(1)?;
    let (hours, minutes) = offset.split_once(':')?;
    let offset = Duration::from_secs(
        u64::from(hours.parse::<u8>().ok()?) * 3600 + u64::from(minutes.parse::<u8>().ok()?) * 60,
    );
    match sign {
        "+" => at.checked_sub(offset),
        "-" => at.checked_add(offset),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn renewal_without_advice() {
        let day = 24 * 3600;
        assert_eq!(without_advice(at(0), at(90 * day)), at(60 * day));
        assert_eq!(without_advice(at(0), at(45 * day)), at(30 * day));
        assert_eq!(without_advice(at(0), at(6 * day)), at(3 * day));
        assert_eq!(latest(at(0), at(90 * day)), at(75 * day));
        // Dates the wrong way round: at once.
        assert_eq!(without_advice(at(10), at(5)), at(5));
    }

    #[test]
    fn a_moment_is_in_its_window_and_differs() {
        let window = at(1000)..=at(1000 + 3600);
        let moments: Vec<_> = (0..200).map(|_| moment_in(&window)).collect();
        assert!(moments.iter().all(|m| window.contains(m)));
        assert!(moments.iter().any(|m| *m < at(1900)));
        assert!(moments.iter().any(|m| *m > at(3700)));
    }

    #[test]
    fn failures_wait_longer_and_longer() {
        let minutes = |failures, life, asked| {
            let wait = backoff(failures, life, asked);
            // The random part on top is under a tenth.
            wait.as_secs_f64() / 60.0
        };
        for (failures, wait) in [(1, 1.0), (2, 10.0), (3, 100.0), (4, 1440.0), (99, 1440.0)] {
            let got = minutes(failures, 90 * DAY, None);
            assert!((wait..=wait * 1.1).contains(&got), "{failures}: {got}");
        }
        // Six days of life: at most 7.2 hours.
        assert!((432.0..=475.3).contains(&minutes(9, 6 * DAY, None)));
        assert!((30.0..=33.0).contains(&minutes(1, 90 * DAY, Some(30 * MINUTE))));
        assert!((1440.0..=1584.0).contains(&minutes(1, 90 * DAY, Some(400 * DAY))));
    }

    #[test]
    fn the_authority_is_asked_twice_a_day_at_least() {
        assert_eq!(next_check(None), 6 * HOUR);
        assert_eq!(next_check(Some(Duration::ZERO)), MINUTE);
        assert_eq!(next_check(Some(2 * HOUR)), 2 * HOUR);
        assert_eq!(next_check(Some(9 * DAY)), 12 * HOUR);
    }

    #[test]
    fn times_as_authorities_write_them() {
        let now = at(784_111_700);
        let secs = |v| retry_after(v, now).map(|d| d.as_secs());
        assert_eq!(secs("120"), Some(120));
        assert_eq!(secs("Sun, 06 Nov 1994 08:49:37 GMT"), Some(77));
        assert_eq!(secs("Sun, 06 Nov 1970 08:49:37 GMT"), Some(0));
        for bad in [
            "",
            "-1",
            "soon",
            "Sun, 06 Nov 1994",
            "Sun, 06 Nov 1994 08:49:37 CET",
        ] {
            assert_eq!(secs(bad), None, "{bad}");
        }

        assert_eq!(rfc3339("1994-11-06T08:49:37Z"), Some(at(784_111_777)));
        assert_eq!(rfc3339("1994-11-06T08:49:37.123Z"), Some(at(784_111_777)));
        assert_eq!(rfc3339("1994-11-06T15:49:37+07:00"), Some(at(784_111_777)));
        assert_eq!(rfc3339("1994-11-06T06:19:37-02:30"), Some(at(784_111_777)));
        for bad in [
            "",
            "1994-11-06",
            "1994-11-06T08:49:37",
            "1994-13-06T08:49:37Z",
            "1994-11-06T08:49:37é",
            "é994-11-06T08:49:37Z",
            "1994-11-06T08:49:37+7",
            "1994-11-06T08:49:+7Z",
        ] {
            assert_eq!(rfc3339(bad), None, "{bad}");
        }
    }
}
