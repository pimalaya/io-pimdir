//! # Refresh
//!
//! I/O-free coroutine folding a store's change feed into its index
//! (SEARCH §4): one batch of the feed per run, read and written through
//! typed requests, never SQL, so `PimdirIndex` over rusqlite
//! (`client::search`) and an owner holding its own SQLite in another
//! language run one fold.
//!
//! A run asks the index's state ([`PimdirIndexMetaRead`]), re-expands the
//! calendar items when the horizon rolled, the time zone database moved or
//! the floating zone is another ([`PimdirIndexReexpandRead`]), folds again
//! the placements whose body an earlier pass could not read
//! ([`PimdirIndexMissingRead`]) when it begins a pass, reads one page of
//! the feed ([`PimdirIndexFeedRead`]) with what the index holds of it
//! ([`PimdirIndexHeldRead`]), the bodies it extracts and expands
//! ([`PimdirIndexBodyRead`]) and the summaries a bodiless or unreadable
//! item is indexed from ([`PimdirIndexSummaryRead`]), then relinks the
//! threads the page touched ([`PimdirIndexMessageRead`]), pruning first
//! the thread of a message that left ([`PimdirIndexThreadRead`]). The run
//! that exhausts the feed also reconciles what the store no longer holds
//! ([`PimdirIndexGoneRead`]). Every write is a [`PimdirIndexOp`] naming the
//! index's rows, its text already folded (SEARCH §5), which a consumer
//! maps to its own shape's statements.
//!
//! One run is one transaction: a consumer answers every request of a run
//! inside one write transaction on the index, the store read in it as one
//! snapshot, and commits when the run completes. [`PimdirIndexWrite`] comes
//! before any read the ops it carries change the answer of, so a consumer
//! applies them in order as they come and reads its own writes. A run
//! completes with the cursor it recorded and whether the feed was
//! exhausted, so a caller runs again or stops within its deadline.
//!
//! A run reads neither the index's version nor the revisions of its
//! extraction (SEARCH §2): before it runs one, a consumer compares what
//! its index records with [`EXTRACTION`](crate::search::extract::EXTRACTION)
//! and [`EXTRACTOR`](crate::search::extract::EXTRACTOR), and one recording
//! another of either is rebuilt, or every body it holds extracted and
//! every calendar item expanded again, whatever its shape.
//!
use core::mem;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};

use io_free::{
    io::Io,
    slot::Route,
    vocab,
    vocab::{Request, Yields},
};
use log::{debug, trace};

use crate::{
    codec,
    object::PimdirHash,
    placement::{PimdirFlags, PimdirLinkId},
    search::{
        coverage,
        extract::{PimdirChunk, PimdirExtract, PimdirExtractStatus},
        fold,
        occurrence::{self, Expansion, Horizon},
        thread::{self, Heads},
    },
    summary::{PimdirAddress, PimdirAddressRole, PimdirSummary, file, time},
};

/// The most bodies one [`PimdirIndexBodyRead`] asks for, so a consumer
/// holds a bounded number of them at once.
pub const BODIES_MAX: usize = 16;

/// What a refresh runs on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexRefreshParams {
    /// The instant the horizon is drawn around, in Unix seconds (SEARCH
    /// §7).
    pub now: i64,
    /// The most feed rows the run folds, one at least.
    pub batch: usize,
    /// The IANA zone floating times and dates are read in (SEARCH §7),
    /// [`FLOATING_ZONE`](coverage::FLOATING_ZONE) unless the indexer
    /// states another: one other than the index records re-expands every
    /// live calendar item and records it.
    pub floating_zone: String,
    /// Whether the run first folds again the placements whose body could
    /// not be read (`load_missing_items`, SEARCH §4), as the first run of a
    /// pass does; true unless set otherwise.
    pub missing: bool,
}

impl PimdirIndexRefreshParams {
    /// The params folding at most `batch` feed rows around `now`.
    pub fn new(now: i64, batch: usize) -> Self {
        Self {
            now,
            batch,
            floating_zone: coverage::FLOATING_ZONE.into(),
            missing: true,
        }
    }
}

/// Folds one batch of a store's change feed into its index (SEARCH §4).
///
/// The ops derived so far are written before each read, so its answer sees
/// them, and with the cursor before the run completes: the last request is
/// always a [`PimdirIndexWrite`].
pub async fn pimdir_index_refresh<V: PimdirIndexIo>(
    io: Io<V>,
    params: PimdirIndexRefreshParams,
) -> PimdirIndexRefreshOutput {
    let missing = params.missing;
    let mut run = RefreshRun::new(params);

    debug!("read the index state");
    let meta = io
        .r#yield::<PimdirIndexMetaRead, _, _>((), |meta| meta)
        .await;
    trace!("index state: {meta:?}");
    if let Some((old, new)) = run.roll(meta) {
        run.reexpand(io, old, new).await;
    }

    if missing {
        run.flush(io).await;
        let rows = io
            .r#yield::<PimdirIndexMissingRead, _, _>((), |rows| rows)
            .await;
        debug!("fold {} row(s) whose body was not read", rows.len());
        run.fold(io, rows, true).await;
    }

    run.flush(io).await;
    let params = PimdirIndexFeedParams {
        since: run.meta.store_change,
        limit: run.batch,
    };
    let rows = io
        .r#yield::<PimdirIndexFeedRead, _, _>(params, |rows| rows)
        .await;
    debug!("fold {} feed row(s)", rows.len());
    run.full = rows.len() >= run.batch;
    run.end = rows.last().map(|row| row.changed);
    run.output.folded += rows.len() as u64;
    run.fold(io, rows, false).await;

    if !run.full && run.meta.purges != run.meta.store_purges {
        debug!("reconcile index keys");
        run.reconcile(io).await;
    }
    if !run.touched.is_empty() {
        debug!("relink {} message(s)", run.touched.len());
        run.relink(io).await;
    }

    run.finish();
    run.flush(io).await;
    debug!(
        "refreshed one batch: {} row(s) folded, cursor {}",
        run.output.folded, run.output.cursor
    );
    run.output
}

/// The state of one refresh.
struct RefreshRun {
    floating_zone: String,
    now: i64,
    batch: usize,
    /// The ops not written yet.
    ops: Vec<PimdirIndexOp>,
    output: PimdirIndexRefreshOutput,
    meta: PimdirIndexMeta,
    horizon: Horizon,
    /// The stamp of the page's last row.
    end: Option<i64>,
    /// Whether the page was full, the feed then not exhausted.
    full: bool,
    /// The bodies this run put an object for.
    put: BTreeSet<PimdirHash>,
    /// The message ids to relink (SEARCH §9).
    touched: BTreeSet<String>,
    /// The bodies a placement of the page left or moved off, dropped once
    /// the page placed what it holds if none names them (SEARCH §4).
    unplaced: BTreeSet<PimdirHash>,
    /// The parents the messages extracted this run name, by body, so the
    /// relink reads none of them again (SEARCH §9).
    heads: Heads,
}

impl RefreshRun {
    fn new(params: PimdirIndexRefreshParams) -> Self {
        Self {
            floating_zone: params.floating_zone,
            now: params.now,
            batch: params.batch.max(1),
            ops: Vec::new(),
            output: PimdirIndexRefreshOutput::default(),
            meta: PimdirIndexMeta::default(),
            horizon: Horizon::around(params.now),
            end: None,
            full: false,
            put: BTreeSet::new(),
            touched: BTreeSet::new(),
            unplaced: BTreeSet::new(),
            heads: Heads::new(),
        }
    }

    /// Writes the ops pending, if any: called before every read, so its
    /// answer sees them.
    async fn flush<V: PimdirIndexIo>(&mut self, io: Io<V>) {
        if self.ops.is_empty() {
            return;
        }

        let ops = mem::take(&mut self.ops);
        trace!("write {} index op(s)", ops.len());
        io.r#yield::<PimdirIndexWrite, _, _>(ops, |()| ()).await;
    }

    /// Reads bodies once the ops pending are written.
    async fn read_bodies<V: PimdirIndexIo>(
        &mut self,
        io: Io<V>,
        hashes: Vec<PimdirHash>,
    ) -> BTreeMap<PimdirHash, Vec<u8>> {
        self.flush(io).await;
        io.r#yield::<PimdirIndexBodyRead, _, _>(hashes, |bodies| bodies)
            .await
    }

    /// Reads messages once the ops pending are written, one the index
    /// knows nothing of answered empty.
    async fn read_messages<V: PimdirIndexIo>(
        &mut self,
        io: Io<V>,
        link_ids: Vec<String>,
    ) -> Vec<(String, PimdirIndexMessage)> {
        self.flush(io).await;
        let mut read = io
            .r#yield::<PimdirIndexMessageRead, _, _>(link_ids.clone(), |read| read)
            .await;
        link_ids
            .into_iter()
            .map(|link_id| {
                let message = read.remove(&link_id).unwrap_or_default();
                (link_id, message)
            })
            .collect()
    }

    /// Rolls the horizon to the one around `now` when it moved by a day or
    /// more, answering the horizons to re-expand what `items_to_reexpand`
    /// names between when it rolled, the time zone database names another
    /// version than the one recorded or the floating zone is another
    /// (SEARCH §7).
    fn roll(&mut self, meta: PimdirIndexMeta) -> Option<(Horizon, Horizon)> {
        let around = Horizon::around(self.now);
        let version = occurrence::tzdb_version();
        let old = meta.horizon.as_ref().and_then(|horizon| {
            Some(Horizon {
                start: occurrence::instant(&horizon.start)?,
                end: occurrence::instant(&horizon.end)?,
            })
        });
        let moved = meta.tzdb_version != version || meta.floating_zone != self.floating_zone;
        self.meta = meta;

        let Some(old) = old else {
            self.record(around);
            return None;
        };
        let rolled = (around.start - old.start).abs() >= occurrence::ROLL;
        if !rolled && !moved {
            self.horizon = old;
            return None;
        }

        let new = if rolled { around } else { old };
        debug!(
            "re-expand calendar items for the horizon {}..{} under tzdb {version:?} in {}",
            time::rfc3339(new.start),
            time::rfc3339(new.end),
            self.floating_zone
        );
        self.horizon = new;
        Some((old, new))
    }

    /// Records the horizon, the time zone database version and the
    /// floating zone in force.
    fn record(&mut self, horizon: Horizon) {
        self.horizon = horizon;
        self.ops
            .push(PimdirIndexOp::SetHorizon(PimdirIndexHorizon::from(horizon)));
        self.ops.push(PimdirIndexOp::SetTzdbVersion(
            occurrence::tzdb_version().into(),
        ));
        self.ops
            .push(PimdirIndexOp::SetFloatingZone(self.floating_zone.clone()));
    }

    /// Replaces the occurrences of every item the horizon moving from `old`
    /// to `new` re-expands and records the new one. An item whose body
    /// could not be read keeps the occurrences it has and is recorded
    /// missing, so the next pass expands it again (SEARCH §4).
    async fn reexpand<V: PimdirIndexIo>(&mut self, io: Io<V>, old: Horizon, new: Horizon) {
        self.flush(io).await;
        let params = PimdirIndexReexpandParams {
            old: PimdirIndexHorizon::from(old),
            new: PimdirIndexHorizon::from(new),
            tzdb_version: occurrence::tzdb_version().into(),
            floating_zone: self.floating_zone.clone(),
        };
        let keys = io
            .r#yield::<PimdirIndexReexpandRead, _, _>(params, |keys| keys)
            .await;
        debug!("re-expand {} calendar item(s)", keys.len());
        if keys.is_empty() {
            self.record(new);
            return;
        }

        self.flush(io).await;
        let params = PimdirIndexHeldParams {
            placements: keys.clone(),
            objects: Vec::new(),
        };
        let held = io
            .r#yield::<PimdirIndexHeldRead, _, _>(params, |held| held)
            .await;
        let held: BTreeMap<PimdirIndexKey, Option<PimdirHash>> = held
            .placements
            .into_iter()
            .map(|placement| (placement.key(), placement.hash))
            .collect();
        let items: Vec<(PimdirIndexKey, Option<PimdirHash>)> = keys
            .into_iter()
            .map(|key| {
                let hash = held.get(&key).cloned().flatten();
                (key, hash)
            })
            .collect();

        let queue: BTreeSet<PimdirHash> =
            items.iter().filter_map(|(_, hash)| hash.clone()).collect();
        let queue: Vec<PimdirHash> = queue.into_iter().collect();
        let mut derived: BTreeMap<PimdirHash, Expansion> = BTreeMap::new();
        for asked in queue.chunks(BODIES_MAX) {
            let bodies = self.read_bodies(io, asked.to_vec()).await;
            for hash in asked {
                if let Some(body) = bodies.get(hash) {
                    let expansion = new.occurrences(body, &self.floating_zone);
                    derived.insert(hash.clone(), expansion);
                }
            }
        }

        for (key, hash) in items {
            let op = match hash {
                None => self.occurrences(&key, None),
                Some(hash) => match derived.get(&hash) {
                    Some(derived) => self.occurrences(&key, Some(derived)),
                    None => {
                        debug!(
                            "body of {}/{} is missing, keeping its occurrences",
                            key.collection, key.seq
                        );
                        PimdirIndexOp::PutMissing(key)
                    }
                },
            };
            self.ops.push(op);
        }
        self.record(new);
    }

    /// The op replacing one placement's occurrences and cut with those
    /// `derived` holds, none without; counted when expanded.
    fn occurrences(&mut self, key: &PimdirIndexKey, derived: Option<&Expansion>) -> PimdirIndexOp {
        let mut occurrences = Vec::new();
        let mut cut = None;
        if let Some((instants, at)) = derived {
            trace!(
                "{} occurrence(s) of {}/{}, cut at {at:?}",
                instants.len(),
                key.collection,
                key.seq
            );
            occurrences = instants
                .iter()
                .map(|(start, end)| PimdirIndexOccurrence {
                    start: time::rfc3339(*start),
                    end: time::rfc3339(*end),
                })
                .collect();
            cut = at.map(time::rfc3339);
            self.output.expanded += 1;
            if cut.is_some() {
                self.output.bounded += 1;
            }
        }
        PimdirIndexOp::ReplaceOccurrences {
            collection: key.collection.clone(),
            seq: key.seq,
            occurrences,
            cut,
        }
    }

    /// Folds `rows`, reading what the index holds of them, the bodies they
    /// need, then the summaries they lack.
    ///
    /// `owing` says the rows are those recorded missing, rather than a page
    /// of the feed.
    async fn fold<V: PimdirIndexIo>(
        &mut self,
        io: Io<V>,
        rows: Vec<PimdirIndexFeedRow>,
        owing: bool,
    ) {
        if rows.is_empty() {
            return;
        }

        let placements: BTreeSet<PimdirIndexKey> =
            rows.iter().map(PimdirIndexFeedRow::key).collect();
        let objects: BTreeSet<PimdirHash> = rows
            .iter()
            .filter(|row| row.is_live())
            .filter_map(PimdirIndexFeedRow::indexable)
            .filter(|hash| !self.put.contains(*hash))
            .cloned()
            .collect();
        self.flush(io).await;
        let params = PimdirIndexHeldParams {
            placements: placements.into_iter().collect(),
            objects: objects.into_iter().collect(),
        };
        let held = io
            .r#yield::<PimdirIndexHeldRead, _, _>(params, |held| held)
            .await;

        let mut fold = Fold::new(rows, held);
        let queue = fold.plan(&self.put, owing);
        for asked in queue.chunks(BODIES_MAX) {
            let bodies = self.read_bodies(io, asked.to_vec()).await;
            fold.read(
                asked,
                &bodies,
                &self.horizon,
                &self.floating_zone,
                &mut self.heads,
            );
        }

        let lacking = fold.lacking(&self.put);
        if !lacking.is_empty() {
            self.flush(io).await;
            fold.summaries = io
                .r#yield::<PimdirIndexSummaryRead, _, _>(lacking, |found| found)
                .await;
        }
        self.emit(fold);
    }

    /// Folds every row of a page (SEARCH §4): a gone row loses its
    /// placement, a live one has its body indexed when new, its placement
    /// upserted, its summary text written while it has no body and dropped
    /// once it has one, its occurrences re-expanded when its body changed
    /// and its keywords replaced, never its system flags, which a query
    /// reads from the store. A message placed, rebodied, rekeyed or
    /// dropped is touched, to be rethreaded before the run completes.
    ///
    /// Summary text is held exactly while a placement names no body, so
    /// only a placement held bodiless has any to drop: a new one, or one
    /// whose body the index held already, drops none.
    ///
    /// A calendar row recorded missing is expanded whatever the index
    /// holds of it, and one whose expansion could not read its body stays
    /// recorded, keeping the occurrences of that same body.
    fn emit(&mut self, mut fold: Fold) {
        let mut rows = mem::take(&mut fold.rows);
        for row in &mut rows {
            if let Some(summary) = row.summary.take() {
                fold.summaries.insert(row.key(), summary);
            }
        }

        for row in rows {
            let key = row.key();
            let held = fold.held.remove(&key);

            if !row.is_live() {
                if let Some(held) = held {
                    self.unplaced.extend(held.hash.clone());
                    self.touched.insert(held.link_id.0.clone());
                    self.output.removed += 1;
                    self.ops.push(PimdirIndexOp::DropPlacement {
                        collection: row.collection,
                        seq: row.seq,
                    });
                }
                continue;
            }

            let hash = fold.hash(&row, &self.put);
            if let Some(hash) = &hash
                && !fold.indexed.contains(hash)
                && !self.put.contains(hash)
            {
                let extract = fold.extract_of(hash);
                trace!(
                    "index object {} ({})",
                    hash.as_str(),
                    extract.status.as_str()
                );
                self.ops
                    .push(PimdirIndexOp::PutObject(PimdirIndexObject::new(
                        hash, &extract,
                    )));
                self.put.insert(hash.clone());
                self.output.indexed += 1;
            }

            let held_hash = held.as_ref().map(|held| held.hash.clone());
            if let Some(Some(left)) = &held_hash
                && hash.as_ref() != Some(left)
            {
                self.unplaced.insert(left.clone());
            }
            if row.kind == MAIL {
                let keyed = held.map(|held| held.link_id);
                if keyed.as_ref() != Some(&row.link_id) {
                    self.touched.extend(keyed.map(|keyed| keyed.0));
                }
                self.touched.insert(row.link_id.0.clone());
            }

            self.ops
                .push(PimdirIndexOp::PutPlacement(PimdirIndexPlacement {
                    collection: row.collection.clone(),
                    seq: row.seq,
                    link_id: row.link_id.clone(),
                    hash: hash.clone(),
                }));
            // NOTE: `None` when the page asked no expansion of the row,
            // `Some(None)` when its body could not be read for one.
            let expansion = match row.kind == CALENDAR {
                true => row.indexable().and_then(|hash| fold.derived.get(hash)),
                false => None,
            };
            let unread = match (row.indexable(), &hash, expansion) {
                (None, ..) => Some(false),
                (Some(_), None, _) | (Some(_), Some(_), Some(None)) => Some(true),
                (Some(_), Some(_), Some(Some(_))) => Some(false),
                // NOTE: a calendar row the page did not expand may be
                // recorded for an expansion it still owes: left as it is.
                (Some(_), Some(_), None) if row.kind == CALENDAR => None,
                (Some(_), Some(_), None) => Some(false),
            };
            match unread {
                Some(true) => {
                    debug!(
                        "body of {}/{} is missing, recording it",
                        row.collection, row.seq
                    );
                    self.ops.push(PimdirIndexOp::PutMissing(key.clone()));
                }
                Some(false) => self.ops.push(PimdirIndexOp::DropMissing(key.clone())),
                None => (),
            }
            match &hash {
                None => {
                    let extract = summary_extract(fold.summaries.get(&key));
                    self.ops.push(PimdirIndexOp::PutSummaryText {
                        collection: row.collection.clone(),
                        seq: row.seq,
                        text: PimdirIndexText::summary(&extract),
                    });
                }
                Some(_) if matches!(held_hash, Some(None)) => {
                    self.ops.push(PimdirIndexOp::DropSummaryText {
                        collection: row.collection.clone(),
                        seq: row.seq,
                    })
                }
                Some(_) => (),
            }

            if row.kind == CALENDAR {
                let same = held_hash.flatten() == hash;
                match expansion {
                    Some(Some(derived)) => {
                        let op = self.occurrences(&key, Some(derived));
                        self.ops.push(op);
                    }
                    // NOTE: the occurrences held are this body's own.
                    Some(None) if same => (),
                    _ if !same => {
                        let op = self.occurrences(&key, None);
                        self.ops.push(op);
                    }
                    _ => (),
                }
            }

            self.ops.push(PimdirIndexOp::ReplaceFlags {
                collection: row.collection,
                seq: row.seq,
                flags: row
                    .flags
                    .known()
                    .into_iter()
                    .flatten()
                    .filter(|flag| codec::mark_of(flag).is_none())
                    .cloned()
                    .collect(),
            });
        }
        self.drop_unplaced();
    }

    /// Drops each body a placement left or moved off once no placement
    /// names it (SEARCH §4), after the ops placing what the page holds; a
    /// body put earlier in the run is put again should a later page name
    /// it.
    fn drop_unplaced(&mut self) {
        for hash in mem::take(&mut self.unplaced) {
            self.put.remove(&hash);
            self.ops.push(PimdirIndexOp::DropUnplaced(hash));
        }
    }

    /// Drops the keys the store no longer holds, asked by the run
    /// exhausting the feed when the store's purge count moved, a rename
    /// counting there (SEARCH §4).
    async fn reconcile<V: PimdirIndexIo>(&mut self, io: Io<V>) {
        self.flush(io).await;
        let gone = io
            .r#yield::<PimdirIndexGoneRead, _, _>((), |gone| gone)
            .await;
        debug!(
            "drop {} placement(s) and {} object(s) the store no longer holds",
            gone.placements.len(),
            gone.objects.len()
        );
        self.output.reconciled = true;
        for placement in gone.placements {
            self.touched.insert(placement.link_id.0);
            self.unplaced.extend(placement.hash);
            self.output.removed += 1;
            self.ops.push(PimdirIndexOp::DropPlacement {
                collection: placement.collection,
                seq: placement.seq,
            });
        }
        self.drop_unplaced();
        self.ops
            .extend(gone.objects.into_iter().map(PimdirIndexOp::DropObject));
    }

    /// Relinks the messages the run touched, reading what that takes,
    /// once the thread of every touched message no placement holds any
    /// more is pruned (SEARCH §9).
    async fn relink<V: PimdirIndexIo>(&mut self, io: Io<V>) {
        let mut heads = mem::take(&mut self.heads);
        let touched = self.touched.iter().cloned().collect();
        let mut nodes: BTreeMap<String, PimdirIndexMessage> = BTreeMap::new();
        nodes.extend(self.read_messages(io, touched).await);

        let threads = self.left(&nodes);
        let mut seeds = BTreeSet::new();
        if !threads.is_empty() {
            seeds = self.prune(io, &threads).await;
            let messages: BTreeSet<&String> = self.touched.iter().chain(&seeds).collect();
            let messages = messages.into_iter().cloned().collect();
            nodes.clear();
            nodes.extend(self.read_messages(io, messages).await);
        }

        let ops = loop {
            let need = match thread::relink(&nodes, &heads, &self.touched, &seeds) {
                Ok(ops) => break ops,
                Err(need) => need,
            };
            if need.messages.is_empty() {
                let asked: Vec<PimdirHash> = need.bodies.into_iter().take(BODIES_MAX).collect();
                let bodies = self.read_bodies(io, asked.clone()).await;
                for hash in asked {
                    let head = bodies.get(&hash).and_then(|body| thread::parent(body));
                    heads.insert(hash, head);
                }
            } else {
                trace!("relink reads {} more message(s)", need.messages.len());
                let messages = need.messages.into_iter().collect();
                nodes.extend(self.read_messages(io, messages).await);
            }
        };
        self.ops.extend(ops);
        self.ops
            .extend(threads.into_iter().map(PimdirIndexOp::DropThread));
    }

    /// The threads touched messages no placement holds any more left.
    fn left(&self, nodes: &BTreeMap<String, PimdirIndexMessage>) -> BTreeSet<String> {
        self.touched
            .iter()
            .filter_map(|link_id| nodes.get(link_id))
            .filter(|node| node.presence.is_none())
            .filter_map(|node| Some(node.row.as_ref()?.thread.clone()))
            .collect()
    }

    /// Prunes `threads` (SEARCH §9): their rows no member holds name no
    /// parent and those no row names go. What is left is answered, to be
    /// re-keyed; a thread left with no row is no seed's, so the rethread
    /// never meets it and it is dropped after.
    async fn prune<V: PimdirIndexIo>(
        &mut self,
        io: Io<V>,
        threads: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        debug!("prune {} thread(s) a message left", threads.len());
        self.ops
            .extend(threads.iter().cloned().map(PimdirIndexOp::PruneThread));
        self.flush(io).await;
        let threads = threads.iter().cloned().collect();
        let rows = io
            .r#yield::<PimdirIndexThreadRead, _, _>(threads, |rows| rows)
            .await;
        trace!("{} message row(s) left in the pruned threads", rows.len());
        rows.into_iter().map(|row| row.link_id).collect()
    }

    /// Records the cursor the run reached, with the purge count the last
    /// completed pass recorded for a full page, a batch never moving it,
    /// and the one the store held before the run for the last one (SEARCH
    /// §4).
    fn finish(&mut self) {
        let op = match self.full {
            true => {
                self.output.cursor = self.end.unwrap_or(self.meta.store_change);
                PimdirIndexOp::SetCursor {
                    store_change: self.output.cursor,
                    store_purges: self.meta.store_purges,
                }
            }
            false => {
                self.output.cursor = self
                    .end
                    .unwrap_or(self.meta.store_change)
                    .max(self.meta.head);
                self.output.exhausted = true;
                PimdirIndexOp::SetCursor {
                    store_change: self.output.cursor,
                    store_purges: self.meta.purges,
                }
            }
        };
        self.ops.push(op);
    }
}

/// The slot of the index's requests.
pub enum PimdirIndexSlot {}

/// Reads the index's `index_meta` with the store's change cursor.
pub enum PimdirIndexMetaRead {}

impl Request for PimdirIndexMetaRead {
    type Params = ();
    type Output<'a> = PimdirIndexMeta;
}

impl Route for PimdirIndexMetaRead {
    type Slot = PimdirIndexSlot;
}

/// Lists the calendar items a horizon roll, a new time zone database or
/// another floating zone re-expands (`items_to_reexpand`, SEARCH §7), by
/// placement key.
pub enum PimdirIndexReexpandRead {}

impl Request for PimdirIndexReexpandRead {
    type Params = PimdirIndexReexpandParams;
    type Output<'a> = Vec<PimdirIndexKey>;
}

impl Route for PimdirIndexReexpandRead {
    type Slot = PimdirIndexSlot;
}

/// What a [`PimdirIndexReexpandRead`] compares.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexReexpandParams {
    /// The horizon in force.
    pub old: PimdirIndexHorizon,
    /// The horizon the run records, the old one when only a zone moved.
    pub new: PimdirIndexHorizon,
    /// The version of the time zone database in use.
    pub tzdb_version: String,
    /// The zone floating times and dates are read in.
    pub floating_zone: String,
}

/// Lists the placements whose body the index could not read (`missing`,
/// `load_missing_items`, SEARCH §4), as the feed answers a row, in stamp
/// order: each is folded again, whether or not the store stamped it again.
pub enum PimdirIndexMissingRead {}

impl Request for PimdirIndexMissingRead {
    type Params = ();
    type Output<'a> = Vec<PimdirIndexFeedRow>;
}

impl Route for PimdirIndexMissingRead {
    type Slot = PimdirIndexSlot;
}

/// Reads the store's feed above a stamp in stamp order
/// (`load_changed_items`, STORAGE §4.5).
pub enum PimdirIndexFeedRead {}

impl Request for PimdirIndexFeedRead {
    type Params = PimdirIndexFeedParams;
    type Output<'a> = Vec<PimdirIndexFeedRow>;
}

impl Route for PimdirIndexFeedRead {
    type Slot = PimdirIndexSlot;
}

/// What a [`PimdirIndexFeedRead`] pages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PimdirIndexFeedParams {
    /// The stamp the rows lie above.
    pub since: i64,
    /// The most rows answered.
    pub limit: usize,
}

/// Reads what the index holds of these placements and objects.
pub enum PimdirIndexHeldRead {}

impl Request for PimdirIndexHeldRead {
    type Params = PimdirIndexHeldParams;
    type Output<'a> = PimdirIndexHeld;
}

impl Route for PimdirIndexHeldRead {
    type Slot = PimdirIndexSlot;
}

/// What a [`PimdirIndexHeldRead`] asks about.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexHeldParams {
    /// The placements, by key.
    pub placements: Vec<PimdirIndexKey>,
    /// The bodies, by hash.
    pub objects: Vec<PimdirHash>,
}

/// What the index holds of what a [`PimdirIndexHeldRead`] asked about.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexHeld {
    /// The placement rows it holds among those asked.
    pub placements: Vec<PimdirIndexPlacement>,
    /// The bodies it holds an `object` row for among those asked.
    pub objects: BTreeSet<PimdirHash>,
}

/// Reads the bytes of these bodies, at most [`BODIES_MAX`], one the blob
/// directory no longer holds left out.
pub enum PimdirIndexBodyRead {}

impl Request for PimdirIndexBodyRead {
    type Params = Vec<PimdirHash>;
    type Output<'a> = BTreeMap<PimdirHash, Vec<u8>>;
}

impl Route for PimdirIndexBodyRead {
    type Slot = PimdirIndexSlot;
}

/// Reads the summaries of these live items, by placement key: one a body
/// was not read for, or none of a parser could read.
pub enum PimdirIndexSummaryRead {}

impl Request for PimdirIndexSummaryRead {
    type Params = Vec<PimdirIndexKey>;
    type Output<'a> = BTreeMap<PimdirIndexKey, PimdirIndexSummary>;
}

impl Route for PimdirIndexSummaryRead {
    type Slot = PimdirIndexSlot;
}

/// Reads what the index holds of these message ids (SEARCH §9), by message
/// id; one the index knows nothing of may be left out.
pub enum PimdirIndexMessageRead {}

impl Request for PimdirIndexMessageRead {
    type Params = Vec<String>;
    type Output<'a> = BTreeMap<String, PimdirIndexMessage>;
}

impl Route for PimdirIndexMessageRead {
    type Slot = PimdirIndexSlot;
}

/// Reads every message row left in these threads once pruned
/// (`thread_rows`, SEARCH §9): what the re-keying reads.
pub enum PimdirIndexThreadRead {}

impl Request for PimdirIndexThreadRead {
    type Params = Vec<String>;
    type Output<'a> = Vec<PimdirIndexThreadRow>;
}

impl Route for PimdirIndexThreadRead {
    type Slot = PimdirIndexSlot;
}

/// Lists what the index holds and the store no longer does
/// (`placements_gone`, `objects_gone`).
///
/// A purge, a collection rename or its delete is a request of its own
/// rather than a row of the feed: the feed pages what the store holds by
/// stamp, and a purged item, a collected object, a renamed collection's old
/// id or a deleted one leaves no row to page and draws no stamp (STORAGE
/// §4.5), so what is gone is a comparison of the index with the store,
/// asked once by the run exhausting the feed when the purge count, which a
/// rename and a delete move too, moved.
pub enum PimdirIndexGoneRead {}

impl Request for PimdirIndexGoneRead {
    type Params = ();
    type Output<'a> = PimdirIndexGone;
}

impl Route for PimdirIndexGoneRead {
    type Slot = PimdirIndexSlot;
}

/// Applies these ops in order, inside the run's transaction.
pub enum PimdirIndexWrite {}

impl Request for PimdirIndexWrite {
    type Params = Vec<PimdirIndexOp>;
    type Output<'a> = ();
}

impl Route for PimdirIndexWrite {
    type Slot = PimdirIndexSlot;
}

vocab! {
    PimdirIndexSeam, PimdirIndexYield, PimdirIndexOutput {
        Meta(PimdirIndexMetaRead),
        Reexpand(PimdirIndexReexpandRead),
        Missing(PimdirIndexMissingRead),
        Feed(PimdirIndexFeedRead),
        Held(PimdirIndexHeldRead),
        Bodies(PimdirIndexBodyRead),
        Summaries(PimdirIndexSummaryRead),
        Messages(PimdirIndexMessageRead),
        Threads(PimdirIndexThreadRead),
        Gone(PimdirIndexGoneRead),
        Write(PimdirIndexWrite),
    }
}

/// What a refresh asks of its consumer.
pub trait PimdirIndexIo:
    Yields<PimdirIndexMetaRead>
    + Yields<PimdirIndexReexpandRead>
    + Yields<PimdirIndexMissingRead>
    + Yields<PimdirIndexFeedRead>
    + Yields<PimdirIndexHeldRead>
    + Yields<PimdirIndexBodyRead>
    + Yields<PimdirIndexSummaryRead>
    + Yields<PimdirIndexMessageRead>
    + Yields<PimdirIndexThreadRead>
    + Yields<PimdirIndexGoneRead>
    + Yields<PimdirIndexWrite>
{
}

impl<V> PimdirIndexIo for V where
    V: Yields<PimdirIndexMetaRead>
        + Yields<PimdirIndexReexpandRead>
        + Yields<PimdirIndexMissingRead>
        + Yields<PimdirIndexFeedRead>
        + Yields<PimdirIndexHeldRead>
        + Yields<PimdirIndexBodyRead>
        + Yields<PimdirIndexSummaryRead>
        + Yields<PimdirIndexMessageRead>
        + Yields<PimdirIndexThreadRead>
        + Yields<PimdirIndexGoneRead>
        + Yields<PimdirIndexWrite>
{
}

/// What one run did and how far it reached.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexRefreshOutput {
    /// The cursor the run recorded: every stamp up to it is folded.
    pub cursor: i64,
    /// Whether the run exhausted the feed, so another one folds nothing
    /// new.
    pub exhausted: bool,
    /// Feed rows folded.
    pub folded: u64,
    /// Bodies extracted and indexed for the first time.
    pub indexed: u64,
    /// Calendar items whose occurrences were expanded (SEARCH §7).
    pub expanded: u64,
    /// Calendar items a bound of SEARCH §7 cut:
    /// [`OCCURRENCES_MAX`](occurrence::OCCURRENCES_MAX) occurrences or
    /// [`PERIODS_MAX`](occurrence::PERIODS_MAX) periods.
    pub bounded: u64,
    /// Placements dropped: deleted, retained, purged or renamed away.
    pub removed: u64,
    /// Whether the key reconciliation ran (SEARCH §4).
    pub reconciled: bool,
}

/// One write to the index, naming the rows of SEARCH §3's model; a
/// consumer maps each to its shape's statements.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirIndexOp {
    /// Puts a body indexed for the first time: its `object` row, its card
    /// categories and its text (`insert_object`, `insert_object_category`,
    /// `insert_object_text`), and its chunks for a shape storing them,
    /// which this crate's does not.
    PutObject(PimdirIndexObject),
    /// Drops a body the store no longer holds, its text and categories
    /// with it (`delete_object`, `delete_object_row`).
    DropObject(PimdirHash),
    /// Drops a body once no placement names it, as [`DropObject`] drops
    /// one (`object_placed`, SEARCH §4): a placement left it or moved off it.
    ///
    /// [`DropObject`]: PimdirIndexOp::DropObject
    DropUnplaced(PimdirHash),
    /// Puts a placement, or updates its key and body (`upsert_placement`).
    PutPlacement(PimdirIndexPlacement),
    /// Drops a placement, its keywords and occurrences with it, and its
    /// summary text (`delete_placement`, then `delete_summary_text` by the
    /// id it returned).
    DropPlacement {
        /// The collection.
        collection: String,
        /// The placement's `seq` there.
        seq: i64,
    },
    /// Replaces a placement's summary text (`delete_summary_text`, then
    /// `insert_summary_text`): a placement holding no body.
    PutSummaryText {
        /// The collection.
        collection: String,
        /// The placement's `seq` there.
        seq: i64,
        /// The text, `title`, `people` and the role fields alone.
        text: PimdirIndexText,
    },
    /// Drops a placement's summary text, if it has any
    /// (`delete_summary_text`): its body is indexed.
    DropSummaryText {
        /// The collection.
        collection: String,
        /// The placement's `seq` there.
        seq: i64,
    },
    /// Replaces a placement's keywords (`replace_flags`, then
    /// `insert_flag`), an unknown set as none: its flags but the five
    /// system flags, which `items.marks` holds and the index refuses
    /// (SEARCH §3, §4).
    ReplaceFlags {
        /// The collection.
        collection: String,
        /// The placement's `seq` there.
        seq: i64,
        /// The keywords.
        flags: BTreeSet<String>,
    },
    /// Replaces a placement's occurrences and records its cut
    /// (`replace_occurrences`, then `insert_occurrence`, then `set_cut`).
    ReplaceOccurrences {
        /// The collection.
        collection: String,
        /// The placement's `seq` there.
        seq: i64,
        /// The occurrences within the horizon, possibly none.
        occurrences: Vec<PimdirIndexOccurrence>,
        /// The instant from which they are not all written, RFC 3339 in
        /// UTC, `None` when no bound of SEARCH §7 stopped them.
        cut: Option<String>,
    },
    /// Records a placement whose body could not be read (`insert_missing`,
    /// SEARCH §4): indexed bodiless meanwhile, or, for a calendar item
    /// whose body the index holds and an expansion could not read, with
    /// the occurrences it had.
    PutMissing(PimdirIndexKey),
    /// Forgets a placement whose body is indexed, and expanded for a
    /// calendar item recorded, or that holds none (`delete_missing`), if
    /// recorded.
    DropMissing(PimdirIndexKey),
    /// Puts a message row (`upsert_message`), after its thread's
    /// [`PutThread`](PimdirIndexOp::PutThread).
    PutMessage {
        /// The message id.
        link_id: String,
        /// Its thread's id.
        thread: String,
        /// The message id it replies to.
        parent: Option<String>,
    },
    /// Prunes a thread a message left (SEARCH §9): its rows no live mail
    /// placement holds name no parent (`unparent_messages`), then those no
    /// row names go (`prune_messages`).
    PruneThread(String),
    /// Puts a thread's span, for a shape keeping a row per thread: this
    /// crate's keeps none, reading the span from the store (SEARCH §9).
    PutThread {
        /// The link id of its present member with the lowest
        /// `(sort_key, link_id)`.
        id: String,
        /// The earliest sort key naming a date among its present members,
        /// empty with none.
        first: String,
        /// The latest, empty with none.
        last: String,
        /// Its present members.
        count: u64,
    },
    /// Drops a thread's row once no message row points to it any more,
    /// for a shape keeping one, as [`PutThread`] puts it.
    ///
    /// [`PutThread`]: PimdirIndexOp::PutThread
    DropThread(String),
    /// Records the store's cursor folded in (`set_index_cursor`).
    SetCursor {
        /// The last stamp folded.
        store_change: i64,
        /// The purge count reconciled.
        store_purges: i64,
    },
    /// Records the horizon occurrences are expanded within
    /// (`set_horizon`).
    SetHorizon(PimdirIndexHorizon),
    /// Records the time zone database version occurrences are expanded
    /// under (`set_tzdb_version`).
    SetTzdbVersion(String),
    /// Records the zone floating times and dates are read in
    /// (`set_floating_zone`).
    SetFloatingZone(String),
}

/// What a [`PimdirIndexMetaRead`] reads: the index's `index_meta`, and the
/// store's change cursor read in the same transaction.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexMeta {
    /// The last stamp the index folded (`index_meta.store_change`).
    pub store_change: i64,
    /// The purge count it reconciled (`index_meta.store_purges`).
    pub store_purges: i64,
    /// The horizon recorded, `None` before one was.
    pub horizon: Option<PimdirIndexHorizon>,
    /// The time zone database version recorded, empty with none.
    pub tzdb_version: String,
    /// The zone floating times and dates were read in
    /// (`index_meta.floating_zone`).
    pub floating_zone: String,
    /// The store's last stamp drawn (`load_change_cursor`).
    pub head: i64,
    /// The store's purge count (`load_change_cursor`), a collection's
    /// rename and its delete counted.
    pub purges: i64,
}

/// The window occurrences are expanded within, RFC 3339 instants in UTC
/// (`index_meta.horizon_start`, `horizon_end`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexHorizon {
    /// Its start, included.
    pub start: String,
    /// Its end, excluded.
    pub end: String,
}

impl From<Horizon> for PimdirIndexHorizon {
    fn from(horizon: Horizon) -> Self {
        Self {
            start: time::rfc3339(horizon.start),
            end: time::rfc3339(horizon.end),
        }
    }
}

/// A placement's key in the index and the store: its collection and its
/// `seq` there.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PimdirIndexKey {
    /// The collection.
    pub collection: String,
    /// The placement's `seq` there.
    pub seq: i64,
}

/// One row of the store's feed, in the crate's types: the placement as
/// `load_changed_items` answers it, with its summary where the fold reads
/// it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexFeedRow {
    /// The collection.
    pub collection: String,
    /// The placement's `seq` there.
    pub seq: i64,
    /// The item's key.
    pub link_id: PimdirLinkId,
    /// The body it holds, `None` while bodiless.
    pub object: Option<PimdirHash>,
    /// Its flags.
    pub flags: PimdirFlags,
    /// Whether it is deleted.
    pub deleted: bool,
    /// Whether it is retained (STORAGE §11).
    pub retained: bool,
    /// The collection's kind, a media type.
    pub kind: String,
    /// The collection's account.
    pub account: Option<String>,
    /// The stamp the row took.
    pub changed: i64,
    /// Its summary: carried by a live row holding no body, and by a file
    /// whatever it holds, which is indexed from its summary alone; any
    /// other row may leave it out, the run asking it by
    /// [`PimdirIndexSummaryRead`] when it needs it.
    pub summary: Option<PimdirIndexSummary>,
}

impl PimdirIndexFeedRow {
    /// Its key.
    pub fn key(&self) -> PimdirIndexKey {
        PimdirIndexKey {
            collection: self.collection.clone(),
            seq: self.seq,
        }
    }

    /// Whether it is live: neither deleted nor retained.
    pub(crate) fn is_live(&self) -> bool {
        !self.deleted && !self.retained
    }

    /// Whether the fold reads its summary whatever the run reads: a live
    /// row holding no body, or a file.
    pub fn needs_summary(&self) -> bool {
        self.is_live() && (self.object.is_none() || self.kind == file::KIND)
    }

    /// The body it is indexed by: its object, a file's never.
    fn indexable(&self) -> Option<&PimdirHash> {
        self.object.as_ref().filter(|_| self.kind != file::KIND)
    }
}

/// An item's summary as the fold reads it: the summary row, its lists
/// (`in_reply_to`, `categories`) filled, and its address rows (STORAGE
/// Annex A.6), a mail summary's own address lists left empty.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexSummary {
    /// The summary row, `None` for an item with none.
    pub summary: Option<PimdirSummary>,
    /// Its address rows, by role, in document order within each.
    pub addresses: Vec<(PimdirAddressRole, PimdirAddress)>,
}

/// A placement row as the index holds it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexPlacement {
    /// The collection.
    pub collection: String,
    /// The placement's `seq` there.
    pub seq: i64,
    /// The item's key.
    pub link_id: PimdirLinkId,
    /// The body indexed for it, `None` while bodiless.
    pub hash: Option<PimdirHash>,
}

impl PimdirIndexPlacement {
    /// Its key.
    pub fn key(&self) -> PimdirIndexKey {
        PimdirIndexKey {
            collection: self.collection.clone(),
            seq: self.seq,
        }
    }
}

/// A body indexed for the first time (SEARCH §6): its `object` row, its
/// folded text, its card categories and the chunks of its unfolded
/// `body` and `note` fields.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexObject {
    /// The body's hash.
    pub hash: PimdirHash,
    /// What the extraction could read (`object.status`).
    pub status: PimdirExtractStatus,
    /// Whether the extraction wrote any text into the `attachment` field
    /// (`object.attachment`).
    pub attachment: bool,
    /// Whether a card holds a `TEL` (`object.tel`).
    pub tel: bool,
    /// Whether a card holds an `ADR` (`object.adr`).
    pub adr: bool,
    /// Whether a card holds a `BDAY` (`object.bday`).
    pub bday: bool,
    /// Whether a card holds a `PHOTO` (`object.photo`).
    pub photo: bool,
    /// The text by field, folded (`object_text`).
    pub text: PimdirIndexText,
    /// A card's `CATEGORIES` values, folded as STORAGE Annex A.2 folds
    /// `fn`, each once (`object_category`).
    pub categories: Vec<String>,
    /// The chunks, numbered in order from 0, for a shape storing them.
    pub chunks: Vec<PimdirChunk>,
}

impl PimdirIndexObject {
    fn new(hash: &PimdirHash, extract: &PimdirExtract) -> Self {
        Self {
            hash: hash.clone(),
            status: extract.status,
            attachment: !extract.attachment.is_empty(),
            tel: extract.tel,
            adr: extract.adr,
            bday: extract.bday,
            photo: extract.photo,
            text: PimdirIndexText::object(extract),
            categories: extract.categories.clone(),
            chunks: extract.chunks(),
        }
    }
}

/// An item's text by field as the index's FTS rows take it, folded under
/// SEARCH §5: the seven fields of SEARCH §6, then one per address role.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexText {
    /// The `title` field.
    pub title: String,
    /// The `people` field.
    pub people: String,
    /// The `body` field, empty in a summary's text.
    pub body: String,
    /// The `attachment` field, empty in a summary's text.
    pub attachment: String,
    /// The `place` field, empty in a summary's text.
    pub place: String,
    /// The `org` field, empty in a summary's text.
    pub org: String,
    /// The `note` field, empty in a summary's text.
    pub note: String,
    /// The `from` role's.
    pub from: String,
    /// The `to` role's.
    pub to: String,
    /// The `cc` role's.
    pub cc: String,
    /// The `bcc` role's.
    pub bcc: String,
    /// The `email` role's.
    pub email: String,
    /// The `organizer` role's.
    pub organizer: String,
    /// The `attendee` role's.
    pub attendee: String,
}

impl PimdirIndexText {
    /// An extraction's every field, folded (`object_text`).
    fn object(extract: &PimdirExtract) -> Self {
        Self {
            body: fold::text(&extract.body),
            attachment: fold::text(&extract.attachment),
            place: fold::text(&extract.place),
            org: fold::text(&extract.org),
            note: fold::text(&extract.note),
            ..Self::summary(extract)
        }
    }

    /// The fields a summary's text holds, folded (`summary_text`).
    fn summary(extract: &PimdirExtract) -> Self {
        Self {
            title: fold::text(&extract.title),
            people: fold::text(&extract.people),
            from: fold::text(&extract.from),
            to: fold::text(&extract.to),
            cc: fold::text(&extract.cc),
            bcc: fold::text(&extract.bcc),
            email: fold::text(&extract.email),
            organizer: fold::text(&extract.organizer),
            attendee: fold::text(&extract.attendee),
            ..Self::default()
        }
    }
}

/// One occurrence of a calendar item, RFC 3339 instants in UTC
/// (`occurrence`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexOccurrence {
    /// When it starts.
    pub start: String,
    /// When it ends, its start for one of zero length.
    pub end: String,
}

/// What the index holds of one message id (SEARCH §9), and where its
/// parent is read from.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexMessage {
    /// Its `message` row, `None` without one.
    pub row: Option<PimdirIndexMessageRow>,
    /// The message ids whose row names it as their parent.
    pub children: Vec<String>,
    /// Its mail placements the index holds, `None` when it holds none: a
    /// message the store does not hold.
    pub presence: Option<PimdirIndexPresence>,
    /// A body the index holds for it, of its mail placement with the
    /// lowest `(collection, seq)` holding one.
    pub hash: Option<PimdirHash>,
    /// The first `In-Reply-To` id of its summary (`in-reply-to` values), of
    /// its placement with the lowest `(collection, seq)` naming one.
    pub in_reply_to: Option<String>,
}

/// A `message` row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexMessageRow {
    /// Its thread's id.
    pub thread: String,
    /// The message id it replies to.
    pub parent: Option<String>,
}

/// The mail placements the index holds for one message id, with their
/// sort keys as the store holds them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexPresence {
    /// Their lowest sort key.
    pub sort_key: String,
    /// Their lowest sort key naming a date, `None` without one.
    pub first: Option<String>,
    /// Their highest.
    pub last: Option<String>,
}

/// A message row of a pruned thread (`thread_rows`, SEARCH §9).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexThreadRow {
    /// The message id.
    pub link_id: String,
    /// The message id it replies to.
    pub parent: Option<String>,
    /// The lowest sort key of its live mail placements, `None` for a
    /// message none holds.
    pub sort_key: Option<String>,
}

/// What the index holds and the store no longer does (SEARCH §4).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PimdirIndexGone {
    /// The placements the store no longer holds (`placements_gone`): purged
    /// rows, a renamed collection's old id.
    pub placements: Vec<PimdirIndexGonePlacement>,
    /// The bodies the collector took (`objects_gone`).
    pub objects: Vec<PimdirHash>,
}

/// A placement the store no longer holds, as `placements_gone` names it:
/// its key and the link id whose thread its leaving may prune (SEARCH §9).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirIndexGonePlacement {
    /// The collection.
    pub collection: String,
    /// The placement's `seq` there.
    pub seq: i64,
    /// The item's key.
    pub link_id: PimdirLinkId,
    /// The body indexed for it, which goes with its last placement.
    pub hash: Option<PimdirHash>,
}

/// The kind a message's collection holds.
const MAIL: &str = "message/rfc822";

/// The kind a calendar item's collection holds.
const CALENDAR: &str = "text/calendar";

/// A page being folded and what was read for it.
struct Fold {
    rows: Vec<PimdirIndexFeedRow>,
    held: BTreeMap<PimdirIndexKey, PimdirIndexPlacement>,
    indexed: BTreeSet<PimdirHash>,
    /// The bodies to extract, with the kind and key of the first row
    /// holding each.
    extract: BTreeMap<PimdirHash, (String, PimdirIndexKey)>,
    /// The bodies a calendar row's occurrences are expanded from.
    expand: BTreeSet<PimdirHash>,
    extracted: BTreeMap<PimdirHash, Extracted>,
    /// The occurrences by hash, `None` for a body not read.
    derived: BTreeMap<PimdirHash, Option<Expansion>>,
    summaries: BTreeMap<PimdirIndexKey, PimdirIndexSummary>,
}

/// A body extracted.
enum Extracted {
    /// Read by its parser.
    Read(Box<PimdirExtract>),
    /// Read from the summary of the row at `key`: no parser accepted it,
    /// `parsed` when one for its kind tried.
    Summary { parsed: bool, key: PimdirIndexKey },
}

impl Fold {
    /// The page `rows`, over what the index holds of it.
    fn new(rows: Vec<PimdirIndexFeedRow>, held: PimdirIndexHeld) -> Self {
        Self {
            rows,
            held: held
                .placements
                .into_iter()
                .map(|placement| (placement.key(), placement))
                .collect(),
            indexed: held.objects,
            extract: BTreeMap::new(),
            expand: BTreeSet::new(),
            extracted: BTreeMap::new(),
            derived: BTreeMap::new(),
            summaries: BTreeMap::new(),
        }
    }

    /// The bodies the page reads: each one the index holds no object for,
    /// to extract, and each a calendar row holds that is not the one its
    /// placement was expanded from, or whatever it was expanded from when
    /// the row is one recorded missing, which may owe an expansion of the
    /// body the index holds (SEARCH §4).
    fn plan(&mut self, put: &BTreeSet<PimdirHash>, owing: bool) -> Vec<PimdirHash> {
        for row in self.rows.iter().filter(|row| row.is_live()) {
            let Some(hash) = row.indexable() else {
                continue;
            };
            let key = row.key();
            if !self.indexed.contains(hash) && !put.contains(hash) {
                self.extract
                    .entry(hash.clone())
                    .or_insert_with(|| (row.kind.clone(), key.clone()));
            }
            let held = self.held.get(&key).and_then(|held| held.hash.as_ref());
            if row.kind == CALENDAR && (owing || held != Some(hash)) {
                self.expand.insert(hash.clone());
            }
        }

        let queue: BTreeSet<&PimdirHash> = self.extract.keys().chain(&self.expand).collect();
        queue.into_iter().cloned().collect()
    }

    /// Extracts and expands the bodies asked, a missing one recorded as
    /// such, the parent each message names kept in `heads`.
    fn read(
        &mut self,
        asked: &[PimdirHash],
        bodies: &BTreeMap<PimdirHash, Vec<u8>>,
        horizon: &Horizon,
        zone: &str,
        heads: &mut Heads,
    ) {
        for hash in asked {
            let body = bodies.get(hash);
            if let Some((kind, key)) = self.extract.get(hash) {
                match body {
                    Some(body) => {
                        if kind == MAIL {
                            heads.insert(hash.clone(), thread::parent(body));
                        }
                        let parsed = PimdirExtract::body(kind, body);
                        let extracted = match parsed {
                            Some(extract) if extract.status != PimdirExtractStatus::Unparseable => {
                                Extracted::Read(Box::new(extract))
                            }
                            parsed => Extracted::Summary {
                                parsed: parsed.is_some(),
                                key: key.clone(),
                            },
                        };
                        self.extracted.insert(hash.clone(), extracted);
                    }
                    None => debug!("blob {} is missing, recording it", hash.as_str()),
                }
            }
            if self.expand.contains(hash) {
                let derived = body.map(|body| horizon.occurrences(body, zone));
                self.derived.insert(hash.clone(), derived);
            }
        }
    }

    /// The body a live row is indexed by, once its page is read: its own
    /// when the index holds it or it was read, `None` while bodiless, for
    /// a file, or for a body the blob directory no longer holds.
    fn hash(&self, row: &PimdirIndexFeedRow, put: &BTreeSet<PimdirHash>) -> Option<PimdirHash> {
        let hash = row.indexable()?;
        let held = self.indexed.contains(hash) || put.contains(hash);
        (held || self.extracted.contains_key(hash)).then(|| hash.clone())
    }

    /// The summaries the page reads that its rows did not carry: a row
    /// indexed by no body, and the row an unparseable body is read from.
    fn lacking(&self, put: &BTreeSet<PimdirHash>) -> Vec<PimdirIndexKey> {
        let carried: BTreeSet<PimdirIndexKey> = self
            .rows
            .iter()
            .filter(|row| row.summary.is_some())
            .map(PimdirIndexFeedRow::key)
            .collect();

        let mut lacking = BTreeSet::new();
        for row in self.rows.iter().filter(|row| row.is_live()) {
            if self.hash(row, put).is_none() {
                lacking.insert(row.key());
            }
        }
        for extracted in self.extracted.values() {
            if let Extracted::Summary { key, .. } = extracted {
                lacking.insert(key.clone());
            }
        }
        lacking.retain(|key| !carried.contains(key));
        lacking.into_iter().collect()
    }

    /// The extraction of a body read for the first time, from its parser
    /// or from the summary of the row it was first met in.
    fn extract_of(&mut self, hash: &PimdirHash) -> PimdirExtract {
        match self.extracted.remove(hash) {
            Some(Extracted::Read(extract)) => *extract,
            Some(Extracted::Summary { parsed, key }) => {
                let mut extract = summary_extract(self.summaries.get(&key));
                if parsed {
                    extract.status = PimdirExtractStatus::Unparseable;
                }
                extract
            }
            None => PimdirExtract::default(),
        }
    }
}

/// An item's text read from its summary and address rows (SEARCH §6).
fn summary_extract(summary: Option<&PimdirIndexSummary>) -> PimdirExtract {
    match summary {
        Some(found) => PimdirExtract::summary(found.summary.as_ref(), &found.addresses),
        None => PimdirExtract::summary(None, &[]),
    }
}

#[cfg(test)]
mod tests {
    use core::pin::pin;

    use alloc::vec;

    use io_free::{
        buffer::ReadBufferNone,
        pump::{Pump, PumpState},
    };

    use crate::search::refresh::*;

    /// A refresh runs on a thread other than the one building it.
    #[test]
    fn a_refresh_is_send() {
        fn sent<T: Send>(_: T) {}
        let io = Io::<PimdirIndexSeam>::new();
        sent(pimdir_index_refresh(
            io,
            PimdirIndexRefreshParams::new(0, 1),
        ));
    }

    /// A first run over an empty store: the horizon and the zones recorded,
    /// the placements recorded missing folded before the feed is read, the
    /// cursor at the store's head once it is exhausted.
    #[test]
    fn an_empty_feed_records_the_horizon_then_the_cursor() {
        crate::testlog::init();
        let params = PimdirIndexRefreshParams::new(1_790_000_000, 8);
        let run = pin!(pimdir_index_refresh(Io::<PimdirIndexSeam>::new(), params));
        let mut pump = Pump::<PimdirIndexSeam, _, _>::new(run, ReadBufferNone::default());

        let mut asked = Vec::new();
        let mut writes = Vec::new();
        let output = loop {
            let (request, answer) = match pump.resume() {
                PumpState::Complete(output) => break output,
                PumpState::Yielded { request, answer } => (request, answer),
            };
            answer.reply(match request {
                PimdirIndexYield::Meta(()) => {
                    asked.push("meta");
                    PimdirIndexOutput::Meta(PimdirIndexMeta {
                        head: 3,
                        ..Default::default()
                    })
                }
                PimdirIndexYield::Missing(()) => {
                    asked.push("missing");
                    PimdirIndexOutput::Missing(Vec::new())
                }
                PimdirIndexYield::Feed(params) => {
                    asked.push("feed");
                    assert_eq!(params, PimdirIndexFeedParams { since: 0, limit: 8 });
                    PimdirIndexOutput::Feed(Vec::new())
                }
                PimdirIndexYield::Write(ops) => {
                    asked.push("write");
                    writes.push(ops);
                    PimdirIndexOutput::Write(())
                }
                _ => panic!("an empty feed reads nothing else, after {asked:?}"),
            });
        };

        assert_eq!(asked, ["meta", "write", "missing", "feed", "write"]);
        let recorded = &writes[0];
        assert!(matches!(recorded[0], PimdirIndexOp::SetHorizon(_)));
        assert!(matches!(recorded[2], PimdirIndexOp::SetFloatingZone(ref zone) if zone == "UTC"));
        assert_eq!(
            writes[1],
            vec![PimdirIndexOp::SetCursor {
                store_change: 3,
                store_purges: 0,
            }]
        );
        assert!(output.exhausted);
        assert_eq!(output.cursor, 3);
    }
}
