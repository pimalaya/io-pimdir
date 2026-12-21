---
cairn: change
id: the-calendars-of-the-pim-binding
status: landed
created: 2026-12-21
---

# The calendars of the PIM binding

The io-pim backend over a store serves the mail and the contacts, and refuses the calendars. Calendula carries its own adapter over the same store, which this replaces.

## What

- The calendar capabilities over `client::pim::item`, as the contacts: calendars, items, versions, writes queued, search.
- What a calendar listing adds: a kind told before the page is cut, a `UID`, and a window. A window is never the whole collection answered.
- What an item without its body adds: its summary answers the window, since the application has nothing to expand.
- The refusal of an online meeting no source declares.
- Behaviour is that of Calendula 1.0.0, texts, order, pages and errors included, except what names an option or a command, which the application words from the variants of `PimdirPimError`.

## Why a window of bodies is loose

Calendula expands every series again to print its occurrences, in the zones the resource defines. Expanding here on those zones would write that code twice. Comparing the times as written, a day of margin on both sides, needs no zone and misses nothing, at the price of a few items the application leaves out.

## What stays with the application

The occurrences and their rendering, replies and cancellations, the queue commands, `status`, the wording of a coverage, the refusal of a to-do by an event command, the check on attendees.
