// The timezone reports bucket by.
//
// The local day of a timestamp depends on the UTC offset in force at
// that moment, which daylight saving moves twice a year, so a zone is a
// list of offsets rather than one.

/// Seconds in a day.
const DAY: i64 = 86_400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    /// `(from_ts, offset_secs)`, ascending and never empty. An offset
    /// holds until the next entry; the first also covers everything
    /// before it.
    offsets: Vec<(i64, i32)>,
}

impl Default for Zone {
    fn default() -> Self {
        Self::fixed(0)
    }
}

impl Zone {
    /// A zone `offset` seconds east of UTC all year.
    pub fn fixed(offset: i32) -> Self {
        Self {
            offsets: vec![(i64::MIN, offset)],
        }
    }

    /// The system's zone, with its offset changes since 2020 — before any
    /// log ccaudit reads.
    pub fn local() -> Self {
        const FIRST: i64 = 1_577_836_800; // 2020-01-01
        // No zone keeps an offset for less than this, so no change falls
        // unseen between two probes.
        const STEP: i64 = 14 * DAY;
        let end = chrono::Utc::now().timestamp() + STEP;
        Self::from_probe(FIRST, end, STEP, system_offset_at)
    }

    /// The offsets `offset_at` reports over `start..end`, sampled every
    /// `step` seconds and bisected to the second where two differ.
    fn from_probe(start: i64, end: i64, step: i64, offset_at: impl Fn(i64) -> i32) -> Self {
        let first = (start, offset_at(start));
        let mut offsets = vec![first];
        let mut prev = first;
        while prev.0 < end {
            let next = (prev.0 + step, offset_at(prev.0 + step));
            if next.1 != prev.1 {
                let (mut lo, mut hi) = (prev.0, next.0);
                while hi - lo > 1 {
                    let mid = lo + (hi - lo) / 2;
                    if offset_at(mid) == prev.1 {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                offsets.push((hi, next.1));
            }
            prev = next;
        }
        Self { offsets }
    }

    /// Seconds east of UTC at `ts`.
    pub fn offset_at(&self, ts: i64) -> i32 {
        // From the end: most timestamps asked about are recent.
        self.offsets
            .iter()
            .rev()
            .find(|&&(from, _)| from <= ts)
            .or_else(|| self.offsets.first())
            .map_or(0, |&(_, offset)| offset)
    }

    /// `ts` moved so that reading it as UTC gives the local clock.
    pub fn local_ts(&self, ts: i64) -> i64 {
        ts + i64::from(self.offset_at(ts))
    }

    /// Local calendar day of `ts`, as days since 1970-01-01.
    pub fn day_of(&self, ts: i64) -> i32 {
        self.local_ts(ts).div_euclid(DAY) as i32
    }
}

/// The system zone's offset at `ts`. Read from libc so the binary needn't
/// link chrono's `clock` feature (see Cargo.toml). `0` if libc can't say.
#[cfg(unix)]
fn system_offset_at(ts: i64) -> i32 {
    let t: libc::time_t = ts;
    // SAFETY: `localtime_r` reads `t` and writes into the `tm` we own; it
    // initializes the zone itself.
    #[allow(unsafe_code)]
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&raw const t, &raw mut tm).is_null() {
            return 0;
        }
        i32::try_from(tm.tm_gmtoff).unwrap_or(0)
    }
}

#[cfg(not(unix))]
fn system_offset_at(ts: i64) -> i32 {
    use chrono::{Local, Offset as _, TimeZone as _};
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map_or(0, |t| t.offset().fix().local_minus_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i32 = 3600;
    // New York in 2026: EDT from 8 March 07:00 UTC, EST from 1 November
    // 06:00 UTC.
    const SPRING: i64 = 1_772_953_200;
    const AUTUMN: i64 = 1_793_512_800;

    fn new_york() -> Zone {
        let offset_at = |ts| {
            if (SPRING..AUTUMN).contains(&ts) {
                -4 * HOUR
            } else {
                -5 * HOUR
            }
        };
        Zone::from_probe(1_767_225_600, 1_798_761_600, 14 * DAY, offset_at)
    }

    #[test]
    fn offset_changes_are_found_to_the_second() {
        let ny = new_york();
        for (ts, hours) in [
            (0, -5),
            (SPRING - 1, -5),
            (SPRING, -4),
            (AUTUMN - 1, -4),
            (AUTUMN, -5),
            (i64::MAX, -5),
        ] {
            assert_eq!(ny.offset_at(ts), hours * HOUR, "at {ts}");
        }
    }

    #[test]
    fn a_summer_evening_lands_on_its_own_day() {
        // 2026-07-01 23:30 EDT is 03:30 UTC the next day; the winter
        // offset would call it 22:30, and an hour later the wrong day.
        let ts = 1_782_963_000;
        assert_eq!(new_york().day_of(ts), new_york().day_of(ts - 12 * 3600));
        assert_eq!(new_york().day_of(ts + 1800), new_york().day_of(ts) + 1);
        assert_eq!(
            Zone::fixed(-5 * HOUR).day_of(ts + 1800),
            new_york().day_of(ts)
        );
    }

    #[test]
    fn a_fixed_zone_never_moves() {
        let z = Zone::fixed(9 * HOUR);
        assert_eq!(z.offset_at(i64::MIN), 9 * HOUR);
        assert_eq!(z.offset_at(i64::MAX), 9 * HOUR);
        assert_eq!(z.day_of(DAY - 1), 1);
    }
}
