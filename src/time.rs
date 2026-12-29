//! Local time. Everything is stored and compared as a [`Timestamp`] (UTC);
//! only what people read, and what "today" means, is local.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

/// The calendar day of `t` in the system's time zone.
pub fn local_date(t: Timestamp) -> Date {
    t.to_zoned_datetime(TimeZone::system()).date()
}

/// The local day it is now.
pub fn today() -> Date {
    local_date(Timestamp::now())
}

/// `t`'s time of day in the system's time zone, as `HH:MM`.
pub fn local_hm(t: Timestamp) -> String {
    t.to_zoned_datetime(TimeZone::system())
        .strftime("%H:%M")
        .to_string()
}
