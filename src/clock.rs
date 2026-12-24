use time::macros::{format_description, offset};
use time::{Date, Duration, OffsetDateTime};

pub fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// The shops' business day. Myanmar is UTC+06:30 all year.
pub fn today() -> Date {
    OffsetDateTime::now_utc().to_offset(offset!(+6:30)).date()
}

pub fn text(date: Date) -> String {
    date.format(format_description!("[year]-[month]-[day]"))
        .expect("a calendar date always formats")
}

pub fn parse(value: &str) -> Option<Date> {
    let date = Date::parse(value, format_description!("[year]-[month]-[day]")).ok()?;
    // Years before that are written with a sign, and no shop needs them.
    (date.year() >= 0).then_some(date)
}

/// First visible day when `days` business days, today included, are allowed.
pub fn window_start(days: i64) -> String {
    text(today() - Duration::days(days - 1))
}
