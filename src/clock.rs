use time::macros::{format_description, offset, time};
use time::{Date, Duration, OffsetDateTime, Time};

/// Before any voucher. For whoever sees them all.
pub const FIRST_DAY: &str = "0000-01-01";

pub fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// The shops' business day. Myanmar is UTC+06:30 all year.
pub fn today() -> Date {
    OffsetDateTime::now_utc().to_offset(offset!(+6:30)).date()
}

/// The last second of a shops' business day.
pub fn day_end(date: Date) -> i64 {
    date.with_time(time!(23:59:59))
        .assume_offset(offset!(+6:30))
        .unix_timestamp()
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

/// The moment of a shops' business day when the clock said `time`, such as 16:05 or 16:05:30.
pub fn moment(date: Date, time: &str) -> Option<i64> {
    let time = Time::parse(time, format_description!("[hour]:[minute]:[second]"))
        .or_else(|_| Time::parse(time, format_description!("[hour]:[minute]")))
        .ok()?;
    let moment = date.with_time(time).assume_offset(offset!(+6:30));
    Some(moment.unix_timestamp())
}

/// First visible day when `days` business days, today included, are allowed.
pub fn window_start(days: i64) -> String {
    text(today() - Duration::days(days - 1))
}
