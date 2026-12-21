---
cairn: log
change: the-pim-binding-by-domain
landed: 2026-12-21
---

# The PIM binding by domain, the contacts

The io-pim backend over a store serves the contacts beside the mail. Local, not committed.

## What moved

- **The account by domain**: `PimdirPimSession::account(domain)` replaces the field `account`, resolved at the first call of the domain and kept. `producer`, `performer` and `performers` take the domain. The opening checks the configured account alone. The case of two mail accounts beside one of contacts fails on the code of before with "The pimdir store holds several accounts of mail".
- **The features**: `pim` no longer turns `mail` on. io-maildir, io-mbox and io-pim-backends ask `mail` beside it. The module `pim` (the filter on a mail) needs both.
- **The modules**: `client::pim` keeps the config, the session, the errors, the account and the performers; the mail moved whole to `client::pim::mail` (`PimdirFlagged`, `mail_summary` and the others with it), its behaviour unchanged; `client::pim::item` holds what raw items share, `client::pim::contact` the capabilities of the contacts, a `search` module under each with the feature.
- **The errors**: `AccountUnknown` and `AccountAmbiguous` became structs naming the accounts held and the domain; the variants of items carry a `PimdirItemDomain`. A duplicate add and a body not local now have their code of io-pim, on the mail too, instead of `backend`; the origin is unchanged.
- **store_support** leaves a capability the backend refuses as declared: a source declaring `collection.create` does not make an address book creatable.
- **The notes**: a queued write is `partial`, "queued to sync, refused now if a source lacks it", since the store refuses at once what a source of it declares it does not support, contacts and calendars alike.

## Kept as it was

- The candidates to perform an intent are the sources of the account whatever they sync (STORAGE §15.6), so a CardDAV source declaring `collection.create` in the account of a mailbox is a candidate for its creation too.

## Left

- The calendar half: its capabilities are refused. It takes `client::pim::item` as is, but for its search, whose failed read is worded "Read item" by Calendula, and for what it adds (online meetings, replies, cancellations, windows).
- Cardamum and Himalaya follow in changes of their own.

Capabilities moved: pim ("An io-pim backend over the store" modified; "The account of a call is its domain's", "The binding compiles by domain", "The mail capabilities", "Items are served in one way", "The contact capabilities", "A card search over the index" added), search ("Search compiles by domain" unchanged, `pim` there meaning `pim` with `mail`).
