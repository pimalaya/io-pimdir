---
cairn: log
change: the-calendars-of-the-pim-binding
landed: 2026-12-21
---

# The calendars of the PIM binding

The io-pim backend over a store serves the calendars beside the mail and the contacts. Local, not committed.

## What moved

- **The capabilities**: `client::pim::calendar`, its window (src/client/pim/calendar/window.rs) and its search, over `client::pim::item`. The rows of the calendars join `CAPABILITIES`.
- **The shared items** branch on the domain where Calendula 1.0.0 differs from Cardamum: an unreadable blob read alone is the failure of the blob, a write reads the current body first, a failed read of a hit is "Read item".
- **The search** takes from each domain what it makes of an item read (`settle`), a check of the body for the contacts, the title and the calendar for the events. `floating_zone` is new on the session.

## Kept as it was in Calendula 1.0.0, suspected wrong

- A series never fetched is compared by the UTC days of the bounds: one starting on the last day of a window is left out in a zone ahead of UTC.
- A series never fetched stands in every window from its start to its `UNTIL`, whatever the days it falls on.
- An unreadable blob fails a read, an update and a deletion with the bare I/O failure, and a deletion without a version too.

## Known limit

- Calendula 1.0.0 compared an event never fetched in the system's zone itself; io-pim gives its IANA name. A system zone without one is read as UTC: ahead of UTC, dates and local times are then a day off on both edges of the window. Bodies are not concerned.
- `PimNote::QueueUnread` is written where Calendula 1.0.0 logged it, but the reader lists a row that does not decode instead of failing, so nothing reaches it.

Capabilities moved: pim ("The calendar capabilities", "A calendar listing is narrowed as it streams", "An event search over the index" added; "The binding compiles by domain" modified).
