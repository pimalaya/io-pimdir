//! Single-source round-trip (write, reopen, load, lookup, drop, GC) and
//! two-source propagation (a copy appears on the other side, a delete
//! lingers as a tombstone): the N=1 and N=2 cases of the same store.

#![cfg(feature = "client")]

use std::{path::Path, pin::pin};

use io_free::{
    buffer::ReadBufferNone,
    io::Io,
    pump::{Pump, PumpState},
};
use io_pimdir::{
    change::{PimdirDropReason, PimdirWriteOp},
    collection::{PimdirCheckpoint, PimdirCollectionId},
    coroutine::{PimdirStoreOutput, PimdirStoreSeam, PimdirStoreYield, PimdirWritten},
    load::PimdirLoadSelection,
    mutate::{PimdirMutateParams, PimdirMutation, pimdir_mutate},
    object::{PimdirHash, PimdirObject},
    placement::{
        PimdirBase, PimdirFlags, PimdirHandle, PimdirLevel, PimdirLinkId, PimdirOrigin,
        PimdirPlacement, PimdirStatus,
    },
};
use io_pimdir::{
    client::{PimdirSourceStore, PimdirStore},
    summary::{PimdirSummary, mail::PimdirMailSummary},
};

/// Runs a `pimdir_mutate` against the store to completion, the same
/// load/write pump a client runs, so a test exercises the real staged
/// mutation path end to end.
fn run_mutation(store: &mut PimdirSourceStore, collection: &str, mutation: PimdirMutation) {
    let params = PimdirMutateParams::new(collection, mutation);
    let mutate = pin!(pimdir_mutate(Io::<PimdirStoreSeam>::new(), params));
    let mut pump = Pump::<PimdirStoreSeam, _, _>::new(mutate, ReadBufferNone::default());
    loop {
        let (request, answer) = match pump.resume() {
            PumpState::Yielded { request, answer } => (request, answer),
            PumpState::Complete(result) => {
                result.unwrap();
                return;
            }
        };
        answer.reply(match request {
            PimdirStoreYield::Load(params) => {
                PimdirStoreOutput::Load(store.load(&params.collection, &params.selection).unwrap())
            }
            PimdirStoreYield::Write(ops) => {
                store.write(ops).unwrap();
                PimdirStoreOutput::Write(PimdirWritten::default())
            }
            PimdirStoreYield::Lookup(links) => panic!("unexpected lookup of {links:?}"),
            PimdirStoreYield::Verify(hashes) => panic!("unexpected verification of {hashes:?}"),
        });
    }
}

fn inbox() -> PimdirCollectionId {
    PimdirCollectionId("INBOX".into())
}

/// A hydrated, linked placement with a matching base (so it projects clean).
fn placement(handle: &str, link: &str, hash: &str, flags: &[&str]) -> PimdirPlacement {
    let flags = PimdirFlags::from_iter(flags.iter().copied());
    PimdirPlacement {
        sort_key: Default::default(),
        collection: inbox(),
        handle: PimdirHandle(handle.into()),
        link_id: Some(PimdirLinkId(link.into())),
        object: Some(PimdirHash(hash.into())),
        level: PimdirLevel::Full,
        summary: None,
        flags: flags.clone(),
        status: PimdirStatus::Clean,
        conflict_revision: None,
        conflict_object: None,
        base: Some(PimdirBase {
            flags,
            revision: None,
            object: Some(PimdirHash(hash.into())),
        }),
        origin: None,
        server_object_id: None,
    }
}

/// A `Meta`-tier linked placement with no body: a summary is known, the
/// object is not local yet.
fn meta_placement(handle: &str, link: &str, subject: &str) -> PimdirPlacement {
    let summary = PimdirSummary::Mail(PimdirMailSummary {
        subject: subject.into(),
        ..Default::default()
    });
    PimdirPlacement {
        sort_key: Default::default(),
        collection: inbox(),
        handle: PimdirHandle(handle.into()),
        link_id: Some(PimdirLinkId(link.into())),
        object: None,
        level: PimdirLevel::Meta,
        summary: Some(summary),
        flags: PimdirFlags::default(),
        status: PimdirStatus::Clean,
        conflict_revision: None,
        conflict_object: None,
        base: Some(PimdirBase {
            flags: PimdirFlags::default(),
            revision: None,
            object: None,
        }),
        origin: None,
        server_object_id: None,
    }
}

fn store_object(hash: &str, body: &[u8]) -> PimdirWriteOp {
    PimdirWriteOp::StoreObject {
        object: PimdirObject {
            hash: PimdirHash(hash.into()),
            size: body.len(),
        },
        body: Some(body.to_vec()),
    }
}

fn blob_exists(dir: &Path, hash: &str) -> bool {
    dir.join("objects").join(&hash[0..2]).join(hash).exists()
}

#[test]
fn single_source_write_reopen_lookup_and_gc() {
    let dir = tempfile::tempdir().unwrap();
    // NOTE: the name of the bytes stored, which a lookup reads and checks
    // before answering it (STORAGE §7).
    let abc = io_pimdir::hash::hash(b"abc").0;

    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();
    store
        .write(vec![
            store_object(&abc, b"abc"),
            PimdirWriteOp::UpsertPlacement(placement("1", "mid:a", &abc, &["\\Seen"])),
            PimdirWriteOp::SetCheckpoint {
                collection: inbox(),
                checkpoint: PimdirCheckpoint(vec![1, 2, 3]),
            },
        ])
        .unwrap();
    assert!(blob_exists(dir.path(), &abc), "blob written");

    // reopen: the item, its flags, its body and the checkpoint survive
    drop(store);
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();
    let loaded = store.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    assert_eq!(loaded.placements.len(), 1);
    assert_eq!(loaded.placements[0].object, Some(PimdirHash(abc.clone())));
    assert!(loaded.placements[0].flags.contains("\\Seen"));
    assert_eq!(loaded.checkpoint, Some(PimdirCheckpoint(vec![1, 2, 3])));

    let known = store
        .lookup_objects(&[PimdirLinkId("mid:a".into())])
        .unwrap();
    assert_eq!(
        known
            .get(&PimdirLinkId("mid:a".into()))
            .and_then(|held| held.first())
            .map(|held| &held.object.hash),
        Some(&PimdirHash(abc.clone()))
    );

    // dropping the only binding retires the item: gone from the seam,
    // kept in the trash with its body
    store
        .write(vec![PimdirWriteOp::DropPlacement {
            collection: inbox(),
            handle: PimdirHandle("1".into()),
            reason: PimdirDropReason::Deleted,
        }])
        .unwrap();
    assert!(
        store
            .load(&inbox(), &PimdirLoadSelection::All)
            .unwrap()
            .placements
            .is_empty()
    );
    let retained = store.list_retained(inbox(), None, 10).unwrap();
    assert_eq!(retained.len(), 1);
    assert!(blob_exists(dir.path(), &abc), "the body is kept");

    // purging is what orphans the blob, and it stays until a collector
    // runs
    assert!(store.purge(inbox(), retained[0].seq).unwrap());
    assert!(blob_exists(dir.path(), &abc), "no write collects");

    let collected = store.collect_garbage().unwrap();
    assert_eq!((collected.objects, collected.blobs), (1, 1));
    assert!(!blob_exists(dir.path(), &abc), "orphan blob collected");
}

#[test]
fn collection_kind_is_declared_and_survives_a_lazy_write() {
    let dir = tempfile::tempdir().unwrap();
    let store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();

    // unknown until declared
    assert_eq!(store.collection_kind("INBOX").unwrap(), None);

    // declaring creates the collection with its media type
    store.ensure_collection("INBOX", "message/rfc822").unwrap();
    assert_eq!(
        store.collection_kind("INBOX").unwrap().as_deref(),
        Some("message/rfc822")
    );

    // a write's lazy `ENSURE_COLLECTION` must not clobber the kind
    let mut store = store;
    store
        .write(vec![PimdirWriteOp::SetCheckpoint {
            collection: inbox(),
            checkpoint: PimdirCheckpoint(vec![9]),
        }])
        .unwrap();
    assert_eq!(
        store.collection_kind("INBOX").unwrap().as_deref(),
        Some("message/rfc822"),
        "a sync write preserves the declared kind"
    );

    // redeclaring updates it
    store.ensure_collection("INBOX", "text/vcard").unwrap();
    assert_eq!(
        store.collection_kind("INBOX").unwrap().as_deref(),
        Some("text/vcard")
    );
}

#[test]
fn two_source_copy_and_delete_propagation() {
    let dir = tempfile::tempdir().unwrap();
    let mut left = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("left")
        .unwrap();
    let mut right = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("right")
        .unwrap();

    // the item lands on the left source only
    left.write(vec![
        store_object(
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
            b"abc",
        ),
        PimdirWriteOp::UpsertPlacement(placement(
            "L1",
            "mid:a",
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
            &["\\Seen"],
        )),
    ])
    .unwrap();

    // right does not hold it yet, but the body is hydrated, so it
    // projects a Created copy
    let right_view = right.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    assert_eq!(right_view.placements.len(), 1);
    assert_eq!(right_view.placements[0].status, PimdirStatus::Created);
    assert_eq!(
        right_view.placements[0].object,
        Some(PimdirHash(
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe".into()
        ))
    );

    // right accepts the copy, binding its own handle
    right
        .write(vec![PimdirWriteOp::UpsertPlacement(placement(
            "R1",
            "mid:a",
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
            &["\\Seen"],
        ))])
        .unwrap();

    // left deletes it, and the item lingers because right still holds it
    left.write(vec![PimdirWriteOp::DropPlacement {
        collection: inbox(),
        handle: PimdirHandle("L1".into()),
        reason: PimdirDropReason::Deleted,
    }])
    .unwrap();

    // right now sees a tombstone: the delete propagated as a pending
    // remove
    let right_view = right.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    assert_eq!(right_view.placements.len(), 1);
    assert_eq!(right_view.placements[0].status, PimdirStatus::Tombstone);
    // left no longer holds it, so it projects nothing rather than a
    // re-copy
    assert!(
        left.load(&inbox(), &PimdirLoadSelection::All)
            .unwrap()
            .placements
            .is_empty()
    );
}

#[test]
fn client_reads_collections_items_page_and_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();
    store.ensure_collection("INBOX", "message/rfc822").unwrap();

    // three live items, out of link-id order on write
    store
        .write(vec![
            store_object("cafebabecafebabecafebabecafebabecafebabecafebabecafe", b"a"),
            store_object("cafebabfcafebabfcafebabfcafebabfcafebabfcafebabfcafe", b"b"),
            store_object("cafebacccafebacccafebacccafebacccafebacccafebacccafe", b"c"),
            PimdirWriteOp::UpsertPlacement(placement(
                "3",
                "mid:c",
                "cafebacccafebacccafebacccafebacccafebacccafebacccafe",
                &[],
            )),
            PimdirWriteOp::UpsertPlacement(placement(
                "1",
                "mid:a",
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                &["\\Seen"],
            )),
            PimdirWriteOp::UpsertPlacement(placement(
                "2",
                "mid:b",
                "cafebabfcafebabfcafebabfcafebabfcafebabfcafebabfcafe",
                &[],
            )),
        ])
        .unwrap();

    // list_collections surfaces the declared kind
    let collections = store.list_collections().unwrap();
    assert_eq!(collections.len(), 1);
    assert_eq!(collections[0].id, "INBOX");
    assert_eq!(collections[0].kind, "message/rfc822");

    // keyset pagination: ordered by link_id, `after` exclusive
    let page1 = store.list_items("INBOX", None, 2).unwrap();
    assert_eq!(
        page1
            .iter()
            .map(|i| i.link_id.0.as_str())
            .collect::<Vec<_>>(),
        ["mid:a", "mid:b"]
    );
    let cursor = page1.last().unwrap().link_id.0.clone();
    let page2 = store.list_items("INBOX", Some(&cursor), 2).unwrap();
    assert_eq!(
        page2
            .iter()
            .map(|i| i.link_id.0.as_str())
            .collect::<Vec<_>>(),
        ["mid:c"]
    );

    // full items carry their object and level, and flags round-trip
    assert_eq!(page1[0].level, PimdirLevel::Full);
    assert_eq!(
        page1[0].object,
        Some(PimdirHash(
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe".into()
        ))
    );
    assert!(page1[0].flags.contains("\\Seen"));

    // every item carries a public id, monotonic in insert order
    assert_eq!(
        store.get_item("INBOX", page1[0].seq).unwrap().unwrap().seq,
        page1[0].seq
    );

    // get_item keys on the public seq: a hit resolves to the link id, a
    // miss is None
    let seq_b = page1[1].seq; // mid:b
    assert_eq!(
        store.get_item("INBOX", seq_b).unwrap().unwrap().link_id.0,
        "mid:b"
    );
    assert!(store.get_item("INBOX", 9999).unwrap().is_none());

    assert_eq!(store.count_items("INBOX").unwrap(), 3);
}

#[test]
fn client_read_surfaces_level_for_a_meta_only_item() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();

    store
        .write(vec![PimdirWriteOp::UpsertPlacement(meta_placement(
            "1", "mid:a", "hi",
        ))])
        .unwrap();

    // the only item in a fresh collection gets public seq 1
    let item = store.get_item("INBOX", 1).unwrap().unwrap();
    // availability-aware: a hydrate is needed, and the caller can tell
    // without touching the blob store
    assert_eq!(item.level, PimdirLevel::Meta);
    assert!(item.object.is_none());
    assert_eq!(item.summary.unwrap().title(), "hi");
}

#[test]
fn public_seq_is_message_scoped_global_and_never_reused() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();
    for collection in ["INBOX", "Archives", "Sent"] {
        store
            .ensure_collection(collection, "message/rfc822")
            .unwrap();
    }

    // two messages in INBOX
    store
        .write(vec![
            PimdirWriteOp::UpsertPlacement(meta_placement("1", "mid:a", "a")),
            PimdirWriteOp::UpsertPlacement(meta_placement("2", "mid:b", "b")),
        ])
        .unwrap();
    let seq = |store: &PimdirStore, coll: &str, link: &str| {
        store
            .list_items(coll, None, 100)
            .unwrap()
            .into_iter()
            .find(|i| i.link_id.0 == link)
            .map(|i| i.seq)
    };
    let a = seq(&store, "INBOX", "mid:a").unwrap();
    let b = seq(&store, "INBOX", "mid:b").unwrap();
    assert!(b > a, "store-global and monotonic: {a} then {b}");

    // the same message filed in another mailbox keeps the same id: the id
    // belongs to the message, not the placement
    let mut a_in_arch = meta_placement("A1", "mid:a", "a");
    a_in_arch.collection = PimdirCollectionId("Archives".into());
    store
        .write(vec![PimdirWriteOp::UpsertPlacement(a_in_arch)])
        .unwrap();
    assert_eq!(
        seq(&store, "Archives", "mid:a"),
        Some(a),
        "a message keeps one id across every mailbox it is filed in"
    );
    // and `seq_for_link` agrees from either collection
    assert_eq!(store.seq_for_link("Archives", "mid:a").unwrap(), Some(a));

    // a different message draws the next store-global id: ids do not
    // restart per mailbox, so they never clash
    let mut s = meta_placement("S1", "mid:s", "s");
    s.collection = PimdirCollectionId("Sent".into());
    store
        .write(vec![PimdirWriteOp::UpsertPlacement(s)])
        .unwrap();
    let s_seq = seq(&store, "Sent", "mid:s").unwrap();
    assert!(
        s_seq > b,
        "a new message takes the next global id: {s_seq} > {b}"
    );

    // retire `mid:b`, then add a new message: b's id is never reused, and
    // a revive keeps the id it retired with
    store
        .write(vec![PimdirWriteOp::DropPlacement {
            collection: inbox(),
            handle: PimdirHandle("2".into()),
            reason: PimdirDropReason::Deleted,
        }])
        .unwrap();
    store
        .write(vec![PimdirWriteOp::UpsertPlacement(meta_placement(
            "3",
            "mid:c",
            "{\"v\":1}",
        ))])
        .unwrap();
    let c = seq(&store, "INBOX", "mid:c").unwrap();
    assert!(
        c > s_seq,
        "a dropped message's id is never reused: next is {c}"
    );
}

#[test]
fn client_read_excludes_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let mut left = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("left")
        .unwrap();
    let mut right = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("right")
        .unwrap();

    // two items on left, only `mid:a` also bound on right
    left.write(vec![
        store_object("cafebabecafebabecafebabecafebabecafebabecafebabecafe", b"a"),
        store_object("cafebabfcafebabfcafebabfcafebabfcafebabfcafebabfcafe", b"b"),
        PimdirWriteOp::UpsertPlacement(placement(
            "LA",
            "mid:a",
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
            &[],
        )),
        PimdirWriteOp::UpsertPlacement(placement(
            "LB",
            "mid:b",
            "cafebabfcafebabfcafebabfcafebabfcafebabfcafebabfcafe",
            &[],
        )),
    ])
    .unwrap();
    right.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    right
        .write(vec![PimdirWriteOp::UpsertPlacement(placement(
            "RA",
            "mid:a",
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
            &[],
        ))])
        .unwrap();

    // left drops `mid:a` and right still holds it, so it lingers as a
    // tombstone while `mid:b` stays live
    left.write(vec![PimdirWriteOp::DropPlacement {
        collection: inbox(),
        handle: PimdirHandle("LA".into()),
        reason: PimdirDropReason::Deleted,
    }])
    .unwrap();

    // the client read excludes the tombstone selectively
    let items = left.list_items("INBOX", None, 10).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i.link_id.0.as_str())
            .collect::<Vec<_>>(),
        ["mid:b"]
    );
    assert_eq!(left.count_items("INBOX").unwrap(), 1);
    // `mid:a`, public seq 1, is a tombstone and excluded from the read
    assert!(left.get_item("INBOX", 1).unwrap().is_none());
}

#[test]
fn a_body_streams_in_and_back_out() {
    use std::io::{Read, Write};

    let dir = tempfile::tempdir().unwrap();
    let store = PimdirStore::open(dir.path()).unwrap();
    let blobs = store.blobs();

    // stream a body in, in chunks, committed under the hash of its bytes
    let mut w = store.blob_stage().writer().unwrap();
    w.write_all(b"hello ").unwrap();
    w.write_all(b"world").unwrap();
    let object = w.commit().unwrap();
    assert_eq!(object.size, 11);
    assert_eq!(object.hash, blobs.hash(b"hello world"));
    assert!(
        blob_exists(dir.path(), &object.hash.0),
        "committed to the shard path"
    );

    // read it back as a stream and buffered: both see the same bytes
    let mut file = blobs.reader(&object.hash).unwrap().unwrap();
    let mut streamed = Vec::new();
    file.read_to_end(&mut streamed).unwrap();
    assert_eq!(streamed, b"hello world");
    assert_eq!(blobs.get(&object.hash).unwrap().unwrap(), b"hello world");

    // a missing object streams as None, and a malformed name builds no path
    assert!(
        blobs
            .reader(&blobs.hash(b"never stored"))
            .unwrap()
            .is_none()
    );
    let refused = blobs
        .reader(&PimdirHash("00000000".into()))
        .err()
        .expect("a malformed name is refused");
    assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn a_byteless_store_object_indexes_a_streamed_blob() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();
    let blobs = store.blobs();

    // the consumer streams the blob into place during a fetch
    let mut w = store.blob_stage().writer().unwrap();
    w.write_all(b"streamed-body").unwrap();
    let object = w.commit().unwrap();
    let hash = object.hash.0.clone();

    // then the write batch records the object with no bytes, plus a
    // placement pointing at it
    store
        .write(vec![
            PimdirWriteOp::StoreObject { object, body: None },
            PimdirWriteOp::UpsertPlacement(placement("1", "mid:a", &hash, &["\\Seen"])),
        ])
        .unwrap();

    // reopen: the object survived indexing, its blob is the streamed
    // bytes, and a placement references it so nothing collected it
    drop(store);
    let store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();
    let loaded = store.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    assert_eq!(loaded.placements[0].object, Some(PimdirHash(hash.clone())));
    assert_eq!(
        blobs.get(&PimdirHash(hash)).unwrap().unwrap(),
        b"streamed-body"
    );
}

#[test]
fn a_shared_blob_survives_until_its_last_referrer_is_purged() {
    // two items pointing at one content hash hold it with a refcount
    // above 1, so losing one keeps the blob and only the last release
    // collects it. Retention adds a second holder: a retired row pins its
    // body exactly as a live one does, so both must be purged.
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();

    store
        .write(vec![
            store_object(
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                b"shared body",
            ),
            PimdirWriteOp::UpsertPlacement(placement(
                "1",
                "mid:a",
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                &["\\Seen"],
            )),
            PimdirWriteOp::UpsertPlacement(placement(
                "2",
                "mid:b",
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                &["\\Seen"],
            )),
        ])
        .unwrap();
    assert!(
        blob_exists(
            dir.path(),
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe"
        ),
        "shared blob written"
    );

    // drop the first referrer: it is retired, and the blob stays for both
    // the second item and the retained row
    store
        .write(vec![PimdirWriteOp::DropPlacement {
            collection: inbox(),
            handle: PimdirHandle("1".into()),
            reason: PimdirDropReason::Deleted,
        }])
        .unwrap();
    assert_eq!(
        store
            .load(&inbox(), &PimdirLoadSelection::All)
            .unwrap()
            .placements
            .len(),
        1
    );
    assert!(
        blob_exists(
            dir.path(),
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe"
        ),
        "blob kept while a second item still references it"
    );

    // drop the last live referrer: nothing is live any more, yet both
    // retained rows still pin the body
    store
        .write(vec![PimdirWriteOp::DropPlacement {
            collection: inbox(),
            handle: PimdirHandle("2".into()),
            reason: PimdirDropReason::Deleted,
        }])
        .unwrap();
    assert!(
        store
            .load(&inbox(), &PimdirLoadSelection::All)
            .unwrap()
            .placements
            .is_empty()
    );
    let retained = store.list_retained(inbox(), None, 10).unwrap();
    assert_eq!(retained.len(), 2);
    assert!(
        blob_exists(
            dir.path(),
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe"
        ),
        "both rows pin it"
    );

    // purging the first releases one reference, and the blob outlives it
    assert!(store.purge(inbox(), retained[0].seq).unwrap());
    assert!(
        blob_exists(
            dir.path(),
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe"
        ),
        "blob kept while the second retained row still references it"
    );

    // purging the last orphans it, and the collector unlinks it
    let report = store.purge(inbox(), retained[1].seq).unwrap();
    assert!(report);
    assert!(
        blob_exists(
            dir.path(),
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe"
        ),
        "no purge collects"
    );

    store.collect_garbage().unwrap();
    assert!(
        !blob_exists(
            dir.path(),
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe"
        ),
        "blob collected once its last referrer is purged"
    );
}

#[test]
fn a_flag_only_update_keeps_the_body() {
    // a flag change updates the item row in place and must not disturb
    // the object refcount, so the body stays put
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();

    store
        .write(vec![
            store_object(
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                b"abc",
            ),
            PimdirWriteOp::UpsertPlacement(placement(
                "1",
                "mid:a",
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                &["\\Seen"],
            )),
        ])
        .unwrap();

    // re-upsert the same item with a different flag set
    store
        .write(vec![PimdirWriteOp::UpsertPlacement(placement(
            "1",
            "mid:a",
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
            &["\\Seen", "\\Flagged"],
        ))])
        .unwrap();

    let loaded = store.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    assert_eq!(loaded.placements.len(), 1);
    assert!(loaded.placements[0].flags.contains("\\Flagged"));
    assert_eq!(
        loaded.placements[0].object,
        Some(PimdirHash(
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe".into()
        ))
    );
    assert!(
        blob_exists(
            dir.path(),
            "cafebabecafebabecafebabecafebabecafebabecafebabecafe"
        ),
        "a flag-only change leaves the body intact"
    );
}

#[test]
fn a_staged_remove_hides_the_item_but_keeps_it_pending_a_sync() {
    // a client-staged Remove drops the item from the read surface yet
    // keeps the binding, so the next sync still pushes the expunge
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("right")
        .unwrap();
    store
        .write(vec![
            store_object(
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                b"abc",
            ),
            PimdirWriteOp::UpsertPlacement(placement(
                "1",
                "mid:a",
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                &["\\Seen"],
            )),
        ])
        .unwrap();
    assert_eq!(store.count_items("INBOX").unwrap(), 1);

    run_mutation(
        &mut store,
        "INBOX",
        PimdirMutation::Remove {
            handle: PimdirHandle("1".into()),
            if_match: None,
            resolves: None,
        },
    );

    // gone from the live-only client read surface
    assert_eq!(store.count_items("INBOX").unwrap(), 0);
    assert!(store.list_items("INBOX", None, 100).unwrap().is_empty());

    // but still projected as a Tombstone on reopen, so the next sync
    // pushes the remove against the kept remote handle
    let reopened = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("right")
        .unwrap();
    let projected = reopened
        .load(&inbox(), &PimdirLoadSelection::All)
        .unwrap()
        .placements;
    assert_eq!(projected.len(), 1, "the binding is kept for the sync");
    assert_eq!(projected[0].status, PimdirStatus::Tombstone);
    assert!(
        projected[0].base.is_some(),
        "based, so the sync pushes a remove"
    );
}

#[test]
fn a_staged_move_empties_the_source_and_fills_the_target() {
    // a move stages a target create and a source tombstone: the source
    // empties, the target gains the item under the same message-scoped
    // seq, and each side projects the push its next sync derives
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("right")
        .unwrap();
    store
        .write(vec![
            store_object(
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                b"abc",
            ),
            PimdirWriteOp::UpsertPlacement(placement(
                "1",
                "mid:a",
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                &["\\Seen"],
            )),
        ])
        .unwrap();
    let seq = store.list_items("INBOX", None, 100).unwrap()[0].seq;

    run_mutation(
        &mut store,
        "INBOX",
        PimdirMutation::Move {
            handle: PimdirHandle("1".into()),
            target: PimdirCollectionId("Archive".into()),
        },
    );

    // the source empties and the target gains it, sharing the seq
    assert_eq!(store.count_items("INBOX").unwrap(), 0);
    let archived = store.list_items("Archive", None, 100).unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].link_id.0, "mid:a");
    assert_eq!(
        archived[0].seq, seq,
        "the moved message keeps its public id"
    );

    // the source projects a Tombstone and the target a base-less pending
    // push, both derived on the next sync
    let inbox_proj = store
        .load(&inbox(), &PimdirLoadSelection::All)
        .unwrap()
        .placements;
    assert_eq!(inbox_proj.len(), 1);
    assert_eq!(inbox_proj[0].status, PimdirStatus::Tombstone);
    let archive_proj = store
        .load(
            &PimdirCollectionId("Archive".into()),
            &PimdirLoadSelection::All,
        )
        .unwrap()
        .placements;
    assert_eq!(archive_proj.len(), 1);
    assert_ne!(
        archive_proj[0].status,
        PimdirStatus::Clean,
        "a pending push"
    );
    assert!(
        archive_proj[0].base.is_none(),
        "no base yet: the sync appends it"
    );

    // both halves are derived from the bindings (SYNC §3), so a reopen
    // reads them the same: the create copies from the source member it
    // still binds, the tombstone relocates into the pending create
    let reopened = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("right")
        .unwrap();
    let inbox_proj = reopened
        .load(&inbox(), &PimdirLoadSelection::All)
        .unwrap()
        .placements;
    assert_eq!(
        inbox_proj[0].origin,
        Some(PimdirOrigin {
            collection: PimdirCollectionId("Archive".into()),
            handle: PimdirHandle("\u{1}mid:a".into()),
        }),
        "the tombstone's destination, under the pending create's handle"
    );
    let archive_proj = reopened
        .load(
            &PimdirCollectionId("Archive".into()),
            &PimdirLoadSelection::All,
        )
        .unwrap()
        .placements;
    assert_eq!(
        archive_proj[0].origin,
        Some(PimdirOrigin {
            collection: inbox(),
            handle: PimdirHandle("1".into()),
        }),
        "the create's origin"
    );
    let by_key = reopened
        .load(
            &inbox(),
            &PimdirLoadSelection::Links(vec![PimdirLinkId("mid:a".into())]),
        )
        .unwrap()
        .placements;
    assert_eq!(by_key[0].origin, inbox_proj[0].origin, "whatever the scope");
}

#[test]
fn a_handles_load_reads_only_its_own_handles() {
    // STORAGE §14: a Handles load reads the placements of the handles it
    // names, not every one the source holds
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("right")
        .unwrap();
    let named = |handle: &str| PimdirPlacement {
        collection: inbox(),
        handle: PimdirHandle(handle.into()),
        link_id: Some(PimdirLinkId(format!("mid:{handle}"))),
        object: None,
        level: PimdirLevel::Meta,
        summary: None,
        sort_key: Default::default(),
        flags: PimdirFlags::default(),
        status: PimdirStatus::Clean,
        conflict_revision: None,
        conflict_object: None,
        base: None,
        origin: None,
        server_object_id: None,
    };
    store
        .write(vec![
            PimdirWriteOp::UpsertPlacement(named("p1")),
            PimdirWriteOp::UpsertPlacement(named("p2")),
        ])
        .unwrap();

    let all = store.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    assert_eq!(all.placements.len(), 2);

    let batch = store
        .load(
            &inbox(),
            &PimdirLoadSelection::Handles(vec![PimdirHandle("p2".into())]),
        )
        .unwrap();
    assert_eq!(batch.placements.len(), 1);
    assert_eq!(batch.placements[0].handle, PimdirHandle("p2".into()));
    assert_eq!(batch.placements[0].level, PimdirLevel::Meta);
}

#[test]
fn an_unknown_flag_set_stores_no_row_and_loads_back_unknown() {
    // spec §13 keeps the two absences apart: NULL means nothing has read
    // the markers, '[]' that the item carries none. A placement read so
    // storing '[]' would claim the second while only the first is true.
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();

    let mut unread = placement(
        "1",
        "mid:a",
        "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
        &[],
    );
    unread.flags = PimdirFlags::Unknown;
    unread.base = None;
    let known_empty = placement(
        "2",
        "mid:b",
        "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
        &[],
    );

    store
        .write(vec![
            store_object(
                "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
                b"abc",
            ),
            PimdirWriteOp::UpsertPlacement(unread),
            PimdirWriteOp::UpsertPlacement(known_empty),
        ])
        .unwrap();

    let conn = rusqlite::Connection::open(dir.path().join("pimdir.db")).unwrap();
    let stored: Vec<(i64, String)> = conn
        .prepare("SELECT flags_known, keywords FROM items i ORDER BY link_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        stored,
        vec![(0, String::new()), (1, String::new())],
        "unknown, then known-empty"
    );
    drop(conn);

    let loaded = store.load(&inbox(), &PimdirLoadSelection::All).unwrap();
    let mut placements = loaded.placements;
    placements.sort_by_key(|p| p.handle.0.clone());
    assert!(placements[0].flags.is_unknown());
    assert_eq!(placements[1].flags, PimdirFlags::default());
}

#[test]
fn a_base_of_nothing_round_trips_as_a_base() {
    // a source reporting no revision, no body and markers nobody has read
    // still agreed, and that agreement is what tells a pending push from
    // a settled one. Inferring the base's presence from its three
    // nullable columns loses exactly this shape.
    let dir = tempfile::tempdir().unwrap();
    let mut store = PimdirStore::open(dir.path())
        .unwrap()
        .for_source("local")
        .unwrap();

    let mut placement = placement(
        "1",
        "mid:a",
        "cafebabecafebabecafebabecafebabecafebabecafebabecafe",
        &[],
    );
    placement.object = None;
    placement.level = PimdirLevel::Meta;
    placement.flags = PimdirFlags::Unknown;
    placement.base = Some(PimdirBase {
        flags: PimdirFlags::Unknown,
        revision: None,
        object: None,
    });
    store
        .write(vec![PimdirWriteOp::UpsertPlacement(placement)])
        .unwrap();

    let loaded = store
        .load(&inbox(), &PimdirLoadSelection::All)
        .unwrap()
        .placements;
    assert_eq!(loaded.len(), 1);
    let base = loaded[0]
        .base
        .as_ref()
        .expect("the agreement survives the round trip");
    assert!(base.flags.is_unknown());
    assert_eq!(loaded[0].status, PimdirStatus::Clean, "not a pending push");
}
