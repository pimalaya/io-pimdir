//! The search index against the format's own vectors (pimdir SEARCH.md
//! §11): the fixture store of vectors/search/store.json built through the
//! owner, indexed, and asked every case of vectors/search/queries.json;
//! the chunk boundaries of vectors/search/chunks.json; the refreshes of
//! vectors/search/refresh.json; the stores and queries of
//! vectors/search/extraction.json.
//!
//! Every case is answered: none is skipped. A case stating `threads` is
//! asked as a threaded listing (SEARCH §9).
//!
//! The vectors are the vendored copy under spec/vectors/, so the suite
//! always runs; a case a later phase fixes is on tests/pending_vectors.txt.

#![cfg(all(feature = "search", feature = "indexer"))]

mod pending;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use io_pimdir::{
    capability::{self, PimdirCapability, PimdirSupport},
    change::{PimdirDropReason, PimdirWriteOp},
    client::{
        PimdirError, PimdirSourceStore, PimdirStore,
        producer::PimdirProducer,
        reader::{PimdirChangeCursor, PimdirReader},
        search::{
            PimdirIndex, PimdirIndexRefreshOptions, PimdirSearchClock, PimdirSearchHit,
            PimdirSearchMatched, PimdirSearchOptions, PimdirSearchThread,
        },
    },
    codec::PimdirAction,
    collection::{PimdirCollectionId, PimdirScope},
    object::{PimdirHash, PimdirObject},
    placement::{
        PimdirFlags, PimdirHandle, PimdirLevel, PimdirLinkId, PimdirPlacement, PimdirSortKey,
        PimdirStatus,
    },
    reference::{PimdirEndpoint, PimdirReferenceOrigin, PimdirReferenceRole},
    search::{
        chunk,
        coverage::{PimdirSearchTemporal, PimdirSearchUnread},
        extract,
        plan::{PimdirPlanForce, PimdirSearchCursor, PimdirSearchSort},
        query::{PimdirQuery, PimdirQueryPredicate},
        tag::{PimdirSearchTagError, PimdirSearchTagPlan},
    },
    summary::{
        self, PimdirAddress, PimdirSummary,
        calendar::{PimdirEventSummary, PimdirTime},
        file::PimdirFileSummary,
        mail::PimdirMailSummary,
    },
};
use serde_json::Value;

/// The specification's vectors, vendored at the revision spec/REVISION names.
fn spec_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spec")
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|values| {
            values
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// One placement, the owner's write of what a source listed.
fn placement(
    collection: &str,
    handle: &str,
    link_id: &str,
    object: Option<PimdirHash>,
    summary: PimdirSummary,
    sort_key: &str,
    flags: PimdirFlags,
) -> PimdirPlacement {
    PimdirPlacement {
        sort_key: PimdirSortKey(sort_key.into()),
        collection: PimdirCollectionId(collection.into()),
        handle: PimdirHandle(handle.into()),
        link_id: Some(PimdirLinkId(link_id.into())),
        level: match object {
            Some(_) => PimdirLevel::Full,
            None => PimdirLevel::Meta,
        },
        object,
        summary: Some(summary),
        flags,
        status: PimdirStatus::Clean,
        conflict_revision: None,
        conflict_object: None,
        base: None,
        origin: None,
        server_object_id: None,
    }
}

/// A bodiless mail summary as a vector states it.
fn mail_summary(row: &Value, addresses: &[Value]) -> PimdirSummary {
    let role = |role: &str| -> Vec<PimdirAddress> {
        addresses
            .iter()
            .filter(|address| address["role"] == role)
            .map(|address| PimdirAddress {
                address: address["address"].as_str().unwrap().into(),
                name: address["name"].as_str().map(Into::into),
            })
            .collect()
    };
    let text = |key: &str| row[key].as_str().map(String::from);

    PimdirSummary::Mail(PimdirMailSummary {
        message_id: text("message_id"),
        in_reply_to: strings(&row["in_reply_to"]),
        subject: text("subject").unwrap_or_default(),
        sender: text("sender"),
        sender_name: text("sender_name"),
        date: text("date"),
        size: row["size"].as_u64(),
        attachment: row["attachment"].as_i64().map(|mark| mark != 0),
        invitation: text("invitation"),
        from: role("from"),
        to: role("to"),
        cc: role("cc"),
        bcc: role("bcc"),
    })
}

/// Builds the fixture store at `dir` through the owner, checking every
/// item draws the seq the vector names, then takes out of the blob
/// directory the body of each item stating `unreadable` (SEARCH §11).
fn build(spec: &Path, dir: &Path) {
    let store = json(&spec.join("vectors/search/store.json"));
    assert_eq!(store["v"], 3, "store.json at another version");
    build_store(spec, dir, &store);
}

/// A store as store.json states one, built through the owner, a stand-in
/// written as an owner recording attachments leaves it (STORAGE §14.3),
/// and each property it states added by the owner on its own account
/// (STORAGE §4.3).
fn build_store(spec: &Path, dir: &Path, store: &Value) {
    let mut unreadable = Vec::new();

    let mut kinds = BTreeMap::new();
    let mut stand_ins = BTreeSet::new();
    for collection in store["collections"].as_array().unwrap() {
        let id = collection["id"].as_str().unwrap();
        let kind = collection["kind"].as_str().unwrap();
        let owner = PimdirStore::open(dir)
            .unwrap()
            .for_account(collection["account"].as_str().unwrap());
        owner.ensure_collection(id, kind).unwrap();
        if let Some(role) = collection["role"].as_str() {
            owner.set_collection_role(id, Some(role)).unwrap();
            if role == "attachments" {
                stand_ins.insert(id.to_string());
            }
        }
        kinds.insert(id.to_string(), kind.to_string());
        drop(owner);

        // NOTE: a coverage row is what a source's rounds leave (STORAGE
        // §10): one closed, or one still open when none ever closed.
        for source in collection["sources"].as_array().into_iter().flatten() {
            let scope = PimdirScope {
                since: source["covered_since"].as_str().map(Into::into),
                until: source["covered_until"].as_str().map(Into::into),
            };
            let mut ops = vec![PimdirWriteOp::OpenRound {
                collection: PimdirCollectionId(id.into()),
                scope: scope.clone(),
                band: false,
            }];
            if !source["covered_at"].is_null() {
                ops.push(PimdirWriteOp::CloseRound {
                    collection: PimdirCollectionId(id.into()),
                    coverage: scope,
                    checkpoint: None,
                });
            }
            PimdirStore::open(dir)
                .unwrap()
                .for_account(collection["account"].as_str().unwrap())
                .for_source(source["source"].as_str().unwrap())
                .unwrap()
                .write(ops)
                .unwrap();
        }
    }

    let mut store_handle = PimdirStore::open(dir)
        .unwrap()
        .for_source("vectors")
        .unwrap();
    for item in store["items"].as_array().unwrap() {
        let collection = item["collection"].as_str().unwrap();
        if !stand_ins.contains(collection) {
            let hash = put(spec, &mut store_handle, &kinds[collection], item);
            if item["unreadable"].as_bool() == Some(true) {
                unreadable.extend(hash);
            }
        }

        let link_id = item["link_id"].as_str().unwrap();
        let placed = store_handle.seq_for_link(collection, link_id).unwrap();
        assert_eq!(
            placed,
            item["seq"].as_i64(),
            "{link_id} draws the vector's seq"
        );
    }

    for reference in store["references"].as_array().unwrap() {
        let end = |kind: &str, link: &str| PimdirEndpoint {
            kind: reference[kind].as_str().unwrap().into(),
            link_id: PimdirLinkId(reference[link].as_str().unwrap().into()),
        };
        store_handle
            .add_reference(
                &end("from_kind", "from_link_id"),
                &end("to_kind", "to_link_id"),
                &PimdirReferenceRole::parse(reference["role"].as_str().unwrap()),
                PimdirReferenceOrigin::parse(reference["origin"].as_str().unwrap()),
            )
            .unwrap()
            .expect("the reference links");
    }

    for property in store["properties"].as_array().into_iter().flatten() {
        let seq = property["seq"].as_i64().unwrap();
        let key = property["key"].as_str().unwrap();
        let value = property["value"].as_str().unwrap();
        let added = store_handle.add_property(seq, key, value).unwrap();
        assert!(added, "{key}={value:?} lands on seq {seq}");
    }
    drop(store_handle);

    let blobs = PimdirReader::open(dir).unwrap().blobs();
    for hash in unreadable {
        fs::remove_file(blobs.path(&hash).unwrap()).unwrap();
    }
}

/// Writes one item as store.json states it, answering its body's hash.
fn put(spec: &Path, store: &mut PimdirSourceStore, kind: &str, item: &Value) -> Option<PimdirHash> {
    let collection = item["collection"].as_str().unwrap();
    let link_id = item["link_id"].as_str().unwrap();
    let handle = item["seq"].as_i64().unwrap().to_string();
    let flags: PimdirFlags = strings(&item["flags"]).into_iter().collect();

    if let Some(fixture) = item["fixture"].as_str() {
        let body = fs::read(spec.join("vectors").join(fixture)).unwrap();
        let derived = summary::derive(kind, &body).unwrap();
        assert_eq!(derived.link_id.as_str(), link_id, "{fixture}: link id");
        let hash = store.hash(&body);
        store
            .write(vec![
                PimdirWriteOp::StoreObject {
                    object: PimdirObject {
                        hash: hash.clone(),
                        size: body.len(),
                    },
                    body: Some(body),
                },
                PimdirWriteOp::UpsertPlacement(placement(
                    collection,
                    &handle,
                    link_id,
                    Some(hash.clone()),
                    derived.summary.unwrap(),
                    derived.sort_key.as_str(),
                    flags,
                )),
            ])
            .unwrap();
        return Some(hash);
    }

    let stated = &item["summary"];
    let row = &stated["row"];
    match stated["table"].as_str().unwrap() {
        "mail_summary" => {
            let addresses = stated["addresses"].as_array().unwrap();
            store
                .write(vec![PimdirWriteOp::UpsertPlacement(placement(
                    collection,
                    &handle,
                    link_id,
                    None,
                    mail_summary(row, addresses),
                    stated["sort_key"].as_str().unwrap(),
                    flags,
                ))])
                .unwrap();
        }
        "event_summary" => {
            let text = |key: &str| row[key].as_str().map(String::from);
            let address = |address: &Value| PimdirAddress {
                address: address["address"].as_str().unwrap().into(),
                name: address["name"].as_str().map(Into::into),
            };
            let addresses = stated["addresses"].as_array().unwrap();
            let event = PimdirEventSummary {
                uid: text("uid"),
                summary: text("summary").unwrap_or_default(),
                location: text("location"),
                dtstart: text("dtstart").map(|value| PimdirTime {
                    value,
                    tzid: text("dtstart_tzid"),
                    date: row["dtstart_value"] == "date",
                }),
                dtend: text("dtend"),
                recurring: row["recurring"].as_i64().map(|recurring| recurring != 0),
                until: text("until"),
                organizer: addresses
                    .iter()
                    .find(|held| held["role"] == "organizer")
                    .map(address),
                attendees: addresses
                    .iter()
                    .filter(|held| held["role"] == "attendee")
                    .map(address)
                    .collect(),
            };
            store
                .write(vec![PimdirWriteOp::UpsertPlacement(placement(
                    collection,
                    &handle,
                    link_id,
                    None,
                    PimdirSummary::Event(event),
                    stated["sort_key"].as_str().unwrap(),
                    flags,
                ))])
                .unwrap();
        }
        "file_summary" => {
            let file = PimdirFileSummary {
                name: row["name"].as_str().unwrap().into(),
                media_type: row["media_type"].as_str().map(Into::into),
                size: row["size"].as_u64(),
                part: row["part"].as_str().map(Into::into),
            };
            store
                .put_file(collection, &PimdirLinkId(link_id.into()), &file)
                .unwrap();
        }
        table => panic!("no fixture builder for {table}"),
    }
    None
}

/// The refresh cases of vectors/search/refresh.json (SEARCH §11, STORAGE
/// §4.5): after each write, the feed above the cursor read before it, then
/// the answers of the refreshed index and of one rebuilt from the store,
/// those of a `lagging` step also asked before the refresh, the index one
/// write behind.
#[test]
fn every_refresh_vector_answers() {
    let spec = spec_dir();
    let vectors = json(&spec.join("vectors/search/refresh.json"));
    assert_eq!(vectors["v"], 7, "refresh.json at another version");
    let now = unix(
        json(&spec.join("vectors/search/queries.json"))["now"]
            .as_str()
            .unwrap(),
    );
    let refreshed = PimdirIndexRefreshOptions {
        now: Some(now),
        ..Default::default()
    };

    let mut outcomes = Vec::new();
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let steps = case["steps"].as_array().unwrap();
        let names: Vec<String> = (1..=steps.len())
            .map(|number| format!("refresh {label:?} step {number}"))
            .collect();
        if names.iter().any(|name| pending::is_listed("refresh", name)) {
            let skipped = || Err(String::from("pending, not run"));
            outcomes.extend(names.into_iter().map(|name| (name, skipped())));
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        build_store(&spec, dir.path(), &case["store"]);
        let mut index = PimdirIndex::open(dir.path()).unwrap();
        index.refresh(&refreshed).unwrap();

        let mut kinds: BTreeMap<String, String> = case["store"]["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["id"].as_str().unwrap().to_string(),
                    c["kind"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let mut pages = BTreeMap::new();
        for (number, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let name = format!("refresh {label:?} step {}", number + 1);
            let outcome = pending::check(|| {
                let cursor = PimdirReader::open(dir.path())
                    .unwrap()
                    .change_cursor()
                    .unwrap();
                apply(&spec, dir.path(), &mut kinds, &step["write"]);
                feed(dir.path(), &cursor, &step["changed"]);

                let lagging = step["lagging"].as_bool() == Some(true);
                if lagging {
                    for query in step["queries"].as_array().unwrap() {
                        let text = query["query"].as_str().unwrap();
                        let want: BTreeSet<_> = pairs(&query["hits"]).into_iter().collect();
                        refreshed_hits(&index, text, &want, "lagging");
                    }
                }
                index.refresh(&refreshed).unwrap();
                let rebuilt = tempfile::tempdir().unwrap();
                PimdirReader::open(dir.path())
                    .unwrap()
                    .backup(rebuilt.path())
                    .unwrap();
                let mut fresh = PimdirIndex::open(rebuilt.path()).unwrap();
                fresh.refresh(&refreshed).unwrap();
                let objects = |dir: &Path| -> i64 {
                    rusqlite::Connection::open(dir.join("index.db"))
                        .unwrap()
                        .query_row("SELECT count(*) FROM object", [], |r| r.get(0))
                        .unwrap()
                };
                assert_eq!(
                    objects(dir.path()),
                    objects(rebuilt.path()),
                    "object rows: refreshed against rebuilt"
                );
                let split = |dir: &Path| -> Vec<i64> {
                    let conn = rusqlite::Connection::open(dir.join("index.db")).unwrap();
                    let mut seqs = conn.prepare("SELECT seq FROM split ORDER BY seq").unwrap();
                    seqs.query_map([], |r| r.get(0))
                        .unwrap()
                        .map(Result::unwrap)
                        .collect()
                };
                assert_eq!(
                    split(dir.path()),
                    split(rebuilt.path()),
                    "split rows: refreshed against rebuilt"
                );
                for (at, query) in step["queries"].as_array().unwrap().iter().enumerate() {
                    let text = query["query"].as_str().unwrap();
                    if query.get("limit").is_some() || query.get("ordered").is_some() {
                        let after = query.get("page").map(|page| {
                            let step = page["step"].as_u64().unwrap();
                            let query = page["query"].as_u64().unwrap();
                            pages.get(&(step, query)).cloned().flatten()
                        });
                        let after = after.flatten();
                        let next = paged(&index, query, after.clone(), "refreshed");
                        paged(&fresh, query, after, "rebuilt");
                        pages.insert((number as u64 + 1, at as u64 + 1), next);
                        continue;
                    }
                    if let Some(threads) = query.get("threads") {
                        let want = thread_set(threads);
                        assert_eq!(listed_threads(&index, text), want, "{text:?}: refreshed");
                        assert_eq!(listed_threads(&fresh, text), want, "{text:?}: rebuilt");
                        continue;
                    }
                    let want: BTreeSet<_> = pairs(&query["hits"]).into_iter().collect();
                    refreshed_hits(&index, text, &want, "refreshed");
                    refreshed_hits(&fresh, text, &want, "rebuilt");
                }
            });
            outcomes.push((name, outcome));
        }
    }
    pending::settle("refresh", outcomes);
}

/// One refresh query answers `want`, its hits listed and counted, under
/// the plan's own driver and under each driver forced, `how` naming the
/// index asked.
fn refreshed_hits(index: &PimdirIndex, text: &str, want: &BTreeSet<(String, i64)>, how: &str) {
    let parsed = PimdirQuery::parse(text).unwrap_or_else(|err| panic!("{text:?}: {err}"));
    let forces = [
        None,
        Some(PimdirPlanForce::Set),
        Some(PimdirPlanForce::Walk),
        Some(PimdirPlanForce::Scope),
        Some(PimdirPlanForce::Fallback),
    ];
    for force in forces {
        let _unforced = Unforced(index);
        index.force_driver(force);
        assert_eq!(
            hit_set(index, text),
            *want,
            "{text:?}: {how} under {force:?}"
        );
        let count = index.count(&parsed, &PimdirSearchClock::default()).unwrap();
        assert_eq!(
            count.count as usize,
            want.len(),
            "{text:?}: {how} count under {force:?}"
        );
    }
}

/// A refresh query asked in its order (SEARCH §8.2): its first `limit`
/// hits or threads, every one when it states none, after the position
/// `after`, compared in order under the plan's own driver and under each
/// driver forced, which end the page on one position, answered.
fn paged(
    index: &PimdirIndex,
    query: &Value,
    after: Option<PimdirSearchCursor>,
    how: &str,
) -> Option<PimdirSearchCursor> {
    let text = query["query"].as_str().unwrap();
    let parsed = PimdirQuery::parse(text).unwrap_or_else(|err| panic!("{text:?}: {err}"));
    let options = PimdirSearchOptions {
        sort: query["sort"]
            .as_str()
            .map_or(PimdirSearchSort::NewestFirst, |sort| {
                PimdirSearchSort::parse(sort).unwrap_or_else(|| panic!("{sort}: a known order"))
            }),
        limit: query["limit"].as_u64().map_or(100, |limit| limit as usize),
        after,
        ..Default::default()
    };
    let forces = [
        None,
        Some(PimdirPlanForce::Set),
        Some(PimdirPlanForce::Walk),
        Some(PimdirPlanForce::Scope),
        Some(PimdirPlanForce::Fallback),
    ];

    let mut ends = Vec::new();
    for force in forces {
        let _unforced = Unforced(index);
        index.force_driver(force);
        let named = format!("{text:?}: {how} under {force:?}");
        if let Some(threads) = query.get("threads") {
            let answer = index
                .threads(&parsed, &options)
                .unwrap_or_else(|err| panic!("{named}: {err}"));
            let got: Vec<ThreadRow> = answer.threads.iter().map(thread_row).collect();
            let want: Vec<ThreadRow> = threads
                .as_array()
                .unwrap()
                .iter()
                .map(stated_thread)
                .collect();
            assert_eq!(got, want, "{named}: threads in order");
            ends.push(answer.next);
            continue;
        }
        let answer = index
            .search(&parsed, &options)
            .unwrap_or_else(|err| panic!("{named}: {err}"));
        let got: Vec<(String, i64)> = answer
            .hits
            .iter()
            .map(|hit| (hit.account.clone().unwrap_or_default(), hit.seq))
            .collect();
        assert_eq!(got, pairs(&query["hits"]), "{named}: hits in order");
        ends.push(answer.next);
    }
    assert!(
        ends.windows(2).all(|pair| pair[0] == pair[1]),
        "{text:?}: {how}, one position under every driver"
    );
    ends.pop().flatten()
}

/// Applies one refresh write as an owner makes it.
fn apply(spec: &Path, dir: &Path, kinds: &mut BTreeMap<String, String>, write: &Value) {
    let collection = || write["collection"].as_str().unwrap();
    let seq = || write["seq"].as_i64().unwrap();
    let mut store = PimdirStore::open(dir)
        .unwrap()
        .for_source("vectors")
        .unwrap();
    match write["kind"].as_str().unwrap() {
        "put" => {
            let item = &write["item"];
            let kind = kinds[item["collection"].as_str().unwrap()].clone();
            put(spec, &mut store, &kind, item);
        }
        "remove" => {
            store
                .write(vec![PimdirWriteOp::DropPlacement {
                    collection: PimdirCollectionId(collection().into()),
                    handle: PimdirHandle(seq().to_string()),
                    reason: PimdirDropReason::Deleted,
                }])
                .unwrap();
        }
        "purge" => assert!(store.purge(collection(), seq()).unwrap(), "purged"),
        "erase" => assert!(store.erase(collection(), seq()).unwrap().erased, "erased"),
        "rename" => {
            let to = write["to"].as_str().unwrap();
            store.rename_collection(collection(), to).unwrap();
            let kind = kinds.remove(collection()).unwrap();
            kinds.insert(to.into(), kind);
        }
        "cover" => {
            let scope = PimdirScope {
                since: write["covered_since"].as_str().map(Into::into),
                until: write["covered_until"].as_str().map(Into::into),
            };
            drop(store);
            PimdirStore::open(dir)
                .unwrap()
                .for_source(write["source"].as_str().unwrap())
                .unwrap()
                .write(vec![
                    PimdirWriteOp::OpenRound {
                        collection: PimdirCollectionId(collection().into()),
                        scope: scope.clone(),
                        band: false,
                    },
                    PimdirWriteOp::CloseRound {
                        collection: PimdirCollectionId(collection().into()),
                        coverage: scope,
                        checkpoint: None,
                    },
                ])
                .unwrap();
        }
        "property" => {
            let action = PimdirAction::SetProperty {
                seq: seq(),
                key: write["key"].as_str().unwrap().into(),
                add: strings(&write["add"]),
                remove: strings(&write["remove"]),
            };
            PimdirProducer::open(dir, "vectors")
                .unwrap()
                .enqueue(collection(), &action, None)
                .unwrap();
            let report = store.drain().unwrap();
            assert_eq!(report.applied, 1, "the set-property applies: {report:?}");
        }
        kind => panic!("no refresh write {kind}"),
    }
}

/// What the feed lists above `cursor` against what a step states.
fn feed(dir: &Path, cursor: &PimdirChangeCursor, changed: &Value) {
    let reader = PimdirReader::open(dir).unwrap();
    let items: BTreeSet<(String, String)> = reader
        .items_changed_since(cursor.changed, 1000)
        .unwrap()
        .into_iter()
        .map(|item| (item.collection, item.link_id.0))
        .collect();
    let want: BTreeSet<(String, String)> = changed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().unwrap().to_string(),
                pair[1].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(items, want, "the items the feed lists");

    let collections: BTreeSet<String> = reader
        .collections_changed_since(cursor.changed, 1000)
        .unwrap()
        .into_iter()
        .map(|collection| collection.id)
        .collect();
    assert_eq!(
        collections,
        strings(&changed["collections"]).into_iter().collect(),
        "the collections the feed lists"
    );

    let purged = reader.change_cursor().unwrap().purges != cursor.purges;
    assert_eq!(
        purged,
        changed["purged"].as_bool().unwrap(),
        "whether the purge count moved"
    );
}

/// A thread as a vector states it: id, count, bounds and hits.
type ThreadRow = (
    Option<String>,
    u64,
    Option<String>,
    Option<String>,
    BTreeSet<(String, i64)>,
);

/// The threads a vector states, each its id, count, bounds and hits.
fn thread_set(threads: &Value) -> BTreeSet<ThreadRow> {
    threads
        .as_array()
        .unwrap()
        .iter()
        .map(stated_thread)
        .collect()
}

/// One thread as a vector states it.
fn stated_thread(thread: &Value) -> ThreadRow {
    (
        thread["thread"].as_str().map(String::from),
        thread["count"].as_u64().unwrap(),
        thread["first"].as_str().map(String::from),
        thread["last"].as_str().map(String::from),
        pairs(&thread["hits"]).into_iter().collect(),
    )
}

/// One thread as a listing answers it.
fn thread_row(thread: &PimdirSearchThread) -> ThreadRow {
    (
        thread.thread.clone(),
        thread.count,
        thread.first.clone(),
        thread.last.clone(),
        thread
            .hits
            .iter()
            .map(|hit| (hit.account.clone().unwrap_or_default(), hit.seq))
            .collect(),
    )
}

/// The threaded listing of `query`, as [`thread_set`] states one.
fn listed_threads(index: &PimdirIndex, query: &str) -> BTreeSet<ThreadRow> {
    let parsed = PimdirQuery::parse(query).unwrap_or_else(|err| panic!("{query:?}: {err}"));
    let options = PimdirSearchOptions {
        limit: 100,
        ..Default::default()
    };
    index
        .threads(&parsed, &options)
        .unwrap_or_else(|err| panic!("{query:?}: {err}"))
        .threads
        .iter()
        .map(thread_row)
        .collect()
}

/// The hits of `query` as a set of `(account, seq)` pairs.
fn hit_set(index: &PimdirIndex, query: &str) -> BTreeSet<(String, i64)> {
    let parsed = PimdirQuery::parse(query).unwrap_or_else(|err| panic!("{query:?}: {err}"));
    let options = PimdirSearchOptions {
        limit: 100,
        ..Default::default()
    };
    index
        .search(&parsed, &options)
        .unwrap_or_else(|err| panic!("{query:?}: {err}"))
        .hits
        .iter()
        .map(|hit| (hit.account.clone().unwrap_or_default(), hit.seq))
        .collect()
}

/// A hit list as `(account, seq)` pairs.
fn pairs(hits: &Value) -> Vec<(String, i64)> {
    hits.as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit[0].as_str().unwrap().to_string(),
                hit[1].as_i64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn every_search_vector_answers() {
    let spec = spec_dir();
    let dir = tempfile::tempdir().unwrap();
    build(&spec, dir.path());
    let vectors = json(&spec.join("vectors/search/queries.json"));
    assert_eq!(vectors["v"], 6, "queries.json at another version");

    // NOTE: the horizon is drawn around the vectors' now (SEARCH §11).
    let now = unix(vectors["now"].as_str().unwrap());
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let report = index
        .refresh(&PimdirIndexRefreshOptions {
            now: Some(now),
            ..Default::default()
        })
        .unwrap();
    assert!(report.is_current(), "one pass folds the whole feed");
    let store = json(&spec.join("vectors/search/store.json"));
    let whole = PimdirQuery::parse("changed:0..").unwrap();
    assert_eq!(
        unread(&spec, &store, &whole),
        counts(&vectors["coverage"]),
        "the store-wide coverage the vectors state"
    );
    assert_eq!(
        index
            .count(&whole, &PimdirSearchClock::default())
            .unwrap()
            .coverage
            .local
            .kinds,
        counts(&vectors["coverage"]),
        "the store-wide coverage the index answers"
    );
    // NOTE: an agenda's windows (SEARCH §7), one row per occurrence in
    // the order occurrences_between answers.
    let windows = vectors["occurrences"].as_array().unwrap();
    assert!(
        !windows.is_empty(),
        "the vectors carry no occurrence window"
    );
    let mut outcomes: Vec<(String, pending::Outcome)> = windows
        .iter()
        .map(|window| {
            let case = format!(
                "occurrences {}..{}",
                window["start"].as_str().unwrap(),
                window["end"].as_str().unwrap()
            );
            (case, pending::check(|| occurs(&index, window)))
        })
        .collect();

    let cases = vectors["cases"].as_array().unwrap();
    assert!(!cases.is_empty(), "the vectors carry no case");

    let mut zones: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for case in cases {
        if let Some(zone) = case["zone"].as_str() {
            let index_zone = case["index_zone"].as_str().unwrap_or(zone);
            zones.entry(index_zone).or_default().push(case);
            continue;
        }
        let clock = clock_of(case, now);
        let outcome = pending::check(|| answers(&index, &spec, &store, &clock, case));
        outcomes.push((case_name(case), outcome));
    }

    // NOTE: a zoned case needs an index refreshed in its zone, or in the
    // `index_zone` it names where the two differ (SEARCH §11).
    for (index_zone, cases) in zones {
        index
            .refresh(&PimdirIndexRefreshOptions {
                now: Some(now),
                floating_zone: index_zone.into(),
                ..Default::default()
            })
            .unwrap();
        let query_index = PimdirIndex::open_query(dir.path()).unwrap();
        assert_eq!(query_index.floating_zone().unwrap(), index_zone);
        for case in cases {
            let clock = clock_of(case, now);
            let outcome = pending::check(|| answers(&query_index, &spec, &store, &clock, case));
            outcomes.push((case_name(case), outcome));
        }
    }
    pending::settle("queries", outcomes);
}

/// The extraction cases of vectors/search/extraction.json (SEARCH §11):
/// each store built through the owner and indexed at the file's `now`,
/// then every query answered as a case of queries.json is, in the zone it
/// states.
#[test]
fn every_extraction_vector_answers() {
    let spec = spec_dir();
    let vectors = json(&spec.join("vectors/search/extraction.json"));
    assert_eq!(vectors["v"], 2, "extraction.json at another version");
    let now = unix(vectors["now"].as_str().unwrap());

    let mut outcomes = Vec::new();
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        build_store(&spec, dir.path(), &case["store"]);
        let mut index = PimdirIndex::open(dir.path()).unwrap();

        for query in case["queries"].as_array().unwrap() {
            let zone = query["index_zone"]
                .as_str()
                .or(query["zone"].as_str())
                .unwrap_or("UTC");
            index
                .refresh(&PimdirIndexRefreshOptions {
                    now: Some(now),
                    floating_zone: zone.into(),
                    ..Default::default()
                })
                .unwrap();
            let clock = clock_of(query, now);
            let name = format!("extraction {label:?} {}", case_name(query));
            let outcome = pending::check(|| extracted(&index, &clock, query));
            outcomes.push((name, outcome));
        }
    }
    pending::settle("extraction", outcomes);
}

/// One extraction query answers the hits, what each matched, the coverage
/// and whether it is complete where it states them, alike under the plan's
/// own driver and under each driver forced.
fn extracted(index: &PimdirIndex, clock: &PimdirSearchClock, query: &Value) {
    let text = query["query"].as_str().unwrap();
    let parsed = PimdirQuery::parse(text).unwrap_or_else(|err| panic!("{text:?}: {err}"));
    let options = PimdirSearchOptions {
        sort: query["sort"]
            .as_str()
            .map_or(PimdirSearchSort::NewestFirst, |sort| {
                PimdirSearchSort::parse(sort).unwrap_or_else(|| panic!("{sort}: a known order"))
            }),
        limit: 100,
        after: None,
        clock: clock.clone(),
    };
    let forces = [
        None,
        Some(PimdirPlanForce::Set),
        Some(PimdirPlanForce::Walk),
        Some(PimdirPlanForce::Scope),
        Some(PimdirPlanForce::Fallback),
    ];

    for force in forces {
        let _unforced = Unforced(index);
        index.force_driver(force);
        let named = format!("{text:?} under {force:?}");

        let answer = index
            .search(&parsed, &options)
            .unwrap_or_else(|err| panic!("{named}: {err}"));
        let got: Vec<(String, i64)> = answer
            .hits
            .iter()
            .map(|hit| (hit.account.clone().unwrap_or_default(), hit.seq))
            .collect();
        let want = pairs(&query["hits"]);
        match query["ordered"].as_bool() {
            Some(true) => assert_eq!(got, want, "{named}: ordered hits"),
            _ => assert_eq!(
                got.iter().collect::<BTreeSet<_>>(),
                want.iter().collect::<BTreeSet<_>>(),
                "{named}: hits"
            ),
        }
        matched(&answer.hits, query, &named);

        let count = index.count(&parsed, clock).unwrap();
        assert_eq!(count.count as usize, want.len(), "{named}: count");
        if let Some(stated) = query.get("coverage") {
            assert_eq!(
                answer.coverage.local.kinds,
                counts(stated),
                "{named}: coverage"
            );
        }
        if let Some(complete) = query.get("complete") {
            assert_eq!(
                Some(answer.coverage.is_complete()),
                complete.as_bool(),
                "{named}: complete, over {:?}",
                answer.coverage
            );
        }
    }
}

/// A coverage as the vectors state one: per kind its four counts.
fn counts(coverage: &Value) -> BTreeMap<String, PimdirSearchUnread> {
    coverage
        .as_object()
        .unwrap()
        .iter()
        .map(|(kind, row)| {
            let count = |key: &str| row[key].as_u64().unwrap();
            let row = PimdirSearchUnread {
                bodiless: count("bodiless"),
                missing: count("missing"),
                unparseable: count("unparseable"),
                encrypted: count("encrypted"),
            };
            (kind.clone(), row)
        })
        .collect()
}

/// A case's clock: its own `now` or the file's, in the zone it states.
fn clock_of(case: &Value, now: i64) -> PimdirSearchClock {
    PimdirSearchClock {
        now: Some(case["now"].as_str().map_or(now, unix)),
        zone: case["zone"].as_str().map(Into::into),
    }
}

/// A case's name on the pending list: its query quoted, a long one cut to
/// its first 40 characters and the count of the rest, then its zone, its
/// index's zone and its now where it states them.
fn case_name(case: &Value) -> String {
    let query = case["query"].as_str().unwrap();
    let length = query.chars().count();
    let mut name = match length > 60 {
        true => {
            let head: String = query.chars().take(40).collect();
            format!("{head:?} and {} more characters", length - 40)
        }
        false => format!("{query:?}"),
    };
    if let Some(zone) = case["zone"].as_str() {
        name += &format!(" in {zone}");
    }
    if let Some(zone) = case["index_zone"].as_str() {
        name += &format!(" on an index in {zone}");
    }
    if let Some(now) = case["now"].as_str() {
        name += &format!(" at {now}");
    }
    name
}

/// One window of an agenda answers the occurrences it states.
fn occurs(index: &PimdirIndex, window: &Value) {
    let start = window["start"].as_str().unwrap();
    let end = window["end"].as_str().unwrap();
    let found: Vec<(String, i64, String, String)> = index
        .occurrences_between(start, end)
        .unwrap()
        .into_iter()
        .map(|occurrence| {
            (
                occurrence.collection,
                occurrence.seq,
                occurrence.start,
                occurrence.end,
            )
        })
        .collect();
    let expected: Vec<(String, i64, String, String)> = window["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row[0].as_str().unwrap().into(),
                row[1].as_i64().unwrap(),
                row[2].as_str().unwrap().into(),
                row[3].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(found, expected, "occurrences {start}..{end}");
}

/// Restores a handle's own choice of plan when dropped, a failed case
/// included.
struct Unforced<'a>(&'a PimdirIndex);

impl Drop for Unforced<'_> {
    fn drop(&mut self) {
        self.0.force_driver(None);
    }
}

/// One case answers alike under the plan's own driver and under each
/// driver forced that can answer it, a set only where a positive term has
/// one, so a choice of plan never changes an answer.
fn answers(
    index: &PimdirIndex,
    spec: &Path,
    store: &Value,
    clock: &PimdirSearchClock,
    case: &Value,
) {
    let query = case["query"].as_str().unwrap();
    let Ok(_) = PimdirQuery::parse(query) else {
        return answers_under(index, spec, store, clock, case, None);
    };
    let forces = [
        None,
        Some(PimdirPlanForce::Set),
        Some(PimdirPlanForce::Walk),
        Some(PimdirPlanForce::Scope),
        Some(PimdirPlanForce::Fallback),
    ];
    for force in forces {
        let _unforced = Unforced(index);
        index.force_driver(force);
        answers_under(index, spec, store, clock, case, force);
    }
}

/// One case answers the hits, the coverage and the refusal it states,
/// under `force`.
fn answers_under(
    index: &PimdirIndex,
    spec: &Path,
    store: &Value,
    clock: &PimdirSearchClock,
    case: &Value,
    force: Option<PimdirPlanForce>,
) {
    let query = case["query"].as_str().unwrap();
    let named = format!("{query:?} under {force:?}");

    if let Some(error) = case.get("error") {
        let refused = PimdirQuery::parse(query).expect_err(query);
        assert_eq!(
            (refused.code.as_str(), refused.start, refused.end),
            (
                error["code"].as_str().unwrap(),
                error["start"].as_u64().unwrap() as usize,
                error["end"].as_u64().unwrap() as usize,
            ),
            "{named}: refusal"
        );
        if refused.code.as_str() == "unknown-field" {
            assert!(!refused.fields.is_empty(), "{named}: the known fields");
        }
        return;
    }

    let parsed = PimdirQuery::parse(query).unwrap_or_else(|err| panic!("{named}: {err}"));

    let options = PimdirSearchOptions {
        sort: case["sort"]
            .as_str()
            .map_or(PimdirSearchSort::NewestFirst, |sort| {
                PimdirSearchSort::parse(sort).unwrap_or_else(|| panic!("{sort}: a known order"))
            }),
        limit: 100,
        after: None,
        clock: clock.clone(),
    };
    if let Some(want) = case.get("threads") {
        let answer = index
            .threads(&parsed, &options)
            .unwrap_or_else(|err| panic!("{named}: {err}"));
        let got: BTreeSet<_> = answer
            .threads
            .iter()
            .map(|thread| {
                let hits: BTreeSet<(String, i64)> = thread
                    .hits
                    .iter()
                    .map(|hit| (hit.account.clone().unwrap_or_default(), hit.seq))
                    .collect();
                (
                    thread.thread.clone(),
                    thread.count,
                    thread.first.clone(),
                    thread.last.clone(),
                    hits,
                )
            })
            .collect();
        let want: BTreeSet<_> = want
            .as_array()
            .unwrap()
            .iter()
            .map(|thread| {
                (
                    thread["thread"].as_str().map(String::from),
                    thread["count"].as_u64().unwrap(),
                    thread["first"].as_str().map(String::from),
                    thread["last"].as_str().map(String::from),
                    pairs(&thread["hits"]).into_iter().collect::<BTreeSet<_>>(),
                )
            })
            .collect();
        assert_eq!(got, want, "{named}: threads");
        return;
    }
    let answer = index
        .search(&parsed, &options)
        .unwrap_or_else(|err| panic!("{named}: {err}"));
    let got: Vec<(String, i64)> = answer
        .hits
        .iter()
        .map(|hit| (hit.account.clone().unwrap_or_default(), hit.seq))
        .collect();
    let mut walked = Vec::new();
    let mut page = PimdirSearchOptions {
        limit: 1,
        ..options.clone()
    };
    loop {
        let answer = index.search(&parsed, &page).unwrap();
        walked.extend(
            answer
                .hits
                .iter()
                .map(|hit| (hit.account.clone().unwrap_or_default(), hit.seq)),
        );
        match answer.next {
            Some(next) => page.after = Some(next),
            None => break,
        }
    }
    assert_eq!(walked, got, "{named}: the pages walked one by one");
    let want = pairs(&case["hits"]);

    if case["ordered"].as_bool() == Some(true) {
        assert_eq!(got, want, "{named}: ordered hits");
    } else {
        assert_eq!(
            got.iter().collect::<BTreeSet<_>>(),
            want.iter().collect::<BTreeSet<_>>(),
            "{named}: hits"
        );
    }
    matched(&answer.hits, case, &named);

    let count = index.count(&parsed, clock).unwrap();
    assert_eq!(count.count as usize, want.len(), "{named}: count");

    let expected = unread(spec, store, &parsed);
    assert_eq!(answer.coverage.local.kinds, expected, "{named}: coverage");
    assert_eq!(count.coverage, answer.coverage, "{named}: a count's");
    if let Some(stated) = case.get("coverage") {
        assert_eq!(
            answer.coverage.local.kinds,
            counts(stated),
            "{named}: the coverage the case states"
        );
    }
    assert_eq!(answer.coverage.local.unindexed, 0, "{named}: unindexed");
    assert_eq!(answer.coverage.local.behind, 0, "{named}: behind");
    if let Some(complete) = case.get("complete") {
        assert_eq!(
            Some(answer.coverage.is_complete()),
            complete.as_bool(),
            "{named}: complete, over {:?}",
            answer.coverage
        );
    }
    assert_eq!(
        answer.coverage.zone_differs,
        case["zone_differs"].as_bool().unwrap_or(false),
        "{named}: zone_differs"
    );
    if let Some(temporal) = case.get("temporal") {
        let expected = match temporal.as_str() {
            Some("full") => PimdirSearchTemporal::Full,
            _ => PimdirSearchTemporal::Bounded {
                since: temporal["since"].as_str().map(Into::into),
                until: temporal["until"].as_str().map(Into::into),
                filling: temporal["filling"].as_bool().unwrap(),
            },
        };
        assert_eq!(answer.coverage.temporal, expected, "{named}: temporal");
    }

    assert_eq!(
        answer.coverage.horizon_left,
        case["horizon_left"].as_bool().unwrap_or(false),
        "{named}: horizon_left"
    );
    if let Some(cut) = case.get("cut") {
        assert_eq!(
            Some(answer.coverage.cut),
            cut.as_u64(),
            "{named}: the series cut before the range's end"
        );
    }
}

/// Each hit a case states `matched` for matched on its body or on its
/// summary as the case says (SEARCH §8.2).
fn matched(hits: &[PimdirSearchHit], case: &Value, named: &str) {
    for stated in case["matched"].as_array().into_iter().flatten() {
        let account = stated[0].as_str().unwrap();
        let seq = stated[1].as_i64().unwrap();
        let hit = hits
            .iter()
            .find(|hit| hit.account.as_deref().unwrap_or_default() == account && hit.seq == seq)
            .unwrap_or_else(|| panic!("{named}: {account} {seq} is a hit"));
        assert_eq!(
            hit.matched.map(|matched| matched.as_str()),
            stated[2].as_str(),
            "{named}: what {account} {seq} matched on"
        );
    }
}

#[test]
fn a_hit_says_what_it_matched_and_carries_a_snippet() {
    let spec = spec_dir();
    let dir = tempfile::tempdir().unwrap();
    build(&spec, dir.path());
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();

    let search = |query: &str| {
        index
            .search(
                &PimdirQuery::parse(query).unwrap(),
                &PimdirSearchOptions::default(),
            )
            .unwrap()
    };

    let budget = search("budget");
    assert_eq!(budget.hits[0].matched, Some(PimdirSearchMatched::Summary));
    assert_eq!(budget.hits[0].snippet, None, "a summary has no chunk");

    let reply = search("final");
    assert_eq!(reply.hits[0].matched, Some(PimdirSearchMatched::Body));
    assert_eq!(
        reply.hits[0].snippet.as_deref(),
        Some("Roadmap roadmap roadmap. The roadmap is not final.")
    );

    let structured = search("is:flagged");
    assert_eq!(structured.hits[0].matched, None, "no text term");
    assert!(
        structured.hits[0].snippet.is_some(),
        "the first chunk stands in"
    );

    let item = index.item(Some("home"), 13).unwrap().unwrap();
    assert_eq!(item.source, PimdirSearchMatched::Body);
    assert!(item.extract.attachment.contains("invoice.pdf"));
    assert_eq!(item.extract.body.trim(), "Attached.");
    assert!(index.item(Some("work"), 13).unwrap().is_none());

    let card = index.item(Some("home"), 5).unwrap().unwrap().extract;
    assert_eq!(card.title, "Doe, Jane\nJane\nDoe");
    assert_eq!(card.org, "Example, Inc.\nResearch");
    assert_eq!(card.email, "Jane.Doe@Example.COM");
    assert_eq!(
        card.note,
        "+33 6 12 34 56 78\n33612345678\nFirst linecontinued."
    );

    let event = index.item(Some("home"), 6).unwrap().unwrap().extract;
    assert_eq!(
        (event.title.as_str(), event.place.as_str()),
        ("Weekly sync", "Room 2")
    );
}

/// What each hit matched is the same off the hit columns, where a hit a
/// positive term matched a body of is `body` with no probe, as when every
/// term is probed per hit, on a page and in threads, for hits matched in
/// a body, in a summary, under a negation and by no text term.
#[test]
fn a_hit_matches_alike_off_the_hit_columns() {
    let spec = spec_dir();
    let dir = tempfile::tempdir().unwrap();
    build(&spec, dir.path());
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();

    type Matched = Vec<(Option<String>, i64, Option<PimdirSearchMatched>)>;
    let answer = |query: &str| -> (Matched, Matched) {
        let parsed = PimdirQuery::parse(query).unwrap();
        let options = PimdirSearchOptions::default();
        let mut paged: Matched = index
            .search(&parsed, &options)
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| (hit.account, hit.seq, hit.matched))
            .collect();
        let mut threaded: Matched = index
            .threads(&parsed, &options)
            .unwrap()
            .threads
            .into_iter()
            .flat_map(|thread| thread.hits)
            .map(|hit| (hit.account, hit.seq, hit.matched))
            .collect();
        paged.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        threaded.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        (paged, threaded)
    };

    let queries = [
        "budget",
        "final",
        "budget or final",
        "final not budget",
        "not final",
        "not not final",
        "roadmap final",
        "is:flagged",
        "is:flagged or final",
    ];
    for query in queries {
        let quick = answer(query);
        let _unforced = Unforced(&index);
        index.force_driver(Some(PimdirPlanForce::Walk));
        let probed = answer(query);
        index.force_driver(None);
        assert_eq!(quick.0, probed.0, "{query:?}: a page's matched");
        assert_eq!(quick.1, probed.1, "{query:?}: threads' matched");
    }
}

#[test]
fn every_chunk_vector_derives() {
    let spec = spec_dir();
    let vectors = json(&spec.join("vectors/search/chunks.json"));

    let outcomes = vectors["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let label = case["label"].as_str().unwrap().to_string();
            (label, pending::check(|| chunks(case)))
        })
        .collect();
    pending::settle("chunks", outcomes);
}

/// One case's fields chunk at the boundaries it states.
fn chunks(case: &Value) {
    let label = case["label"].as_str().unwrap();
    let mut got = Vec::new();
    for field in ["body", "note"] {
        let Some(parts) = case["fields"].get(field) else {
            continue;
        };
        let text: String = parts
            .as_array()
            .unwrap()
            .iter()
            .map(|part| match part.as_str() {
                Some(text) => text.to_string(),
                None => part["repeat"]
                    .as_str()
                    .unwrap()
                    .repeat(part["times"].as_u64().unwrap() as usize),
            })
            .collect();
        for range in chunk::chunks(&text) {
            got.push(serde_json::json!({
                "ord": got.len(),
                "field": field,
                "start": range.start,
                "end": range.end,
            }));
        }
    }
    assert_eq!(Value::from(got), case["chunks"], "{label}");
}

/// A message with one subject and one body line.
fn message(id: &str, subject: &str, text: &str) -> Vec<u8> {
    format!(
        "Message-ID: <{id}>\r\nSubject: {subject}\r\nFrom: Ann <ann@example.org>\r\n\
         Date: Sat, 01 Aug 2026 12:00:00 +0000\r\n\r\n{text}\r\n"
    )
    .into_bytes()
}

/// Files a message into a collection as source `local`.
fn file_message(dir: &Path, collection: &str, body: Vec<u8>, flags: &[&str]) {
    let mut store = PimdirStore::open(dir).unwrap().for_source("local").unwrap();
    store
        .ensure_collection(collection, "message/rfc822")
        .unwrap();
    let derived = summary::derive("message/rfc822", &body).unwrap();
    let hash = store.hash(&body);
    store
        .write(vec![
            PimdirWriteOp::StoreObject {
                object: PimdirObject {
                    hash: hash.clone(),
                    size: body.len(),
                },
                body: Some(body),
            },
            PimdirWriteOp::UpsertPlacement(placement(
                collection,
                derived.link_id.as_str(),
                derived.link_id.as_str(),
                Some(hash),
                derived.summary.unwrap(),
                derived.sort_key.as_str(),
                flags.iter().copied().collect(),
            )),
        ])
        .unwrap();
}

fn hits(index: &PimdirIndex, query: &str) -> Vec<i64> {
    index
        .search(
            &PimdirQuery::parse(query).unwrap(),
            &PimdirSearchOptions::default(),
        )
        .unwrap()
        .hits
        .iter()
        .map(|hit| hit.seq)
        .collect()
}

#[test]
fn a_refresh_follows_the_feed_within_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    file_message(
        dir.path(),
        "Archive",
        message("b@x", "Beta", "second body"),
        &[],
    );

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let past = PimdirIndexRefreshOptions {
        batch: 1,
        deadline: Some(std::time::Instant::now()),
        ..Default::default()
    };
    let report = index.refresh(&past).unwrap();
    assert_eq!(
        (report.folded, report.cursor),
        (0, 0),
        "nothing past the deadline"
    );
    let stale = index
        .count(
            &PimdirQuery::parse("body").unwrap(),
            &PimdirSearchClock::default(),
        )
        .unwrap();
    assert_eq!(stale.count, 0);
    assert_eq!(
        stale.coverage.local.unindexed, 2,
        "the answer says what it missed"
    );
    assert!(!stale.coverage.is_complete());

    let report = index
        .refresh(&PimdirIndexRefreshOptions {
            batch: 1,
            ..Default::default()
        })
        .unwrap();
    assert!(report.is_current());
    assert_eq!((report.folded, report.indexed), (2, 2));
    assert_eq!(hits(&index, "body").len(), 2);
    assert!(
        index
            .count(
                &PimdirQuery::parse("body").unwrap(),
                &PimdirSearchClock::default()
            )
            .unwrap()
            .coverage
            .is_complete()
    );

    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &["\\Flagged"],
    );
    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(
        (report.folded, report.indexed),
        (1, 0),
        "a body is indexed once"
    );
    assert_eq!(hits(&index, "is:flagged").len(), 1);

    PimdirStore::open(dir.path())
        .unwrap()
        .delete_collection("Archive")
        .unwrap();
    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert!(
        report.reconciled,
        "a purge moves the count the index follows"
    );
    assert_eq!(report.removed, 1);
    assert_eq!(hits(&index, "beta"), Vec::<i64>::new());
}

/// A hit whose placements in one account hold two bodies meets a term when
/// any of them matches it (SEARCH §8.2), so its terms are counted across
/// the bodies, never within each one: `apple banana` holds for it though
/// neither body holds both words, and `apple not banana` does not. The
/// index keeps the public ids so split as their placements move.
#[test]
fn a_hit_holding_two_bodies_counts_its_terms_across_them() {
    let dir = tempfile::tempdir().unwrap();
    file_message(dir.path(), "INBOX", message("a@x", "Alpha", "apple"), &[]);
    file_message(
        dir.path(),
        "Archive",
        message("a@x", "Alpha", "banana"),
        &[],
    );
    file_message(
        dir.path(),
        "INBOX",
        message("b@x", "Beta", "apple banana"),
        &[],
    );
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let refresh = |index: &mut PimdirIndex| {
        assert!(
            index
                .refresh(&PimdirIndexRefreshOptions::default())
                .unwrap()
                .is_current()
        );
    };
    let count = |index: &PimdirIndex, query: &str| {
        index
            .count(
                &PimdirQuery::parse(query).unwrap(),
                &PimdirSearchClock::default(),
            )
            .unwrap()
            .count
    };
    let split = || -> Vec<i64> {
        let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
        let mut statement = conn.prepare("SELECT seq FROM split ORDER BY seq").unwrap();
        statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    refresh(&mut index);
    let seq = hits(&index, "banana not beta")[0];

    assert_eq!(split(), vec![seq]);
    assert_eq!(count(&index, "apple banana"), 2);
    assert_eq!(count(&index, "body:apple body:banana"), 2);
    assert_eq!(count(&index, "apple not banana"), 0);
    assert_eq!(count(&index, "alpha not (apple or banana)"), 0);
    assert_eq!(count(&index, "apple or banana"), 2);

    file_message(dir.path(), "Archive", message("a@x", "Alpha", "apple"), &[]);
    refresh(&mut index);
    assert_eq!(split(), Vec::<i64>::new(), "both name one body now");
    assert_eq!(count(&index, "apple banana"), 1);
    assert_eq!(count(&index, "apple not banana"), 1);

    file_message(
        dir.path(),
        "Archive",
        message("a@x", "Alpha", "banana"),
        &[],
    );
    refresh(&mut index);
    assert_eq!(split(), vec![seq]);
    assert_eq!(count(&index, "apple banana"), 2);

    PimdirStore::open(dir.path())
        .unwrap()
        .delete_collection("Archive")
        .unwrap();
    refresh(&mut index);
    assert_eq!(split(), Vec::<i64>::new(), "its other placement went");
    assert_eq!(count(&index, "apple banana"), 1);
    assert_eq!(count(&index, "apple not banana"), 1);
}

/// A batch writes the text of its bodies as one full-text segment: FTS5
/// flushes its pending terms at every statement savepoint, which the
/// placement, flag and thread writes between two bodies each open, so
/// interleaved they would write a segment per body and merge them again.
#[test]
fn a_batch_writes_its_text_as_one_segment() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..32 {
        let body = message(&format!("{n}@x"), "Alpha", &format!("body {n}"));
        file_message(dir.path(), "INBOX", body, &["\\Seen"]);
    }

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(report.indexed, 32);
    assert_eq!(hits(&index, "body").len(), 32);

    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    let segments: i64 = conn
        .query_row(
            "SELECT count(DISTINCT segid) FROM object_text_idx",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(segments, 1);
}

/// A build holds its full-text merges back, through a pass its deadline
/// cut, and merges each table into one segment once the feed is folded,
/// the merges then settled to FTS5's defaults.
#[test]
fn a_build_merges_its_text_once_at_its_end() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..40 {
        let body = message(&format!("{n}@x"), "Alpha", &format!("body {n}"));
        file_message(dir.path(), "INBOX", body, &["\\Seen"]);
    }
    let config = |table: &str| -> Option<i64> {
        let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
        conn.query_row(
            &format!("SELECT v FROM {table}_config WHERE k = 'automerge'"),
            [],
            |r| r.get(0),
        )
        .ok()
    };
    let segments = |table: &str| -> i64 {
        let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
        conn.query_row(
            &format!("SELECT count(DISTINCT segid) FROM {table}_idx"),
            [],
            |r| r.get(0),
        )
        .unwrap()
    };

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let cut = PimdirIndexRefreshOptions {
        batch: 4,
        deadline: Some(std::time::Instant::now()),
        ..Default::default()
    };
    assert_eq!(index.refresh(&cut).unwrap().folded, 0);
    assert_eq!(config("object_text"), Some(16), "merges held");

    let report = index
        .refresh(&PimdirIndexRefreshOptions {
            batch: 4,
            ..Default::default()
        })
        .unwrap();
    assert!(report.is_current());
    assert_eq!(report.indexed, 40);
    assert_eq!(hits(&index, "body").len(), 40);
    for table in ["object_text", "pimdir_fields"] {
        assert_eq!(segments(table), 1, "{table}");
        assert_eq!(config(table), Some(4), "{table}");
    }
}

#[test]
fn a_hit_whose_body_cannot_be_read_lists_without_a_snippet() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    file_message(
        dir.path(),
        "INBOX",
        message("b@x", "Beta", "second body"),
        &[],
    );
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();

    let query = PimdirQuery::parse("subject:alpha").unwrap();
    let alpha = index
        .search(&query, &PimdirSearchOptions::default())
        .unwrap();
    let hash = alpha.hits[0].placements[0].object.clone().unwrap();
    let blob = index.reader().blobs().path(&hash).unwrap();
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o000)).unwrap();

    let answer = index
        .search(
            &PimdirQuery::parse("body").unwrap(),
            &PimdirSearchOptions::default(),
        )
        .unwrap();
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o400)).unwrap();

    let snippets: BTreeMap<String, Option<String>> = answer
        .hits
        .into_iter()
        .map(|hit| (hit.title, hit.snippet))
        .collect();
    assert_eq!(
        snippets,
        BTreeMap::from([
            ("Alpha".to_string(), None),
            ("Beta".to_string(), Some("second body".to_string())),
        ]),
        "the other hits list, the unreadable body cuts no snippet"
    );
}

#[test]
fn a_body_the_refresh_cannot_read_is_recorded_missing_then_indexed() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let alpha = message("a@x", "Alpha", "first body");
    let hash = PimdirStore::open(dir.path()).unwrap().hash(&alpha);
    file_message(dir.path(), "INBOX", alpha, &[]);
    file_message(
        dir.path(),
        "INBOX",
        message("b@x", "Beta", "second body"),
        &[],
    );
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let blob = index.reader().blobs().path(&hash).unwrap();
    let missing = || -> i64 {
        rusqlite::Connection::open(dir.path().join("index.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM missing", [], |r| r.get(0))
            .unwrap()
    };

    fs::set_permissions(&blob, fs::Permissions::from_mode(0o000)).unwrap();
    let report = index.refresh(&PimdirIndexRefreshOptions::default());
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o400)).unwrap();

    assert_eq!(report.unwrap().indexed, 1, "the other body is indexed");
    assert_eq!(missing(), 1);
    assert_eq!(hits(&index, "first").len(), 0);
    assert_eq!(hits(&index, "second").len(), 1);

    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(report.indexed, 1, "tried again once readable");
    assert_eq!(missing(), 0);
    assert_eq!(hits(&index, "first").len(), 1);
}

#[test]
fn an_index_built_otherwise_is_rebuilt_and_a_held_lock_skips_the_refresh() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    drop(index);

    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    conn.execute("UPDATE index_meta SET tokenizer = 'porter'", [])
        .unwrap();
    drop(conn);

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(index.cursor().unwrap(), 0, "rebuilt, not migrated");

    let held = fs::File::create(dir.path().join("index.lock")).unwrap();
    fs4::FileExt::try_lock(&held).unwrap();
    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert!(report.busy && !report.is_current());
    drop(held);

    assert!(
        index
            .refresh(&PimdirIndexRefreshOptions::default())
            .unwrap()
            .is_current()
    );
    assert_eq!(hits(&index, "alpha").len(), 1);
}

/// What a query's coverage counts per kind (SEARCH §8.2), from the
/// vector store alone: among the collections its conjuncts leave, a
/// group that is one read through at any depth, a term negated or beside
/// an `or` ruling none out, the items stating no fixture (bodiless),
/// those stating `unreadable` (missing) and the placements of a message
/// whose fixture is encrypted, read off its `Content-Type`; none is
/// unparseable, a file never counts and a kind counting nothing is left
/// out.
fn unread(spec: &Path, store: &Value, query: &PimdirQuery) -> BTreeMap<String, PimdirSearchUnread> {
    let mut conjuncts = Vec::new();
    let mut pending = vec![query];
    while let Some(node) = pending.pop() {
        match node {
            PimdirQuery::And(operands) => pending.extend(operands),
            PimdirQuery::Group(operand) => pending.push(operand),
            node => conjuncts.push(node),
        }
    }
    let collections = store["collections"].as_array().unwrap();
    let in_scope = |collection: &Value| {
        conjuncts.iter().all(|conjunct| {
            let PimdirQuery::Term(term) = conjunct else {
                return true;
            };
            match &term.predicate {
                PimdirQueryPredicate::Account(account) => collection["account"] == *account,
                PimdirQueryPredicate::Collection(id) => collection["id"] == *id,
                PimdirQueryPredicate::Kind(kind) => {
                    let media = match kind.as_str() {
                        "mail" => "message/rfc822",
                        "contact" => "text/vcard",
                        "file" => "application/octet-stream",
                        _ => "text/calendar",
                    };
                    collection["kind"] == media
                }
                _ => true,
            }
        })
    };

    let mut counts: BTreeMap<String, PimdirSearchUnread> = BTreeMap::new();
    for item in store["items"].as_array().unwrap() {
        let collection = collections
            .iter()
            .find(|c| c["id"] == item["collection"])
            .unwrap();
        let kind = collection["kind"].as_str().unwrap();
        if kind == "application/octet-stream" || !in_scope(collection) {
            continue;
        }
        let mut one = PimdirSearchUnread::default();
        match item["fixture"].as_str() {
            None => one.bodiless = 1,
            Some(_) if item["unreadable"].as_bool() == Some(true) => one.missing = 1,
            Some(fixture) => {
                let body = fs::read(spec.join("vectors").join(fixture)).unwrap();
                let sealed = String::from_utf8_lossy(&body)
                    .lines()
                    .take_while(|line| !line.is_empty())
                    .any(|line| {
                        let line = line.to_ascii_lowercase();
                        line.starts_with("content-type: multipart/encrypted")
                            || line.starts_with("content-type: application/pkcs7-mime")
                    });
                one.encrypted = u64::from(kind == "message/rfc822" && sealed);
            }
        }
        if !one.is_empty() {
            let row = counts.entry(kind.to_string()).or_default();
            row.bodiless += one.bodiless;
            row.missing += one.missing;
            row.encrypted += one.encrypted;
        }
    }
    counts
}

/// An RFC 3339 instant in UTC, `YYYY-MM-DDTHH:MM:SSZ`, as Unix seconds.
fn unix(instant: &str) -> i64 {
    let part = |range: core::ops::Range<usize>| instant[range].parse::<i64>().unwrap();
    let (year, month, day) = (part(0..4), part(5..7), part(8..10));

    // NOTE: days from the epoch to a civil date, proleptic Gregorian.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;

    days * 86_400 + part(11..13) * 3_600 + part(14..16) * 60 + part(17..19)
}

/// Every text field alone answers in every order: a term matching bodies
/// alone once ranked outside its full-text query, which FTS5 refuses.
#[test]
fn every_field_alone_answers_in_every_order() {
    let spec = spec_dir();
    let dir = tempfile::tempdir().unwrap();
    build(&spec, dir.path());
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();

    let queries = [
        "location:room",
        "location:\"Room 2\"",
        "attachment:invoice",
        "mimetype:pdf",
        "body:roadmap",
        "body:roa*",
        "title:sync",
        "subject:sync",
        "summary:sync",
        "with:alice",
        "from:alice",
        "to:bob",
        "cc:carol",
        "bcc:bob",
        "email:jane",
        "organizer:alice",
        "attendee:bob",
        "person:jane",
        "not body:roadmap",
    ];
    let sorts = [
        PimdirSearchSort::NewestFirst,
        PimdirSearchSort::OldestFirst,
        PimdirSearchSort::Title,
        PimdirSearchSort::Sender,
        PimdirSearchSort::Relevance,
    ];
    for query in queries {
        let parsed = PimdirQuery::parse(query).unwrap();
        for sort in sorts {
            let options = PimdirSearchOptions {
                sort,
                ..Default::default()
            };
            if let Err(err) = index.search(&parsed, &options) {
                panic!("{query:?} sorted {sort:?}: {err}");
            }
        }
    }

    let room = index
        .search(
            &PimdirQuery::parse("location:room").unwrap(),
            &PimdirSearchOptions::default(),
        )
        .unwrap();
    assert_eq!(room.hits.len(), 1, "the event in Room 2");
}

/// A message dated 1 August 2026 at `hour`, `headers` before its own.
fn mail(id: &str, hour: u32, headers: &str) -> Vec<u8> {
    format!(
        "Message-ID: <{id}>\r\n{headers}Subject: {id}\r\nFrom: Ann <ann@example.org>\r\n\
         Date: Sat, 01 Aug 2026 {hour:02}:00:00 +0000\r\n\r\nText\r\n"
    )
    .into_bytes()
}

/// Deletes the message `id` filed by [`file_message`] in `INBOX`.
fn delete_message(dir: &Path, id: &str) {
    PimdirStore::open(dir)
        .unwrap()
        .for_source("local")
        .unwrap()
        .write(vec![PimdirWriteOp::DropPlacement {
            collection: PimdirCollectionId("INBOX".into()),
            handle: PimdirHandle(id.into()),
            reason: PimdirDropReason::Deleted,
        }])
        .unwrap();
}

/// Refreshes the index, then lists every message as threads: each its id,
/// count and the link ids of its hits.
fn threads(index: &mut PimdirIndex) -> BTreeSet<(String, u64, BTreeSet<String>)> {
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    index
        .threads(
            &PimdirQuery::parse("kind:mail").unwrap(),
            &PimdirSearchOptions::default(),
        )
        .unwrap()
        .threads
        .into_iter()
        .map(|thread| {
            let hits = thread
                .hits
                .iter()
                .map(|hit| hit.placements[0].link_id.0.clone())
                .collect();
            (thread.thread.unwrap(), thread.count, hits)
        })
        .collect()
}

/// The threads the `message` rows of index.db name, and those rows.
fn thread_rows(dir: &Path) -> (i64, i64) {
    let conn = rusqlite::Connection::open(dir.join("index.db")).unwrap();
    conn.query_row(
        "SELECT count(DISTINCT thread), count(*) FROM message",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn thread(id: &str, count: u64, hits: &[&str]) -> (String, u64, BTreeSet<String>) {
    (
        id.into(),
        count,
        hits.iter().map(|hit| hit.to_string()).collect(),
    )
}

#[test]
fn two_replies_to_a_parent_never_held_are_one_thread() {
    let dir = tempfile::tempdir().unwrap();
    for (id, hour) in [("c1@x", 10), ("c2@x", 11)] {
        let body = mail(
            id,
            hour,
            "In-Reply-To: <p@x>\r\nReferences: <r@x> <p@x>\r\n",
        );
        file_message(dir.path(), "INBOX", body, &[]);
    }

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("c1@x", 2, &["c1@x", "c2@x"])])
    );
    assert_eq!(
        thread_rows(dir.path()),
        (1, 3),
        "the parent nobody holds has a row; References is read only without In-Reply-To"
    );
    assert_eq!(hits(&index, "thread:c2@x").len(), 2, "any member names it");
}

#[test]
fn a_parent_arriving_later_joins_its_replies_and_names_the_thread() {
    let dir = tempfile::tempdir().unwrap();
    let reply = mail("c@x", 10, "References: <q@x> <p@x>\r\n");
    file_message(dir.path(), "INBOX", reply, &[]);
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("c@x", 1, &["c@x"])])
    );

    file_message(dir.path(), "INBOX", mail("p@x", 9, ""), &[]);
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("p@x", 2, &["p@x", "c@x"])]),
        "the last References id is the parent, the earliest member the name"
    );
    assert_eq!(thread_rows(dir.path()), (1, 2), "the old thread row went");
}

#[test]
fn a_message_joining_two_threads_renames_them_and_drops_the_old_row() {
    let dir = tempfile::tempdir().unwrap();
    file_message(dir.path(), "INBOX", mail("x@x", 10, ""), &[]);
    let reply = mail("y@x", 9, "In-Reply-To: <q@x>\r\n");
    file_message(dir.path(), "INBOX", reply, &[]);
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("x@x", 1, &["x@x"]), thread("y@x", 1, &["y@x"]),])
    );

    let bridge = mail("q@x", 11, "In-Reply-To: <x@x>\r\n");
    file_message(dir.path(), "INBOX", bridge, &[]);
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("y@x", 3, &["x@x", "y@x", "q@x"])])
    );
    assert_eq!(thread_rows(dir.path()), (1, 3));
    assert_eq!(
        hits(&index, "thread:x@x").len(),
        3,
        "the old id still reaches the thread"
    );
}

#[test]
fn a_cycle_is_broken_into_one_thread() {
    let dir = tempfile::tempdir().unwrap();
    let a = mail("a@x", 9, "In-Reply-To: <b@x>\r\n");
    let b = mail("b@x", 10, "In-Reply-To: <a@x>\r\n");
    let own = mail("o@x", 11, "In-Reply-To: <o@x>\r\n");
    for body in [a, b, own] {
        file_message(dir.path(), "INBOX", body, &[]);
    }

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([
            thread("a@x", 2, &["a@x", "b@x"]),
            thread("o@x", 1, &["o@x"]),
        ])
    );
    assert_eq!(thread_rows(dir.path()), (2, 3));

    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    let edges: i64 = conn
        .query_row(
            "SELECT count(*) FROM message WHERE parent IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(edges, 1, "one edge of the two, and no self edge, is kept");
}

#[test]
fn a_deleted_member_leaves_its_thread_consistent() {
    let dir = tempfile::tempdir().unwrap();
    file_message(dir.path(), "INBOX", mail("a@x", 8, ""), &[]);
    let b = mail("b@x", 9, "In-Reply-To: <a@x>\r\n");
    file_message(dir.path(), "INBOX", b, &[]);
    let c = mail("c@x", 10, "In-Reply-To: <b@x>\r\n");
    file_message(dir.path(), "INBOX", c, &[]);
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("a@x", 3, &["a@x", "b@x", "c@x"])])
    );

    delete_message(dir.path(), "a@x");
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("b@x", 2, &["b@x", "c@x"])]),
        "the earliest present member names it"
    );
    assert_eq!(thread_rows(dir.path()), (1, 3), "b still names a");

    delete_message(dir.path(), "b@x");
    assert_eq!(
        threads(&mut index),
        BTreeSet::from([thread("c@x", 1, &["c@x"])])
    );
    assert_eq!(
        thread_rows(dir.path()),
        (1, 2),
        "b stays as c's parent, a goes, named by nobody"
    );
}

/// The flags the store holds for the item `seq` in `collection`.
fn store_flags(dir: &Path, collection: &str, seq: i64) -> Vec<String> {
    PimdirStore::open(dir)
        .unwrap()
        .get_item(collection, seq)
        .unwrap()
        .unwrap()
        .flags
        .known()
        .unwrap()
        .iter()
        .cloned()
        .collect()
}

/// One message filed in `INBOX` and `Archive`, another in `INBOX`, the
/// index refreshed; the first one's seq.
fn tag_store(dir: &Path) -> (PimdirIndex, i64) {
    let alpha = || mail("alpha@x", 9, "");
    file_message(dir, "INBOX", alpha(), &["\\Seen"]);
    file_message(dir, "Archive", alpha(), &[]);
    file_message(dir, "INBOX", mail("beta@x", 10, ""), &[]);

    let mut index = PimdirIndex::open(dir).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let seq = hits(&index, "id:alpha@x")[0];
    (index, seq)
}

#[test]
fn a_tag_stages_one_action_per_placement_and_a_drain_applies_it() {
    let dir = tempfile::tempdir().unwrap();
    let (index, seq) = tag_store(dir.path());
    let query = PimdirQuery::parse("subject:alpha").unwrap();
    let clock = PimdirSearchClock::default();

    let plan = index
        .tag(
            &query,
            &["flagged".into(), "work".into()],
            &["read".into()],
            None,
            &clock,
        )
        .unwrap();
    assert_eq!(plan.hits.len(), 1, "one hit for the message in two folders");
    let next: Vec<_> = plan.hits[0]
        .placements
        .iter()
        .map(|placement| {
            (
                placement.collection.as_str(),
                placement.next.clone().unwrap(),
            )
        })
        .collect();
    let want: BTreeSet<String> = ["\\Flagged", "work"].map(String::from).into();
    assert_eq!(next, [("Archive", want.clone()), ("INBOX", want.clone())]);

    let mut producer = PimdirProducer::open(dir.path(), "test").unwrap();
    let actions = plan.stage(&mut producer).unwrap();
    assert_eq!(actions.len(), 2, "one set-flags per placement");
    assert!(
        actions.iter().all(|action| action.source == "local"),
        "the only source syncing each collection"
    );
    assert_eq!(
        store_flags(dir.path(), "INBOX", seq),
        ["\\Seen"],
        "staged only"
    );
    drop(producer);

    PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap()
        .drain()
        .unwrap();
    for collection in ["INBOX", "Archive"] {
        assert_eq!(
            store_flags(dir.path(), collection, seq),
            ["\\Flagged", "work"]
        );
    }

    let again = index
        .tag(&query, &["work".into()], &[], None, &clock)
        .unwrap();
    let mut producer = PimdirProducer::open(dir.path(), "test").unwrap();
    assert!(
        again.stage(&mut producer).unwrap().is_empty(),
        "a placement the change leaves as it is stages nothing"
    );
}

#[test]
fn a_tag_refuses_a_change_naming_no_flag() {
    let dir = tempfile::tempdir().unwrap();
    let (index, _) = tag_store(dir.path());
    let query = PimdirQuery::parse("alpha").unwrap();
    let clock = PimdirSearchClock::default();
    let refusal = |add: &[&str], remove: &[&str]| {
        let add: Vec<String> = add.iter().map(|flag| flag.to_string()).collect();
        let remove: Vec<String> = remove.iter().map(|flag| flag.to_string()).collect();
        match index.tag(&query, &add, &remove, None, &clock) {
            Err(PimdirError::Tag(err)) => err,
            other => panic!("{add:?} {remove:?}: refused, got {other:?}"),
        }
    };

    assert_eq!(refusal(&[], &[]), PimdirSearchTagError::Empty);
    assert_eq!(
        refusal(&["unread"], &[]),
        PimdirSearchTagError::NotAFlag("unread".into())
    );
    assert_eq!(
        refusal(&["read"], &["\\Seen"]),
        PimdirSearchTagError::Both("\\Seen".into())
    );
}

#[test]
fn a_thread_answers_its_members_from_any_of_them() {
    let dir = tempfile::tempdir().unwrap();
    file_message(dir.path(), "INBOX", mail("p@x", 9, ""), &[]);
    let reply = mail("c@x", 10, "In-Reply-To: <p@x>\r\n");
    file_message(dir.path(), "INBOX", reply, &[]);
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();
    store
        .ensure_collection("Files", "application/octet-stream")
        .unwrap();
    let file = PimdirFileSummary {
        name: "notes.txt".into(),
        media_type: None,
        size: None,
        part: None,
    };
    store
        .put_file("Files", &PimdirLinkId("notes".into()), &file)
        .unwrap();
    drop(store);

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let seq = |id: &str| hits(&index, &format!("id:{id}"))[0];
    let (root, child, notes) = (seq("p@x"), seq("c@x"), seq("notes"));

    for from in [child, root] {
        let thread = index.thread(None, from).unwrap().unwrap();
        let members: Vec<i64> = thread.hits.iter().map(|hit| hit.seq).collect();
        assert_eq!(
            (thread.thread.as_deref(), thread.count, members),
            (Some("p@x"), 2, vec![root, child]),
            "from {from}: oldest first"
        );
        assert_eq!(
            (thread.first.as_deref(), thread.last.as_deref()),
            (Some("2026-08-01T09:00:00Z"), Some("2026-08-01T10:00:00Z"))
        );
    }

    let alone = index.thread(None, notes).unwrap().unwrap();
    let members: Vec<i64> = alone.hits.iter().map(|hit| hit.seq).collect();
    assert_eq!((alone.thread, alone.count, members), (None, 1, vec![notes]));
    assert!(index.thread(Some("other"), root).unwrap().is_none());
}

/// Files a body into a collection of `kind` as `source`.
fn file_as(dir: &Path, source: &str, collection: &str, kind: &str, body: Vec<u8>) {
    let mut store = PimdirStore::open(dir).unwrap().for_source(source).unwrap();
    store.ensure_collection(collection, kind).unwrap();
    let derived = summary::derive(kind, &body).unwrap();
    let hash = store.hash(&body);
    store
        .write(vec![
            PimdirWriteOp::StoreObject {
                object: PimdirObject {
                    hash: hash.clone(),
                    size: body.len(),
                },
                body: Some(body),
            },
            PimdirWriteOp::UpsertPlacement(placement(
                collection,
                derived.link_id.as_str(),
                derived.link_id.as_str(),
                Some(hash),
                derived.summary.unwrap(),
                derived.sort_key.as_str(),
                PimdirFlags::Known(BTreeSet::new()),
            )),
        ])
        .unwrap();
}

/// Declares `source` supporting every capability of `names` in full.
fn declare(dir: &Path, source: &str, names: &[&str]) {
    let capabilities: Vec<PimdirCapability> = names
        .iter()
        .map(|name| PimdirCapability {
            collection: None,
            name: name.to_string(),
            support: PimdirSupport::Full,
            detail: None,
        })
        .collect();
    PimdirStore::open(dir)
        .unwrap()
        .declare(source, &capabilities)
        .unwrap();
}

#[test]
fn a_tag_says_which_placements_reach_their_server() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    file_as(dir, "imap", "INBOX", "message/rfc822", mail("a@x", 9, ""));
    file_as(dir, "pop", "Local", "message/rfc822", mail("b@x", 10, ""));
    let event = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//x//EN\r\nBEGIN:VEVENT\r\n\
                 UID:standup@x\r\nDTSTAMP:20260801T000000Z\r\nDTSTART:20260801T090000Z\r\n\
                 SUMMARY:Standup\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    file_as(dir, "caldav", "Calendar", "text/calendar", event.into());
    declare(dir, "imap", capability::MAIL);
    declare(dir, "pop", &[capability::MAIL_FLAGS_SEEN]);

    let mut index = PimdirIndex::open(dir).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let query = PimdirQuery::parse("kind:mail or kind:event").unwrap();
    let plan = index
        .tag(
            &query,
            &["work".into()],
            &[],
            None,
            &PimdirSearchClock::default(),
        )
        .unwrap();
    let reach = |plan: &PimdirSearchTagPlan| -> BTreeMap<String, (bool, Vec<String>)> {
        plan.hits
            .iter()
            .flat_map(|hit| &hit.placements)
            .map(|placement| {
                (
                    placement.collection.clone(),
                    (placement.syncs, placement.missing.clone()),
                )
            })
            .collect()
    };
    assert_eq!(
        reach(&plan),
        BTreeMap::from([
            ("Calendar".into(), (false, vec![])),
            ("INBOX".into(), (true, vec![])),
            (
                "Local".into(),
                (false, vec![capability::MAIL_FLAGS_KEYWORDS.to_string()])
            ),
        ]),
        "flags reach a server for mail alone, from a source declaring them"
    );

    let mut producer = PimdirProducer::open(dir, "test").unwrap();
    let staged: BTreeSet<String> = plan
        .stage(&mut producer)
        .unwrap()
        .into_iter()
        .map(|action| action.collection)
        .collect();
    assert_eq!(
        staged,
        BTreeSet::from(["Calendar".into(), "INBOX".into()]),
        "nothing for the source lacking the capability, the others staged"
    );
    drop(producer);
    PimdirStore::open(dir)
        .unwrap()
        .for_source("imap")
        .unwrap()
        .drain()
        .unwrap();
    let inbox = hits(&index, "id:a@x")[0];
    assert_eq!(store_flags(dir, "INBOX", inbox), ["work"]);
    let local = hits(&index, "id:b@x")[0];
    assert!(store_flags(dir, "Local", local).is_empty());

    // NOTE: a declaration changed between the plan and the stage: the
    // gate refuses at the stage, and the queue stays as it was.
    declare(dir, "pop", capability::MAIL);
    let plan = index
        .tag(
            &PimdirQuery::parse("id:b@x").unwrap(),
            &["late".into()],
            &[],
            None,
            &PimdirSearchClock::default(),
        )
        .unwrap();
    assert!(plan.hits[0].placements[0].missing.is_empty());
    declare(dir, "pop", &[capability::MAIL_FLAGS_SEEN]);
    let mut producer = PimdirProducer::open(dir, "test").unwrap();
    match plan.stage(&mut producer) {
        Err(PimdirError::Unsupported(refusal)) => assert_eq!(
            (refusal.source.as_str(), refusal.capability.as_str()),
            ("pop", capability::MAIL_FLAGS_KEYWORDS)
        ),
        other => panic!("the gate refuses the keyword on pop, got {other:?}"),
    }
    assert!(producer.pending_actions("Local").unwrap().is_empty());
}

/// A query client never builds, rebuilds nor refreshes the index (SEARCH
/// §3): a missing or outdated index is a coded error naming the indexer,
/// and an answer says how far the index lags the store.
#[test]
fn a_query_open_neither_builds_rebuilds_nor_refreshes() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );

    let Err(err) = PimdirIndex::open_query(dir.path()) else {
        panic!("a missing index opens for queries");
    };
    assert_eq!(err.code(), "index-missing");
    assert!(!dir.path().join("index.db").exists(), "nothing created");

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    drop(index);

    let mut query = PimdirIndex::open_query(dir.path()).unwrap();
    assert_eq!(hits(&query, "alpha").len(), 1);
    let Err(err) = query.refresh(&PimdirIndexRefreshOptions::default()) else {
        panic!("a query handle refreshed");
    };
    assert_eq!(err.code(), "index-query-only");

    file_message(
        dir.path(),
        "INBOX",
        message("b@x", "Beta", "second body"),
        &[],
    );
    let answer = query
        .count(
            &PimdirQuery::parse("beta").unwrap(),
            &PimdirSearchClock::default(),
        )
        .unwrap();
    assert_eq!(answer.count, 0, "the index answers as it stands");
    assert!(answer.coverage.local.behind > 0, "and says it is behind");
    assert!(!answer.coverage.is_complete());
    drop(query);

    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    conn.execute("UPDATE index_meta SET tokenizer = 'porter'", [])
        .unwrap();
    drop(conn);
    let Err(err) = PimdirIndex::open_query(dir.path()) else {
        panic!("an outdated index opens for queries");
    };
    assert_eq!(err.code(), "index-outdated");
    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    let tokenizer: String = conn
        .query_row("SELECT tokenizer FROM index_meta", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tokenizer, "porter", "nothing rebuilt");
}

/// An index an earlier draft built is told by its shape (SEARCH §2): one
/// whose tables, indexes or triggers differ from the schema's is rebuilt
/// by the indexer and refused by a query client, while a table of another
/// implementation's beside them, and FTS5's own, change nothing.
#[test]
fn an_index_of_another_schema_text_is_rebuilt_never_queried() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    drop(index);

    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    conn.execute("CREATE TABLE another_indexer (x INTEGER)", [])
        .unwrap();
    drop(conn);
    let index = PimdirIndex::open_query(dir.path()).unwrap();
    assert_eq!(hits(&index, "alpha").len(), 1, "another table is left out");
    drop(index);

    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    conn.execute("DROP INDEX placement_by_link", []).unwrap();
    drop(conn);
    let Err(err) = PimdirIndex::open_query(dir.path()) else {
        panic!("an index of another shape opens for queries");
    };
    assert_eq!(err.code(), "index-outdated");

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(index.cursor().unwrap(), 0, "rebuilt, not migrated");
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    drop(index);
    let index = PimdirIndex::open_query(dir.path()).unwrap();
    assert_eq!(hits(&index, "alpha").len(), 1);
}

/// A collection's name is a label, never an address (STORAGE §14):
/// An index.db built and refreshed over one message, its handle closed.
fn indexed(dir: &Path) {
    file_message(dir, "INBOX", message("a@x", "Alpha", "first body"), &[]);
    let mut index = PimdirIndex::open(dir).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
}

/// Runs `sql` on index.db as another program would.
fn alter_index(dir: &Path, sql: &str) {
    rusqlite::Connection::open(dir.join("index.db"))
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

/// One `index_meta` column of index.db.
fn index_meta(dir: &Path, column: &str) -> rusqlite::types::Value {
    rusqlite::Connection::open(dir.join("index.db"))
        .unwrap()
        .query_row(&format!("SELECT {column} FROM index_meta"), [], |r| {
            r.get(0)
        })
        .unwrap()
}

/// An index of another shape, of a later version or holding no
/// `index_meta` is refused by the indexer and by a query client, naming
/// what it holds, and left byte for byte as it was (SEARCH §2): a person
/// deleting index.db hands the store to this indexer.
#[test]
fn an_index_of_another_shape_or_a_later_version_is_refused_and_left_as_it_is() {
    for (altered, version, shape) in [
        (
            "UPDATE index_meta SET shape = 'fts4'",
            Some("search-v1"),
            Some("fts4"),
        ),
        (
            "UPDATE index_meta SET format_version = 'search-v2'",
            Some("search-v2"),
            Some("canonical"),
        ),
        (
            "UPDATE index_meta SET format_version = 'search-v01'",
            Some("search-v01"),
            Some("canonical"),
        ),
        ("DROP TABLE index_meta", None, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        indexed(dir.path());
        alter_index(dir.path(), altered);
        let bytes = fs::read(dir.path().join("index.db")).unwrap();

        for refused in [
            PimdirIndex::open(dir.path()).err(),
            PimdirIndex::open_query(dir.path()).err(),
        ] {
            let Some(PimdirError::IndexVersion {
                version: found,
                shape: named,
                ..
            }) = refused
            else {
                panic!("{altered}: refused as index-version, got {refused:?}");
            };
            assert_eq!(
                (found.as_deref(), named.as_deref()),
                (version, shape),
                "{altered}"
            );
        }
        assert_eq!(
            fs::read(dir.path().join("index.db")).unwrap(),
            bytes,
            "{altered}: nothing rebuilt, written nor deleted"
        );
        let wal = fs::metadata(dir.path().join("index.db-wal")).map_or(0, |wal| wal.len());
        assert_eq!(wal, 0, "{altered}: no frame written");
    }
}

/// An index of this shape at an earlier version, or naming none, is
/// rebuilt by the indexer and refused by a query client (SEARCH §2).
#[test]
fn an_index_of_an_earlier_version_is_rebuilt_never_queried() {
    for altered in [
        "UPDATE index_meta SET format_version = 'search-draft-07'",
        "UPDATE index_meta SET format_version = 'search-draft-09'",
        "UPDATE index_meta SET format_version = 'search-draft-10'",
        "UPDATE index_meta SET format_version = 'search-draft-11'",
        "UPDATE index_meta SET format_version = 'search-draft-12'",
        "UPDATE index_meta SET format_version = 'search-draft-13'",
        "UPDATE index_meta SET format_version = 'search-draft-14'",
        "UPDATE index_meta SET format_version = 'search-draft-15'",
        "UPDATE index_meta SET format_version = 'search-draft-16'",
        "UPDATE index_meta SET format_version = 'search-draft-17'",
        "UPDATE index_meta SET format_version = 'search-draft-18'",
        "UPDATE index_meta SET format_version = 'search-draft-19'",
        "UPDATE index_meta SET format_version = 'search-draft-20'",
        "ALTER TABLE index_meta DROP COLUMN format_version",
    ] {
        let dir = tempfile::tempdir().unwrap();
        indexed(dir.path());
        alter_index(dir.path(), altered);

        let Err(err) = PimdirIndex::open_query(dir.path()) else {
            panic!("{altered}: an earlier index opens for queries");
        };
        assert_eq!(err.code(), "index-version", "{altered}");

        let index = PimdirIndex::open(dir.path()).unwrap();
        assert_eq!(index.cursor().unwrap(), 0, "{altered}: rebuilt");
        drop(index);
        assert_eq!(
            index_meta(dir.path(), "format_version"),
            rusqlite::types::Value::Text("search-v1".into()),
            "{altered}"
        );
    }
}

/// An index built from another store, another copy of it, or holding a
/// cursor above the store's last stamp is rebuilt by the indexer, when it
/// opens it and when a refresh finds the store restored under it, and
/// refused by a query client (SEARCH §2, §4).
#[test]
fn an_index_built_from_another_store_or_copy_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    indexed(dir.path());
    let store_id = index_meta(dir.path(), "store_id");

    for altered in [
        "UPDATE index_meta SET store_id = 'another'",
        "UPDATE index_meta SET store_incarnation = store_incarnation + 1",
        "UPDATE index_meta SET store_change = store_change + 1",
    ] {
        alter_index(dir.path(), altered);
        let Err(err) = PimdirIndex::open_query(dir.path()) else {
            panic!("{altered}: opens for queries");
        };
        assert_eq!(err.code(), "index-outdated", "{altered}");

        let mut index = PimdirIndex::open(dir.path()).unwrap();
        assert_eq!(index.cursor().unwrap(), 0, "{altered}: rebuilt");
        assert!(
            index
                .refresh(&PimdirIndexRefreshOptions::default())
                .unwrap()
                .is_current()
        );
        assert_eq!(index_meta(dir.path(), "store_id"), store_id, "{altered}");
    }

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let incarnation = PimdirStore::open(dir.path())
        .unwrap()
        .raise_incarnation(None)
        .unwrap();
    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(report.folded, 1, "the restored store folded again whole");
    assert_eq!(
        index_meta(dir.path(), "store_incarnation"),
        rusqlite::types::Value::Integer(incarnation)
    );
    assert_eq!(hits(&index, "alpha").len(), 1);
}

/// An index standing under another revision of SEARCH §6, or under
/// another indexer's own extraction, is answered from by a query client
/// and rebuilt by the indexer, which extracts every body and expands every
/// calendar item again and records its own revisions (SEARCH §2).
#[test]
fn an_index_under_another_extraction_is_rebuilt_and_every_body_indexed_again() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    file_message(dir, "INBOX", message("a@x", "Alpha", "zanzibar body"), &[]);
    file_message(dir, "INBOX", message("b@x", "Beta", "second body"), &[]);
    file_message(dir, "Archive", message("c@x", "Gamma", "third body"), &[]);
    let event = b"BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//x//EN\r\nBEGIN:VEVENT\r\n\
        UID:e@x\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:20260801T120000Z\r\nDURATION:PT1H\r\n\
        SUMMARY:Delta\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    file_as(dir, "local", "Calendar", "text/calendar", event.to_vec());

    let options = PimdirIndexRefreshOptions {
        now: Some(unix("2026-08-20T00:00:00Z")),
        ..Default::default()
    };
    let mut index = PimdirIndex::open(dir).unwrap();
    let first = index.refresh(&options).unwrap();
    assert_eq!((first.indexed, first.expanded), (4, 1));
    drop(index);

    let recorded = |dir: &Path| (index_meta(dir, "extraction"), index_meta(dir, "extractor"));
    let own = (
        rusqlite::types::Value::Integer(extract::EXTRACTION),
        rusqlite::types::Value::Text(extract::EXTRACTOR.into()),
    );
    assert_eq!(recorded(dir), own, "init_index_meta records both");

    for restated in ["extractor = 'another 7'", "extraction = 2"] {
        alter_index(dir, &format!("UPDATE index_meta SET {restated}"));
        assert_ne!(recorded(dir), own);

        let query = PimdirIndex::open_query(dir).unwrap();
        let answer = query
            .search(
                &PimdirQuery::parse("zanzibar").unwrap(),
                &PimdirSearchOptions::default(),
            )
            .unwrap();
        assert_eq!(answer.hits.len(), 1, "{restated}: a query client answers");
        assert_eq!(
            answer.hits[0].snippet.as_deref(),
            Some("zanzibar body"),
            "{restated}: a snippet cut from its own chunks"
        );
        assert_ne!(recorded(dir), own, "{restated}: and writes nothing");
        drop(query);

        let mut index = PimdirIndex::open(dir).unwrap();
        assert_eq!(index.cursor().unwrap(), 0, "{restated}: rebuilt");
        let report = index.refresh(&options).unwrap();
        assert_eq!(
            (report.indexed, report.expanded),
            (4, 1),
            "{restated}: every body extracted, the event expanded again"
        );
        assert_eq!(recorded(dir), own, "{restated}: its own recorded");
        assert_eq!(hits(&index, "zanzibar").len(), 1);
    }

    // NOTE: a refresh makes the same check under index.lock.
    let mut index = PimdirIndex::open(dir).unwrap();
    assert_eq!(index.refresh(&options).unwrap().indexed, 0, "at rest");
    alter_index(dir, "UPDATE index_meta SET extractor = 'another 7'");
    let report = index.refresh(&options).unwrap();
    assert_eq!((report.indexed, report.expanded), (4, 1));
    assert_eq!(recorded(dir), own);
    assert_eq!(
        index
            .occurrences_between("2026-08-01T00:00:00Z", "2026-08-02T00:00:00Z")
            .unwrap()
            .len(),
        1
    );
}

/// An index the first batches of draft-10 wrote names the draft and lacks
/// the columns `load_index_meta` reads: it is rebuilt by its schema text,
/// never read (SEARCH §2).
#[test]
fn an_index_of_the_earlier_draft_10_text_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    indexed(dir.path());
    alter_index(
        dir.path(),
        "DROP INDEX object_not_ok; ALTER TABLE index_meta DROP COLUMN extractor;",
    );

    let Err(err) = PimdirIndex::open_query(dir.path()) else {
        panic!("an index of the earlier text opens for queries");
    };
    assert_eq!(err.code(), "index-outdated");

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    assert_eq!(index.cursor().unwrap(), 0, "rebuilt, not migrated");
    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(report.indexed, 1);
    assert_eq!(
        index_meta(dir.path(), "extractor"),
        rusqlite::types::Value::Text(extract::EXTRACTOR.into())
    );
}

/// Coverage counts, per kind among the query's collections, the items
/// holding no body and the placements whose body the index could not
/// read, could not parse or found encrypted, and an answer is complete by
/// what its terms read of them (SEARCH §8.2).
#[test]
fn a_coverage_counts_what_the_index_could_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let sealed = fs::read(spec_dir().join("vectors/fixtures/mail-encrypted.eml")).unwrap();
    file_message(dir, "INBOX", sealed.clone(), &[]);
    file_message(dir, "Archive", sealed, &[]);
    file_message(dir, "Archive", message("a@x", "Alpha", "first body"), &[]);

    // NOTE: a body no header field opens and no blank line ends, which no
    // parser accepts, under a summary a listing gave.
    let garbled = b"no field and no blank line".to_vec();
    let lost = message("l@x", "Lost", "vault body");
    let mut store = PimdirStore::open(dir).unwrap().for_source("local").unwrap();
    let garbled_hash = store.hash(&garbled);
    let lost_hash = store.hash(&lost);
    let row = serde_json::json!({ "message_id": "g@x", "subject": "Garbled" });
    store
        .write(vec![
            PimdirWriteOp::StoreObject {
                object: PimdirObject {
                    hash: garbled_hash.clone(),
                    size: garbled.len(),
                },
                body: Some(garbled),
            },
            PimdirWriteOp::UpsertPlacement(placement(
                "INBOX",
                "g@x",
                "g@x",
                Some(garbled_hash),
                mail_summary(&row, &[]),
                "2026-08-01T12:00:00Z",
                PimdirFlags::default(),
            )),
        ])
        .unwrap();
    drop(store);
    file_message(dir, "INBOX", lost.clone(), &[]);
    let blob = PimdirReader::open(dir)
        .unwrap()
        .blobs()
        .path(&lost_hash)
        .unwrap();
    fs::remove_file(&blob).unwrap();

    let mut index = PimdirIndex::open(dir).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let coverage = |index: &PimdirIndex, query: &str| {
        index
            .count(
                &PimdirQuery::parse(query).unwrap(),
                &PimdirSearchClock::default(),
            )
            .unwrap()
            .coverage
    };
    let mail = |index: &PimdirIndex, query: &str| {
        coverage(index, query)
            .local
            .kinds
            .get("message/rfc822")
            .copied()
            .unwrap_or_default()
    };
    let counts = |missing, unparseable, encrypted| PimdirSearchUnread {
        bodiless: 0,
        missing,
        unparseable,
        encrypted,
    };

    assert_eq!(mail(&index, "is:read"), counts(1, 1, 2), "the whole store");
    assert_eq!(mail(&index, "collection:INBOX is:read"), counts(1, 1, 1));
    assert_eq!(
        mail(&index, "collection:Archive is:read"),
        counts(0, 0, 1),
        "a body filed twice counts once per placement"
    );
    assert_eq!(
        mail(&index, "(collection:Archive) is:read"),
        counts(0, 0, 1),
        "a group that is a conjunct is read through"
    );
    assert_eq!(
        mail(&index, "((collection:Archive) (is:read))"),
        counts(0, 0, 1),
        "at any depth"
    );
    assert_eq!(
        mail(&index, "collection:Archive or is:read"),
        counts(1, 1, 2),
        "a term beside an or rules no collection out"
    );
    assert_eq!(
        mail(&index, "(collection:Archive or is:flagged) is:read"),
        counts(1, 1, 2),
        "nor one in a group holding the or"
    );
    assert_eq!(
        mail(&index, "-collection:Archive is:read"),
        counts(1, 1, 2),
        "nor a negated one"
    );
    assert_eq!(
        mail(&index, "-(collection:Archive) is:read"),
        counts(1, 1, 2),
        "nor one in a negated group"
    );

    let complete = |index: &PimdirIndex, query: &str| coverage(index, query).is_complete();
    assert!(complete(&index, "is:read"), "no term reads a body");
    assert!(
        !complete(&index, "collection:INBOX subject:lost"),
        "a text term reads the bodies the index could not"
    );
    assert!(complete(&index, "collection:Archive subject:roadmap"));
    assert!(complete(&index, "collection:Archive from:a@example.org"));
    assert!(
        !complete(&index, "collection:Archive roadmap"),
        "free text reaches the body an encrypted message hides"
    );
    assert!(!complete(&index, "collection:Archive -attachment:pdf"));
    assert!(
        complete(&index, "collection:INBOX has:phone"),
        "a card's body, where the bodies out of sight are messages'"
    );
    assert!(!complete(&index, "collection:INBOX is:encrypted"));

    // NOTE: the body read at last leaves the count (SEARCH §4).
    fs::write(&blob, &lost).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(mail(&index, "is:read"), counts(0, 1, 2));

    // NOTE: an answer behind the store is never complete, one call
    // saying so.
    assert!(complete(&index, "collection:Archive subject:roadmap"));
    file_message(dir, "Elsewhere", message("z@x", "Zeta", "late body"), &[]);
    let behind = coverage(&index, "collection:Archive subject:roadmap");
    assert_eq!(behind.local.unindexed, 0, "nothing of its collections");
    assert!(behind.local.behind > 0);
    assert!(!behind.is_complete(), "the lag is store-wide");
}

/// A mailbox listed and not yet fetched answers complete to a query none
/// of whose terms reads a message's body, the store answering such a term
/// whole (SEARCH §8.2): a `bodiless` item counts against an answer only
/// while a term reads a body of its kind, as a `missing` one does, and
/// against `has:attachment`, its mark being a guess until its body is
/// read.
#[test]
fn a_message_held_without_its_body_counts_only_against_what_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let row = serde_json::json!({
        "message_id": "m@x",
        "subject": "Listed",
        "sender": "ann@example.org",
        "date": "2026-08-01T12:00:00Z",
        "attachment": 0,
    });
    let from = serde_json::json!({ "role": "from", "address": "ann@example.org", "name": "Ann" });
    let mut store = PimdirStore::open(dir).unwrap().for_source("local").unwrap();
    store.ensure_collection("INBOX", "message/rfc822").unwrap();
    store
        .write(vec![PimdirWriteOp::UpsertPlacement(placement(
            "INBOX",
            "1",
            "m@x",
            None,
            mail_summary(&row, &[from]),
            "2026-08-01T12:00:00Z",
            PimdirFlags::default(),
        ))])
        .unwrap();
    drop(store);

    let mut index = PimdirIndex::open(dir).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let coverage = |query: &str| {
        let query = PimdirQuery::parse(query).unwrap();
        let clock = PimdirSearchClock::default();
        index.count(&query, &clock).unwrap().coverage
    };
    assert_eq!(
        coverage("is:unread").local.kinds["message/rfc822"].bodiless,
        1,
        "counted whatever the query"
    );

    for query in [
        "is:unread",
        "-is:flagged",
        "tag:todo",
        "date:2026-08",
        "from:ann@example.org",
        "kind:mail has:phone",
        "id:m@x",
    ] {
        assert!(coverage(query).is_complete(), "{query}: reads no message");
    }
    for query in [
        "listed",
        "subject:listed",
        "from:ann",
        "-body:x",
        "has:attachment",
        "-has:attachment",
        "thread:m@x",
        "is:encrypted",
    ] {
        assert!(!coverage(query).is_complete(), "{query}: its body may tell");
    }
    assert_eq!(hits(&index, "is:unread").len(), 1, "a hit itself");
}

/// Floating times are read in the zone the indexer states, `UTC` unless
/// it states another, which re-expands every live calendar item once and
/// is recorded (SEARCH §7); a zone the IANA database does not name is
/// refused before anything is read.
#[test]
fn another_floating_zone_re_expands_every_calendar_item() {
    let dir = tempfile::tempdir().unwrap();
    let event = |uid: &str, start: &str| {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//x//EN\r\nBEGIN:VEVENT\r\n\
             UID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:{start}\r\nDURATION:PT1H\r\n\
             SUMMARY:{uid}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )
        .into_bytes()
    };
    let calendar = "text/calendar";
    file_as(
        dir.path(),
        "local",
        "Calendar",
        calendar,
        event("floating", "20260801T090000"),
    );
    file_as(
        dir.path(),
        "local",
        "Calendar",
        calendar,
        event("utc", "20260801T120000Z"),
    );

    let now = unix("2026-08-20T00:00:00Z");
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let mut refresh = |zone: &str| {
        index.refresh(&PimdirIndexRefreshOptions {
            now: Some(now),
            floating_zone: zone.into(),
            ..Default::default()
        })
    };
    let starts = |dir: &Path| -> Vec<String> {
        PimdirIndex::open_query(dir)
            .unwrap()
            .occurrences_between("2026-08-01T00:00:00Z", "2026-08-02T00:00:00Z")
            .unwrap()
            .into_iter()
            .map(|occurrence| occurrence.start)
            .collect()
    };

    assert_eq!(refresh("UTC").unwrap().expanded, 2);
    assert_eq!(
        starts(dir.path()),
        ["2026-08-01T09:00:00Z", "2026-08-01T12:00:00Z"]
    );
    assert_eq!(refresh("UTC").unwrap().expanded, 0, "nothing moved");

    assert_eq!(refresh("Europe/Paris").unwrap().expanded, 2);
    assert_eq!(
        starts(dir.path()),
        ["2026-08-01T07:00:00Z", "2026-08-01T12:00:00Z"]
    );
    assert_eq!(
        index_meta(dir.path(), "floating_zone"),
        rusqlite::types::Value::Text("Europe/Paris".into())
    );
    assert_eq!(
        refresh("Europe/Paris").unwrap().expanded,
        0,
        "recorded once"
    );

    let Err(err) = refresh("Mars/Olympus") else {
        panic!("an unknown zone refreshed");
    };
    assert_eq!(err.code(), "index-zone-unknown");
    assert_eq!(
        refresh("UTC").unwrap().expanded,
        2,
        "UTC is another zone again"
    );
    assert_eq!(
        starts(dir.path()),
        ["2026-08-01T09:00:00Z", "2026-08-01T12:00:00Z"]
    );
}

/// A re-expansion that cannot read an item's body keeps the occurrences
/// the item has and records it missing, for as long as the body stays
/// unread; the pass that reads it again expands it under the zone in
/// force, though the index holds that body already, and forgets the
/// record (SEARCH §4, §7).
#[test]
fn a_re_expansion_keeps_the_occurrences_of_an_unread_body() {
    let dir = tempfile::tempdir().unwrap();
    let body = b"BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//x//EN\r\nBEGIN:VEVENT\r\n\
        UID:floating\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:20260801T090000\r\n\
        DURATION:PT1H\r\nSUMMARY:floating\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        .to_vec();
    file_as(
        dir.path(),
        "local",
        "Calendar",
        "text/calendar",
        body.clone(),
    );
    let reader = io_pimdir::client::reader::PimdirReader::open(dir.path()).unwrap();
    let blob = reader.blobs().path(&reader.blobs().hash(&body)).unwrap();
    drop(reader);

    let now = unix("2026-08-20T00:00:00Z");
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let mut refresh = |zone: &str| {
        index
            .refresh(&PimdirIndexRefreshOptions {
                now: Some(now),
                floating_zone: zone.into(),
                ..Default::default()
            })
            .unwrap()
    };
    let starts = |dir: &Path| -> Vec<String> {
        PimdirIndex::open_query(dir)
            .unwrap()
            .occurrences_between("2026-08-01T00:00:00Z", "2026-08-02T00:00:00Z")
            .unwrap()
            .into_iter()
            .map(|occurrence| occurrence.start)
            .collect()
    };
    let missing = |dir: &Path| -> i64 {
        rusqlite::Connection::open(dir.join("index.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM missing", [], |r| r.get(0))
            .unwrap()
    };

    assert_eq!(refresh("UTC").expanded, 1);
    assert_eq!(starts(dir.path()), ["2026-08-01T09:00:00Z"]);
    assert_eq!(missing(dir.path()), 0);

    fs::remove_file(&blob).unwrap();
    for pass in ["the re-expansion", "the next pass"] {
        assert_eq!(refresh("Europe/Paris").expanded, 0, "{pass}");
        assert_eq!(starts(dir.path()), ["2026-08-01T09:00:00Z"], "{pass}");
        assert_eq!(missing(dir.path()), 1, "{pass}");
    }

    fs::write(&blob, &body).unwrap();
    let report = refresh("Europe/Paris");
    assert_eq!(
        (report.folded, report.indexed, report.expanded),
        (0, 0, 1),
        "expanded from the body the index already holds"
    );
    assert_eq!(starts(dir.path()), ["2026-08-01T07:00:00Z"]);
    assert_eq!(missing(dir.path()), 0);
}

/// The same over a rolled horizon (SEARCH §4, §7): a series whose body
/// cannot be read when the roll expands it keeps the occurrences of the
/// horizon it was read under and stays recorded, the new horizon recorded
/// for every other item; the pass reading its body expands it, though the
/// horizon no longer moves.
#[test]
fn a_roll_keeps_the_occurrences_of_an_unread_series() {
    let dir = tempfile::tempdir().unwrap();
    let body = b"BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//x//EN\r\nBEGIN:VEVENT\r\n\
        UID:yearly\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:20260105T090000Z\r\n\
        DURATION:PT1H\r\nRRULE:FREQ=YEARLY\r\nSUMMARY:yearly\r\nEND:VEVENT\r\n\
        END:VCALENDAR\r\n"
        .to_vec();
    file_as(
        dir.path(),
        "local",
        "Calendar",
        "text/calendar",
        body.clone(),
    );
    let reader = PimdirReader::open(dir.path()).unwrap();
    let blob = reader.blobs().path(&reader.blobs().hash(&body)).unwrap();
    drop(reader);

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let mut refresh = |now: &str| {
        index
            .refresh(&PimdirIndexRefreshOptions {
                now: Some(unix(now)),
                ..Default::default()
            })
            .unwrap()
    };
    let starts = |dir: &Path| -> Vec<String> {
        PimdirIndex::open_query(dir)
            .unwrap()
            .occurrences_between("2026-01-01T00:00:00Z", "2030-01-01T00:00:00Z")
            .unwrap()
            .into_iter()
            .map(|occurrence| occurrence.start)
            .collect()
    };
    let missing = |dir: &Path| -> i64 {
        rusqlite::Connection::open(dir.join("index.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM missing", [], |r| r.get(0))
            .unwrap()
    };
    let read = [
        "2026-01-05T09:00:00Z",
        "2027-01-05T09:00:00Z",
        "2028-01-05T09:00:00Z",
    ];

    assert_eq!(refresh("2026-08-20T00:00:00Z").expanded, 1);
    assert_eq!(starts(dir.path()), read);

    fs::remove_file(&blob).unwrap();
    for pass in ["the roll", "the next pass"] {
        assert_eq!(refresh("2027-09-24T00:00:00Z").expanded, 0, "{pass}");
        assert_eq!(starts(dir.path()), read, "{pass}: kept, never none");
        assert_eq!(missing(dir.path()), 1, "{pass}");
    }
    assert_eq!(
        index_meta(dir.path(), "horizon_start"),
        rusqlite::types::Value::Text("2026-09-24T00:00:00Z".into()),
        "the new horizon stands for every item but the one recorded"
    );

    fs::write(&blob, &body).unwrap();
    let report = refresh("2027-09-24T00:00:00Z");
    assert_eq!(
        (report.folded, report.indexed, report.expanded),
        (0, 0, 1),
        "expanded though the horizon did not move"
    );
    assert_eq!(
        starts(dir.path()),
        [
            "2027-01-05T09:00:00Z",
            "2028-01-05T09:00:00Z",
            "2029-01-05T09:00:00Z"
        ]
    );
    assert_eq!(missing(dir.path()), 0);
}

#[test]
fn a_query_reads_the_index_zone_and_refuses_an_unknown_one() {
    let dir = tempfile::tempdir().unwrap();
    file_message(dir.path(), "INBOX", message("a@x", "Hello", "Text"), &[]);
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let query = PimdirIndex::open_query(dir.path()).unwrap();
    assert_eq!(query.floating_zone().unwrap(), "UTC");

    index
        .refresh(&PimdirIndexRefreshOptions {
            floating_zone: "Europe/Paris".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(query.floating_zone().unwrap(), "Europe/Paris");

    let clock = PimdirSearchClock {
        now: None,
        zone: Some("Mars/Olympus".into()),
    };
    let today = PimdirQuery::parse("date:today").unwrap();
    let Err(err) = query.count(&today, &clock) else {
        panic!("an unknown zone answered");
    };
    assert_eq!(err.code(), "index-zone-unknown");
    let options = PimdirSearchOptions {
        clock,
        ..Default::default()
    };
    assert!(query.search(&today, &options).is_err());
}

/// A body the blob directory does not hold when the index folds its row is
/// indexed bodiless and recorded; the next pass folds it again though the
/// store stamped nothing, so a body put back under its name is indexed and
/// leaves the record (SEARCH §4).
#[test]
fn a_body_that_could_not_be_read_is_folded_again() {
    let dir = tempfile::tempdir().unwrap();
    let body = message("a@x", "Alpha", "zanzibar body");
    let hash = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap()
        .hash(&body);
    file_message(dir.path(), "INBOX", body.clone(), &[]);
    let blob = io_pimdir::client::reader::PimdirReader::open(dir.path())
        .unwrap()
        .blobs()
        .path(&hash)
        .unwrap();
    fs::remove_file(&blob).unwrap();

    let missing = |dir: &Path| -> i64 {
        rusqlite::Connection::open(dir.join("index.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM missing", [], |r| r.get(0))
            .unwrap()
    };
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(missing(dir.path()), 1);
    assert!(hits(&index, "zanzibar").is_empty());
    assert_eq!(hits(&index, "alpha").len(), 1, "searched by its summary");

    fs::write(&blob, &body).unwrap();
    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(
        (report.folded, report.indexed),
        (0, 1),
        "the store stamped nothing"
    );
    assert_eq!(missing(dir.path()), 0);
    let answer = index
        .search(
            &PimdirQuery::parse("zanzibar").unwrap(),
            &PimdirSearchOptions::default(),
        )
        .unwrap();
    assert_eq!(answer.hits.len(), 1);
    assert_eq!(answer.hits[0].matched, Some(PimdirSearchMatched::Body));
}

/// The `message` rows, then the threads they name, of an index, as text.
type ThreadRows = (Vec<Vec<String>>, Vec<Vec<String>>);

/// The `message` rows index.db holds and the threads they name, then
/// those of an index rebuilt from the store as it stands, the rebuild
/// left in place.
fn thread_rows_and_rebuilt(dir: &Path) -> [ThreadRows; 2] {
    let read = |dir: &Path| {
        let conn = rusqlite::Connection::open(dir.join("index.db")).unwrap();
        let rows = |sql: &str| -> Vec<Vec<String>> {
            let mut stmt = conn.prepare(sql).unwrap();
            let width = stmt.column_count();
            stmt.query_map([], |r| {
                (0..width)
                    .map(|at| {
                        Ok(match r.get::<_, rusqlite::types::Value>(at)? {
                            rusqlite::types::Value::Text(text) => text,
                            rusqlite::types::Value::Integer(int) => int.to_string(),
                            _ => String::from("NULL"),
                        })
                    })
                    .collect()
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        (
            rows("SELECT link_id, thread, parent FROM message ORDER BY link_id"),
            rows("SELECT DISTINCT thread FROM message ORDER BY thread"),
        )
    };

    let refreshed = read(dir);
    for name in ["index.db", "index.db-wal", "index.db-shm"] {
        let _ = fs::remove_file(dir.join(name));
    }
    let mut index = PimdirIndex::open(dir).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    drop(index);
    [refreshed, read(dir)]
}

/// A message whose last placement goes prunes its thread (SEARCH §9): the
/// rows no member holds name no parent, those no row names go, a phantom
/// parent with them, and each set left is re-keyed, so the rows are those
/// a rebuild from the store as it stands writes.
#[test]
fn a_message_that_leaves_prunes_its_thread_as_a_rebuild_would() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        mail("a@x", 8, "In-Reply-To: <p@x>\r\n"),
        &[],
    );
    file_message(
        dir.path(),
        "INBOX",
        mail("b@x", 9, "In-Reply-To: <a@x>\r\n"),
        &[],
    );
    file_message(
        dir.path(),
        "INBOX",
        mail("c@x", 10, "In-Reply-To: <b@x>\r\n"),
        &[],
    );
    file_message(
        dir.path(),
        "INBOX",
        mail("d@x", 11, "In-Reply-To: <a@x>\r\n"),
        &[],
    );
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    drop(index);

    for (gone, messages) in [("b@x", 5), ("a@x", 4)] {
        delete_message(dir.path(), gone);
        let mut index = PimdirIndex::open(dir.path()).unwrap();
        index
            .refresh(&PimdirIndexRefreshOptions::default())
            .unwrap();
        drop(index);

        let [refreshed, rebuilt] = thread_rows_and_rebuilt(dir.path());
        assert_eq!(refreshed, rebuilt, "{gone} left: the rows a rebuild writes");
        assert_eq!(
            refreshed.0.len(),
            messages,
            "{gone} left: {:?}",
            refreshed.0
        );
    }
}

/// A message alone in its thread that leaves takes the thread row with
/// its own (SEARCH §9): no row is left that a rebuild would not write.
#[test]
fn a_lone_message_that_leaves_drops_its_thread_row() {
    let dir = tempfile::tempdir().unwrap();
    file_message(dir.path(), "INBOX", mail("kept@x", 8, ""), &[]);
    file_message(dir.path(), "INBOX", mail("alone@x", 9, ""), &[]);
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();

    delete_message(dir.path(), "alone@x");
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    drop(index);

    let [refreshed, rebuilt] = thread_rows_and_rebuilt(dir.path());
    assert_eq!(refreshed, rebuilt, "the rows a rebuild writes");
    assert_eq!(refreshed.1.len(), 1, "{:?}", refreshed.1);
}

/// `collection:` and `folder:` name an id alone.
#[test]
fn a_collection_term_names_an_id_never_a_display_name() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    PimdirStore::open(dir.path())
        .unwrap()
        .set_collection_name("INBOX", "Archive")
        .unwrap();

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(hits(&index, "collection:INBOX").len(), 1);
    assert_eq!(hits(&index, "collection:Archive"), Vec::<i64>::new());
    assert_eq!(hits(&index, "folder:Archive"), Vec::<i64>::new());
}

/// A rename a deadline-cut pass folded past is still reconciled by the
/// next pass completing (SEARCH §4): the rename counts in the store's
/// purges, which a batch never records, so the purge count alone says the
/// keys moved.
#[test]
fn a_rename_a_cut_pass_went_past_is_reconciled_by_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    file_message(
        dir.path(),
        "INBOX",
        message("b@x", "Beta", "second body"),
        &[],
    );

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    PimdirStore::open(dir.path())
        .unwrap()
        .rename_collection("INBOX", "Mail")
        .unwrap();

    // NOTE: the state a pass cut by its deadline right after the batch
    // folding the restamped items leaves: its cursor at their last stamp,
    // the purge count as the previous pass recorded it, the completing
    // transaction never run (SEARCH §4).
    let head = io_pimdir::client::reader::PimdirReader::open(dir.path())
        .unwrap()
        .change_cursor()
        .unwrap()
        .changed;
    let conn = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    conn.execute("UPDATE index_meta SET store_change = ?1", [head])
        .unwrap();
    drop(conn);

    let report = index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert!(report.reconciled, "the rename is reconciled");
    assert_eq!(report.removed, 2, "the old id's placements go");
}

/// An empty collection's delete draws no stamp and counts in the store's
/// purges (STORAGE §4.5), so the next pass reconciles its keys though no
/// item left, and drops nothing of the collections that stay (SEARCH §4).
#[test]
fn an_empty_collection_s_delete_is_reconciled() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    let mut store = PimdirStore::open(dir.path()).unwrap();
    store.ensure_collection("Empty", "message/rfc822").unwrap();

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let options = PimdirIndexRefreshOptions::default();
    assert!(index.refresh(&options).unwrap().is_current());
    assert!(!index.refresh(&options).unwrap().reconciled, "at rest");

    let before = store.change_cursor().unwrap();
    assert!(store.delete_collection("Empty").unwrap());
    let after = store.change_cursor().unwrap();
    assert_eq!(
        (after.changed, after.purges),
        (before.changed, before.purges + 1),
        "no stamp, one purge"
    );

    let report = index.refresh(&options).unwrap();
    assert!(report.reconciled, "the delete moved the count");
    assert_eq!(report.removed, 0, "nothing of it was indexed");
    assert_eq!(hits(&index, "alpha").len(), 1);
    assert!(!index.refresh(&options).unwrap().reconciled, "recorded");
}

/// A horizon that rolled re-expands every live journal, a recurring one
/// among them, a journal's summary not saying whether it recurs (SEARCH
/// §7); one that did not move expands none.
#[test]
fn a_rolled_horizon_re_expands_a_recurring_journal() {
    let dir = tempfile::tempdir().unwrap();
    let journal = b"BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//x//EN\r\nBEGIN:VJOURNAL\r\n\
        UID:log\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:20260105T090000Z\r\n\
        RRULE:FREQ=YEARLY\r\nSUMMARY:log\r\nEND:VJOURNAL\r\nEND:VCALENDAR\r\n"
        .to_vec();
    file_as(dir.path(), "local", "Journal", "text/calendar", journal);

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let mut refresh = |now: &str| {
        index
            .refresh(&PimdirIndexRefreshOptions {
                now: Some(unix(now)),
                ..Default::default()
            })
            .unwrap()
    };
    let starts = |dir: &Path| -> Vec<String> {
        PimdirIndex::open_query(dir)
            .unwrap()
            .occurrences_between("2026-01-01T00:00:00Z", "2030-01-01T00:00:00Z")
            .unwrap()
            .into_iter()
            .map(|occurrence| occurrence.start)
            .collect()
    };

    // NOTE: the horizon runs a year back and two forward (SEARCH §7).
    assert_eq!(refresh("2026-08-20T00:00:00Z").expanded, 1);
    assert_eq!(
        starts(dir.path()),
        [
            "2026-01-05T09:00:00Z",
            "2027-01-05T09:00:00Z",
            "2028-01-05T09:00:00Z"
        ]
    );
    assert_eq!(refresh("2026-08-20T00:00:00Z").expanded, 0, "nothing moved");

    assert_eq!(refresh("2027-09-24T00:00:00Z").expanded, 1, "rolled");
    assert_eq!(
        starts(dir.path()),
        [
            "2027-01-05T09:00:00Z",
            "2028-01-05T09:00:00Z",
            "2029-01-05T09:00:00Z"
        ]
    );
}

/// A value of digits names the item of that seq and every item whose link
/// id it is (SEARCH §8), a hit set rather than a guess.
#[test]
fn an_id_of_digits_names_the_seq_and_the_link_id() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    file_message(
        dir.path(),
        "INBOX",
        message("777", "Digits", "second body"),
        &[],
    );

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let alpha = hits(&index, "alpha");
    let digits = hits(&index, "subject:digits");
    assert_eq!((alpha.len(), digits.len()), (1, 1));

    assert_eq!(hits(&index, "id:777"), digits, "the link id 777");
    assert_eq!(hits(&index, &format!("id:{}", alpha[0])), alpha, "a seq");
    let mut both = hits(&index, &format!("id:{} or id:777", alpha[0]));
    both.sort();
    assert_eq!(both.len(), 2);
}

/// The refresh coroutine answered over an index held in plain maps, as an
/// owner holding its own database in another language answers it: every
/// request answered from the store and from the maps, every op mapped to
/// them, never through the crate's `PimdirIndex`. The index it leaves must
/// be the one `PimdirIndex` builds, row for row.
mod memory {
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        path::Path,
        pin::pin,
    };

    use io_free::{
        buffer::ReadBufferNone,
        io::Io,
        pump::{Pump, PumpState},
    };
    use io_pimdir::{
        change::{PimdirDropReason, PimdirWriteOp},
        client::{PimdirStore, reader::PimdirReader, search::PimdirIndex},
        codec,
        collection::PimdirCollectionId,
        object::PimdirHash,
        placement::{PimdirHandle, PimdirLinkId},
        search::refresh::{
            PimdirIndexFeedRow, PimdirIndexGone, PimdirIndexGonePlacement, PimdirIndexHeld,
            PimdirIndexHorizon, PimdirIndexKey, PimdirIndexMessage, PimdirIndexMessageRow,
            PimdirIndexMeta, PimdirIndexObject, PimdirIndexOp, PimdirIndexOutput,
            PimdirIndexPlacement, PimdirIndexPresence, PimdirIndexReexpandParams,
            PimdirIndexRefreshParams, PimdirIndexSeam, PimdirIndexSummary, PimdirIndexText,
            PimdirIndexThreadRow, PimdirIndexYield, pimdir_index_refresh,
        },
        sql,
        summary::{PimdirAddress, PimdirAddressRole},
    };
    use rusqlite::{Connection, OptionalExtension, params};

    use crate::{PimdirIndexRefreshOptions, build, file_as, json, message, spec_dir, unix};

    type Key = (String, i64);

    /// An index in maps, and the store it reads.
    struct Memory {
        store: Connection,
        reader: PimdirReader,
        meta: PimdirIndexMeta,
        placements: BTreeMap<Key, (String, Option<String>)>,
        objects: BTreeMap<String, PimdirIndexObject>,
        summary_text: BTreeMap<Key, PimdirIndexText>,
        flags: BTreeMap<Key, BTreeSet<String>>,
        occurrences: BTreeMap<Key, Vec<(String, String)>>,
        cuts: BTreeMap<Key, String>,
        missing: BTreeSet<Key>,
        messages: BTreeMap<String, (String, Option<String>)>,
        threads: BTreeMap<String, (String, String, i64)>,
    }

    impl Memory {
        fn new(dir: &Path) -> Self {
            let store = Connection::open_in_memory().unwrap();
            store
                .execute(
                    "ATTACH DATABASE ?1 AS store",
                    [dir.join("pimdir.db").to_str().unwrap()],
                )
                .unwrap();
            Self {
                store,
                reader: PimdirReader::open(dir).unwrap(),
                meta: PimdirIndexMeta {
                    floating_zone: "UTC".into(),
                    ..Default::default()
                },
                placements: BTreeMap::new(),
                objects: BTreeMap::new(),
                summary_text: BTreeMap::new(),
                flags: BTreeMap::new(),
                occurrences: BTreeMap::new(),
                cuts: BTreeMap::new(),
                missing: BTreeSet::new(),
                messages: BTreeMap::new(),
                threads: BTreeMap::new(),
            }
        }

        /// Folds the whole feed, one run per batch, the placements
        /// recorded missing first, floating times read in `zone`.
        fn refresh(&mut self, now: i64, batch: usize, zone: &str) {
            let mut first = true;
            loop {
                let mut params = PimdirIndexRefreshParams::new(now, batch);
                params.floating_zone = zone.into();
                params.missing = first;
                first = false;
                let run = pin!(pimdir_index_refresh(Io::<PimdirIndexSeam>::new(), params));
                let mut pump = Pump::<PimdirIndexSeam, _, _>::new(run, ReadBufferNone::default());
                let output = loop {
                    match pump.resume() {
                        PumpState::Yielded { request, answer } => {
                            answer.reply(self.answer(request));
                        }
                        PumpState::Complete(output) => break output,
                    }
                };
                if output.exhausted {
                    break;
                }
            }
        }

        fn kind(&self, collection: &str) -> String {
            self.store
                .query_row(
                    "SELECT kind FROM store.collections WHERE id = ?1",
                    [collection],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
                .unwrap_or_default()
        }

        /// A live store item's sort key, `None` once it is gone.
        fn sort_key(&self, (collection, seq): &Key) -> Option<String> {
            self.store
                .query_row(
                    "SELECT sort_key FROM store.items WHERE collection = ?1 AND seq = ?2",
                    params![collection, seq],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
        }

        fn feed(&self, statement: &str, params: impl rusqlite::Params) -> Vec<PimdirIndexFeedRow> {
            let mut stmt = self.store.prepare(statement).unwrap();
            let rows: Vec<PimdirIndexFeedRow> = stmt
                .query_map(params, |r| {
                    Ok(PimdirIndexFeedRow {
                        collection: r.get(0)?,
                        link_id: PimdirLinkId(r.get(1)?),
                        seq: r.get(2)?,
                        object: r.get::<_, Option<String>>(3)?.map(PimdirHash),
                        flags: codec::flags_from_column(r.get::<_, Option<String>>(4)?.as_deref()),
                        deleted: r.get::<_, i64>(5)? != 0,
                        retained: r.get::<_, Option<String>>(6)?.is_some(),
                        kind: r.get(7)?,
                        account: r.get(8)?,
                        changed: r.get(9)?,
                        summary: None,
                    })
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.into_iter()
                .map(|mut row| {
                    if row.needs_summary() {
                        row.summary = Some(self.summary(&row.collection, row.seq));
                    }
                    row
                })
                .collect()
        }

        /// An item's summary through the reader, its address rows read
        /// beside it.
        fn summary(&self, collection: &str, seq: i64) -> PimdirIndexSummary {
            let Some(item) = self.reader.get_item(collection, seq).unwrap() else {
                return PimdirIndexSummary::default();
            };
            let mut stmt = self
                .store
                .prepare(
                    "SELECT a.role, a.value, a.name FROM store.summary_value a \
                     JOIN store.items i ON i.id = a.item \
                     WHERE i.collection = ?1 AND i.link_id = ?2 \
                     AND a.role NOT IN ('in-reply-to', 'category') ORDER BY a.role, a.position",
                )
                .unwrap();
            let addresses = stmt
                .query_map(params![collection, item.link_id.0], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        PimdirAddress {
                            address: r.get(1)?,
                            name: r.get(2)?,
                        },
                    ))
                })
                .unwrap()
                .map(Result::unwrap)
                .filter_map(|(role, address)| Some((PimdirAddressRole::parse(&role)?, address)))
                .collect();
            PimdirIndexSummary {
                summary: item.summary,
                addresses,
            }
        }

        fn held(&self, (collection, seq): &Key) -> Option<PimdirIndexPlacement> {
            let (link_id, hash) = self.placements.get(&(collection.clone(), *seq))?;
            Some(PimdirIndexPlacement {
                collection: collection.clone(),
                seq: *seq,
                link_id: PimdirLinkId(link_id.clone()),
                hash: hash.clone().map(PimdirHash),
            })
        }

        fn message(&self, link_id: &str) -> PimdirIndexMessage {
            let mail: Vec<&Key> = self
                .placements
                .iter()
                .filter(|(key, (link, _))| link == link_id && self.kind(&key.0) == "message/rfc822")
                .map(|(key, _)| key)
                .collect();
            let keys: Vec<String> = mail.iter().filter_map(|key| self.sort_key(key)).collect();
            let dated = keys.iter().filter(|key| !key.is_empty());
            let in_reply_to = self
                .placements
                .iter()
                .filter(|(_, (link, _))| link == link_id)
                .find_map(|((collection, _), _)| {
                    self.store
                        .query_row(
                            "SELECT r.value FROM store.summary_value r \
                             JOIN store.items i ON i.id = r.item \
                             WHERE i.collection = ?1 AND i.link_id = ?2 \
                             AND r.role = 'in-reply-to' ORDER BY r.position LIMIT 1",
                            params![collection, link_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .unwrap()
                });

            PimdirIndexMessage {
                row: self
                    .messages
                    .get(link_id)
                    .map(|(thread, parent)| PimdirIndexMessageRow {
                        thread: thread.clone(),
                        parent: parent.clone(),
                    }),
                children: self
                    .messages
                    .iter()
                    .filter(|(_, (_, parent))| parent.as_deref() == Some(link_id))
                    .map(|(child, _)| child.clone())
                    .collect(),
                presence: (!keys.is_empty()).then(|| PimdirIndexPresence {
                    sort_key: keys.iter().min().cloned().unwrap_or_default(),
                    first: dated.clone().min().cloned(),
                    last: dated.max().cloned(),
                }),
                hash: mail
                    .iter()
                    .find_map(|key| self.placements[*key].1.clone())
                    .map(PimdirHash),
                in_reply_to,
            }
        }

        fn answer(&mut self, request: PimdirIndexYield) -> PimdirIndexOutput<'static> {
            match request {
                PimdirIndexYield::Meta(()) => {
                    let mut meta = self.meta.clone();
                    (meta.head, meta.purges) = self
                        .store
                        .query_row(
                            "SELECT next_change - 1, purges FROM store.store_meta WHERE id = 1",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap();
                    PimdirIndexOutput::Meta(meta)
                }
                PimdirIndexYield::Reexpand(PimdirIndexReexpandParams {
                    old,
                    new,
                    tzdb_version,
                    floating_zone,
                }) => {
                    let every = tzdb_version != self.meta.tzdb_version
                        || floating_zone != self.meta.floating_zone;
                    let mut stmt = self
                        .store
                        .prepare(
                            "SELECT i.collection, i.seq, i.sort_key, \
                                    s.recurring, s.until \
                             FROM store.items i JOIN store.collections c ON c.id = i.collection \
                             LEFT JOIN store.summary s \
                               ON s.item = i.id \
                             WHERE c.kind = 'text/calendar' AND i.deleted = 0",
                        )
                        .unwrap();
                    let old_end = old.end[..10].replace('-', "");
                    let keys = stmt
                        .query_map([], |r| {
                            Ok((
                                PimdirIndexKey {
                                    collection: r.get(0)?,
                                    seq: r.get(1)?,
                                },
                                r.get::<_, String>(2)?,
                                r.get::<_, Option<i64>>(3)? == Some(1),
                                r.get::<_, Option<String>>(4)?,
                            ))
                        })
                        .unwrap()
                        .map(Result::unwrap)
                        .filter(|(_, sort_key, recurring, until)| {
                            let key = sort_key.as_str();
                            every
                                || (*recurring
                                    && until.as_ref().is_none_or(|until| {
                                        until.get(..8).unwrap_or(until) >= old_end.as_str()
                                    }))
                                || (!*recurring
                                    && ((key >= old.end.as_str() && key < new.end.as_str())
                                        || (key >= new.start.as_str() && key < old.start.as_str())))
                        })
                        .map(|(key, ..)| key)
                        .collect();
                    PimdirIndexOutput::Reexpand(keys)
                }
                PimdirIndexYield::Feed(params) => {
                    PimdirIndexOutput::Feed(self.feed(
                        sql::search::LOAD_CHANGED_ITEMS,
                        rusqlite::named_params! { ":since": params.since, ":limit": params.limit as i64 },
                    ))
                }
                PimdirIndexYield::Missing(()) => {
                    let mut rows = Vec::new();
                    for (collection, seq) in &self.missing {
                        rows.extend(self.feed(
                            "SELECT i.collection, i.link_id, i.seq, \
                               (SELECT o.hash FROM store.objects o WHERE o.id = i.object), \
                               CASE WHEN i.flags_known = 1 THEN trim( \
                                 CASE WHEN i.marks & 1 THEN '\\Seen ' ELSE '' END \
                                 || CASE WHEN i.marks & 2 THEN '\\Answered ' ELSE '' END \
                                 || CASE WHEN i.marks & 4 THEN '\\Flagged ' ELSE '' END \
                                 || CASE WHEN i.marks & 8 THEN '\\Draft ' ELSE '' END \
                                 || CASE WHEN i.marks & 16 THEN '\\Deleted ' ELSE '' END \
                                 || i.keywords) END, \
                               i.deleted, i.retained_at, c.kind, c.account, i.changed \
                             FROM store.items i JOIN store.collections c ON c.id = i.collection \
                             WHERE i.collection = ?1 AND i.seq = ?2",
                            params![collection, seq],
                        ));
                    }
                    rows.sort_by_key(|row| row.changed);
                    PimdirIndexOutput::Missing(rows)
                }
                PimdirIndexYield::Held(params) => PimdirIndexOutput::Held(PimdirIndexHeld {
                    placements: params
                        .placements
                        .into_iter()
                        .filter_map(|key| self.held(&(key.collection, key.seq)))
                        .collect(),
                    objects: params
                        .objects
                        .into_iter()
                        .filter(|hash| self.objects.contains_key(hash.as_str()))
                        .collect(),
                }),
                PimdirIndexYield::Bodies(hashes) => {
                    let blobs = self.reader.blobs();
                    PimdirIndexOutput::Bodies(
                        hashes
                            .into_iter()
                            .filter_map(|hash| Some((hash.clone(), blobs.get(&hash).unwrap()?)))
                            .collect(),
                    )
                }
                PimdirIndexYield::Summaries(placements) => {
                    PimdirIndexOutput::Summaries(
                        placements
                            .into_iter()
                            .map(|key| {
                                let summary = self.summary(&key.collection, key.seq);
                                (key, summary)
                            })
                            .collect(),
                    )
                }
                PimdirIndexYield::Messages(link_ids) => {
                    PimdirIndexOutput::Messages(
                        link_ids
                            .into_iter()
                            .map(|link_id| {
                                let message = self.message(&link_id);
                                (link_id, message)
                            })
                            .collect(),
                    )
                }
                PimdirIndexYield::Threads(threads) => {
                    let mut rows = Vec::new();
                    for (link_id, (thread, parent)) in &self.messages {
                        if !threads.contains(thread) {
                            continue;
                        }
                        let sort_key = self
                            .placements
                            .iter()
                            .filter(|(key, (link, _))| {
                                link == link_id && self.kind(&key.0) == "message/rfc822"
                            })
                            .filter_map(|(key, _)| self.sort_key(key))
                            .min();
                        rows.push(PimdirIndexThreadRow {
                            link_id: link_id.clone(),
                            parent: parent.clone(),
                            sort_key,
                        });
                    }
                    PimdirIndexOutput::Threads(rows)
                }
                PimdirIndexYield::Gone(()) => {
                    let placements = self
                        .placements
                        .keys()
                        .filter(|(collection, seq)| {
                            self.store
                                .query_row(
                                    "SELECT 1 FROM store.items WHERE collection = ?1 AND seq = ?2",
                                    params![collection, seq],
                                    |_| Ok(()),
                                )
                                .optional()
                                .unwrap()
                                .is_none()
                        })
                        .map(|key| PimdirIndexGonePlacement {
                            collection: key.0.clone(),
                            seq: key.1,
                            link_id: PimdirLinkId(self.placements[key].0.clone()),
                            hash: self.placements[key].1.clone().map(PimdirHash),
                        })
                        .collect();
                    let objects = self
                        .objects
                        .keys()
                        .filter(|hash| {
                            self.store
                                .query_row(
                                    "SELECT 1 FROM store.objects WHERE hash = ?1",
                                    [hash],
                                    |_| Ok(()),
                                )
                                .optional()
                                .unwrap()
                                .is_none()
                        })
                        .map(|hash| PimdirHash(hash.clone()))
                        .collect();
                    PimdirIndexOutput::Gone(PimdirIndexGone {
                        placements,
                        objects,
                    })
                }
                PimdirIndexYield::Write(ops) => {
                    for op in ops {
                        self.write(op);
                    }
                    PimdirIndexOutput::Write(())
                }
            }
        }

        fn write(&mut self, op: PimdirIndexOp) {
            match op {
                PimdirIndexOp::PutObject(object) => {
                    self.objects.insert(object.hash.0.clone(), object);
                }
                PimdirIndexOp::DropObject(hash) => {
                    self.objects.remove(&hash.0);
                }
                PimdirIndexOp::DropUnplaced(hash) => {
                    let placed = self
                        .placements
                        .values()
                        .any(|(_, held)| held.as_deref() == Some(hash.0.as_str()));
                    if !placed {
                        self.objects.remove(&hash.0);
                    }
                }
                PimdirIndexOp::PutPlacement(placement) => {
                    self.placements.insert(
                        (placement.collection, placement.seq),
                        (placement.link_id.0, placement.hash.map(|hash| hash.0)),
                    );
                }
                PimdirIndexOp::DropPlacement { collection, seq } => {
                    let key = (collection, seq);
                    self.placements.remove(&key);
                    self.summary_text.remove(&key);
                    self.flags.remove(&key);
                    self.occurrences.remove(&key);
                    self.cuts.remove(&key);
                    self.missing.remove(&key);
                }
                PimdirIndexOp::PutSummaryText {
                    collection,
                    seq,
                    text,
                } => {
                    let key = (collection, seq);
                    if self.placements.contains_key(&key) {
                        self.summary_text.insert(key, text);
                    }
                }
                PimdirIndexOp::DropSummaryText { collection, seq } => {
                    self.summary_text.remove(&(collection, seq));
                }
                PimdirIndexOp::ReplaceFlags {
                    collection,
                    seq,
                    flags,
                } => {
                    let key = (collection, seq);
                    self.flags.remove(&key);
                    if !flags.is_empty() {
                        self.flags.insert(key, flags);
                    }
                }
                PimdirIndexOp::ReplaceOccurrences {
                    collection,
                    seq,
                    occurrences,
                    cut,
                } => {
                    let key = (collection, seq);
                    self.cuts.remove(&key);
                    if let Some(cut) = cut {
                        self.cuts.insert(key.clone(), cut);
                    }
                    self.occurrences.remove(&key);
                    if !occurrences.is_empty() {
                        let rows = occurrences.into_iter().map(|o| (o.start, o.end)).collect();
                        self.occurrences.insert(key, rows);
                    }
                }
                PimdirIndexOp::PutMessage {
                    link_id,
                    thread,
                    parent,
                } => {
                    assert!(
                        self.threads.contains_key(&thread),
                        "{thread} is written first"
                    );
                    self.messages.insert(link_id, (thread, parent));
                }
                PimdirIndexOp::PutMissing(key) => {
                    self.missing.insert((key.collection, key.seq));
                }
                PimdirIndexOp::DropMissing(key) => {
                    self.missing.remove(&(key.collection, key.seq));
                }
                PimdirIndexOp::PruneThread(thread) => {
                    let held = |memory: &Self, link_id: &str| {
                        memory.placements.iter().any(|(key, (link, _))| {
                            link == link_id && memory.kind(&key.0) == "message/rfc822"
                        })
                    };
                    let rows: Vec<String> = self
                        .messages
                        .iter()
                        .filter(|(link_id, (of, _))| *of == thread && !held(self, link_id))
                        .map(|(link_id, _)| link_id.clone())
                        .collect();
                    for link_id in &rows {
                        self.messages.get_mut(link_id).unwrap().1 = None;
                    }
                    let named: BTreeSet<String> = self
                        .messages
                        .values()
                        .filter_map(|(_, parent)| parent.clone())
                        .collect();
                    for link_id in rows {
                        if !named.contains(&link_id) {
                            self.messages.remove(&link_id);
                        }
                    }
                }
                PimdirIndexOp::PutThread {
                    id,
                    first,
                    last,
                    count,
                } => {
                    self.threads.insert(id, (first, last, count as i64));
                }
                PimdirIndexOp::DropThread(id) => {
                    if !self.messages.values().any(|(thread, _)| *thread == id) {
                        self.threads.remove(&id);
                    }
                }
                PimdirIndexOp::SetCursor {
                    store_change,
                    store_purges,
                } => {
                    self.meta.store_change = store_change;
                    self.meta.store_purges = store_purges;
                }
                PimdirIndexOp::SetHorizon(horizon) => self.meta.horizon = Some(horizon),
                PimdirIndexOp::SetTzdbVersion(version) => self.meta.tzdb_version = version,
                PimdirIndexOp::SetFloatingZone(zone) => self.meta.floating_zone = zone,
            }
        }
    }

    /// The index.db `PimdirIndex` built, row for row, against the maps.
    fn agree(dir: &Path, memory: &Memory) {
        let conn = Connection::open(dir.join("index.db")).unwrap();
        let rows = |sql: &str| -> Vec<Vec<rusqlite::types::Value>> {
            let mut stmt = conn.prepare(sql).unwrap();
            let width = stmt.column_count();
            stmt.query_map([], |r| (0..width).map(|at| r.get(at)).collect())
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let text = |value: &rusqlite::types::Value| match value {
            rusqlite::types::Value::Text(text) => text.clone(),
            value => panic!("not a text: {value:?}"),
        };
        let int = |value: &rusqlite::types::Value| match value {
            rusqlite::types::Value::Integer(int) => *int,
            value => panic!("not an integer: {value:?}"),
        };
        let maybe = |value: &rusqlite::types::Value| match value {
            rusqlite::types::Value::Null => None,
            value => Some(text(value)),
        };

        let placements: BTreeMap<Key, (String, Option<String>)> = rows(
            "SELECT p.collection, p.seq, p.link_id, o.hash FROM placement p \
                 LEFT JOIN object o ON o.id = p.object",
        )
        .iter()
        .map(|r| ((text(&r[0]), int(&r[1])), (text(&r[2]), maybe(&r[3]))))
        .collect();
        assert_eq!(placements, memory.placements, "placements");

        let objects: BTreeMap<String, Vec<i64>> =
            rows("SELECT hash, attachment, tel, adr, bday, photo, status FROM object")
                .iter()
                .map(|r| (text(&r[0]), (1..6).map(|at| int(&r[at])).collect()))
                .collect();
        let held: BTreeMap<String, Vec<i64>> = memory
            .objects
            .iter()
            .map(|(hash, o)| {
                let marks = [o.attachment, o.tel, o.adr, o.bday, o.photo];
                (hash.clone(), marks.into_iter().map(i64::from).collect())
            })
            .collect();
        assert_eq!(objects, held, "objects");
        let statuses: BTreeMap<String, String> = rows("SELECT hash, status FROM object")
            .iter()
            .map(|r| (text(&r[0]), text(&r[1])))
            .collect();
        let held: BTreeMap<String, String> = memory
            .objects
            .iter()
            .map(|(hash, o)| (hash.clone(), o.status.as_str().to_string()))
            .collect();
        assert_eq!(statuses, held, "object statuses");

        let categories: BTreeSet<(String, String)> =
            rows("SELECT o.hash, c.value FROM object_category c JOIN object o ON o.id = c.object")
                .iter()
                .map(|r| (text(&r[0]), text(&r[1])))
                .collect();
        let held: BTreeSet<(String, String)> = memory
            .objects
            .iter()
            .flat_map(|(hash, o)| {
                o.categories
                    .iter()
                    .map(|value| (hash.clone(), value.clone()))
            })
            .collect();
        assert_eq!(categories, held, "card categories");

        let texts: BTreeSet<String> =
            rows("SELECT o.hash FROM object_text t JOIN object o ON o.id = t.rowid")
                .iter()
                .map(|r| text(&r[0]))
                .collect();
        let held: BTreeSet<String> = memory.objects.keys().cloned().collect();
        assert_eq!(texts, held, "the bodies holding text");
        let summaries: BTreeSet<Key> = rows(
            "SELECT p.collection, p.seq FROM summary_text t JOIN placement p ON p.id = t.rowid",
        )
        .iter()
        .map(|r| (text(&r[0]), int(&r[1])))
        .collect();
        let held: BTreeSet<Key> = memory.summary_text.keys().cloned().collect();
        assert_eq!(summaries, held, "the placements holding summary text");

        let flags: BTreeMap<Key, BTreeSet<String>> = rows("SELECT collection, seq, flag FROM flag")
            .iter()
            .fold(BTreeMap::new(), |mut flags, r| {
                flags
                    .entry((text(&r[0]), int(&r[1])))
                    .or_insert_with(BTreeSet::new)
                    .insert(text(&r[2]));
                flags
            });
        assert_eq!(flags, memory.flags, "flags");

        let occurrences: BTreeMap<Key, Vec<(String, String)>> = rows(
            "SELECT collection, seq, start, end FROM occurrence ORDER BY collection, seq, start, end",
        )
        .iter()
        .fold(BTreeMap::new(), |mut occurrences, r| {
            occurrences
                .entry((text(&r[0]), int(&r[1])))
                .or_insert_with(Vec::new)
                .push((text(&r[2]), text(&r[3])));
            occurrences
        });
        let mut held = memory.occurrences.clone();
        held.values_mut().for_each(|rows| rows.sort());
        assert_eq!(occurrences, held, "occurrences");
        let cuts: BTreeMap<Key, String> =
            rows("SELECT collection, seq, cut FROM placement WHERE cut IS NOT NULL")
                .iter()
                .map(|r| ((text(&r[0]), int(&r[1])), text(&r[2])))
                .collect();
        assert_eq!(cuts, memory.cuts, "cuts");
        let missing: BTreeSet<Key> = rows("SELECT collection, seq FROM missing")
            .iter()
            .map(|r| (text(&r[0]), int(&r[1])))
            .collect();
        assert_eq!(missing, memory.missing, "missing");

        let messages: BTreeMap<String, (String, Option<String>)> =
            rows("SELECT link_id, thread, parent FROM message")
                .iter()
                .map(|r| (text(&r[0]), (text(&r[1]), maybe(&r[2]))))
                .collect();
        assert_eq!(messages, memory.messages, "messages");
        let threads: BTreeSet<String> = rows("SELECT DISTINCT thread FROM message")
            .iter()
            .map(|r| text(&r[0]))
            .collect();
        let held: BTreeSet<String> = memory.threads.keys().cloned().collect();
        assert_eq!(threads, held, "the threads the message rows name");

        let meta = &rows(
            "SELECT store_change, store_purges, horizon_start, horizon_end, \
             tzdb_version, floating_zone FROM index_meta",
        )[0];
        let held = &memory.meta;
        assert_eq!(
            (int(&meta[0]), int(&meta[1])),
            (held.store_change, held.store_purges),
            "the cursor"
        );
        assert_eq!(
            Some(PimdirIndexHorizon {
                start: text(&meta[2]),
                end: text(&meta[3]),
            }),
            held.horizon,
            "the horizon"
        );
        assert_eq!(text(&meta[4]), held.tzdb_version, "the tzdb version");
        assert_eq!(text(&meta[5]), held.floating_zone, "the floating zone");
    }

    /// The vectors' fixture store, indexed by `PimdirIndex` and by
    /// a consumer holding its index in maps, agrees row for row: once
    /// whole in small batches, then after a rename, which the key
    /// reconciliation follows, and a horizon rolled a week later, after a
    /// reply left, its thread pruned, under another floating zone, and
    /// over a body missing, then put back.
    #[test]
    fn a_consumer_of_its_own_shape_folds_the_canonical_index() {
        let spec = spec_dir();
        let dir = tempfile::tempdir().unwrap();
        build(&spec, dir.path());
        let vectors = json(&spec.join("vectors/search/queries.json"));
        let now = unix(vectors["now"].as_str().unwrap());

        let mut index = PimdirIndex::open(dir.path()).unwrap();
        let options = PimdirIndexRefreshOptions {
            batch: 4,
            now: Some(now),
            ..Default::default()
        };
        assert!(index.refresh(&options).unwrap().is_current());
        let mut memory = Memory::new(dir.path());
        memory.refresh(now, 4, "UTC");
        assert!(!memory.placements.is_empty() && !memory.messages.is_empty());
        assert!(!memory.occurrences.is_empty());
        agree(dir.path(), &memory);

        PimdirStore::open(dir.path())
            .unwrap()
            .rename_collection("work/INBOX", "work/Mail")
            .unwrap();
        let later = now + 7 * 86_400;
        let options = PimdirIndexRefreshOptions {
            now: Some(later),
            ..options
        };
        let report = index.refresh(&options).unwrap();
        assert!(report.reconciled && report.removed > 0, "{report:?}");
        memory.refresh(later, 4, "UTC");
        agree(dir.path(), &memory);

        PimdirStore::open(dir.path())
            .unwrap()
            .for_source("vectors")
            .unwrap()
            .write(vec![PimdirWriteOp::DropPlacement {
                collection: PimdirCollectionId("home/INBOX".into()),
                handle: PimdirHandle("11".into()),
                reason: PimdirDropReason::Deleted,
            }])
            .unwrap();
        let paris = PimdirIndexRefreshOptions {
            floating_zone: "Europe/Paris".into(),
            ..options.clone()
        };
        assert!(index.refresh(&paris).unwrap().expanded > 0);
        memory.refresh(later, 4, "Europe/Paris");
        assert!(!memory.messages.contains_key("reply-1@example.org"));
        agree(dir.path(), &memory);

        let body = message("late@x", "Late", "late body");
        let hash = PimdirStore::open(dir.path())
            .unwrap()
            .for_source("vectors")
            .unwrap()
            .hash(&body);
        file_as(
            dir.path(),
            "vectors",
            "home/INBOX",
            "message/rfc822",
            body.clone(),
        );
        let blob = memory.reader.blobs().path(&hash).unwrap();
        fs::remove_file(&blob).unwrap();
        index.refresh(&options).unwrap();
        memory.refresh(later, 4, "UTC");
        // NOTE: beside the item the vectors state unreadable, recorded
        // from the first pass on.
        assert_eq!(memory.missing.len(), 2);
        agree(dir.path(), &memory);

        fs::write(&blob, &body).unwrap();
        index.refresh(&options).unwrap();
        memory.refresh(later, 4, "UTC");
        let lost: Vec<(&str, i64)> = memory
            .missing
            .iter()
            .map(|(collection, seq)| (collection.as_str(), *seq))
            .collect();
        assert_eq!(lost, [("home/Lost", 34)]);
        agree(dir.path(), &memory);
    }
}

/// A store its operator keeps on a rollback journal (STORAGE §8, a
/// network filesystem) is indexed and searched as any other: the index
/// sets its own journal mode, never the read-only store's it attaches.
#[test]
fn a_store_on_a_rollback_journal_is_indexed() {
    let dir = tempfile::tempdir().unwrap();
    file_message(
        dir.path(),
        "INBOX",
        message("a@x", "Alpha", "first body"),
        &[],
    );
    let conn = rusqlite::Connection::open(dir.path().join("pimdir.db")).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    drop(conn);

    let mut index = PimdirIndex::open(dir.path()).unwrap();
    index
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    assert_eq!(hits(&index, "alpha").len(), 1);
    drop(index);
    let index = PimdirIndex::open_query(dir.path()).unwrap();
    assert_eq!(hits(&index, "alpha").len(), 1);
}

/// A page starts after the last hit the one before it answered (SEARCH
/// §8.2): a message arriving before that place repeats no hit, and two
/// leaving it hide none, where a count of hits skipped would.
#[test]
fn a_page_resumes_after_the_last_hit_it_answered() {
    let dir = tempfile::tempdir().unwrap();
    for hour in 1..=5 {
        let id = format!("m{hour}");
        file_message(dir.path(), "INBOX", mail(&id, hour, ""), &[]);
    }
    let mut index = PimdirIndex::open(dir.path()).unwrap();
    let query = PimdirQuery::parse("kind:mail").unwrap();
    let page = |index: &mut PimdirIndex, after| {
        index
            .refresh(&PimdirIndexRefreshOptions::default())
            .unwrap();
        let options = PimdirSearchOptions {
            limit: 2,
            after,
            ..Default::default()
        };
        let answer = index.search(&query, &options).unwrap();
        let titles: Vec<String> = answer.hits.iter().map(|hit| hit.title.clone()).collect();
        (titles, answer.next)
    };

    let (first, next) = page(&mut index, None);
    assert_eq!(first, ["m5", "m4"]);
    file_message(dir.path(), "INBOX", mail("m6", 6, ""), &[]);
    let (second, next) = page(&mut index, next);
    assert_eq!(second, ["m3", "m2"], "m4 not answered twice");

    delete_message(dir.path(), "m6");
    delete_message(dir.path(), "m5");
    let (third, next) = page(&mut index, next);
    assert_eq!(third, ["m1"], "m1 not hidden");
    assert_eq!(next, None);

    let token = PimdirSearchCursor::from_token("1.0.-.-..7.").unwrap();
    assert_eq!(PimdirSearchCursor::from_token(&token.token()), Some(token));
    assert_eq!(PimdirSearchCursor::from_token("2"), None);
}

/// A `from:` or `subject:` word off the hit columns reads the posting
/// lists, so a row taken out of them is a hit fewer; an index lacking the
/// lists answers a query client the same as one holding them, off
/// `object_text`, and the indexer rebuilds it with the lists.
#[test]
fn a_from_word_reads_the_posting_list_and_falls_back_without_it() {
    let dir = tempfile::tempdir().unwrap();
    build(&spec_dir(), dir.path());
    PimdirIndex::open(dir.path())
        .unwrap()
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let clock = PimdirSearchClock::default();
    let count = |query: &str| {
        let index = PimdirIndex::open_query(dir.path()).unwrap();
        let parsed = PimdirQuery::parse(query).unwrap();
        index.count(&parsed, &clock).unwrap().count
    };
    let queries = [
        "from:alice",
        "from:ali*",
        "from:alice not body:roadmap",
        "subject:sync",
        "subject:syn*",
        "from:alice sync",
        "subject:sync from:ali* not body:roadmap",
    ];
    let held: Vec<u64> = queries.iter().map(|query| count(query)).collect();
    assert!(held.iter().all(|count| *count > 0), "{held:?}");

    let index = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    let posted = |index: &rusqlite::Connection| {
        index
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name = 'pimdir_fields'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(posted(&index), 1);
    let first: i64 = index
        .query_row(
            "SELECT min(rowid) FROM pimdir_fields WHERE pimdir_fields MATCH '{from} : alice'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    index
        .execute("DELETE FROM pimdir_fields WHERE rowid = ?1", [first])
        .unwrap();
    assert_eq!(count("from:alice"), held[0] - 1);

    index.execute_batch("DROP TABLE pimdir_fields;").unwrap();
    let fallen: Vec<u64> = queries.iter().map(|query| count(query)).collect();
    assert_eq!(fallen, held);

    drop(index);
    PimdirIndex::open(dir.path())
        .unwrap()
        .refresh(&PimdirIndexRefreshOptions::default())
        .unwrap();
    let index = rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
    assert_eq!(posted(&index), 1);
    let rebuilt: Vec<u64> = queries.iter().map(|query| count(query)).collect();
    assert_eq!(rebuilt, held);
}
