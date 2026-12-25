---
cairn: log
change: no-dependency-in-the-api
landed: 2026-12-26
---

# No dependency in the API

The audit before the merge looked for what is public with no caller: twelve methods of the `pim` client and one free function served its own modules alone. They were in no release.

Capabilities touched: none.
