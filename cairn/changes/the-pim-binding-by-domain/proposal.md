---
cairn: change
id: the-pim-binding-by-domain
status: landed
created: 2026-12-21
---

# The PIM binding by domain

The io-pim backend over a store served mail alone. Cardamum and Calendula each carry an adapter of their own over the same store, some 4000 lines apiece and mostly the same: collections, account, queue, versions, paging, search. io-pim now has the contact and calendar capabilities, so the binding takes them, the contacts first.

## What

- The account of a call is resolved among the collections of its domain. A store of two mail accounts and one of contacts was refused whole at the opening, though contacts have one account.
- The feature `pim` is the half every domain shares, and `mail`, `contact` and `calendar` turn theirs on beside it, so a contacts application compiles no mail code.
- What raw items share, whatever they are, is written once (`client::pim::item`): the calendars take it as the contacts do.
- The contact capabilities behave as Cardamum's adapter does, texts, order, pages and errors included, except what names Cardamum itself, which the application words from the variants of `PimdirPimError`.

## What stays with the applications

The queue commands, `status`, the wording of a coverage, the preview of a card not downloaded, the refusal of a query drawn over it, the store codes and the names of configuration keys.
