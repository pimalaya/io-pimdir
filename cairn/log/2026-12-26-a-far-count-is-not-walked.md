---
cairn: log
change: a-far-count-is-not-walked
landed: 2026-12-26
---

# A far count is not walked

The audit before the merge stored one event of `RRULE:FREQ=SECONDLY;COUNT=4000000000`: a listing with a window counted every occurrence before it, one by one. A count over 200 000 is now left out of the loose reading, the caller comparing what is answered.

Capabilities touched: pim.
