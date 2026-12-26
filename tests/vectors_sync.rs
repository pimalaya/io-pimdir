//! The sync conformance suite (pimdir SYNC.md §11): every case under the
//! specification's vectors/sync/ is built into a real store, run through
//! the engine against a scripted remote, and compared as parsed rows.
//!
//! The vectors are the vendored copy under spec/vectors/, so the suite
//! always runs; a case a later phase fixes is on tests/pending_vectors.txt.

#![cfg(feature = "client")]

mod pending;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    pin::pin,
};

use io_free::{
    buffer::ReadBufferNone,
    io::Io,
    pump::{Pump, PumpState},
};
use io_pimdir::{
    change::{PimdirChange, PimdirChangeKind},
    client::{PimdirSourceStore, PimdirStore, blobs::PimdirBlobs, producer::PimdirProducer},
    codec,
    collection::{PimdirCheckpoint, PimdirCollectionId, PimdirCursor, PimdirScope},
    coroutine::{
        PimdirEngine, PimdirEngineOutput, PimdirEngineYield, PimdirRemoteOutput, PimdirRemoteYield,
    },
    hash,
    mutate::PimdirMutation,
    object::{PimdirHash, PimdirObject},
    placement::{PimdirFlags, PimdirHandle, PimdirLinkId},
    remote::{
        PimdirEnumerate, PimdirEnumerated, PimdirFetchedBody, PimdirFetchedItem, PimdirHead,
        PimdirHeads, PimdirPushOutcome, PimdirPushResult, PimdirRemote, PimdirRemoteItem,
        PimdirRemoteMeta, PimdirRemoteSnapshot, PimdirTier,
    },
    sql,
    summary::{
        self, PimdirDerivation,
        file::{self, PimdirFileSummary},
        mail,
    },
    sync::{
        PimdirConflictPolicy, PimdirParked, PimdirPushRights, PimdirSyncEvent, PimdirSyncOptions,
        PimdirSyncParams, PimdirSyncReport, pimdir_sync,
    },
};
use rusqlite::{Connection, named_params, params};
use serde_json::{Map, Value, json};

/// The specification's vectors, vendored at the revision spec/REVISION names.
fn spec_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spec")
}

/// Bodies by label, the store rows and the pushes name them by.
#[derive(Clone)]
struct Bodies {
    hashes: BTreeMap<String, String>,
    bytes: BTreeMap<String, Vec<u8>>,
}

impl Bodies {
    fn label(&self, hash: Option<String>) -> Value {
        match hash {
            None => Value::Null,
            Some(hash) => self
                .hashes
                .iter()
                .find(|(_, h)| **h == hash)
                .map(|(label, _)| json!(label))
                .unwrap_or(json!(hash)),
        }
    }

    fn hash(&self, label: &Value) -> Option<String> {
        label.as_str().map(|label| {
            self.hashes
                .get(label)
                .cloned()
                .unwrap_or_else(|| label.to_string())
        })
    }

    /// The object and bytes a mutation carries for a labelled body.
    fn object(&self, label: &Value) -> (PimdirObject, Vec<u8>) {
        let label = label.as_str().expect("a body label");
        let bytes = self.bytes[label].clone();
        let object = PimdirObject {
            hash: PimdirHash::from(self.hashes[label].clone()),
            size: bytes.len(),
        };
        (object, bytes)
    }
}

fn flags(value: &Value) -> PimdirFlags {
    match value.as_array() {
        Some(items) => PimdirFlags::from_iter(items.iter().filter_map(Value::as_str)),
        None => PimdirFlags::Unknown,
    }
}

/// A flag set as a read answers it (STORAGE §4.4), joined by spaces in no
/// order, as the array a case states, sorted so a comparison reads it as
/// a set; `NULL` unknown.
fn flags_json(flags: &Option<String>) -> Value {
    match flags {
        None => Value::Null,
        Some(joined) => {
            let set: BTreeSet<&str> = joined.split(' ').filter(|f| !f.is_empty()).collect();
            json!(set)
        }
    }
}

/// A case's flag set's system flags as the row's bits (STORAGE §13), `0`
/// for an unknown set.
fn marks(value: &Value) -> i64 {
    let flags = value.as_array().into_iter().flatten();
    flags
        .filter_map(|flag| codec::mark_of(flag.as_str().unwrap()))
        .sum()
}

/// A case's flag set's other flags as the row's text (STORAGE §13): sorted
/// bytewise, each once, joined by single spaces, `''` for none and for an
/// unknown set.
fn keywords(value: &Value) -> String {
    let others: std::collections::BTreeSet<&[u8]> = value
        .as_array()
        .into_iter()
        .flatten()
        .map(|flag| flag.as_str().unwrap())
        .filter(|flag| codec::mark_of(flag).is_none())
        .map(str::as_bytes)
        .collect();
    let others: Vec<&str> = others
        .into_iter()
        .map(|flag| std::str::from_utf8(flag).unwrap())
        .collect();
    others.join(" ")
}

/// Seeds a store from a case's `store` object.
fn seed(dir: &Path, spec: &Path, store: &Value) -> Bodies {
    let owner = PimdirStore::open(dir).unwrap();
    let blobs = owner.blobs();
    let stage = owner.blob_stage();
    let mut hashes = BTreeMap::new();
    let mut bytes = BTreeMap::new();
    for (label, object) in store["objects"].as_object().unwrap() {
        let body = fs::read(spec.join("vectors").join(object["body"].as_str().unwrap())).unwrap();
        let hash = stage.stage_body(&body).unwrap().hash;
        hashes.insert(label.clone(), hash.0.clone());
        bytes.insert(label.clone(), body);
    }
    let bodies = Bodies { hashes, bytes };
    drop(owner);

    // NOTE: an object stated with `blob` false has its row and no file, one
    // stated `corrupt` a file whose bytes do not hash to its name (SYNC §11).
    let damaged = |object: &Value, key: &str| object[key].as_bool();
    let damage = |label: &str, object: &Value| {
        let path = blobs.path(&bodies.hashes[label].clone().into()).unwrap();
        if damaged(object, "blob") == Some(false) {
            fs::remove_file(&path).unwrap();
        } else if damaged(object, "corrupt") == Some(true) {
            let mut altered = fs::read(&path).unwrap();
            altered.push(b'\n');
            fs::write(&path, altered).unwrap();
        }
    };

    let conn = Connection::open(dir.join("pimdir.db")).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    conn.execute_batch(sql::CREATE_PARAM).unwrap();
    for collection in store["collections"].as_array().unwrap() {
        conn.execute(
            sql::SET_COLLECTION_KIND,
            named_params! {
                ":collection": collection["id"].as_str().unwrap(),
                ":account": collection["account"].as_str(),
                ":kind": collection["kind"].as_str().unwrap_or(""),
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE collections SET conflict = ?1, generation = ?2 WHERE id = ?3",
            params![
                collection["conflict"].as_str().unwrap_or("manual"),
                collection["generation"].as_i64().unwrap_or(1),
                collection["id"].as_str().unwrap(),
            ],
        )
        .unwrap();
    }
    for (label, object) in &bodies.hashes {
        let size = bodies.bytes[label].len();
        if store["objects"][label]["row"].as_bool() != Some(false) {
            conn.execute(
                sql::STORE_OBJECT,
                named_params! { ":hash": object, ":size": size as i64 },
            )
            .unwrap();
        }
        damage(label, &store["objects"][label]);
    }
    let mut next_seq = 1;
    for item in store["items"].as_array().unwrap() {
        let seq = item["seq"].as_i64().unwrap();
        next_seq = next_seq.max(seq + 1);
        conn.execute(
            sql::INSERT_ITEM,
            named_params! {
                ":collection": item["collection"].as_str().unwrap(),
                ":link_id": item["link_id"].as_str().unwrap(),
                ":seq": seq,
                ":flags_known": item.get("flags").is_some_and(|f| !f.is_null()),
                ":marks": marks(&item["flags"]),
                ":keywords": keywords(&item["flags"]),
                ":object_hash": bodies.hash(&item["object"]),
                ":sort_key": item["sort_key"].as_str().unwrap_or(""),
                ":level": item["level"].as_i64().unwrap_or(0),
                ":deleted": item["deleted"].as_i64().unwrap_or(0),
                ":conflicted": item["conflicted"].as_i64().unwrap_or(0),
                ":conflict_object": bodies.hash(&item["conflict_object"]),
            },
        )
        .unwrap();
        if item["retained"].as_bool() == Some(true) {
            conn.execute(
                sql::RETAIN_ITEM,
                named_params! {
                    ":collection": item["collection"].as_str().unwrap(),
                    ":link_id": item["link_id"].as_str().unwrap(),
                    ":source": item["retained_by"].as_str(),
                },
            )
            .unwrap();
        }
    }
    conn.execute("UPDATE store_meta SET next_seq = ?1", params![next_seq])
        .unwrap();
    for binding in store["bindings"].as_array().unwrap() {
        // NOTE: a case states no agreement point (STORAGE §10), and a
        // binding whose source folded the item's body agrees with it: the
        // store would have moved shared_object with the absorbed upsert.
        let shared_object = match binding.get("shared_object") {
            Some(stated) => bodies.hash(stated),
            None => store["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| {
                    item["collection"] == binding["collection"]
                        && item["link_id"] == binding["link_id"]
                })
                .and_then(|item| bodies.hash(&item["object"])),
        };
        conn.execute(
            sql::INSERT_BINDING,
            named_params! {
                ":collection": binding["collection"].as_str().unwrap(),
                ":link_id": binding["link_id"].as_str().unwrap(),
                ":source": binding["source"].as_str().unwrap(),
                ":handle": binding["handle"].as_str().unwrap(),
                ":base_flags_known": binding.get("base_flags").is_some_and(|f| !f.is_null()),
                ":base_marks": marks(&binding["base_flags"]),
                ":base_keywords": keywords(&binding["base_flags"]),
                ":base_object": bodies.hash(&binding["base_object"]),
                ":base_revision": binding["base_revision"].as_str(),
                ":base_present": binding["base_present"].as_i64().unwrap_or(0),
                ":conflicted": binding["conflicted"].as_i64().unwrap_or(0),
                ":conflict_revision": binding["conflict_revision"].as_str(),
                ":conflict_object": bodies.hash(&binding["conflict_object"]),
                ":shared_object": shared_object,
                ":server_object_id": binding["server_object_id"].as_str(),
            },
        )
        .unwrap();
        // NOTE: a refusal standing on the binding (SYNC §5), its instant
        // stamped by the statement.
        if let Some(reason) = binding["refusal"].as_str() {
            conn.execute(
                sql::REFUSE_BINDING,
                named_params! {
                    ":collection": binding["collection"].as_str().unwrap(),
                    ":source": binding["source"].as_str().unwrap(),
                    ":handle": binding["handle"].as_str().unwrap(),
                    ":key": binding["refused_key"].as_str(),
                    ":reason": reason,
                },
            )
            .unwrap();
        }
    }
    // NOTE: what an add carrying `supersedes` recorded (STORAGE §15.3).
    for pair in store["supersessions"].as_array().into_iter().flatten() {
        conn.execute(
            sql::SUPERSEDE_ITEM,
            named_params! {
                ":collection": pair["collection"].as_str().unwrap(),
                ":link_id": pair["link_id"].as_str().unwrap(),
                ":by_collection": pair["by_collection"].as_str().unwrap(),
                ":by_link_id": pair["by_link_id"].as_str().unwrap(),
            },
        )
        .unwrap();
    }
    for binding in store["bindings"].as_array().unwrap() {
        if let Some(round) = binding.get("round") {
            conn.execute(
                "UPDATE bindings SET round = ?1 WHERE item = (SELECT id FROM items WHERE collection = ?2 AND link_id = ?3) AND source = ?4",
                params![
                    round.as_i64(),
                    binding["collection"].as_str().unwrap(),
                    binding["link_id"].as_str().unwrap(),
                    binding["source"].as_str().unwrap(),
                ],
            )
            .unwrap();
        }
    }
    for entry in store["summaries"].as_array().into_iter().flatten() {
        let table = entry["table"].as_str().unwrap();
        let (row, lists): (Vec<Column>, Vec<Column>) = entry["row"]
            .as_object()
            .unwrap()
            .iter()
            .partition(|(column, _)| list_role(table, column).is_none());
        let columns: Vec<&str> = row
            .iter()
            .map(|(column, _)| summary_column(table, column))
            .collect();
        let values: Vec<rusqlite::types::Value> = row
            .iter()
            .map(|(_, value)| match value {
                Value::Null => rusqlite::types::Value::Null,
                Value::Bool(b) => rusqlite::types::Value::Integer(*b as i64),
                Value::Number(n) => rusqlite::types::Value::Integer(n.as_i64().unwrap()),
                Value::String(s) => rusqlite::types::Value::Text(s.clone()),
                other => rusqlite::types::Value::Text(other.to_string()),
            })
            .collect();
        let query = format!(
            "INSERT INTO summary (item, component, {}) VALUES ((SELECT id FROM items WHERE collection = ?1 AND link_id = ?2), ?3, {})",
            columns.join(", "),
            (4..columns.len() + 4)
                .map(|at| format!("?{at}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        let mut bound: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Text(entry["collection"].as_str().unwrap().into()),
            rusqlite::types::Value::Text(entry["link_id"].as_str().unwrap().into()),
            rusqlite::types::Value::Text(component(table).into()),
        ];
        bound.extend(values);
        conn.execute(&query, rusqlite::params_from_iter(bound))
            .unwrap();
        // NOTE: a case states a summary's lists as arrays, whichever table
        // a shape keeps them in (STORAGE §16).
        for (column, values) in lists {
            let role = list_role(table, column).unwrap();
            for (position, value) in values.as_array().into_iter().flatten().enumerate() {
                conn.execute(
                    "INSERT INTO summary_value (item, role, position, value) \
                     VALUES ((SELECT id FROM items WHERE collection = ?1 AND link_id = ?2), ?3, ?4, ?5)",
                    params![
                        entry["collection"].as_str().unwrap(),
                        entry["link_id"].as_str().unwrap(),
                        role,
                        position as i64,
                        value.as_str().unwrap(),
                    ],
                )
                .unwrap();
            }
        }
    }
    // NOTE: the references an owner recorded before the run (STORAGE
    // §14.2), through the canonical statement, which answers no row for
    // an end the store states no item of.
    for reference in store["references"].as_array().into_iter().flatten() {
        conn.query_row(
            sql::ADD_REFERENCE,
            named_params! {
                ":from_kind": reference["from_kind"].as_str().unwrap(),
                ":from_link_id": reference["from_link_id"].as_str().unwrap(),
                ":to_kind": reference["to_kind"].as_str().unwrap(),
                ":to_link_id": reference["to_link_id"].as_str().unwrap(),
                ":role": reference["role"].as_str().unwrap(),
                ":origin": reference["origin"].as_str().unwrap(),
            },
            |_| Ok(()),
        )
        .expect("a reference between two items the store states");
    }
    for source in store["sources"].as_array().unwrap() {
        conn.execute(
            sql::UPSERT_CHECKPOINT,
            named_params! {
                ":collection": source["collection"].as_str().unwrap(),
                ":source": source["source"].as_str().unwrap(),
                ":checkpoint": source["checkpoint"].as_str().map(str::as_bytes),
            },
        )
        .unwrap();
        // NOTE: the instants SQLite stamps are stated as present or absent
        // (SYNC §11), any instant standing in for one.
        let instant = |present: &Value| {
            present
                .as_bool()
                .unwrap_or(false)
                .then_some("2026-10-07T00:00:00.000Z")
        };
        // NOTE: a case states the instant a band head reads (SYNC §11).
        let started = source["round_started_at"]
            .as_str()
            .or(instant(&source["round_open"]));
        conn.execute(
            "UPDATE sources SET round = ?1, round_since = ?2, round_until = ?3, round_cursor = ?4,
                round_checkpoint = ?5, round_started_at = ?6, covered_since = ?7,
                covered_until = ?8, covered_at = ?9, round_band = ?12
             WHERE collection = ?10 AND source = ?11",
            params![
                source["round"].as_i64().unwrap_or(0),
                source["round_since"].as_str(),
                source["round_until"].as_str(),
                source["round_cursor"].as_str().map(str::as_bytes),
                source["round_checkpoint"].as_str().map(str::as_bytes),
                started,
                source["covered_since"].as_str(),
                source["covered_until"].as_str(),
                instant(&source["covered"]),
                source["collection"].as_str().unwrap(),
                source["source"].as_str().unwrap(),
                source["round_band"].as_bool().unwrap_or(false),
            ],
        )
        .unwrap();
    }
    conn.execute(sql::RECOMPUTE_REFCOUNTS, []).unwrap();

    bodies
}

/// The remote a case scripts: its pages, fetch answers by handle and
/// tier, outcomes by handle, and every push it was handed, recorded on
/// the terms SYNC §11 compares a push on.
struct Scripted {
    spec: PathBuf,
    kind: String,
    bodies: Bodies,
    /// The pages still to serve, in order.
    pages: Vec<PimdirRemoteSnapshot>,
    /// How many pages are served before the connector fails.
    interrupted_after: Option<usize>,
    served: usize,
    /// Whether the cursor of a resumed round is refused, once.
    cursor_rejected: bool,
    /// Whether the checkpoint is bound to the scope it was made under.
    scope_bound: bool,
    /// The heads the connector lists (SYNC §4).
    heads: PimdirHeads,
    /// The case's answer to the run's head, until the engine asks for it.
    head: Option<Value>,
    fetch: Map<String, Value>,
    outcomes: Vec<Value>,
    pushes: Vec<Value>,
}

/// A file's derivation from the key and summary its source states
/// (Annex A.7).
fn stated_file(meta: &Value) -> PimdirDerivation {
    let summary = &meta["summary"];
    PimdirFileSummary {
        name: summary["name"].as_str().unwrap_or_default().into(),
        media_type: summary["media_type"].as_str().map(String::from),
        size: summary["size"].as_u64(),
        part: summary["part"].as_str().map(String::from),
    }
    .derivation(PimdirLinkId(meta["link_id"].as_str().unwrap().into()))
}

impl Scripted {
    /// The meta a member carries, read from its fixture (SYNC §11): for
    /// mail without the body, the attachment mark and the size the source
    /// states where the case states them (Annex A.1), and the server object
    /// id it gives the content where the case states one (SYNC §4); for a
    /// file, the key and summary its source states, the bytes saying
    /// nothing (A.7). A member stating `carries` carries the fixture as its
    /// body, as a DAV listing may (SYNC §4).
    fn meta(spec: &Path, kind: &str, member: &Value) -> PimdirRemoteMeta {
        let meta = &member["meta"];
        if kind == file::KIND {
            return PimdirRemoteMeta::new(stated_file(meta));
        }
        let body = fs::read(spec.join("vectors").join(meta["body"].as_str().unwrap())).unwrap();
        let derivation = match kind.split(';').next().unwrap_or_default().trim() {
            "message/rfc822" => mail::derive_meta(
                &body,
                Some(meta["size"].as_u64().unwrap_or(body.len() as u64)),
                meta["attachment"].as_bool(),
            ),
            _ => summary::derive(kind, &body).expect("a known kind"),
        };
        let carried = match meta["server_object_id"].as_str() {
            Some(id) => PimdirRemoteMeta::new(derivation).with_server_object_id(id),
            None => PimdirRemoteMeta::new(derivation),
        };
        match member["carries"].as_bool() {
            Some(true) => carried.with_body(PimdirFetchedBody::Inline {
                hash: hash::hash(&body),
                bytes: body,
            }),
            _ => carried,
        }
    }

    /// One page as a case spells it, `snapshot` or one of `pages`.
    fn page(spec: &Path, kind: &str, page: &Value) -> PimdirRemoteSnapshot {
        let complete = page["complete"].as_bool().unwrap_or(true);
        let cursor = page["cursor"]
            .as_str()
            .map(|cursor| PimdirCursor(cursor.as_bytes().to_vec()));
        PimdirRemoteSnapshot {
            items: page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| PimdirRemoteItem {
                    handle: PimdirHandle::from(item["handle"].as_str().unwrap()),
                    flags: flags(&item["flags"]),
                    revision: item["revision"].as_str().map(String::from),
                    meta: Self::meta(spec, kind, item),
                })
                .collect(),
            vanished: page["vanished"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(PimdirHandle::from)
                .collect(),
            complete,
            last: page["last"].as_bool().unwrap_or(true),
            cursor,
            checkpoint: page["checkpoint"]
                .as_str()
                .map(|checkpoint| PimdirCheckpoint(checkpoint.as_bytes().to_vec())),
            narrowed: page["narrowed"].as_bool().unwrap_or(false),
            capped: page["capped"].as_bool().unwrap_or(false),
            enumerated: page["enumerated"].as_array().map(|handles| {
                handles
                    .iter()
                    .filter_map(Value::as_str)
                    .map(PimdirHandle::from)
                    .collect()
            }),
        }
    }

    /// One push as the case's `expect.pushes` spells it.
    fn record(&self, change: &PimdirChange) -> Value {
        let handle = change.handle().0.clone();
        let key = change.key.as_str();
        let label =
            |hash: &Option<PimdirHash>| self.bodies.label(hash.as_ref().map(|h| h.0.clone()));
        match &change.kind {
            PimdirChangeKind::SetFlags { add, remove, .. } => json!({
                "kind": "SetFlags",
                "handle": handle,
                "key": key,
                "add": add,
                "remove": remove,
            }),
            PimdirChangeKind::Remove {
                to,
                link_id,
                if_match,
                ..
            } => json!({
                "kind": "Remove",
                "handle": handle,
                "key": key,
                "to": to.as_ref().map(|t| t.0.clone()),
                "link_id": link_id.as_ref().map(|l| l.0.clone()),
                "if_match": if_match,
            }),
            PimdirChangeKind::Update {
                object, if_match, ..
            } => json!({
                "kind": "Update",
                "handle": handle,
                "key": key,
                "object": label(&Some(object.clone())),
                "if_match": if_match,
            }),
            PimdirChangeKind::Add {
                link_id,
                flags,
                origin,
                supersedes,
                object,
                ..
            } => {
                let mut push = json!({
                    "kind": "Add",
                    "handle": handle,
                    "key": key,
                    "link_id": link_id.as_ref().map(|l| l.0.clone()),
                    "flags": flags.known(),
                    "origin": origin.as_ref().map(|o| json!({
                        "collection": o.collection.0,
                        "handle": o.handle.0,
                    })),
                    "object": label(object),
                });
                // NOTE: stated only when the add carries it (SYNC §11), so
                // a case predating it reads the same.
                if let Some(s) = supersedes {
                    push["supersedes"] = json!({
                        "collection": s.collection.0,
                        "handle": s.handle.0,
                        "if_match": s.if_match,
                    });
                }
                push
            }
        }
    }
}

impl PimdirRemote for Scripted {
    type Error = String;

    fn enumerate(
        &mut self,
        _: &PimdirCollectionId,
        request: PimdirEnumerate,
    ) -> Result<PimdirEnumerated, String> {
        // NOTE: a head is asked for from the position or the instant the
        // case names, and is no page `interrupted_after` counts.
        if let Some(asked) = request.head() {
            let Some(head) = self.head.take() else {
                return Ok(PimdirEnumerated::NoHead);
            };
            match asked {
                PimdirHead::Delta(checkpoint) => {
                    assert_eq!(head["kind"], "delta", "a delta head was asked for");
                    assert_eq!(
                        head["from"].as_str().map(str::as_bytes),
                        Some(checkpoint.0.as_slice()),
                        "the delta head's position"
                    );
                }
                PimdirHead::Band { since } => {
                    assert_eq!(head["kind"], "band", "a band head was asked for");
                    assert_eq!(
                        head["since"].as_str(),
                        Some(since.as_str()),
                        "the band head's instant"
                    );
                }
            }
            if head["rejected"].as_bool() == Some(true) {
                return Ok(PimdirEnumerated::HeadRejected);
            }
            let mut page = Self::page(&self.spec, &self.kind, &head);
            page.complete = false;
            return Ok(PimdirEnumerated::Page(page));
        }
        if request.cursor().is_some() && self.cursor_rejected {
            self.cursor_rejected = false;
            return Ok(PimdirEnumerated::CursorRejected);
        }
        if self
            .interrupted_after
            .is_some_and(|after| self.served >= after)
        {
            return Err("interrupted".into());
        }
        if self.pages.is_empty() {
            return Err("no page scripted".into());
        }
        self.served += 1;
        Ok(PimdirEnumerated::Page(self.pages.remove(0)))
    }

    fn scope_bound(&self) -> bool {
        self.scope_bound
    }

    fn heads(&self) -> PimdirHeads {
        self.heads
    }

    fn fetch(
        &mut self,
        _: &PimdirCollectionId,
        handles: Vec<PimdirHandle>,
        tier: PimdirTier,
    ) -> Result<Vec<PimdirFetchedItem>, String> {
        let tier_name = match tier {
            PimdirTier::Meta => "Meta",
            PimdirTier::Full => "Full",
        };
        let mut items = Vec::new();
        for handle in handles {
            let Some(answer) = self.fetch.get(&handle.0).and_then(|t| t.get(tier_name)) else {
                continue;
            };
            let body = fs::read(
                self.spec
                    .join("vectors")
                    .join(answer["body"].as_str().unwrap()),
            )
            .unwrap();
            // NOTE: a Meta fetch answers from an ENVELOPE and the header
            // fields, which walk no part; the fixture stands in for one
            // (Annex A.1).
            let derivation = match (tier, self.kind.as_str()) {
                (_, file::KIND) => stated_file(&answer["meta"]),
                (PimdirTier::Meta, "message/rfc822") => {
                    mail::derive_meta(&body, Some(body.len() as u64), None)
                }
                _ => summary::derive(&self.kind, &body).expect("a known kind"),
            };
            items.push(PimdirFetchedItem {
                handle,
                link_id: derivation.link_id,
                summary: derivation.summary,
                sort_key: derivation.sort_key,
                body: match tier {
                    PimdirTier::Meta => None,
                    PimdirTier::Full => Some(PimdirFetchedBody::Inline {
                        hash: hash::hash(&body),
                        bytes: body,
                    }),
                },
                revision: answer["revision"].as_str().map(String::from),
            });
        }
        Ok(items)
    }

    fn push(
        &mut self,
        _: &PimdirCollectionId,
        changes: Vec<PimdirChange>,
    ) -> Result<Vec<PimdirPushResult>, String> {
        let mut results = Vec::new();
        for change in changes {
            self.pushes.push(self.record(&change));
            let handle = change.handle().clone();
            // NOTE: a push the case feeds no outcome back for is unreported,
            // which leaves it pending (SYNC §5): read as accepted with no
            // handle, it would deliver its create (SYNC §4).
            let Some(scripted) = self
                .outcomes
                .iter()
                .find(|o| o["handle"].as_str() == Some(&handle.0))
            else {
                continue;
            };
            results.push(PimdirPushResult {
                relocated: scripted["relocated"].as_bool().unwrap_or(false),
                handle,
                outcome: match scripted["outcome"].as_str() {
                    Some("Rejected") => PimdirPushOutcome::Rejected,
                    Some("Refused") => PimdirPushOutcome::Refused {
                        reason: scripted["reason"].as_str().unwrap().to_string(),
                    },
                    _ => PimdirPushOutcome::Accepted,
                },
                assigned: scripted["assigned"].as_str().map(PimdirHandle::from),
                revision: scripted["revision"].as_str().map(String::from),
            });
        }
        Ok(results)
    }
}

fn options(value: &Value) -> PimdirSyncOptions {
    let rights = &value["rights"];
    PimdirSyncOptions {
        push: value["push"].as_bool().unwrap_or(true),
        rights: PimdirPushRights {
            flags: rights["flags"].as_bool().unwrap_or(true),
            content: rights["content"].as_bool().unwrap_or(true),
            add: rights["add"].as_bool().unwrap_or(true),
            remove: rights["remove"].as_bool().unwrap_or(true),
        },
        conflict: match value["conflict"].as_str() {
            Some("prefer-local") => PimdirConflictPolicy::PreferLocal,
            Some("keep-local") => PimdirConflictPolicy::KeepLocal,
            Some("prefer-remote") => PimdirConflictPolicy::PreferRemote,
            _ => PimdirConflictPolicy::Manual,
        },
        full: false,
        scope: PimdirScope {
            since: value["scope"]["since"].as_str().map(String::from),
            until: value["scope"]["until"].as_str().map(String::from),
        },
        accept_absences: value["accept_absences"].as_bool().unwrap_or(false),
    }
}

/// A body a mutation carries, read through the store as a producer's
/// drain reads it: checked against its name, `None` when it cannot be
/// read (STORAGE §7, §15.2).
fn readable(store: &PimdirSourceStore, bodies: &Bodies, label: &Value) -> Option<PimdirObject> {
    let hash = PimdirHash::from(bodies.hash(label).expect("a body label"));
    let bytes = store.blobs().get(&hash).unwrap()?;
    Some(PimdirObject {
        hash,
        size: bytes.len(),
    })
}

/// The mutation a `mutate` run carries (SYNC §7), bodies by label; the
/// placement it names by `seq` resolves to this source's handle.
fn mutation(
    store: &PimdirSourceStore,
    collection: &str,
    value: &Value,
    kind: &str,
    bodies: &Bodies,
) -> Option<PimdirMutation> {
    let handle = || {
        let seq = value["seq"].as_i64().expect("the item's seq");
        let item = store
            .get_item(collection, seq)
            .unwrap()
            .expect("a live item under that seq");
        let bindings = store.item_bindings(collection, &item.link_id.0).unwrap();
        bindings[&io_pimdir::hub::PimdirSourceId::from(store.source())]
            .handle
            .clone()
    };
    let target = || PimdirCollectionId::from(value["to"].as_str().unwrap());
    let derived = |body: &[u8]| summary::derive(kind, body);
    // NOTE: the diverging bodies a person's resolution names, by label
    // (SYNC §7, §11).
    let resolves = |value: &Value| {
        value.as_array().map(|labels| {
            labels
                .iter()
                .map(|label| PimdirHash::from(bodies.hash(label).expect("a body label")))
                .collect::<Vec<_>>()
        })
    };

    Some(match value["kind"].as_str().unwrap() {
        // NOTE: the set its producer read, where the case states one
        // (SYNC §7, §11).
        "SetFlags" => PimdirMutation::SetFlags {
            handle: handle(),
            flags: flags(&value["flags"]),
            base: value.get("base").map(flags),
        },
        "Remove" => PimdirMutation::Remove {
            handle: handle(),
            if_match: bodies.hash(&value["if_match"]).map(PimdirHash::from),
            resolves: resolves(&value["resolves"]),
        },
        "Edit" => {
            readable(store, bodies, &value["object"])?;
            let (object, body) = bodies.object(&value["object"]);
            let derivation = derived(&body);
            PimdirMutation::Edit {
                handle: handle(),
                object,
                summary: derivation.as_ref().and_then(|d| d.summary.clone()),
                sort_key: derivation.map(|d| d.sort_key),
                body,
                if_match: bodies.hash(&value["if_match"]).map(PimdirHash::from),
                overrule: value["overrule"].as_bool().unwrap_or(false),
                resolves: resolves(&value["resolves"]),
            }
        }
        "Copy" => PimdirMutation::Copy {
            handle: handle(),
            target: target(),
        },
        "Move" => PimdirMutation::Move {
            handle: handle(),
            target: target(),
        },
        "Add" => {
            readable(store, bodies, &value["object"])?;
            let (object, body) = bodies.object(&value["object"]);
            let derivation = derived(&body);
            let link_id = value["link_id"]
                .as_str()
                .map(PimdirLinkId::from)
                .or_else(|| derivation.as_ref().map(|d| d.link_id.clone()))
                .expect("a link id, stated or derived");
            PimdirMutation::Add {
                link_id,
                flags: flags(&value["flags"]),
                object,
                summary: derivation.as_ref().and_then(|d| d.summary.clone()),
                sort_key: derivation.map(|d| d.sort_key).unwrap_or_default(),
                body,
            }
        }
        // NOTE: the delivered create a person gives up (SYNC §7, §11).
        "Abandon" => PimdirMutation::Abandon { handle: handle() },
        kind => panic!("unsupported mutation {kind}"),
    })
}

/// What a run gave back: its pushes, its events, whether it failed, the
/// counts of a round or a rekey it parked, and the based bindings a capped
/// or narrowed round left unlisted.
struct Ran {
    pushes: Vec<Value>,
    events: Vec<Value>,
    failed: bool,
    parked: Option<PimdirParked>,
    unlisted: usize,
}

/// An event as SYNC §11 spells it.
fn event_json(event: &PimdirSyncEvent) -> Value {
    let (kind, handle) = match event {
        PimdirSyncEvent::Added(h) => ("Added", h),
        PimdirSyncEvent::FlagsChanged(h) => ("FlagsChanged", h),
        PimdirSyncEvent::ContentChanged(h) => ("ContentChanged", h),
        PimdirSyncEvent::Vanished(h) => ("Vanished", h),
        PimdirSyncEvent::Conflicted(h) => ("Conflicted", h),
        PimdirSyncEvent::Created(h) => ("Created", h),
        PimdirSyncEvent::Abandoned(h) => ("Abandoned", h),
        PimdirSyncEvent::Overruled { handle, link_id } => {
            return json!({ "kind": "Overruled", "handle": handle.0, "link_id": link_id.0 });
        }
        PimdirSyncEvent::Disagreed { handle, link_id } => {
            return json!({ "kind": "Disagreed", "handle": handle.0, "link_id": link_id.0 });
        }
        PimdirSyncEvent::Refused { handle, reason } => {
            return json!({ "kind": "Refused", "handle": handle.0, "reason": reason });
        }
        event => panic!("unexpected event {event:?}"),
    };
    json!({ "kind": kind, "handle": handle.0 })
}

/// Runs a sync here rather than through the store's runner, so the report
/// of the pages that landed before an interruption is read all the same
/// (SYNC §5); whether the engine itself failed.
fn sync(
    store: &mut PimdirSourceStore,
    remote: &mut Scripted,
    params: PimdirSyncParams,
    report: &mut PimdirSyncReport,
) -> bool {
    let engine = pin!(pimdir_sync(Io::<PimdirEngine>::new(), params, report));
    let mut pump = Pump::<PimdirEngine, _, _>::new(engine, ReadBufferNone::default());
    loop {
        let (request, answer) = match pump.resume() {
            PumpState::Complete(out) => return out.is_err(),
            PumpState::Yielded { request, answer } => (request, answer),
        };
        let request = match request {
            PimdirEngineYield::Store(request) => {
                answer.reply(PimdirEngineOutput::Store(store.serve(request).unwrap()));
                continue;
            }
            PimdirEngineYield::Remote(request) => request,
        };
        answer.reply(PimdirEngineOutput::Remote(match request {
            PimdirRemoteYield::Enumerate(params) => {
                match remote.enumerate(&params.collection, params.request) {
                    Ok(listed) => PimdirRemoteOutput::Enumerate(listed),
                    Err(_) => return false,
                }
            }
            PimdirRemoteYield::Fetch(params) => PimdirRemoteOutput::Fetch(
                remote
                    .fetch(&params.collection, params.handles, params.tier)
                    .unwrap(),
            ),
            PimdirRemoteYield::Push(params) => {
                PimdirRemoteOutput::Push(remote.push(&params.collection, params.changes).unwrap())
            }
        }));
    }
}

/// Runs one case's verb.
fn run(store: &mut PimdirSourceStore, case: &Value, remote: &mut Scripted) -> Ran {
    let run = &case["run"];
    let collection = run["collection"].as_str().unwrap();
    let mut failed = false;
    let mut parked = None;
    let mut unlisted = 0;
    let events = match run["verb"].as_str().unwrap() {
        "sync" => {
            let mut params = store
                .prepare_sync(collection, options(&run["options"]), remote.scope_bound())
                .unwrap();
            params.heads = remote.heads();
            let mut report = PimdirSyncReport::default();
            failed = sync(store, remote, params, &mut report);
            parked = report.parked;
            unlisted = report.unlisted;
            report.events
        }
        "upgrade" => {
            let handles = run["handles"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .map(PimdirHandle::from)
                .collect();
            let tier = match run["tier"].as_str() {
                Some("Full") => PimdirTier::Full,
                _ => PimdirTier::Meta,
            };
            store
                .upgrade(
                    collection,
                    handles,
                    tier,
                    (&options(&run["options"])).into(),
                    remote,
                )
                .unwrap()
                .events
        }
        "mutate" => {
            let mutation = mutation(
                store,
                collection,
                &run["mutation"],
                &remote.kind,
                &remote.bodies,
            );
            match mutation.map(|mutation| store.mutate(collection, mutation)) {
                Some(Ok(report)) => report.events,
                Some(Err(_)) | None => {
                    failed = true;
                    Vec::new()
                }
            }
        }
        "rekey" => {
            let accept = run["options"]["accept_absences"].as_bool().unwrap_or(false);
            let report = store.rekey(collection, accept, remote).unwrap();
            parked = report.parked;
            report.events
        }
        "open" => {
            store.open_collection(collection).unwrap();
            Vec::new()
        }
        verb => panic!("unsupported verb {verb}"),
    };

    Ran {
        pushes: std::mem::take(&mut remote.pushes),
        events: events.iter().map(event_json).collect(),
        failed,
        parked,
        unlisted,
    }
}

/// Every row of a table the case expects, projected onto the keys the
/// expected rows carry, bodies by label.
fn actual_rows(conn: &Connection, bodies: &Bodies, table: &str, expected: &[Value]) -> Vec<Value> {
    // NOTE: rows are compared on the columns the case names (SYNC §11).
    let keys: Vec<String> = expected
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|row| row.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();

    let query = match table {
        "items" => {
            "SELECT i.collection, i.link_id, i.seq, CASE WHEN i.flags_known = 1 THEN trim(CASE WHEN i.marks & 1 THEN '\\Seen ' ELSE '' END || CASE WHEN i.marks & 2 THEN '\\Answered ' ELSE '' END || CASE WHEN i.marks & 4 THEN '\\Flagged ' ELSE '' END || CASE WHEN i.marks & 8 THEN '\\Draft ' ELSE '' END || CASE WHEN i.marks & 16 THEN '\\Deleted ' ELSE '' END || i.keywords) END, (SELECT o.hash FROM objects o WHERE o.id = i.object), i.level, i.deleted, i.retained_at, i.retained_by, i.sort_key, i.conflicted, (SELECT o.hash FROM objects o WHERE o.id = i.conflict_object) FROM items i ORDER BY i.collection, i.link_id"
        }
        "bindings" => {
            "SELECT b.collection, i.link_id, b.source, b.handle, CASE WHEN b.base_flags_known = 1 THEN trim(CASE WHEN b.base_marks & 1 THEN '\\Seen ' ELSE '' END || CASE WHEN b.base_marks & 2 THEN '\\Answered ' ELSE '' END || CASE WHEN b.base_marks & 4 THEN '\\Flagged ' ELSE '' END || CASE WHEN b.base_marks & 8 THEN '\\Draft ' ELSE '' END || CASE WHEN b.base_marks & 16 THEN '\\Deleted ' ELSE '' END || b.base_keywords) END, (SELECT o.hash FROM objects o WHERE o.id = b.base_object), b.base_revision, b.base_present, b.conflicted, b.conflict_revision, (SELECT o.hash FROM objects o WHERE o.id = b.conflict_object), (SELECT o.hash FROM objects o WHERE o.id = b.shared_object), b.round, b.refusal, b.refused_key, b.server_object_id FROM bindings b JOIN items i ON i.id = b.item ORDER BY b.collection, i.link_id, b.source"
        }
        "sources" => {
            "SELECT collection, source, checkpoint, round, round_started_at, round_since, round_until, round_cursor, round_checkpoint, covered_at, covered_since, covered_until, round_band FROM sources ORDER BY collection, source"
        }
        "collections" => {
            "SELECT id, account, kind, conflict, generation, name, role FROM collections ORDER BY id"
        }
        "addresses" => {
            "SELECT i.collection, i.link_id, a.role, a.position, a.value, a.name FROM summary_value a JOIN items i ON i.id = a.item WHERE a.role NOT IN ('in-reply-to', 'category') ORDER BY i.collection, i.link_id, a.role, a.position"
        }
        "references" => {
            "SELECT from_kind, from_link_id, to_kind, to_link_id, role, origin FROM item_reference ORDER BY from_kind, from_link_id, to_kind, to_link_id, role"
        }
        "supersessions" => {
            "SELECT i.collection, i.link_id, j.collection, j.link_id FROM supersessions s JOIN items i ON i.id = s.item JOIN items j ON j.id = s.by_item ORDER BY i.collection, i.link_id"
        }
        _ => panic!("unknown table {table}"),
    };

    let mut stmt = conn.prepare(query).unwrap();
    let rows = stmt
        .query_map([], |row| {
            let mut object = Map::new();
            let mut get = |name: &str, value: Value| {
                if keys.iter().any(|key| key == name) {
                    object.insert(name.to_string(), value);
                }
            };
            match table {
                "items" => {
                    get("collection", json!(row.get::<_, String>(0)?));
                    get("link_id", json!(row.get::<_, String>(1)?));
                    get("seq", json!(row.get::<_, i64>(2)?));
                    get("flags", flags_json(&row.get::<_, Option<String>>(3)?));
                    get("object", bodies.label(row.get(4)?));
                    get("level", json!(row.get::<_, i64>(5)?));
                    get("deleted", json!(row.get::<_, i64>(6)?));
                    get(
                        "retained",
                        json!(row.get::<_, Option<String>>(7)?.is_some()),
                    );
                    get("retained_by", json!(row.get::<_, Option<String>>(8)?));
                    get("sort_key", json!(row.get::<_, String>(9)?));
                    get("conflicted", json!(row.get::<_, i64>(10)?));
                    get("conflict_object", bodies.label(row.get(11)?));
                }
                "bindings" => {
                    get("collection", json!(row.get::<_, String>(0)?));
                    get("link_id", json!(row.get::<_, String>(1)?));
                    get("source", json!(row.get::<_, String>(2)?));
                    get("handle", json!(row.get::<_, String>(3)?));
                    get("base_flags", flags_json(&row.get::<_, Option<String>>(4)?));
                    get("base_object", bodies.label(row.get(5)?));
                    get("base_revision", json!(row.get::<_, Option<String>>(6)?));
                    get("base_present", json!(row.get::<_, i64>(7)?));
                    get("conflicted", json!(row.get::<_, i64>(8)?));
                    get("conflict_revision", json!(row.get::<_, Option<String>>(9)?));
                    get("conflict_object", bodies.label(row.get(10)?));
                    get("shared_object", bodies.label(row.get(11)?));
                    get("round", json!(row.get::<_, Option<i64>>(12)?));
                    get("refusal", json!(row.get::<_, Option<String>>(13)?));
                    get("refused_key", json!(row.get::<_, Option<String>>(14)?));
                    get("server_object_id", json!(row.get::<_, Option<String>>(15)?));
                }
                "sources" => {
                    get("collection", json!(row.get::<_, String>(0)?));
                    get("source", json!(row.get::<_, String>(1)?));
                    let checkpoint: Option<Vec<u8>> = row.get(2)?;
                    get(
                        "checkpoint",
                        json!(checkpoint.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())),
                    );
                    let text = |bytes: Option<Vec<u8>>| {
                        json!(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
                    };
                    get("round", json!(row.get::<_, i64>(3)?));
                    get(
                        "round_open",
                        json!(row.get::<_, Option<String>>(4)?.is_some()),
                    );
                    get("round_since", json!(row.get::<_, Option<String>>(5)?));
                    get("round_until", json!(row.get::<_, Option<String>>(6)?));
                    get("round_cursor", text(row.get(7)?));
                    get("round_checkpoint", text(row.get(8)?));
                    get("covered", json!(row.get::<_, Option<String>>(9)?.is_some()));
                    get("covered_since", json!(row.get::<_, Option<String>>(10)?));
                    get("covered_until", json!(row.get::<_, Option<String>>(11)?));
                    get("round_band", json!(row.get::<_, bool>(12)?));
                }
                "collections" => {
                    get("id", json!(row.get::<_, String>(0)?));
                    get("account", json!(row.get::<_, Option<String>>(1)?));
                    get("kind", json!(row.get::<_, String>(2)?));
                    get("conflict", json!(row.get::<_, String>(3)?));
                    get("generation", json!(row.get::<_, i64>(4)?));
                    get("name", json!(row.get::<_, String>(5)?));
                    get("role", json!(row.get::<_, Option<String>>(6)?));
                }
                "addresses" => {
                    get("collection", json!(row.get::<_, String>(0)?));
                    get("link_id", json!(row.get::<_, String>(1)?));
                    get("role", json!(row.get::<_, String>(2)?));
                    get("position", json!(row.get::<_, i64>(3)?));
                    get("address", json!(row.get::<_, String>(4)?));
                    get("name", json!(row.get::<_, Option<String>>(5)?));
                }
                "references" => {
                    get("from_kind", json!(row.get::<_, String>(0)?));
                    get("from_link_id", json!(row.get::<_, String>(1)?));
                    get("to_kind", json!(row.get::<_, String>(2)?));
                    get("to_link_id", json!(row.get::<_, String>(3)?));
                    get("role", json!(row.get::<_, String>(4)?));
                    get("origin", json!(row.get::<_, String>(5)?));
                }
                "supersessions" => {
                    get("collection", json!(row.get::<_, String>(0)?));
                    get("link_id", json!(row.get::<_, String>(1)?));
                    get("by_collection", json!(row.get::<_, String>(2)?));
                    get("by_link_id", json!(row.get::<_, String>(3)?));
                }
                _ => unreachable!(),
            }
            Ok(Value::Object(object))
        })
        .unwrap();

    rows.map(Result::unwrap).collect()
}

/// The summary rows the case expects, read from the summary of the
/// component each names and its lists.
fn actual_summaries(conn: &Connection, expected: &[Value]) -> Vec<Value> {
    expected
        .iter()
        .map(|entry| {
            let table = entry["table"].as_str().unwrap();
            let (columns, lists): (Vec<String>, Vec<String>) = entry["row"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .partition(|column| list_role(table, column).is_none());
            let key = params![
                entry["collection"].as_str().unwrap(),
                entry["link_id"].as_str().unwrap()
            ];
            let query = format!(
                "SELECT {} FROM summary WHERE item = (SELECT id FROM items WHERE collection = ?1 AND link_id = ?2) AND component = ?3",
                columns
                    .iter()
                    .map(|column| summary_column(table, column))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let row = conn
                .query_row(
                    &query,
                    params![
                        entry["collection"].as_str().unwrap(),
                        entry["link_id"].as_str().unwrap(),
                        component(table),
                    ],
                    |row| {
                        let mut object = Map::new();
                        for (at, column) in columns.iter().enumerate() {
                            let value: rusqlite::types::Value = row.get(at)?;
                            let value = match value {
                                rusqlite::types::Value::Null => Value::Null,
                                rusqlite::types::Value::Integer(i) => json!(i),
                                rusqlite::types::Value::Real(f) => json!(f),
                                rusqlite::types::Value::Text(t) => json!(t),
                                rusqlite::types::Value::Blob(_) => Value::Null,
                            };
                            object.insert(column.clone(), value);
                        }
                        Ok(Value::Object(object))
                    },
                )
                .unwrap_or(Value::Null);
            let mut row = row;
            if let Value::Object(object) = &mut row {
                for column in lists {
                    let role = list_role(table, &column).unwrap();
                    let values: Vec<String> = conn
                        .prepare(
                            "SELECT value FROM summary_value \
                             WHERE item = (SELECT id FROM items WHERE collection = ?1 AND link_id = ?2) \
                             AND role = ?3 ORDER BY position",
                        )
                        .unwrap()
                        .query_map(params![key[0], key[1], role], |r| r.get(0))
                        .unwrap()
                        .map(Result::unwrap)
                        .collect();
                    object.insert(column, json!(values));
                }
            }
            json!({
                "table": table,
                "collection": entry["collection"],
                "link_id": entry["link_id"],
                "row": row,
            })
        })
        .collect()
}

/// One column of a case's summary row and its value.
type Column<'a> = (&'a String, &'a Value);

/// The component of the summary a case's table names (STORAGE §4.4).
fn component(table: &str) -> &'static str {
    match table {
        "mail_summary" => "mail",
        "contact_summary" => "contact",
        "event_summary" => "event",
        "task_summary" => "task",
        "journal_summary" => "journal",
        "file_summary" => "file",
        other => panic!("no summary table {other}"),
    }
}

/// The column of `summary` a case's summary column is kept in.
fn summary_column<'a>(table: &str, column: &'a str) -> &'a str {
    match (table, column) {
        ("mail_summary", "message_id") => "uid",
        ("mail_summary", "subject") | ("contact_summary", "fn") | ("file_summary", "name") => {
            "title"
        }
        ("event_summary" | "task_summary" | "journal_summary", "summary") => "title",
        ("contact_summary", "kind") => "card_kind",
        (_, column) => column,
    }
}

/// The role of `summary_value` a summary list a case states as an array
/// is kept under (STORAGE §4.4), `None` for a column of the summary's own.
fn list_role(table: &str, column: &str) -> Option<&'static str> {
    match (table, column) {
        ("mail_summary", "in_reply_to") => Some("in-reply-to"),
        ("task_summary", "categories") => Some("category"),
        _ => None,
    }
}

/// Compares the objects a case states after its run (SYNC §11): each one's
/// row, and the file the run leaves under its name, missing for `blob`
/// false, failing its name for `corrupt` true, else holding bytes that hash
/// to it.
fn assert_objects(label: &str, dir: &Path, conn: &Connection, spec: &Path, objects: &Value) {
    let blobs = PimdirBlobs::open(dir);
    for (object, stated) in objects.as_object().expect("objects by label") {
        let fixture = stated["body"].as_str().expect("the object's body");
        let body = fs::read(spec.join("vectors").join(fixture)).unwrap();
        let name = hash::hash(&body);
        let row = conn
            .query_row(
                "SELECT count(*) FROM objects WHERE hash = ?1",
                [&name.0],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        let rows = i64::from(stated["row"].as_bool() != Some(false));
        assert_eq!(row, rows, "{label}: object {object}'s rows");

        let held = fs::read(blobs.path(&name).unwrap()).ok();
        match (stated["blob"].as_bool(), stated["corrupt"].as_bool()) {
            (Some(false), _) => {
                assert!(held.is_none(), "{label}: object {object} has no file")
            }
            (_, Some(true)) => assert!(
                held.is_some_and(|held| hash::hash(&held) != name),
                "{label}: object {object} holds bytes failing its name"
            ),
            _ => assert!(
                held.is_some_and(|held| hash::hash(&held) == name),
                "{label}: object {object} holds bytes hashing to its name"
            ),
        }
    }
}

fn assert_same_set(label: &str, table: &str, mut expected: Vec<Value>, actual: Vec<Value>) {
    // NOTE: each row is compared on the columns its own expected row names
    // (SYNC §11), the two paired by the columns naming the row.
    const NAMING: [&str; 6] = ["id", "collection", "link_id", "source", "role", "position"];
    let mut actual: Vec<Value> = actual
        .into_iter()
        .map(|row| {
            let paired = expected.iter().find(|wanted| {
                NAMING
                    .iter()
                    .filter(|key| wanted.get(**key).is_some())
                    .all(|key| wanted[*key] == row[*key])
            });
            match (paired, row.as_object()) {
                (Some(wanted), Some(columns)) => Value::Object(
                    columns
                        .iter()
                        .filter(|(key, _)| wanted.get(key.as_str()).is_some())
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
                _ => row,
            }
        })
        .collect();
    let key = |value: &Value| value.to_string();
    expected.sort_by_key(key);
    actual.sort_by_key(key);
    assert_eq!(
        expected, actual,
        "{label}: {table} rows differ\nexpected {expected:#?}\nactual {actual:#?}"
    );
}

/// The pushes in order, each projected onto the keys the case carries for
/// it (SYNC §11): kind, handle, key, and what the kind carries.
fn assert_same_pushes(label: &str, expected: &[Value], actual: &[Value]) {
    assert_eq!(
        expected.len(),
        actual.len(),
        "{label}: pushes differ\nexpected {expected:#?}\nactual {actual:#?}"
    );
    for (expected, actual) in expected.iter().zip(actual) {
        let projected: Map<String, Value> = expected
            .as_object()
            .unwrap()
            .keys()
            .map(|key| (key.clone(), actual[key].clone()))
            .collect();
        assert_eq!(
            expected,
            &Value::Object(projected),
            "{label}: push differs\nexpected {expected:#?}\nactual {actual:#?}"
        );
    }
}

#[test]
fn every_sync_vector_reproduces() {
    let spec = spec_dir();

    let mut paths: Vec<PathBuf> = fs::read_dir(spec.join("vectors/sync"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "the sync vectors carry no case");

    let outcomes = paths
        .iter()
        .map(|path| {
            let case = path.file_stem().unwrap().to_string_lossy().into_owned();
            (case, pending::check(|| reproduce(&spec, path)))
        })
        .collect();
    pending::settle("sync", outcomes);
}

/// Builds one case into a store, runs it and compares what it expects.
fn reproduce(spec: &Path, path: &Path) {
    {
        let case: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let label = format!(
            "{}: {}",
            path.file_name().unwrap().to_string_lossy(),
            case["label"].as_str().unwrap_or("")
        );
        println!("{label}");
        // NOTE: a case of another format version states fields this
        // runner would read under another meaning, or not at all (SYNC
        // §11), so it is refused rather than run.
        assert_eq!(case["v"], 11, "{label}: the sync format's version");
        let dir = tempfile::tempdir().unwrap();
        let bodies = seed(dir.path(), spec, &case["store"]);

        let run_spec = &case["run"];
        let collection = run_spec["collection"].as_str().unwrap();
        let kind = case["store"]["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"].as_str() == Some(collection))
            .and_then(|c| c["kind"].as_str())
            .unwrap_or("")
            .to_string();
        let remote_spec = &case["remote"];
        let pages: Vec<PimdirRemoteSnapshot> = match remote_spec["pages"].as_array() {
            Some(pages) => pages
                .iter()
                .map(|page| Scripted::page(spec, &kind, page))
                .collect(),
            None => remote_spec["snapshot"]
                .as_object()
                .map(|_| Scripted::page(spec, &kind, &remote_spec["snapshot"]))
                .into_iter()
                .collect(),
        };
        let mut remote = Scripted {
            spec: spec.to_path_buf(),
            kind,
            bodies: bodies.clone(),
            pages,
            interrupted_after: remote_spec["interrupted_after"]
                .as_u64()
                .map(|after| after as usize),
            served: 0,
            cursor_rejected: remote_spec["cursor_rejected"].as_bool().unwrap_or(false),
            scope_bound: remote_spec["scope_bound"].as_bool().unwrap_or(true),
            heads: remote_spec["heads"].as_array().into_iter().flatten().fold(
                PimdirHeads::NONE,
                |heads, kind| match kind.as_str() {
                    Some("delta") => PimdirHeads {
                        delta: true,
                        ..heads
                    },
                    Some("band") => PimdirHeads {
                        band: true,
                        ..heads
                    },
                    other => panic!("unknown head kind {other:?}"),
                },
            ),
            head: remote_spec.get("head").cloned(),
            fetch: case["remote"]["fetch"]
                .as_object()
                .cloned()
                .unwrap_or_default(),
            outcomes: case["expect"]["outcomes"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            pushes: Vec::new(),
        };

        let mut store = PimdirStore::open(dir.path())
            .unwrap()
            .for_source(run_spec["source"].as_str().unwrap())
            .unwrap();
        let Ran {
            pushes,
            events,
            failed,
            parked,
            unlisted,
        } = run(&mut store, &case, &mut remote);
        drop(store);
        assert!(
            remote.head.is_none(),
            "{label}: the run listed no head, the case scripts one"
        );

        let expected_pushes = case["expect"]["pushes"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_same_pushes(&label, &expected_pushes, &pushes);
        // NOTE: compared as a multiset: vector 41 lists its events out of
        // the handle order every other case keeps (36 included), so no
        // walk reproduces both orders.
        let mut expected_events = case["expect"]["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut events = events;
        expected_events.sort_by_key(|event| event.to_string());
        events.sort_by_key(|event| event.to_string());
        assert_eq!(expected_events, events, "{label}: events differ");

        let expect_failed = case["expect"]["failed"].as_bool().unwrap_or(false);
        assert_eq!(expect_failed, failed, "{label}: the run failing differs");
        let expect_parked = case["expect"]["parked"]
            .as_object()
            .map(|parked| PimdirParked {
                absent: parked["absent"].as_u64().unwrap() as usize,
                bound: parked["bound"].as_u64().unwrap() as usize,
            });
        assert_eq!(expect_parked, parked, "{label}: the park differs");
        let expect_unlisted = case["expect"]["unlisted"].as_u64().unwrap_or(0) as usize;
        assert_eq!(
            expect_unlisted, unlisted,
            "{label}: the bindings left unlisted differ"
        );

        let conn = Connection::open(dir.path().join("pimdir.db")).unwrap();
        let expect = case["expect"]["store"].as_object().unwrap();
        for (table, rows) in expect {
            if table == "objects" {
                assert_objects(&label, dir.path(), &conn, spec, rows);
                continue;
            }
            let expected = rows.as_array().cloned().unwrap_or_default();
            let actual = match table.as_str() {
                "summaries" => actual_summaries(&conn, &expected),
                table => actual_rows(&conn, &bodies, table, &expected),
            };
            assert_same_set(&label, table, expected, actual);
        }
    }
}

/// The mutate cases the queue's drain disagrees with, each with its reason
/// (cairn/changes/what-the-consumers-need report.md): none known.
const DRAIN_KNOWN: &[(&str, &str)] = &[];

/// Every mutate case a queue action expresses, its item bound by one
/// source, drained from the queue to the rows `store.mutate` leaves (SYNC
/// §7, STORAGE §14, §15): a `SetFlags`, a `Remove`, a `Move`, a `Copy` and
/// an `Edit` overruling nothing. The vectors have no drain verb, so the
/// drain is held to the mutate case's rows, its events and pushes being the
/// mutation's own.
#[test]
fn every_expressible_mutate_vector_drains_to_its_rows() {
    let spec = spec_dir();
    let mut paths: Vec<PathBuf> = fs::read_dir(spec.join("vectors/sync"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();

    let mut drained = 0;
    let mut disagreeing = Vec::new();
    for path in &paths {
        let case: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let Some(rows) = drain_case(&spec, &case) else {
            continue;
        };
        drained += 1;
        let known = DRAIN_KNOWN.iter().any(|(case, _)| *case == stem);
        match (rows, known) {
            (Ok(()), true) => disagreeing.push(format!("{stem}: listed known, agrees")),
            (Err(err), false) => disagreeing.push(format!("{stem}: {err}")),
            _ => {}
        }
    }
    assert!(
        drained > 0,
        "no mutate case is expressible as a queue action"
    );
    assert!(disagreeing.is_empty(), "{disagreeing:#?}");
}

/// One mutate case enqueued and drained: `None` when no queue action
/// expresses it, else whether the rows agree with the case's.
fn drain_case(spec: &Path, case: &Value) -> Option<Result<(), String>> {
    let run = &case["run"];
    if run["verb"].as_str() != Some("mutate") {
        return None;
    }
    let sources: BTreeSet<&str> = case["store"]["bindings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|binding| binding["source"].as_str())
        .collect();
    if sources.len() != 1 {
        return None;
    }
    let mutation = &run["mutation"];
    let collection = run["collection"].as_str().unwrap();
    let seq = || mutation["seq"].as_i64().expect("the item's seq");
    let to = || PimdirCollectionId::from(mutation["to"].as_str().unwrap());

    let dir = tempfile::tempdir().unwrap();
    let bodies = seed(dir.path(), spec, &case["store"]);
    let resolves = |value: &Value| {
        value.as_array().map(|labels| {
            labels
                .iter()
                .map(|label| PimdirHash::from(bodies.hash(label).expect("a body label")))
                .collect::<Vec<_>>()
        })
    };
    let (action, object) = match mutation["kind"].as_str().unwrap() {
        "SetFlags" => (
            codec::PimdirAction::SetFlags {
                seq: seq(),
                flags: flags(&mutation["flags"]),
                base: mutation.get("base").map(flags),
            },
            None,
        ),
        "Remove" => (
            codec::PimdirAction::Remove {
                seq: seq(),
                if_match: bodies.hash(&mutation["if_match"]).map(PimdirHash::from),
                resolves: resolves(&mutation["resolves"]),
            },
            None,
        ),
        "Move" => (
            codec::PimdirAction::Move {
                seq: seq(),
                to: to(),
            },
            None,
        ),
        "Copy" => (
            codec::PimdirAction::Copy {
                seq: seq(),
                to: to(),
            },
            None,
        ),
        "Edit" if !mutation["overrule"].as_bool().unwrap_or(false) => {
            let (object, _) = bodies.object(&mutation["object"]);
            (
                codec::PimdirAction::Update {
                    seq: seq(),
                    object: object.hash.clone(),
                    if_match: bodies.hash(&mutation["if_match"]).map(PimdirHash::from),
                    resolves: resolves(&mutation["resolves"]),
                },
                Some(object),
            )
        }
        _ => return None,
    };

    let mut producer = PimdirProducer::open(dir.path(), "vectors").unwrap();
    if producer
        .enqueue(collection, &action, object.as_ref())
        .is_err()
    {
        return None;
    }
    drop(producer);
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source(run["source"].as_str().unwrap())
        .unwrap();
    store.drain().unwrap();
    drop(store);

    let conn = Connection::open(dir.path().join("pimdir.db")).unwrap();
    let expect = case["expect"]["store"].as_object().unwrap();
    for (table, rows) in expect {
        if table == "objects" {
            continue;
        }
        let mut expected = rows.as_array().cloned().unwrap_or_default();
        let mut actual = match table.as_str() {
            "summaries" => actual_summaries(&conn, &expected),
            table => actual_rows(&conn, &bodies, table, &expected),
        };
        expected.sort_by_key(|row| row.to_string());
        actual.sort_by_key(|row| row.to_string());
        if expected != actual {
            return Some(Err(format!(
                "{table} rows differ:\n  expected {expected:?}\n  drained {actual:?}"
            )));
        }
    }
    Some(Ok(()))
}
