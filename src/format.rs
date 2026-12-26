use dekopon_provider_sdk::provider::workspace::{EntryKind, EntryStat};

/// One `ls` line: the name, with `/` after a directory; `-l` puts kind, size and modification
/// time before it, and `human` prints that size as `human_size` does.
pub(crate) fn entry_line(name: &str, stat: &EntryStat, long: bool, human: bool) -> String {
    let (kind, slash) = match stat.kind {
        EntryKind::File => ('-', ""),
        EntryKind::Directory => ('d', "/"),
    };
    if long {
        format!(
            "{kind} {:>12} {} {name}{slash}\n",
            size(stat.size, human),
            time(stat.modified_ms)
        )
    } else {
        format!("{name}{slash}\n")
    }
}

/// A size in bytes: every digit, or with `human` as `human_size` prints it.
pub(crate) fn size(bytes: u64, human: bool) -> String {
    if human {
        human_size(bytes)
    } else {
        bytes.to_string()
    }
}

/// `1.4M`, `312K` or `87`, as GNU's `-h` prints sizes: units of 1024, rounded up, with one digit
/// after the point below 10. What would round up to 1024 of a unit is `1.0` of the next.
fn human_size(bytes: u64) -> String {
    let bytes = u128::from(bytes);
    let (mut unit, mut suffix) = (1, "");
    for next in ["K", "M", "G", "T", "P", "E"] {
        if bytes <= 1023 * unit {
            break;
        }
        unit *= 1024;
        suffix = next;
    }
    let tenths = (bytes * 10).div_ceil(unit);
    if suffix.is_empty() || tenths >= 100 {
        format!("{}{suffix}", bytes.div_ceil(unit))
    } else {
        format!("{}.{}{suffix}", tenths / 10, tenths % 10)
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
    use super::{human_size, time};

    // Each as `numfmt --to=iec --round=up` prints it.
    #[test]
    fn human_sizes_round_up_and_carry_into_the_next_unit() {
        for (bytes, human) in [
            (1025, "1.1K"),
            (10_137, "9.9K"),
            (10_138, "10K"),
            (10_241, "11K"),
            (1_047_552, "1023K"),
            (1_047_553, "1.0M"),
            (1_048_575, "1.0M"),
            (1_048_577, "1.1M"),
            (1 << 40, "1.0T"),
            (u64::MAX, "16E"),
        ] {
            assert_eq!(human_size(bytes), human, "{bytes}");
        }
    }

    #[test]
    fn times_are_utc_calendar_dates() {
        assert_eq!(time(0), "1970-01-01T00:00:00Z");
        assert_eq!(time(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(time(1_797_321_176_999), "2026-12-15T07:52:56Z");
    }
}
