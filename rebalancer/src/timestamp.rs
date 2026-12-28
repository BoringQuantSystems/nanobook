//! UTC times as RFC 3339 text.
//!
//! The text must never change: a target without an id takes its client order ids
//! from the text of its timestamp. Another text would make a second run send the
//! same orders again.

use serde::{Deserialize, Deserializer, Serializer};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

/// Date and time in UTC, with 0, 3, 6 or 9 digits after the second and no offset.
fn date_time(at: OffsetDateTime) -> String {
    let at = at.to_offset(UtcOffset::UTC);
    let nanos = at.nanosecond();
    let fraction = match nanos {
        0 => String::new(),
        n if n % 1_000_000 == 0 => format!(".{:03}", n / 1_000_000),
        n if n % 1_000 == 0 => format!(".{:06}", n / 1_000),
        n => format!(".{n:09}"),
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
    )
}

/// The time in UTC with the offset `+00:00`.
pub(crate) fn to_rfc3339(at: OffsetDateTime) -> String {
    format!("{}+00:00", date_time(at))
}

/// The time of a quote in UTC, in whole seconds, with the offset `Z`.
#[cfg(feature = "write_ahead_logging")]
pub(crate) fn whole_seconds(at: std::time::SystemTime) -> String {
    let at = OffsetDateTime::from(at);
    let whole = at - time::Duration::nanoseconds(at.nanosecond().into());
    format!("{}Z", date_time(whole))
}

/// Read an RFC 3339 time with any offset.
pub(crate) fn parse(text: &str) -> Result<OffsetDateTime, time::error::Parse> {
    OffsetDateTime::parse(text, &Rfc3339).map(|at| at.to_offset(UtcOffset::UTC))
}

pub(crate) fn serialize<S: Serializer>(at: &OffsetDateTime, to: S) -> Result<S::Ok, S::Error> {
    to.serialize_str(&format!("{}Z", date_time(*at)))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<OffsetDateTime, D::Error> {
    parse(&String::deserialize(from)?).map_err(serde::de::Error::custom)
}

/// The same for a time that can be missing.
pub(crate) mod option {
    use super::*;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct At(#[serde(with = "super")] OffsetDateTime);

    pub(crate) fn serialize<S: Serializer>(
        at: &Option<OffsetDateTime>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&at.map(At), to)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<OffsetDateTime>, D::Error> {
        Ok(Option::<At>::deserialize(from)?.map(|at| at.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texts are those of earlier versions. See the note at the top.
    #[test]
    fn the_text_of_a_time_is_fixed() {
        for (read, text) in [
            ("2026-02-08T15:30:00Z", "2026-02-08T15:30:00"),
            ("2026-02-08T15:30:00+02:00", "2026-02-08T13:30:00"),
            ("2026-02-08T15:30:00.5-05:30", "2026-02-08T21:00:00.500"),
            ("2026-02-08T15:30:00.120Z", "2026-02-08T15:30:00.120"),
            ("2026-02-08T15:30:00.1234Z", "2026-02-08T15:30:00.123400"),
            (
                "2026-02-08T15:30:00.12345678Z",
                "2026-02-08T15:30:00.123456780",
            ),
            ("0099-01-02T03:04:05Z", "0099-01-02T03:04:05"),
        ] {
            let at = parse(read).unwrap();
            assert_eq!(to_rfc3339(at), format!("{text}+00:00"));
            let mut json = Vec::new();
            serialize(&at, &mut serde_json::Serializer::new(&mut json)).unwrap();
            assert_eq!(String::from_utf8(json).unwrap(), format!("\"{text}Z\""));
        }
    }

    #[test]
    fn a_time_without_an_offset_is_refused() {
        for text in [
            "",
            "2026-02-08",
            "2026-02-08T15:30:00",
            "2026-02-30T00:00:00Z",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn a_quote_time_has_whole_seconds() {
        let at = parse("2026-02-08T15:30:07.999Z").unwrap();
        assert_eq!(whole_seconds(at.into()), "2026-02-08T15:30:07Z");
    }
}
