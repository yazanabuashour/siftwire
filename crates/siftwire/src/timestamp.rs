use anyhow::{Result, bail};
use jiff::Timestamp;

// Guard the process contract against additional ISO spellings and leap-second clamping.
pub fn parse(value: &str) -> Result<Timestamp> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || !is_digits(bytes.get(0..4))
        || bytes.get(4) != Some(&b'-')
        || !is_digits(bytes.get(5..7))
        || bytes.get(7) != Some(&b'-')
        || !is_digits(bytes.get(8..10))
        || !matches!(bytes.get(10), Some(b'T' | b't' | b' '))
        || !is_digits(bytes.get(11..13))
        || bytes.get(13) != Some(&b':')
        || !is_digits(bytes.get(14..16))
        || bytes.get(16) != Some(&b':')
        || !matches!(bytes.get(17), Some(b'0'..=b'5'))
        || !bytes.get(18).is_some_and(u8::is_ascii_digit)
    {
        bail!("invalid RFC 3339 syntax");
    }
    let head = value
        .get(..19)
        .ok_or_else(|| anyhow::anyhow!("invalid RFC 3339 syntax"))?;
    let mut cursor = 19_usize;
    let digits = if bytes.get(cursor) == Some(&b'.') {
        let frac_start = cursor;
        cursor = cursor.saturating_add(1);
        let digits_start = cursor;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor = cursor.saturating_add(1);
        }
        if cursor == digits_start {
            bail!("invalid RFC 3339 syntax");
        }
        let kept_end = digits_start.saturating_add(9).min(cursor);
        value
            .get(frac_start..kept_end)
            .ok_or_else(|| anyhow::anyhow!("invalid RFC 3339 syntax"))?
    } else {
        ""
    };
    let offset = value
        .get(cursor..)
        .ok_or_else(|| anyhow::anyhow!("invalid RFC 3339 syntax"))?;
    let unicode_minus_suffix = validate_offset(offset)?;
    if unicode_minus_suffix.is_none()
        && head
            .len()
            .saturating_add(digits.len())
            .saturating_add(offset.len())
            == value.len()
    {
        return Ok(value.parse()?);
    }
    let normalized = unicode_minus_suffix.map_or_else(
        || format!("{head}{digits}{offset}"),
        |suffix| format!("{head}{digits}-{suffix}"),
    );
    Ok(normalized.parse()?)
}

fn is_digits(slice: Option<&[u8]>) -> bool {
    slice.is_some_and(|bytes| !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit))
}

fn validate_offset(offset: &str) -> Result<Option<&str>> {
    if matches!(offset, "Z" | "z") {
        return Ok(None);
    }
    let (unicode_minus, rest) = if let Some(rest) = offset.strip_prefix('−') {
        (true, rest)
    } else if let Some(rest) = offset.strip_prefix(['+', '-']) {
        (false, rest)
    } else {
        bail!("invalid RFC 3339 syntax");
    };
    if !matches!(
        rest.as_bytes(),
        [b'0' | b'1', b'0'..=b'9', b':', b'0'..=b'5', b'0'..=b'9']
            | [b'2', b'0'..=b'3', b':', b'0'..=b'5', b'0'..=b'9']
    ) {
        bail!("invalid RFC 3339 syntax");
    }
    Ok(unicode_minus.then_some(rest))
}

pub fn wire(value: Timestamp) -> String {
    let precision = match value.subsec_nanosecond() {
        0 => 0,
        nanos if nanos % 1_000_000 == 0 => 3,
        nanos if nanos % 1_000 == 0 => 6,
        _ => 9,
    };
    format!("{value:.precision$}")
}

#[cfg(test)]
mod tests {
    use super::{parse, wire};

    #[test]
    fn preserves_wire_precision_and_legacy_iso_spellings() {
        for (input, expected) in [
            ("2024-02-29t12:30:00z", "2024-02-29T12:30:00Z"),
            ("2024-02-29 12:30:00.1+05:30", "2024-02-29T07:00:00.100Z"),
            (
                "2024-02-29T23:30:00.1234−02:00",
                "2024-03-01T01:30:00.123400Z",
            ),
            (
                "2024-02-29T12:30:00.123456789999-00:00",
                "2024-02-29T12:30:00.123456789Z",
            ),
            ("1969-12-31T23:59:59.1Z", "1969-12-31T23:59:59.100Z"),
        ] {
            assert_eq!(
                parse(input)
                    .as_ref()
                    .map(|value| wire(*value))
                    .ok()
                    .as_deref(),
                Some(expected),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_leap_seconds_and_non_contract_iso_spellings() {
        for value in [
            "2016-12-31T23:59:60Z",
            "2023-02-29T12:30:00Z",
            "2024-02-29T12:30Z",
            "2024-02-29T12:30:000Z",
            "2024-02-29T12:30:00+0530",
            "2024-02-29T12:30:00+24:00",
            "2024-02-29T12:30:00,1Z",
            "2024-02-29T12:30:00Z[UTC]",
        ] {
            assert!(parse(value).is_err(), "{value}");
        }
    }
}
