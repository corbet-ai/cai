//! Parser for `agy usage` tab-separated output.
//!
//! Security rules:
//! - Observer-provided window labels are NEVER carried into output.
//! - Reset timestamps are parsed strictly as RFC 3339 into Unix epoch seconds, or dropped.

use crate::{MeterKind, ParsedWindow, round1, time};

/// Classify an observer window label strictly into a closed [`MeterKind`]. Never retains raw text.
pub fn classify_meter_label(label: &str) -> Option<MeterKind> {
    let lower = label.to_ascii_lowercase();
    if lower.contains("weekly")
        || lower.contains("week")
        || lower.contains("7d")
        || lower.contains("7 day")
    {
        Some(MeterKind::Week)
    } else if lower.contains("five hour")
        || lower.contains("5 hour")
        || lower.contains("5h")
        || lower.contains("five-hour")
        || lower.contains("5-hour")
    {
        Some(MeterKind::FiveHour)
    } else if lower.contains("daily") || lower.contains("day") || lower.contains("24h") {
        Some(MeterKind::Day)
    } else if lower.contains("session") {
        Some(MeterKind::Session)
    } else {
        None
    }
}

/// Parse `agy usage` output lines:
/// `group<TAB>window label<TAB>NN%<TAB>reset time` (reset time optional).
///
/// The group string is used only for matching against our declared `observer.group` and is never
/// copied into `PoolObservation`. The window label is mapped strictly into [`MeterKind`] or `None`.
pub fn parse_agy_usage(text: &str) -> Vec<(String, ParsedWindow)> {
    text.lines().filter_map(parse_line).collect()
}

fn parse_line(line: &str) -> Option<(String, ParsedWindow)> {
    let mut f = line.split('\t').map(str::trim);
    let group = f.next().filter(|s| !s.is_empty())?;
    let label = f.next().filter(|s| !s.is_empty())?;
    let left = f.next()?.strip_suffix('%')?.trim().parse::<f64>().ok()?;
    if !left.is_finite() || !(0.0..=100.0).contains(&left) {
        return None;
    }
    let resets_at_epoch = f.next().and_then(time::parse_rfc3339);
    Some((
        group.to_owned(),
        ParsedWindow {
            meter: classify_meter_label(label),
            left: Some(round1(left)),
            resets_at_epoch,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_usage_lines() {
        let sample = "Gemini Models\tWeekly Limit Remaining\t90%\t2030-12-27T12:00:00Z\n\
                      Gemini Models\tFive Hour Limit Remaining\t80%\t2030-12-20T18:00:00Z\n\
                      Claude and GPT models\tWeekly Limit Remaining\t100%\t\n\
                      Fetching usage...\n\
                      Bad\tRow\tNaN%\t\n";
        let rows = parse_agy_usage(sample);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "Gemini Models");
        assert_eq!(rows[0].1.meter, Some(MeterKind::Week));
        assert_eq!(rows[0].1.left, Some(90.0));
        assert_eq!(
            rows[0]
                .1
                .resets_at_epoch
                .map(time::format_rfc3339)
                .as_deref(),
            Some("2030-12-27T12:00:00Z")
        );
        assert_eq!(rows[1].1.meter, Some(MeterKind::FiveHour));
        assert_eq!(rows[1].1.left, Some(80.0));
        assert_eq!(rows[2].0, "Claude and GPT models");
        assert_eq!(rows[2].1.meter, Some(MeterKind::Week));
        assert_eq!(rows[2].1.resets_at_epoch, None);
    }

    #[test]
    fn parses_both_groups_with_four_meters() {
        let sample = "Gemini Models\tWeekly Limit Remaining\t70%\t2030-12-27T12:00:00Z\n\
                      Gemini Models\tFive Hour Limit Remaining\t60%\t2030-12-21T06:00:00Z\n\
                      Claude and GPT models\tWeekly Limit Remaining\t40%\t2030-12-27T13:00:00Z\n\
                      Claude and GPT models\tFive Hour Limit Remaining\t10%\t2030-12-21T07:00:00Z\n";
        let rows = parse_agy_usage(sample);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].0, "Gemini Models");
        assert_eq!(rows[0].1.meter, Some(MeterKind::Week));
        assert_eq!(rows[0].1.left, Some(70.0));
        assert_eq!(rows[1].0, "Gemini Models");
        assert_eq!(rows[1].1.meter, Some(MeterKind::FiveHour));
        assert_eq!(rows[1].1.left, Some(60.0));
        assert_eq!(rows[2].0, "Claude and GPT models");
        assert_eq!(rows[2].1.meter, Some(MeterKind::Week));
        assert_eq!(rows[2].1.left, Some(40.0));
        assert_eq!(rows[3].0, "Claude and GPT models");
        assert_eq!(rows[3].1.meter, Some(MeterKind::FiveHour));
        assert_eq!(rows[3].1.left, Some(10.0));
    }

    #[test]
    fn drops_unparsable_reset_strings_and_never_keeps_observer_labels() {
        // Finding 2 regression: credentials/emails in label or reset column must not survive.
        let tok = ["sk", "-", "secret", "99999999"].concat();
        let sample = format!(
            "Gemini Models\talice@example.com Basic dXNlcjpwYXNz\t75%\tinvalid reset {tok}\n"
        );
        let rows = parse_agy_usage(&sample);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.meter, None);
        assert_eq!(rows[0].1.left, Some(75.0));
        assert_eq!(rows[0].1.resets_at_epoch, None);
    }
}
