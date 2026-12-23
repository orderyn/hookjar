use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Unix time in milliseconds, like all times in the database.
pub fn now_ms() -> i64 {
    let since_1970 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_1970.as_millis()).unwrap_or(i64::MAX)
}

/// For example "5m". The largest unit is enough to read.
pub fn short(time: Duration) -> String {
    let seconds = time.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

/// For example "5m ago". A time in the future counts as now, because clocks can
/// be set back.
pub fn ago(then_ms: i64, now_ms: i64) -> String {
    let passed = u64::try_from(now_ms.saturating_sub(then_ms)).unwrap_or(0);
    format!("{} ago", short(Duration::from_millis(passed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ago_uses_the_largest_unit_that_fits() {
        for (seconds, expected) in [
            (-5, "0s ago"),
            (0, "0s ago"),
            (59, "59s ago"),
            (60, "1m ago"),
            (3599, "59m ago"),
            (3600, "1h ago"),
            (86399, "23h ago"),
            (86400, "1d ago"),
            (30 * 86400, "30d ago"),
        ] {
            assert_eq!(ago(1_000_000, 1_000_000 + seconds * 1000), expected);
        }
    }
}
