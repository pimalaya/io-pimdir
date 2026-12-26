---
cairn: tasks
change: the-store-on-io-free
---

- [x] Open point 1 closed (2026-12-19, night.md ruling 1)
- [x] io-pim: `PimSearchMatch` removed, `PimSearchDay` on the day variants (84edf94)
- [x] io-pimdir: feature `pim` with `pim_search_hit` and `pim_search_flags` (0db0443); the store backend `client::pim` under `all(client, pim)` (abfac22)
- [x] io-maildir, io-mbox: the search evaluated in the coroutine (0629eea, 452c363)
- [x] io-pim-backends: `Backend::Pimdir`, feature `pimdir`, not a default (3e1ac5e, 0b06c6e)
- [x] Himalaya: `pim_backend!`, src/pimdir/pim.rs and the `search` module removed (2f665f32, 76322348); tests, 18 clippy sets, the three parities at baseline
- [x] Specs folded, logs written in every repository touched (2026-12-20)
- [x] Push the night's commits, re-signed (owner; 2026-12-26)
- [x] Himalaya on git pins instead of path patches, relocked (owner; 2026-12-26)
- [x] coroutine-v2 merged into master where the night ran on it (owner; 2026-12-26)
