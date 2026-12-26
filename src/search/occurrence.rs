//! # Occurrences
//!
//! Calendar time derived for the index (SEARCH §7): every occurrence of a
//! calendar resource within the horizon, one year back and two forward,
//! as instants, so a date term reaches the twelfth Friday of a series
//! whose sort key holds its first.
//!
//! Expansion is ical-rs's: the resource's own `VTIMEZONE`s, else the
//! bundled database by `TZID`, else floating, a floating time and a date
//! read in the zone the indexer states. One item writes at most
//! [`OCCURRENCES_MAX`] occurrences, and a rule is examined for at most
//! [`PERIODS_MAX`] periods and walked for at most [`INSTANCES_MAX`]
//! instances; an item a bound stops records its cut. One of many such rules
//! or series, which no bound stops, is given up past [`STEPS`] steps.
//! What re-expands an item, and the rows the occurrences are written to,
//! are the refresh's ([`refresh`](crate::search::refresh)).

use alloc::{collections::BTreeSet, vec::Vec};
use core::iter;

use ical::{
    ical::Ical,
    recur::{
        IcalRecurDateTime, IcalRecurFreq, IcalRecurRule, expand::IcalRecurExpand,
        instant::IcalRecurTimeline, set::IcalRecurZone,
    },
    tree::cst::IcalCst,
    tz::{IcalTz, IcalTzTransitions},
    tzdb,
    value::IcalValue,
};

use crate::{
    search::coverage::FLOATING_ZONE,
    summary::{calendar, time},
};

/// The most occurrences one calendar item writes (SEARCH §7): the first,
/// by start then end, of those overlapping the horizon.
pub const OCCURRENCES_MAX: usize = 10_000;

/// The most periods of a recurrence rule an expansion examines (SEARCH
/// §7), a period being `INTERVAL` times the rule's `FREQ` from the one
/// holding its `DTSTART`, whether or not it yields.
pub const PERIODS_MAX: i64 = 1_000_000;

/// The most instances of a recurrence rule an expansion walks (SEARCH
/// §7), each start the rule yields from its `DTSTART`, before the horizon
/// or in it, whatever `COUNT` it states beyond them.
pub const INSTANCES_MAX: usize = 10_000_000;

/// What expanding one item takes at most, in ical-rs's steps, a few
/// seconds: three times what one rule reaching both bounds takes.
///
/// The bounds of SEARCH §7 are a rule's, and an item may hold ten thousand
/// rules or series. One taking more writes no occurrence and is cut before
/// its first, none of its periods having been examined.
const STEPS: u64 = 200_000_000;

/// The cut of an item given up: before every occurrence there may be.
const BEFORE_ALL: i64 = -62_135_596_800;

/// The seconds a horizon has to move by before the index rolls it: a
/// day, so a refresh re-expands at most once a day.
pub(crate) const ROLL: i64 = 86_400;

/// Seconds in a day: how far a floating occurrence may move once read in
/// a zone, so its walk is widened by it on both sides.
const DAY: i64 = 86_400;

/// A calendar resource's occurrences within the horizon, `(start, end)`
/// Unix seconds by start then end, and its cut: the instant from which
/// they are not all written, `None` when no bound stopped it.
pub(crate) type Expansion = (Vec<(i64, i64)>, Option<i64>);

/// The window occurrences are materialised within, `[start, end)` in Unix
/// seconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Horizon {
    pub(crate) start: i64,
    pub(crate) end: i64,
}

impl Horizon {
    /// The default horizon around `now` (SEARCH §7): the same instant one
    /// calendar year before and two after, a 29 February landing on the
    /// 28th.
    pub(crate) fn around(now: i64) -> Self {
        let shift = |years: i32| {
            let days = now.div_euclid(86_400);
            let seconds = now.rem_euclid(86_400);
            let (year, month, day) = time::civil_from_days(days);
            let year = year + years;
            let day = day.min(time::days_in_month(year, month));
            time::days_from_civil(year, month, day) * 86_400 + seconds
        };
        Self {
            start: shift(-1),
            end: shift(2),
        }
    }

    /// The occurrences of a calendar resource overlapping the horizon and
    /// its cut (SEARCH §7): one timeline per `UID` of its events, tasks and
    /// journals, overrides included, every time resolved through its own
    /// `VTIMEZONE`s, else the bundled database, else read in `zone`, an
    /// IANA name. A rule's occurrences from its first unexamined period on
    /// are not written, and of the rest the first [`OCCURRENCES_MAX`] by
    /// start then end are. A resource no parser accepts, or a component
    /// naming no `UID`, yields nothing, and so does one taking more than
    /// [`STEPS`], cut before its first occurrence.
    pub(crate) fn occurrences(&self, body: &[u8], zone: &str) -> Expansion {
        let Ok(cst) = IcalCst::parse(body) else {
            return (Vec::new(), None);
        };

        self.occurrences_within(&cst.decode(), zone, STEPS)
            .unwrap_or_else(|| (Vec::new(), Some(BEFORE_ALL)))
    }

    /// The occurrences of a calendar and its cut, `None` when they take more
    /// than `steps`.
    ///
    /// The first of all its series are among the first of each, so no more
    /// than a few times [`OCCURRENCES_MAX`] are held at once.
    fn occurrences_within(
        &self,
        calendar: &Ical<'_>,
        zone: &str,
        mut steps: u64,
    ) -> Option<Expansion> {
        let steps = &mut steps;

        let mut seen = BTreeSet::new();
        let mut uids: Vec<&str> = Vec::new();
        for component in &calendar.components {
            let item = matches!(
                component.name.to_ascii_uppercase().as_str(),
                "VEVENT" | "VTODO" | "VJOURNAL"
            );
            let uid = component.props.iter().find_map(|prop| match &prop.value {
                IcalValue::Text(uid) if prop.name.eq_ignore_ascii_case("UID") => {
                    Some(uid.0.as_ref())
                }
                _ => None,
            });
            if let Some(uid) = uid.filter(|uid| item && seen.insert(*uid)) {
                uids.push(uid);
            }
        }

        let through = time::civil_from_days(self.end.div_euclid(86_400)).0 + 1;
        let zones = tzdb::zones_within(&calendar.components, through, steps)?;
        let floating = |seconds: i64| match zone {
            FLOATING_ZONE => seconds,
            zone => calendar::iana(zone, seconds).unwrap_or(seconds),
        };

        let mut occurrences = Vec::new();
        let mut cut: Option<i64> = None;
        for uid in uids {
            let timeline =
                IcalRecurTimeline::of_uid_within(&calendar.components, uid, &zones, steps)?;
            let examined = self.examined(&timeline, &zones, &floating, steps);
            if let Some(examined) = examined {
                cut = Some(cut.map_or(examined, |cut| cut.min(examined)));
            }

            let mut walk = timeline.expand(
                examined.map_or(self.start, |examined| examined.min(self.start)) - DAY,
                examined.map_or(self.end, |examined| examined.min(self.end)) + DAY,
            );
            let walked = iter::from_fn(|| walk.next_within(steps))
                .map(|instant| match instant.floating {
                    true => (floating(instant.start), floating(instant.end)),
                    false => (instant.start, instant.end),
                })
                .filter(|(start, end)| self.overlaps(*start, *end))
                .filter(|(start, _)| examined.is_none_or(|examined| *start < examined))
                .take(OCCURRENCES_MAX + 1);
            occurrences.extend(walked);

            if *steps == 0 {
                return None;
            }

            if occurrences.len() > 8 * OCCURRENCES_MAX {
                occurrences.sort_unstable();
                occurrences.truncate(OCCURRENCES_MAX + 1);
            }
        }

        occurrences.sort_unstable();
        if let Some((start, _)) = occurrences.get(OCCURRENCES_MAX) {
            cut = Some(cut.map_or(*start, |cut| cut.min(*start)));
        }
        occurrences.truncate(OCCURRENCES_MAX);
        Some((occurrences, cut))
    }

    /// Whether an occurrence overlaps the horizon: it starts before the
    /// horizon ends and ends after it starts, or, lasting no time, starts
    /// within it.
    fn overlaps(&self, start: i64, end: i64) -> bool {
        start < self.end && (end > self.start || start >= self.start)
    }

    /// The instant a series' rules stop being examined (SEARCH §7): the
    /// earliest, before the horizon's end, of a rule's first instance not
    /// walked and its first unexamined period, `None` when every rule ends
    /// before both, by its `UNTIL` or its `COUNT`, or reaches the horizon's
    /// end within the bounds. The walk stops at the horizon's end, so a
    /// rule costs at most [`INSTANCES_MAX`] instances.
    fn examined(
        &self,
        timeline: &IcalRecurTimeline,
        zones: &[IcalTz],
        floating: &impl Fn(i64) -> i64,
        steps: &mut u64,
    ) -> Option<i64> {
        let set = timeline.set();
        let start = set.start?;
        let mut zone = match &set.zone {
            IcalRecurZone::Tz(id) => zones.iter().find(|zone| zone.id == *id),
            _ => None,
        }
        .map(|zone| IcalTzTransitions::of_zone(zone.clone()));
        let mut instant = |local: IcalRecurDateTime| match (&set.zone, &mut zone) {
            (IcalRecurZone::Utc, _) => local.seconds(),
            (_, Some(zone)) => zone.resolve(local).literal_instant(local),
            (_, None) => floating(local.seconds()),
        };

        set.rules
            .iter()
            .filter_map(|rule| {
                let unexamined = unexamined(rule, start);
                let count = rule.count.map(|count| count as usize);
                let end = IcalRecurDateTime::from_seconds(self.end + DAY);
                let mut walk = IcalRecurExpand::new(rule.clone(), start);
                walk.stop_after(unexamined.map_or(end, |unexamined| unexamined.min(end)));

                let mut instances = 0;
                while let Some(at) = walk.next_within(steps) {
                    if unexamined.is_some_and(|unexamined| at >= unexamined) {
                        break;
                    }
                    let at = instant(at);
                    if at >= self.end || count == Some(instances) {
                        break;
                    }
                    if instances == INSTANCES_MAX {
                        return Some(at);
                    }
                    instances += 1;
                }
                if count == Some(instances) {
                    return None;
                }

                let unexamined = unexamined?;
                if instant(unexamined) >= self.end {
                    return None;
                }
                if rule.until.is_some_and(|until| until < unexamined) {
                    return None;
                }
                Some(instant(unexamined))
            })
            .min()
    }
}

/// The start of a rule's first period past [`PERIODS_MAX`], on the
/// series' clock: the period holding `start` is the first, each next one
/// `INTERVAL` times `FREQ` on, as RFC 5545 §3.3.10 steps them. `None` past
/// the last year a date spells, however far past it the period lies.
fn unexamined(rule: &IcalRecurRule, start: IcalRecurDateTime) -> Option<IcalRecurDateTime> {
    let steps = PERIODS_MAX * i64::from(rule.interval.max(1));
    let day = start.seconds().div_euclid(DAY);
    let last = time::days_from_civil(9999, 12, 31);
    let date = |day: Option<i64>| {
        day.filter(|day| *day <= last)
            .map(|day| IcalRecurDateTime::from_seconds(day * DAY))
    };
    let moment = |unit: i64| {
        let seconds = steps
            .checked_mul(unit)
            .and_then(|span| start.seconds().checked_add(span))
            .filter(|seconds| seconds.div_euclid(DAY) <= last)?;
        Some(IcalRecurDateTime::from_seconds(seconds))
    };

    let at = match rule.freq {
        IcalRecurFreq::Secondly => moment(1)?,
        IcalRecurFreq::Minutely => moment(60)?,
        IcalRecurFreq::Hourly => moment(3600)?,
        IcalRecurFreq::Daily => date(day.checked_add(steps))?,
        IcalRecurFreq::Weekly => {
            // NOTE: 1970-01-01 was a Thursday, weekday 4 counted from
            // Sunday as `WKST` is.
            let back = (day + 4 - rule.week_start as i64).rem_euclid(7);
            let span = steps.checked_mul(7);
            date(span.and_then(|span| (day - back).checked_add(span)))?
        }
        IcalRecurFreq::Monthly => {
            let month = i64::from(start.year) * 12 + i64::from(start.month) - 1 + steps;
            let year = i32::try_from(month.div_euclid(12)).ok()?;
            IcalRecurDateTime::date(year, month.rem_euclid(12) as u8 + 1, 1)
        }
        IcalRecurFreq::Yearly => {
            let year = i32::try_from(i64::from(start.year) + steps).ok()?;
            IcalRecurDateTime::date(year, 1, 1)
        }
    };

    (at.year <= 9999).then_some(at)
}

/// The version of the time zone database occurrences resolve through,
/// empty with none.
pub(crate) fn tzdb_version() -> &'static str {
    tzdb::version().unwrap_or_default()
}

/// An RFC 3339 instant in UTC, `YYYY-MM-DDTHH:MM:SSZ`, as Unix seconds.
pub(crate) fn instant(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() != 20 || bytes[10] != b'T' || bytes[19] != b'Z' {
        return None;
    }
    Some(time::unix(
        time::digits(bytes, 0, 4)? as i32,
        time::digits(bytes, 5, 2)?,
        time::digits(bytes, 8, 2)?,
        time::digits(bytes, 11, 2)?,
        time::digits(bytes, 14, 2)?,
        time::digits(bytes, 17, 2)?,
    ))
}

#[cfg(test)]
mod tests {
    use crate::{search::occurrence::*, summary::time};

    fn event(start: &str, rule: &str) -> alloc::string::String {
        alloc::format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:series\r\n\
             DTSTART{start}\r\nDURATION:PT5M\r\nRRULE:{rule}\r\nEND:VEVENT\r\n\
             END:VCALENDAR\r\n"
        )
    }

    #[test]
    fn the_horizon_spans_a_year_back_and_two_forward() {
        let now = time::unix(2026, 8, 20, 12, 0, 0);
        let horizon = Horizon::around(now);
        assert_eq!(time::rfc3339(horizon.start), "2025-08-20T12:00:00Z");
        assert_eq!(time::rfc3339(horizon.end), "2028-08-20T12:00:00Z");

        let leap = Horizon::around(time::unix(2028, 2, 29, 0, 0, 0));
        assert_eq!(time::rfc3339(leap.start), "2027-02-28T00:00:00Z");
        assert_eq!(time::rfc3339(leap.end), "2030-02-28T00:00:00Z");
    }

    #[test]
    fn an_instant_reads_back_what_it_renders() {
        let at = time::unix(2026, 8, 20, 12, 34, 56);
        assert_eq!(instant(&time::rfc3339(at)), Some(at));
        assert_eq!(instant("2026-08-20"), None);
        assert_eq!(instant("2026-08-20T12:00:00+02:00"), None);
    }

    /// A rule whose every instance an `EXRULE` removes yields nothing to
    /// bound: it is walked to the horizon's end or to its millionth period,
    /// never to the year 9999, in a zone changing every second as well.
    #[test]
    fn a_series_removing_its_every_instance_ends() {
        let horizon = Horizon::around(time::unix(2026, 8, 20, 0, 0, 0));
        let start = time::unix(2026, 8, 1, 0, 0, 0);
        let removed = |at: &str, freq: &str| {
            let rule = alloc::format!("FREQ={freq}\r\nEXRULE:FREQ={freq}");
            let body = event(at, &rule);
            horizon.occurrences(body.as_bytes(), FLOATING_ZONE)
        };
        let utc = ":20260801T000000Z";

        assert_eq!(removed(utc, "DAILY"), (Vec::new(), None));
        let cut = start + PERIODS_MAX * 60;
        assert_eq!(removed(utc, "MINUTELY"), (Vec::new(), Some(cut)));

        let zone = "BEGIN:VTIMEZONE\r\nTZID:X\r\nBEGIN:STANDARD\r\n\
             DTSTART:19700101T000000\r\nTZOFFSETFROM:+0000\r\nTZOFFSETTO:+0000\r\n\
             RRULE:FREQ=SECONDLY\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n";
        let rule = "FREQ=HOURLY\r\nEXRULE:FREQ=HOURLY";
        let body = event(";TZID=X:20260801T000000", rule);
        let body = body.replacen("BEGIN:VEVENT", &alloc::format!("{zone}BEGIN:VEVENT"), 1);
        let (occurrences, cut) = horizon.occurrences(body.as_bytes(), FLOATING_ZONE);
        assert_eq!((occurrences.len(), cut), (0, None));
    }

    /// An item taking more than its steps writes nothing, cut before every
    /// occurrence, so a date query says it does not see all of it.
    #[test]
    fn an_item_out_of_steps_is_given_up() {
        let horizon = Horizon::around(time::unix(2026, 8, 20, 0, 0, 0));
        let within = |steps: u64| {
            let body = event(":20260801T000000Z", "FREQ=DAILY");
            let cst = IcalCst::parse(body.as_bytes()).unwrap();
            horizon.occurrences_within(&cst.decode(), FLOATING_ZONE, steps)
        };

        assert_eq!(within(1_000), None);
        let (occurrences, cut) = within(STEPS).unwrap();
        assert_eq!((occurrences.len(), cut), (750, None));
        assert_eq!(time::rfc3339(BEFORE_ALL), "0001-01-01T00:00:00Z");
    }

    /// The occurrence bound keeps the first by start and cuts at the start
    /// of the one past it.
    #[test]
    fn one_item_writes_at_most_the_bound_and_is_cut_at_the_next() {
        let body = event(":20260101T090000Z", "FREQ=HOURLY");
        let horizon = Horizon::around(time::unix(2026, 8, 20, 0, 0, 0));
        let (occurrences, cut) = horizon.occurrences(body.as_bytes(), FLOATING_ZONE);
        assert_eq!(occurrences.len(), OCCURRENCES_MAX);
        let next = occurrences[OCCURRENCES_MAX - 1].0 + 3600;
        assert_eq!(cut, Some(next));
    }

    /// The period bound stops a rule whose `BYxxx` parts seldom match at
    /// its millionth period, counted from `DTSTART` before the horizon;
    /// one whose `UNTIL` or `COUNT` ends first is not cut.
    #[test]
    fn a_rule_is_examined_for_at_most_the_period_bound() {
        let horizon = Horizon::around(time::unix(2026, 8, 20, 0, 0, 0));
        let sparse = "FREQ=SECONDLY;BYMONTH=8;BYMONTHDAY=1;BYHOUR=0;BYMINUTE=0;BYSECOND=0";
        let body = event(":20260801T000000Z", sparse);
        let (occurrences, cut) = horizon.occurrences(body.as_bytes(), FLOATING_ZONE);
        let start = time::unix(2026, 8, 1, 0, 0, 0);
        assert_eq!(occurrences, [(start, start + 300)]);
        assert_eq!(cut, Some(start + PERIODS_MAX));

        let until = alloc::format!("{sparse};UNTIL=20260810T000000Z");
        let body = event(":20260801T000000Z", &until);
        assert_eq!(horizon.occurrences(body.as_bytes(), FLOATING_ZONE).1, None);
        let body = event(":20260801T000000Z", &alloc::format!("{sparse};COUNT=1"));
        assert_eq!(horizon.occurrences(body.as_bytes(), FLOATING_ZONE).1, None);

        let body = event(":20260801T000000Z", "FREQ=DAILY");
        assert_eq!(
            horizon.occurrences(body.as_bytes(), FLOATING_ZONE).1,
            None,
            "a daily rule reaches the horizon's end long before its bound"
        );
    }

    /// The instance bound stops a rule whose `BYxxx` parts fill every period
    /// at its 10,000,001st instance, counted from `DTSTART` before the
    /// horizon, whatever `COUNT` it states beyond them; one whose `COUNT`
    /// ends first is not cut (PIM-15: this rule walked its four billion
    /// instances).
    #[test]
    fn a_rule_is_walked_for_at_most_the_instance_bound() {
        let horizon = Horizon::around(time::unix(2026, 8, 20, 0, 0, 0));
        let every: alloc::vec::Vec<alloc::string::String> =
            (0..60).map(|n| alloc::format!("{n}")).collect();
        let every = every.join(",");
        let dense = alloc::format!("FREQ=HOURLY;BYMINUTE={every};BYSECOND={every}");

        let body = event(
            ":19140601T000000Z",
            &alloc::format!("{dense};COUNT=4000000000"),
        );
        let (occurrences, cut) = horizon.occurrences(body.as_bytes(), FLOATING_ZONE);
        let start = time::unix(1914, 6, 1, 0, 0, 0);
        assert!(occurrences.is_empty());
        assert_eq!(cut, Some(start + INSTANCES_MAX as i64));

        let body = event(":19140601T000000Z", &alloc::format!("{dense};COUNT=100"));
        assert_eq!(horizon.occurrences(body.as_bytes(), FLOATING_ZONE).1, None);
    }

    /// A rule whose first unexamined period lies past the last year a date
    /// spells is examined whole, however large its `INTERVAL`: its
    /// occurrences in the horizon are written and it is not cut.
    #[test]
    fn a_rule_stepping_past_year_9999_is_not_cut() {
        let horizon = Horizon::around(time::unix(2026, 8, 20, 0, 0, 0));
        let start = time::unix(2026, 8, 1, 0, 0, 0);
        for freq in ["SECONDLY", "MINUTELY", "HOURLY", "DAILY", "WEEKLY"] {
            for interval in [200_000_000, u32::MAX] {
                let rule = alloc::format!("FREQ={freq};INTERVAL={interval}");
                let body = event(":20260801T000000Z", &rule);
                let (occurrences, cut) = horizon.occurrences(body.as_bytes(), FLOATING_ZONE);
                assert_eq!(occurrences.first(), Some(&(start, start + 300)), "{rule}");
                assert_eq!(cut, None, "{rule}");
            }
        }
    }

    /// A floating time is read in the zone the indexer states, a zoned or
    /// UTC one never.
    #[test]
    fn a_floating_time_is_read_in_the_stated_zone() {
        let horizon = Horizon::around(time::unix(2026, 8, 20, 0, 0, 0));
        let floating = event(":20260801T090000", "COUNT=1;FREQ=DAILY");
        let utc = event(":20260801T090000Z", "COUNT=1;FREQ=DAILY");
        let nine = time::unix(2026, 8, 1, 9, 0, 0);

        let (read, _) = horizon.occurrences(floating.as_bytes(), FLOATING_ZONE);
        assert_eq!(read[0].0, nine);
        let (read, _) = horizon.occurrences(floating.as_bytes(), "Europe/Paris");
        assert_eq!(read[0].0, nine - 2 * 3600);
        let (read, _) = horizon.occurrences(utc.as_bytes(), "Europe/Paris");
        assert_eq!(read[0].0, nine);
    }
}
