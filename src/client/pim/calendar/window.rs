//! # Window of a calendar listing
//!
//! Tells the items of a window of time ([`Window`]) from their summary or
//! from their body.
//!
//! A summary is compared by day, as nothing compares it after: a UTC time
//! is an instant, a date or a local time falls on the days the bounds have
//! in the zone of the window.
//!
//! A body is told loosely, whoever reads it expanding it again: its times
//! are compared as written, no zone resolved, [`DRIFT`] making up for it on
//! both sides. So an occurrence of the window is never missed, whatever its
//! zone defines or a transition does to it, and an item may be kept for one
//! falling just outside.

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use chrono::{DateTime, Utc};
use ical::{
    component::{IcalComponent, IcalComponentKind, IcalComponentName},
    param::IcalParam,
    prop::{IcalProp, IcalPropKind, IcalPropName},
    recur::{IcalRecurDateTime, set::IcalRecurSet},
    value::IcalValue,
};
use io_pim::calendar::PimEventWindow;
use jiff::{Timestamp, tz::TimeZone};

use crate::{
    client::pim::{PimdirPimError, Result},
    summary::{PimdirSummary, calendar::PimdirEventSummary},
};

/// Seconds in a day.
const DAY: i64 = 86_400;

/// How far a time as written may be from the instant it names: more than
/// any offset from UTC and a transition together.
const DRIFT: i64 = DAY;

/// The largest `COUNT` read as written: the occurrences before a window are
/// counted one by one, and one event would hold the whole listing.
const COUNT_MAX: u32 = 200_000;

/// A window of time, a bound left out being open.
pub(super) struct Window {
    start: Option<Bound>,
    end: Option<Bound>,
}

/// A bound of a window, to the second.
struct Bound {
    /// In Unix seconds.
    seconds: i64,
    /// As an iCalendar UTC time.
    stamp: String,
    /// The day it falls on in the zone of the window, `YYYYMMDD`.
    day: String,
}

impl Bound {
    /// The bound at `at`, rounded up, which leaves the whole seconds on
    /// either side of it unchanged; `None` past what a calendar can spell.
    fn new(at: DateTime<Utc>, zone: &TimeZone) -> Option<Self> {
        let seconds = at.timestamp() + i64::from(at.timestamp_subsec_nanos() > 0);
        let at = Timestamp::from_second(seconds).ok()?;
        let spelled = |zone: TimeZone, format| {
            let at = at.to_zoned_datetime(zone);
            at.strftime(format).to_string()
        };

        Some(Self {
            seconds,
            stamp: spelled(TimeZone::UTC, "%Y%m%dT%H%M%SZ"),
            day: spelled(zone.clone(), "%Y%m%d"),
        })
    }
}

impl Window {
    /// Reads `window`, `None` when it is open on both sides. A zone the
    /// time zone database does not name is refused.
    pub(super) fn new(window: &PimEventWindow<'_>) -> Result<Option<Self>> {
        let zone = match window.zone {
            Some(name) => TimeZone::get(name).map_err(|_| {
                PimdirPimError::Refused(format!("Cannot read a window in the zone `{name}`"))
            })?,
            None => TimeZone::UTC,
        };
        let bound = |at: Option<DateTime<Utc>>| at.and_then(|at| Bound::new(at, &zone));
        let (start, end) = (bound(window.start), bound(window.end));

        Ok((start.is_some() || end.is_some()).then_some(Self { start, end }))
    }

    /// Whether the item `summary` describes starts in the window, a to-do
    /// without a start by its `DUE`, or is a series running in it.
    pub(super) fn holds(&self, summary: &PimdirSummary) -> bool {
        let start = match summary {
            PimdirSummary::Event(event) if event.recurring == Some(true) => {
                return self.runs(event);
            }
            PimdirSummary::Event(event) => event.dtstart.as_ref(),
            PimdirSummary::Task(task) => task.dtstart.as_ref().or(task.due.as_ref()),
            PimdirSummary::Journal(journal) => journal.dtstart.as_ref(),
            _ => None,
        };

        start.is_some_and(|start| self.contains(&start.value))
    }

    /// Whether a series starts before the end of the window and is not
    /// over at its start, by the days written, those of the bounds being
    /// read in UTC.
    fn runs(&self, event: &PimdirEventSummary) -> bool {
        let Some(start) = &event.dtstart else {
            return false;
        };

        let end = self.end.as_ref();
        let started = end.is_none_or(|end| day_of(&start.value) < day_of(&end.stamp));
        let over = match (&event.until, &self.start) {
            (Some(until), Some(from)) => day_of(until) < day_of(&from.stamp),
            _ => false,
        };

        started && !over
    }

    /// Whether the time `stamp` falls in the window: a UTC one as an
    /// instant, a date or a local one by its day.
    fn contains(&self, stamp: &str) -> bool {
        let utc = stamp.len() == 16 && stamp.ends_with('Z');
        let (stamp, bound): (_, fn(&Bound) -> &str) = match utc {
            true => (stamp, |bound| &bound.stamp),
            false => (day_of(stamp), |bound| &bound.day),
        };

        self.start.as_ref().is_none_or(|from| stamp >= bound(from))
            && self.end.as_ref().is_none_or(|end| stamp < bound(end))
    }

    /// Whether an event of `components` may have an occurrence in the
    /// window.
    pub(super) fn may_hold(&self, components: &[IcalComponent<'_>]) -> bool {
        let is_event = |held: &&IcalComponent<'_>| {
            matches!(
                held.name,
                IcalComponentName::Kind(IcalComponentKind::VEvent)
            )
        };
        let events = Vec::from_iter(components.iter().filter(is_event));

        events.iter().any(|event| self.may_reach(event, &events))
    }

    /// Whether `event`, overridden by some of `events`, may have an
    /// occurrence in the window.
    fn may_reach(&self, event: &IcalComponent<'_>, events: &[&IcalComponent<'_>]) -> bool {
        let Some(start) = Time::of(event, IcalPropKind::DtStart) else {
            return false;
        };

        let length = length(event, &start);
        let from = self.start.as_ref().map(|from| from.seconds - length);
        let until = self.end.as_ref().map(|end| end.seconds);

        let set = loosened(event);
        let lone = set.rules.is_empty() && set.dates.is_empty();
        if lone || prop(event, IcalPropKind::RecurrenceId).is_some() {
            let at = start.at.seconds();
            return from.is_none_or(|from| at + DRIFT >= from)
                && until.is_none_or(|until| at - DRIFT < until);
        }

        let overrides = Vec::from_iter(overrides(event, events));
        let shift = overrides.iter().filter_map(|over| shift(over)).max();
        let drift = DRIFT + shift.unwrap_or(0);
        let gone = gone(event, &start, &overrides);

        let mut walk = set.expand();
        if let Some(from) = from {
            walk.skip_to(IcalRecurDateTime::from_seconds(from - drift));
        }

        walk.map(|occurrence| occurrence.id)
            .take_while(|id| until.is_none_or(|until| id.seconds() - drift < until))
            .any(|id| !gone.contains(&id))
    }
}

/// The recurrence of `event` without what drops an occurrence of it, its
/// rules running a day past their `UNTIL`, and past a `COUNT` over
/// [`COUNT_MAX`]: an exclusion or an `UNTIL` written on another clock than
/// the series' takes a zone to read. [`gone`] gathers the exclusions that
/// take none.
fn loosened(event: &IcalComponent<'_>) -> IcalRecurSet {
    let mut set = IcalRecurSet::of_component(event);
    set.exrules.clear();
    set.exdates.clear();
    set.exdays.clear();

    for rule in &mut set.rules {
        let later = |at: IcalRecurDateTime| IcalRecurDateTime::from_seconds(at.seconds() + DAY);
        rule.until = rule.until.map(later);
        rule.count = rule.count.filter(|count| *count <= COUNT_MAX);
    }

    set
}

/// A time of a component, as written.
struct Time<'a> {
    at: IcalRecurDateTime,
    date: bool,
    clock: Clock<'a>,
}

/// The clock a time is written on.
#[derive(Eq, PartialEq)]
enum Clock<'a> {
    Utc,
    Zone(&'a str),
    Floating,
}

impl<'a> Time<'a> {
    /// The time of the first property of `kind`.
    fn of(component: &'a IcalComponent<'_>, kind: IcalPropKind) -> Option<Self> {
        let prop = prop(component, kind)?;
        Self::read(prop, texts(prop).next()?)
    }

    /// The time `text` is, among those of `prop`.
    fn read(prop: &'a IcalProp<'_>, text: &str) -> Option<Self> {
        let zone = prop.params.iter().find_map(|param| match param {
            IcalParam::TzId(zone) => Some(Clock::Zone(zone.as_ref())),
            _ => None,
        });

        Some(Self {
            at: IcalRecurDateTime::parse(text).ok()?,
            date: !text.contains(['T', 't']),
            clock: match text.ends_with(['Z', 'z']) {
                true => Clock::Utc,
                false => zone.unwrap_or(Clock::Floating),
            },
        })
    }
}

/// The seconds from the start of `component` to its end, both as written:
/// its `DTEND`, else its `DURATION`, else a day for a date.
fn length(component: &IcalComponent<'_>, start: &Time<'_>) -> i64 {
    let end = Time::of(component, IcalPropKind::DtEnd);
    let duration = || match &prop(component, IcalPropKind::Duration)?.value {
        IcalValue::Duration(duration) => duration.seconds(),
        _ => None,
    };

    let seconds = match end {
        Some(end) => Some(end.at.seconds() - start.at.seconds()),
        None => duration(),
    };
    let default = if start.date { DAY } else { 0 };
    seconds.unwrap_or(default).max(0)
}

/// The components among `events` replacing an occurrence of `series`.
fn overrides<'a, 'v>(
    series: &'a IcalComponent<'v>,
    events: &'a [&'a IcalComponent<'v>],
) -> impl Iterator<Item = &'a IcalComponent<'v>> {
    let uid = uid(series);
    let events = events.iter().copied();

    events.filter(move |event| {
        uid.is_some()
            && self::uid(event) == uid
            && prop(event, IcalPropKind::RecurrenceId).is_some()
    })
}

/// How far an override may stretch the occurrences after its own, moved and
/// lasting as it does, `None` for one replacing its own alone.
fn shift(over: &IcalComponent<'_>) -> Option<i64> {
    let replaced = prop(over, IcalPropKind::RecurrenceId)?;
    let following = replaced.params.iter().any(|param| {
        matches!(param, IcalParam::Range(range) if range.eq_ignore_ascii_case("THISANDFUTURE"))
    });
    if !following {
        return None;
    }

    let from = Time::of(over, IcalPropKind::RecurrenceId)?.at.seconds();
    let start = Time::of(over, IcalPropKind::DtStart)?;
    let moved = (start.at.seconds() - from).abs();
    Some(moved + length(over, &start) + 2 * DRIFT)
}

/// The occurrences of `series` that an `EXDATE` drops or an override
/// replaces, those named on the clock of its `start`: naming one on
/// another takes a zone, and it is kept.
fn gone(
    series: &IcalComponent<'_>,
    start: &Time<'_>,
    overrides: &[&IcalComponent<'_>],
) -> Vec<IcalRecurDateTime> {
    let dropped = series
        .props
        .iter()
        .filter(|prop| is(prop, IcalPropKind::ExDate));
    let dropped = dropped.flat_map(|prop| texts(prop).filter_map(|text| Time::read(prop, text)));

    let replaced = overrides.iter().filter_map(|over| {
        Time::of(over, IcalPropKind::DtStart)?;
        Time::of(over, IcalPropKind::RecurrenceId)
    });

    dropped
        .chain(replaced)
        .filter(|time| time.clock == start.clock && time.date == start.date)
        .map(|time| time.at)
        .collect()
}

/// The first property of `kind`.
fn prop<'a, 'v>(component: &'a IcalComponent<'v>, kind: IcalPropKind) -> Option<&'a IcalProp<'v>> {
    component.props.iter().find(|prop| is(prop, kind))
}

/// Whether `prop` is of `kind`.
fn is(prop: &IcalProp<'_>, kind: IcalPropKind) -> bool {
    matches!(prop.name, IcalPropName::Kind(held) if held == kind)
}

/// The `UID` of a component, `None` for an empty one.
fn uid<'a>(component: &'a IcalComponent<'_>) -> Option<&'a str> {
    match &prop(component, IcalPropKind::Uid)?.value {
        IcalValue::Text(uid) => Some(uid.0.as_ref()).filter(|uid| !uid.is_empty()),
        _ => None,
    }
}

/// The dates and times a property lists.
fn texts<'a>(prop: &'a IcalProp<'_>) -> impl Iterator<Item = &'a str> {
    let (one, several) = match &prop.value {
        IcalValue::Date(date) => (Some(date.0.as_ref()), &[][..]),
        IcalValue::DateTime(time) => (Some(time.0.as_ref()), &[][..]),
        IcalValue::DateTimeList(times) => (None, times.0.as_slice()),
        _ => (None, &[][..]),
    };

    one.into_iter()
        .chain(several.iter().map(|time| time.as_ref()))
}

/// The day a date or a time is written with, the whole of a value too short
/// or no text of digits.
fn day_of(stamp: &str) -> &str {
    stamp.get(..8).unwrap_or(stamp)
}

#[cfg(test)]
mod tests {
    use ical::tree::cst::IcalCst;
    use jiff::{SignedDuration, ToSpan, civil::DateTime as Civil};
    use proptest::prelude::*;

    use super::*;

    const ZONES: [&str; 4] = [
        "UTC",
        "America/New_York",
        "Pacific/Kiritimati",
        "Pacific/Pago_Pago",
    ];

    /// A series, its third occurrence moved and its fourth excluded.
    #[derive(Debug)]
    struct Series {
        start: Civil,
        zone: &'static str,
        floating: bool,
        days: i32,
        count: i32,
        minutes: i64,
        moved: i64,
        following: bool,
    }

    impl Series {
        /// The hours occurrence `index` is moved by.
        fn moved(&self, index: i32) -> i64 {
            match index == 2 || (self.following && index > 2) {
                true => self.moved,
                false => 0,
            }
        }

        fn at(&self, index: i32) -> Civil {
            self.start + (self.days * index).days()
        }

        fn body(&self) -> String {
            let time = |name: &str, at: Civil| {
                let at = at.strftime("%Y%m%dT%H%M%S");
                match self.floating {
                    true => format!("{name}:{at}\r\n"),
                    false => format!("{name};TZID={}:{at}\r\n", self.zone),
                }
            };
            let range = match self.following {
                true => "RECURRENCE-ID;RANGE=THISANDFUTURE",
                false => "RECURRENCE-ID",
            };
            let minutes = self.minutes;

            format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:s\r\n{}\
                 DURATION:PT{minutes}M\r\nRRULE:FREQ=DAILY;INTERVAL={};COUNT={}\r\n{}\
                 END:VEVENT\r\nBEGIN:VEVENT\r\nUID:s\r\n{}{}DURATION:PT{minutes}M\r\n\
                 END:VEVENT\r\nEND:VCALENDAR\r\n",
                time("DTSTART", self.start),
                self.days,
                self.count,
                time("EXDATE", self.at(3)),
                time(range, self.at(2)),
                time("DTSTART", self.at(2) + self.moved.hours()),
            )
        }
    }

    fn series() -> impl Strategy<Value = Series> {
        let start = (0..700i32, 0..1440i32);
        let shape = (1..40i32, 5..60i32, 0..6000i64);
        let moved = (-900..900i64, any::<bool>());

        (start, 0..ZONES.len(), any::<bool>(), shape, moved).prop_map(
            |((day, minute), zone, floating, (days, count, minutes), (moved, following))| {
                let first = jiff::civil::date(2026, 1, 1).at(0, 0, 0, 0);
                Series {
                    start: first + day.days().minutes(minute),
                    zone: ZONES[zone],
                    floating,
                    days,
                    count,
                    minutes,
                    moved,
                    following,
                }
            },
        )
    }

    /// The occurrences a `COUNT` counts are walked one by one: one too
    /// large to walk is left out, as no bound at all, which drops nothing.
    #[test]
    fn a_count_too_large_to_walk_is_left_out() {
        let count = |rule: &str| {
            let body = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:s\r\n\
                 DTSTART:19700101T000000Z\r\n{rule}\r\n\
                 END:VEVENT\r\nEND:VCALENDAR\r\n"
            );
            let cst = IcalCst::parse(body.as_bytes()).unwrap();
            loosened(&cst.decode().components[0]).rules[0].count
        };

        assert_eq!(Some(200), count("RRULE:FREQ=DAILY;COUNT=200"));
        assert_eq!(None, count("RRULE:FREQ=SECONDLY;COUNT=4000000000"));
    }

    proptest! {
        /// A window answers every series with an occurrence in it, and none
        /// without one for a while around.
        #[test]
        fn a_window_misses_no_occurrence(
            series in series(),
            from in 0..80_000i64,
            hours in 1..200i64,
        ) {
            let first = Timestamp::from_second(1_767_225_600).unwrap();
            let start = first + SignedDuration::from_hours(from);
            let end = start + SignedDuration::from_hours(hours);
            let utc = |at: Timestamp| DateTime::from_timestamp(at.as_second(), 0);
            let window = Window::new(&PimEventWindow {
                start: utc(start),
                end: utc(end),
                zone: Some(series.zone),
            });
            let window = window.unwrap().unwrap();

            let zone = TimeZone::get(series.zone).unwrap();
            let within = |margin: i64| {
                let margin = SignedDuration::from_hours(margin);
                (0..series.count).filter(|index| *index != 3).any(|index| {
                    let at = series.at(index) + series.moved(index).hours();
                    let at = at.to_zoned_datetime(zone.clone()).unwrap().timestamp();
                    let over = at + SignedDuration::from_mins(series.minutes);
                    at < end + margin && (over > start - margin || at >= start - margin)
                })
            };

            let body = series.body();
            let cst = IcalCst::parse(body.as_bytes()).unwrap();
            let held = window.may_hold(&cst.decode().components);
            prop_assert!(held || !within(0), "missed: {body}");
            if !series.following {
                prop_assert!(!held || within(72), "far: {body}");
            }
        }
    }
}
