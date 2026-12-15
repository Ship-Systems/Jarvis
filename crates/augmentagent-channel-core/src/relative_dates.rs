//! Resolve relative calendar phrases against a message's sent date.

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, FixedOffset, Weekday};
use regex::Regex;

static RELATIVE_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?P<today>today)|(?P<tonight>tonight)|(?P<tomorrow>tomorrow)|(?P<yesterday>yesterday)|(?:(?:this|next)\s+(?P<weekday>monday|tuesday|wednesday|thursday|friday|saturday|sunday))|(?:in\s+(?P<days>[1-9]|[12][0-9]|30)\s+days))\b",
    )
    .expect("relative-date pattern is valid")
});

/// Append absolute-date glosses to supported relative phrases.
pub fn annotate(body: &str, sent: DateTime<FixedOffset>) -> String {
    RELATIVE_DATE
        .replace_all(body, |captures: &regex::Captures<'_>| {
            let date = if captures.name("today").is_some() || captures.name("tonight").is_some() {
                sent.date_naive()
            } else if captures.name("tomorrow").is_some() {
                sent.date_naive() + Duration::days(1)
            } else if captures.name("yesterday").is_some() {
                sent.date_naive() - Duration::days(1)
            } else if let Some(days) = captures.name("days") {
                sent.date_naive() + Duration::days(days.as_str().parse::<i64>().unwrap())
            } else {
                next_weekday(sent, weekday(captures.name("weekday").unwrap().as_str()))
            };
            format!("{} [={date}]", captures.get(0).unwrap().as_str())
        })
        .into_owned()
}

fn weekday(value: &str) -> Weekday {
    match value.to_ascii_lowercase().as_str() {
        "monday" => Weekday::Mon,
        "tuesday" => Weekday::Tue,
        "wednesday" => Weekday::Wed,
        "thursday" => Weekday::Thu,
        "friday" => Weekday::Fri,
        "saturday" => Weekday::Sat,
        "sunday" => Weekday::Sun,
        _ => unreachable!("weekday capture is constrained by RELATIVE_DATE"),
    }
}

fn next_weekday(sent: DateTime<FixedOffset>, target: Weekday) -> chrono::NaiveDate {
    let days = (target.num_days_from_monday() + 7 - sent.weekday().num_days_from_monday()) % 7;
    sent.date_naive() + Duration::days(i64::from(if days == 0 { 7 } else { days }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent() -> DateTime<FixedOffset> {
        "2026-11-25T09:00:00-05:00".parse().unwrap()
    }

    #[test]
    fn glosses_supported_phrases_against_the_sent_date() {
        assert_eq!(
            annotate("see you tomorrow, or next Tuesday, or in 3 days", sent()),
            "see you tomorrow [=2026-11-26], or next Tuesday [=2026-12-01], or in 3 days [=2026-11-28]"
        );
        assert_eq!(annotate("Friday was fun", sent()), "Friday was fun");
        assert_eq!(annotate("next week", sent()), "next week");
    }

    #[test]
    fn glosses_each_supported_phrase_case_insensitively() {
        assert_eq!(
            annotate(
                "TODAY, Tonight, yesterday, this Friday, and IN 30 DAYS",
                sent()
            ),
            "TODAY [=2026-11-25], Tonight [=2026-11-25], yesterday [=2026-11-24], this Friday [=2026-11-27], and IN 30 DAYS [=2026-12-25]"
        );
    }

    #[test]
    fn weekdays_are_strictly_after_the_sent_date() {
        let monday: DateTime<FixedOffset> = "2026-11-23T09:00:00-05:00".parse().unwrap();
        assert_eq!(
            annotate("this Monday and next Monday", monday),
            "this Monday [=2026-11-30] and next Monday [=2026-11-30]"
        );
    }

    #[test]
    fn leaves_unsupported_and_partial_phrases_unchanged() {
        assert_eq!(
            annotate("todayish, soon, this weekend, next week, in 31 days", sent()),
            "todayish, soon, this weekend, next week, in 31 days"
        );
    }
}
