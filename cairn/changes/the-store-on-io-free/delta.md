---
cairn: delta
change: the-store-on-io-free
---

Written for phase A; phases B and C get their delta when the open points are ruled. Target files: cli.md, store.md, search.md, and a new pim.md.

## ADDED Requirements

### Requirement: An io-pim backend over the store

io-pimdir SHALL offer, behind the feature `pim`, an io-pim backend over a store, reading through the reader with the queue overlaid and writing by staging for the owner, its errors and outputs io-pim's.

#### Scenario: An application lists a mailbox of a store

- GIVEN a store and the backend's config
- WHEN the application runs the envelope list capability on it
- THEN the envelopes come from the summaries, the staged actions of this process overlaid

### Requirement: A filter evaluated on a raw message

io-pimdir SHALL offer, behind the feature `pim`, a function telling whether a raw message with its flags is a hit of a `PimSearchFilter`, its terms matched as the store's mail matcher matches them.

## MODIFIED Requirements

### Requirement: The CLI

The `pimdir` binary SHALL ship as a crate of its own, versioned apart from the library, over the library's public API only.
