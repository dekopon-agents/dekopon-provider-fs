use dekopon_provider_sdk::provider::workspace::{EntryKind, EntryStat};

/// One `ls` line: the name, with `/` after a directory; `-l` puts kind, size and modification
/// time before it.
pub(crate) fn entry_line(name: &str, stat: &EntryStat, long: bool) -> String {
    let (kind, slash) = match stat.kind {
        EntryKind::File => ('-', ""),
        EntryKind::Directory => ('d', "/"),
    };
    if long {
        format!(
            "{kind} {:>12} {} {name}{slash}\n",
            stat.size,
            time(stat.modified_ms)
        )
    } else {
        format!("{name}{slash}\n")
    }
}

/// Milliseconds since the Unix epoch as UTC, `2026-12-14T09:30:00Z`.
pub(crate) fn time(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

// The standard days-to-civil conversion, for days on or after 1970-01-01.
const fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::time;

    #[test]
    fn times_are_utc_calendar_dates() {
        assert_eq!(time(0), "1970-01-01T00:00:00Z");
        assert_eq!(time(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(time(1_797_321_176_999), "2026-12-15T07:52:56Z");
    }
}
