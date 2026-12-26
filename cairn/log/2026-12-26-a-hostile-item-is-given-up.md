---
cairn: log
change: a-hostile-item-is-given-up
landed: 2026-12-26
---

# A hostile item is given up

An event of `RRULE:FREQ=MINUTELY` beside `EXRULE:FREQ=MINUTELY` yields nothing, so neither bound of SEARCH §7 stopped its walk, which ical-rs followed to the year 9999: the refresh of the index never ended, in 1.0.0 as well, and `neverest sync` with it. A refresh reads its deadline between items, never inside one.

ical-rs now ends a walk with its window, which bounds that event to a fifth of a second. Twelve other shapes were tried, and three still took over 45 s: ten thousand rules, five thousand series in one item, and one small event in a zone of its own changing every second, whose transitions were read again at each instance. The zone is now read once, and the work of an item is counted in ical-rs's steps: past 200 million it is given up, cut before its first occurrence. The slowest shape takes about four seconds, and every other gives the occurrences and the cut it gave.

SEARCH §7 says its bounds as the most an expander does, so giving an item up conforms; it does not say so of an item, which its next revision could.

ical-rs is read from its `master` until its next release: `IcalRecurTimelineExpand::next_within` and `IcalRecurExpand::stop_after` are not in 0.7.3.

Capabilities touched: search.
