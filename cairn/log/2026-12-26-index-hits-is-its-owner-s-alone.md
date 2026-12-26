---
cairn: log
change: index-hits-is-its-owner-s-alone
landed: 2026-12-26
---

# index.hits is its owner's alone

The audit before the merge listed the modes of a store made under umask 022: index.hits was the one file at `0644`. Its directory being `0700`, no other user reached it, unless the store was moved.

Capabilities touched: store.
