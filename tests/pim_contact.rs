//! The contact capabilities of the io-pim backend over real stores: the
//! address books and cards listed, read and staged, the pages of a listing
//! and of a search, and the account a store of several domains is read
//! for.

#![cfg(all(feature = "client", feature = "pim", feature = "contact"))]

use std::{
    error::Error,
    fs::{self, Permissions},
    future::Future,
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::pin,
    task::{Context, Poll, Waker},
};

use io_free::{io::Io, vocab::Request};
use io_pim::{
    capability::{PimCapabilities, PimCapability, PimDomain, PimSupport},
    collection::{
        PimCollection, PimCollectionCreateParams, PimCollectionDeleteParams,
        PimCollectionListParams, PimCollectionUpdateParams, PimItem, PimItemAddParams,
        PimItemAdded, PimItemDeleteParams, PimItemGetParams, PimItemListParams, PimItemSummary,
        PimItemUpdateParams, PimItems, PimNote,
    },
    contact::{
        PimAddressbookCreate, PimAddressbookDelete, PimAddressbookList, PimAddressbookUpdate,
        PimCardAdd, PimCardDelete, PimCardGet, PimCardList, PimCardSummary, PimCardUpdate,
    },
    error::PimError,
};
use io_pimdir::{
    capability::{
        COLLECTION_CREATE, CONTACTS_CARD_ADD, CONTACTS_CARD_UPDATE, PimdirCapability, PimdirSupport,
    },
    change::PimdirWriteOp,
    client::{
        PimdirError, PimdirStore,
        pim::{
            CARD_KIND, MAIL_KIND, PimdirItemDomain, PimdirPimConfig, PimdirPimError,
            PimdirPimSession, PimdirStoreLevel, SCAN_BATCH,
        },
    },
    codec::PimdirAction,
    collection::{PimdirCheckpoint, PimdirCollectionId, PimdirScope},
    placement::{
        PimdirBase, PimdirFlags, PimdirHandle, PimdirLevel, PimdirPlacement, PimdirStatus,
    },
    summary::contact,
};
use tempfile::TempDir;

const BOOK: &str = "book";
const TEAM: &str = "team";

/// The one request of an application that yields none.
struct Silent;

impl Request for Silent {
    type Params = ();
    type Output<'a> = ();
}

/// The output of a capability, which never waits on its host.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a capability waited on its host"),
    }
}

const IO: Io<Silent> = Io::new();

/// A vCard 4.0 of `uid` and `name`, then `lines`, each ending CRLF.
fn card(uid: &str, name: &str, lines: &str) -> Vec<u8> {
    format!("BEGIN:VCARD\r\nVERSION:4.0\r\nUID:{uid}\r\nFN:{name}\r\n{lines}END:VCARD\r\n")
        .into_bytes()
}

/// Declares `collection` of `kind`, synced by `source` and grouped under
/// `account` when named, as a first sync finding it empty leaves it.
fn synced(root: &Path, source: &str, account: Option<&str>, collection: &str, kind: &str) {
    let mut store = PimdirStore::open(root).unwrap().for_source(source).unwrap();
    if let Some(account) = account {
        store = store.for_account(account);
    }
    store.ensure_collection(collection, kind).unwrap();
    let id = || PimdirCollectionId::from(collection);
    store
        .write(vec![PimdirWriteOp::SetCheckpoint {
            collection: id(),
            checkpoint: PimdirCheckpoint(Vec::new()),
        }])
        .unwrap();
    store
        .write(vec![
            PimdirWriteOp::OpenRound {
                collection: id(),
                scope: PimdirScope::unbounded(),
                band: false,
            },
            PimdirWriteOp::CloseRound {
                collection: id(),
                coverage: PimdirScope::unbounded(),
                checkpoint: None,
            },
        ])
        .unwrap();
}

/// The write of the card `body` at `handle` of `collection`, its body
/// never fetched.
fn unfetched(collection: &str, handle: &str, body: &[u8]) -> PimdirWriteOp {
    let derived = contact::derive(body);
    let flags = PimdirFlags::default();
    PimdirWriteOp::UpsertPlacement(PimdirPlacement {
        collection: PimdirCollectionId::from(collection),
        handle: PimdirHandle(handle.into()),
        link_id: Some(derived.link_id),
        object: None,
        level: PimdirLevel::Meta,
        summary: derived.summary,
        sort_key: derived.sort_key,
        flags: flags.clone(),
        status: PimdirStatus::Clean,
        conflict_revision: None,
        server_object_id: None,
        conflict_object: None,
        base: Some(PimdirBase {
            flags,
            revision: None,
            object: None,
        }),
        origin: None,
    })
}

/// Applies `writes` as the `carddav` source.
fn write(root: &Path, writes: Vec<PimdirWriteOp>) {
    let mut store = PimdirStore::open(root)
        .unwrap()
        .for_source("carddav")
        .unwrap();
    store.write(writes).unwrap();
}

/// Writes into `collection` a card whose body was never fetched.
fn bodiless(root: &Path, collection: &str, body: &[u8]) {
    let link_id = contact::derive(body).link_id;
    let handle = format!("{}.vcf", link_id.as_str());
    write(root, vec![unfetched(collection, &handle, body)]);
}

/// Applies the queue as the store's owner does.
fn drain(root: &Path) {
    let store = PimdirStore::open(root).unwrap();
    store.for_source("carddav").unwrap().drain().unwrap();
}

/// A backend over the store at `root`, and its session.
struct Opened {
    config: PimdirPimConfig,
    session: PimdirPimSession,
}

impl Opened {
    fn new(root: &Path, account: Option<&str>) -> Self {
        let config = PimdirPimConfig {
            root: root.to_path_buf(),
            account: account.map(String::from),
            producer: "pim-test".into(),
            outbox: None,
            copy: false,
        };
        let session = PimdirPimSession::open(&config).unwrap();
        Self { config, session }
    }

    fn list(&mut self, skip: usize, take: Option<usize>) -> Result<PimItems, PimError> {
        let params = PimItemListParams {
            collection: BOOK,
            skip,
            take,
        };
        now(self.config.card_list(IO, &mut self.session, &params))
    }

    fn get(&mut self, collection: &str, id: &str) -> Result<PimItem, PimError> {
        let params = PimItemGetParams { collection, id };
        let read = now(self.config.card_get(IO, &mut self.session, &params));
        read.map(|read| read.item)
    }

    fn add(&mut self, collection: &str, contents: &[u8]) -> Result<PimItemAdded, PimError> {
        let params = PimItemAddParams {
            collection,
            contents,
        };
        now(self.config.card_add(IO, &mut self.session, &params))
    }

    fn update(
        &mut self,
        id: &str,
        contents: &[u8],
        if_match: Option<&str>,
    ) -> Result<Vec<PimNote>, PimError> {
        let params = PimItemUpdateParams {
            collection: BOOK,
            id,
            contents,
            if_match,
            read: None,
        };
        let updated = now(self.config.card_update(IO, &mut self.session, &params));
        updated.map(|updated| {
            assert_eq!(updated.etag, None, "the owner gives the version");
            updated.notes
        })
    }

    fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<Vec<PimNote>, PimError> {
        let params = PimItemDeleteParams {
            collection: BOOK,
            id,
            if_match,
        };
        let deleted = now(self.config.card_delete(IO, &mut self.session, &params));
        deleted.map(|deleted| deleted.notes)
    }

    /// The addressbooks as `card_list` names them.
    fn addressbooks(&mut self) -> Result<Vec<PimCollection>, PimError> {
        let params = PimCollectionListParams;
        let listed = now(self.config.addressbook_list(IO, &mut self.session, &params));
        listed.map(|listed| listed.collections)
    }

    /// The id of the card named `name`.
    fn id_of(&mut self, name: &str) -> String {
        let listed = self.list(0, None).unwrap();
        let named = listed.items.iter().find(|item| full_name(item) == name);
        named.unwrap().id.clone()
    }
}

/// The full name of a card, read from its contents, else its summary.
fn full_name(item: &PimItem) -> String {
    if let Some(contents) = &item.contents {
        let text = String::from_utf8_lossy(contents);
        let mut lines = text.lines();
        return lines.find_map(|l| l.strip_prefix("FN:")).unwrap().into();
    }
    match &item.summary {
        Some(PimItemSummary::Card(card)) => card.full_name.clone(),
        summary => panic!("no card summary: {summary:?}"),
    }
}

fn names(items: &[PimItem]) -> Vec<String> {
    items.iter().map(full_name).collect()
}

/// The failure of the store or of the backend an error originates from.
fn origin(err: &PimError) -> &PimdirPimError {
    let mut failure = err.origin.as_ref().unwrap().downcast_ref().unwrap();
    while let PimdirPimError::Context { cause, .. } = failure {
        failure = cause;
    }
    failure
}

fn code(err: &PimError) -> &'static str {
    err.code.name()
}

/// A store whose `carddav` source syncs the address books `book` and
/// `team`, holding in `book` Carol, Alice and Bob, whose bodies are local,
/// and Dan, whose was never fetched.
fn store() -> (TempDir, Opened) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    synced(root, "carddav", None, BOOK, CARD_KIND);
    synced(root, "carddav", None, TEAM, CARD_KIND);
    synced(root, "imap", None, "imap/INBOX", MAIL_KIND);

    let mut opened = Opened::new(root, None);
    for (uid, name) in [("carol", "Carol"), ("alice", "Alice"), ("bob", "Bob")] {
        let email = format!("EMAIL:{uid}@example.org\r\n");
        opened.add(BOOK, &card(uid, name, &email)).unwrap();
    }
    drain(root);
    bodiless(root, BOOK, &card("dan", "Dan", "EMAIL:dan@example.org\r\n"));

    (dir, opened)
}

/// Declares `rows` for the `carddav` source.
fn declare(root: &Path, account: Option<&str>, rows: &[(&str, PimdirSupport, Option<&str>)]) {
    let mut store = PimdirStore::open(root).unwrap();
    if let Some(account) = account {
        store = store.for_account(account);
    }
    let rows: Vec<_> = rows
        .iter()
        .map(|(name, support, detail)| PimdirCapability {
            collection: None,
            name: (*name).into(),
            support: *support,
            detail: detail.map(String::from),
        })
        .collect();
    store.declare("carddav", &rows).unwrap();
}

#[test]
fn the_address_books_of_the_account_list_by_name() {
    let (dir, mut opened) = store();
    PimdirStore::open(dir.path())
        .unwrap()
        .set_collection_role(TEAM, Some("default"))
        .unwrap();

    let books = opened.addressbooks().unwrap();
    let shown: Vec<_> = books
        .iter()
        .map(|book| (book.id.as_str(), book.name.as_str(), book.default))
        .collect();
    assert_eq!(shown, [(BOOK, BOOK, false), (TEAM, TEAM, true)]);
}

/// The sync declares an address book: each write is refused, a creation
/// naming one the store holds as a duplicate, by its id else its name.
#[test]
fn an_address_book_is_never_written() {
    let (_dir, mut opened) = store();
    let mut create = |id, name| {
        let params = PimCollectionCreateParams {
            id,
            name,
            description: None,
            color: None,
        };
        let created = opened
            .config
            .addressbook_create(IO, &mut opened.session, &params);
        now(created).unwrap_err()
    };

    for err in [create(Some(BOOK), "New"), create(None, BOOK)] {
        assert_eq!(code(&err), "addressbook-duplicate");
        assert_eq!(
            err.text,
            "Cannot create address book `book`: it exists already"
        );
    }

    let err = create(None, "New");
    assert_eq!(code(&err), "unsupported");
    assert_eq!(
        err.text,
        "The pimdir backend cannot create an addressbook: the collection row is the sync's to \
         write. Create it on the server and sync"
    );

    let params = PimCollectionUpdateParams {
        id: BOOK,
        name: Some("New"),
        description: None,
        color: None,
    };
    let updated = opened
        .config
        .addressbook_update(IO, &mut opened.session, &params);
    assert_eq!(code(&now(updated).unwrap_err()), "unsupported");

    let params = PimCollectionDeleteParams { id: BOOK };
    let deleted = opened
        .config
        .addressbook_delete(IO, &mut opened.session, &params);
    assert_eq!(code(&now(deleted).unwrap_err()), "unsupported");
}

/// A listing goes by display name; a card whose body is not local lists
/// with what the store keeps of it, and no version.
#[test]
fn a_card_never_fetched_lists_with_its_summary() {
    let (_dir, mut opened) = store();

    let listed = opened.list(0, None).unwrap();
    assert_eq!(names(&listed.items), ["Alice", "Bob", "Carol", "Dan"]);
    assert!(!listed.more);
    assert!(listed.errors.is_empty(), "{:?}", listed.errors);

    let alice = &listed.items[0];
    assert_eq!(alice.collection, BOOK);
    assert!(alice.etag.is_some());
    assert_eq!(alice.summary, None);

    let dan = &listed.items[3];
    assert_eq!((&dan.contents, &dan.etag), (&None, &None));
    let summary = PimCardSummary {
        uid: Some("dan".into()),
        full_name: "Dan".into(),
        emails: vec!["dan@example.org".into()],
    };
    assert_eq!(dan.summary, Some(PimItemSummary::Card(summary)));

    let err = opened.get(BOOK, &dan.id.clone()).unwrap_err();
    assert_eq!(code(&err), "body-pending");
    let text = format!(
        "Card `{}` in `book` is not downloaded yet (body not fetched); run a sync to hydrate it",
        dan.id
    );
    assert_eq!(err.text, text);
}

/// A body gone from the blob tree is not hydrated: no error.
#[test]
fn a_card_whose_blob_is_gone_lists_with_its_summary() {
    let (_dir, mut opened) = store();
    let id = opened.id_of("Bob");
    let stored = opened
        .session
        .find_item(PimdirItemDomain::Contact, BOOK, &id)
        .unwrap();
    let blob = opened.session.blobs.path(&stored.object.unwrap()).unwrap();
    fs::remove_file(blob).unwrap();

    let listed = opened.list(0, None).unwrap();
    assert_eq!(names(&listed.items), ["Alice", "Bob", "Carol", "Dan"]);
    assert_eq!(listed.items[1].etag, None);
    assert!(listed.errors.is_empty());
    assert_eq!(code(&opened.get(BOOK, &id).unwrap_err()), "body-pending");
}

/// A card that cannot be read holds its place in the page it falls in, and
/// is an error there alone.
#[test]
fn a_page_is_cut_over_the_places_of_the_listing() {
    let (_dir, mut opened) = store();
    let bob = opened.id_of("Bob");
    let stored = opened
        .session
        .find_item(PimdirItemDomain::Contact, BOOK, &bob)
        .unwrap();
    let blob = opened.session.blobs.path(&stored.object.unwrap()).unwrap();
    fs::set_permissions(&blob, Permissions::from_mode(0o000)).unwrap();
    if fs::read(&blob).is_ok() {
        return;
    }

    let mut page = |skip, take| {
        let page = opened.list(skip, take).unwrap();
        let failed: Vec<_> = page.errors.iter().map(|(id, _)| id.clone()).collect();
        (names(&page.items), page.more, failed)
    };
    let failed = vec![Some(bob.clone())];

    assert_eq!(page(0, Some(0)), (vec![], false, vec![]));
    assert_eq!(page(0, Some(1)), (vec!["Alice".into()], true, vec![]));
    assert_eq!(
        page(0, Some(2)),
        (vec!["Alice".into()], true, failed.clone())
    );
    assert_eq!(page(1, Some(1)), (vec![], true, failed.clone()));
    assert_eq!(
        page(2, Some(2)),
        (vec!["Carol".into(), "Dan".into()], false, vec![])
    );
    assert_eq!(page(4, Some(2)), (vec![], false, vec![]));
    assert_eq!(page(9, None), (vec![], false, vec![]));

    let listed = opened.list(0, None).unwrap();
    let (_, err) = &listed.errors[0];
    assert_eq!(code(err), "card-unreadable");
    assert_eq!(err.text, "Cannot read the card body");
    assert_eq!(err.sources.len(), 1, "{:?}", err.sources);

    let err = opened.get(BOOK, &bob).unwrap_err();
    assert_eq!(code(&err), "card-unreadable");
    assert_eq!(
        err.text,
        format!("Cannot read card `{bob}` in address book `book`")
    );
}

/// Two items of one `UID` are two cards, each under its own id and name:
/// the `UID` is shown as it is written, never the key the sync minted for
/// the second.
#[test]
fn two_items_sharing_a_uid_are_two_distinct_cards() {
    let (dir, mut opened) = store();
    let one = card("shared", "Jane Doe", "EMAIL:jane@example.org\r\n");
    let two = card("shared", "Jane Doh", "EMAIL:doh@example.org\r\n");
    let link_ids = [&one, &two].map(|body| contact::derive(body).link_id.0);
    assert_eq!(link_ids, ["shared", "shared"]);

    let first = unfetched(BOOK, "shared.vcf", &one);
    let mut second = unfetched(BOOK, "copy.vcf", &two);
    if let PimdirWriteOp::UpsertPlacement(copy) = &mut second {
        copy.link_id = copy.link_id.as_ref().map(|key| key.minted(&copy.handle));
    }
    write(dir.path(), vec![first, second]);

    let listed = opened.list(0, None).unwrap().items;
    let shared: Vec<_> = listed
        .iter()
        .filter_map(|item| match &item.summary {
            Some(PimItemSummary::Card(card)) => Some((&item.id, card)),
            _ => None,
        })
        .filter(|(_, card)| card.uid.as_deref() == Some("shared"))
        .collect();
    let shown: Vec<_> = shared
        .iter()
        .map(|(_, card)| (card.full_name.as_str(), card.emails[0].as_str()))
        .collect();
    assert_eq!(
        shown,
        [
            ("Jane Doe", "jane@example.org"),
            ("Jane Doh", "doh@example.org")
        ]
    );
    assert_ne!(shared[0].0, shared[1].0);
}

/// A listing read in batches is the whole read cut, the queue folded in:
/// a staged update under its new name, a staged removal gone.
#[test]
fn a_listing_over_several_batches_is_the_whole_read_cut() {
    let (dir, mut opened) = store();
    let first = ["Zoé", "adam", "Émile", "bob", "Bob", "", "carla", "Zoé"];
    let count = 2 * SCAN_BATCH + 10;
    let writes = (0..count).map(|index| {
        let name = format!("{} {index:04}", first[index % first.len()]);
        let body = card(&format!("u{index}"), name.trim(), "");
        unfetched(BOOK, &format!("u{index}.vcf"), &body)
    });
    write(dir.path(), writes.collect());
    assert_cut(&mut opened, count + 4);

    let renamed = opened.id_of("adam 0001");
    opened
        .update(&renamed, &card("u1", "Renamed", ""), None)
        .unwrap();
    let removed = opened.id_of("Bob 0004");
    opened.delete(&removed, None).unwrap();
    assert_cut(&mut opened, count + 3);

    let listed = opened.list(0, None).unwrap().items;
    assert_eq!(opened.id_of("Renamed"), renamed);
    assert!(listed.iter().all(|item| item.id != removed));
}

/// Fails unless each page of `book` is the one the `count` items of the
/// store, read at once, are cut to.
fn assert_cut(opened: &mut Opened, count: usize) {
    let whole = opened.session.reader.list_summaries(BOOK, None, 2 * count);
    let whole: Vec<_> = whole.unwrap().iter().map(|i| i.seq.to_string()).collect();
    assert_eq!(whole.len(), count);

    let edges = [0, 1, SCAN_BATCH - 1, SCAN_BATCH, SCAN_BATCH + 1, count];
    for skip in edges {
        let takes = edges.into_iter().map(Some);
        for take in takes.chain([None]) {
            let page = opened.list(skip, take).unwrap();
            let ids: Vec<_> = page.items.into_iter().map(|item| item.id).collect();
            let left = whole.iter().skip(skip);
            let expected: Vec<_> = left.take(take.unwrap_or(count)).cloned().collect();
            assert_eq!(ids, expected, "{take:?} after {skip}");
            assert!(page.errors.is_empty(), "{:?}", page.errors);
            let follows = take.is_some_and(|take| take > 0 && skip + take < count);
            assert_eq!(page.more, follows, "{take:?} after {skip}");
        }
    }
}

/// What does not exist is named, with what the account holds.
#[test]
fn an_unknown_address_book_or_card_is_not_found() {
    let (_dir, mut opened) = store();

    let err = opened.get("nope", "1").unwrap_err();
    assert_eq!(code(&err), "addressbook-not-found");
    assert_eq!(
        err.text,
        "Addressbook `nope` not found; this account holds: book, team"
    );
    let err = opened.add("imap/INBOX", b"").unwrap_err();
    assert_eq!(code(&err), "addressbook-not-found");

    let err = opened.get(BOOK, "alice").unwrap_err();
    assert_eq!(code(&err), "card-not-found");
    assert_eq!(err.text, "Invalid card id `alice` (expected a number)");

    let err = opened.get(BOOK, "999").unwrap_err();
    assert_eq!(code(&err), "card-not-found");
    assert_eq!(err.text, "Card `999` not found in address book `book`");
}

/// An add is named by its `UID`, or by the key the store derives from a
/// body without one; it lists once the owner applied it.
#[test]
fn an_added_card_is_queued_under_its_link_id() {
    let (dir, mut opened) = store();

    let added = opened.add(BOOK, &card("eve", "Eve", "")).unwrap();
    assert_eq!((added.id.as_str(), added.etag), ("eve", None));
    assert!(added.notes.is_empty());

    let nameless = b"BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Zed\r\nEND:VCARD\r\n";
    let added = opened.add(BOOK, nameless).unwrap();
    assert!(added.id.starts_with("hash:"), "{}", added.id);

    let pending = opened.session.reader.pending_actions(BOOK).unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].producer, "pim-test");
    assert_eq!(opened.list(0, None).unwrap().items.len(), 4);

    drain(dir.path());
    let listed = opened.list(0, None).unwrap();
    assert_eq!(
        names(&listed.items),
        ["Alice", "Bob", "Carol", "Dan", "Eve", "Zed"]
    );
}

/// A `UID` the address book holds or has queued is refused, nothing
/// staged, the store's failure kept.
#[test]
fn a_duplicate_card_is_refused() {
    let (_dir, mut opened) = store();
    opened.add(BOOK, &card("eve", "Eve", "")).unwrap();

    for (uid, held) in [("alice", "item"), ("eve", "row")] {
        let err = opened.add(BOOK, &card(uid, "Other", "")).unwrap_err();
        assert_eq!(code(&err), "item-duplicate");
        assert_eq!(err.text, "Stage the pimdir action");
        assert_eq!(err.sources.len(), 1, "{:?}", err.sources);

        let PimdirPimError::Store(failure) = origin(&err) else {
            panic!("not a store failure: {err:?}");
        };
        assert_eq!(failure.code(), "item-duplicate", "{held}");
        assert_eq!(err.sources[0], failure.to_string());
    }

    let pending = opened.session.reader.pending_actions(BOOK).unwrap();
    assert_eq!(pending.len(), 1);
}

/// An update shows on the next read, its action naming the body it was
/// made against when a version was named.
#[test]
fn an_update_is_gated_on_the_version_named() {
    let (_dir, mut opened) = store();
    let id = opened.id_of("Alice");
    let etag = opened.get(BOOK, &id).unwrap().etag.unwrap();
    let body = card("alice", "Alice B", "");

    let quoted = format!(" \"{etag}\" ");
    assert!(opened.update(&id, &body, Some(&quoted)).unwrap().is_empty());
    let read = opened.get(BOOK, &id).unwrap();
    assert_eq!(read.contents.as_deref(), Some(body.as_slice()));

    let pending = opened.session.reader.pending_actions(BOOK).unwrap();
    let PimdirAction::Update { if_match, .. } = &pending[0].action else {
        panic!("not an update: {:?}", pending[0].action);
    };
    assert_eq!(if_match.as_ref().map(|hash| &hash.0), Some(&etag));

    let err = opened.update(&id, &body, Some(&etag)).unwrap_err();
    assert_eq!(code(&err), "precondition-failed");
    let current = read.etag.unwrap();
    assert_eq!(
        err.text,
        format!(
            "Precondition failed: card `{id}` in addressbook `book` is at version `{current}`, \
             not `{etag}`; read it again"
        )
    );

    opened.update(&id, &body, None).unwrap();
    let pending = opened.session.reader.pending_actions(BOOK).unwrap();
    let PimdirAction::Update { if_match, .. } = &pending[1].action else {
        panic!("not an update: {:?}", pending[1].action);
    };
    assert_eq!(*if_match, None);

    let dan = opened.id_of("Dan");
    let err = opened.update(&dan, &body, Some("x")).unwrap_err();
    let version = "is at version `none (body not local)`, not `x`";
    assert!(err.text.contains(version), "{}", err.text);
}

#[test]
fn a_deletion_is_gated_on_the_version_named() {
    let (_dir, mut opened) = store();
    let id = opened.id_of("Alice");
    let etag = opened.get(BOOK, &id).unwrap().etag.unwrap();

    let err = opened.delete(&id, Some("stale")).unwrap_err();
    assert_eq!(code(&err), "precondition-failed");
    assert_eq!(opened.list(0, None).unwrap().items.len(), 4);

    assert!(opened.delete(&id, Some(&etag)).unwrap().is_empty());
    let listed = opened.list(0, None).unwrap();
    assert_eq!(names(&listed.items), ["Bob", "Carol", "Dan"]);
    assert_eq!(code(&opened.get(BOOK, &id).unwrap_err()), "card-not-found");
}

/// An address book no source syncs takes no write: nobody would push it.
#[test]
fn an_address_book_nobody_syncs_takes_no_write() {
    let (dir, mut opened) = store();
    PimdirStore::open(dir.path())
        .unwrap()
        .ensure_collection("local", CARD_KIND)
        .unwrap();

    let err = opened.add("local", &card("eve", "Eve", "")).unwrap_err();
    assert_eq!(
        err.text,
        "No source syncs address book `local` yet, so a card written there would be pushed by \
         nobody: run a sync first, or write into a synced address book"
    );
    assert!(matches!(
        origin(&err),
        PimdirPimError::CollectionUnsynced { .. }
    ));
}

/// What a source does in part is a note of the write, what it does not do
/// refuses it.
#[test]
fn a_partial_support_is_a_note_of_the_write() {
    let (dir, mut opened) = store();
    let detail = "photos are dropped";
    declare(
        dir.path(),
        None,
        &[
            (CONTACTS_CARD_ADD, PimdirSupport::Partial, Some(detail)),
            (CONTACTS_CARD_UPDATE, PimdirSupport::None, None),
        ],
    );

    let added = opened.add(BOOK, &card("eve", "Eve", "")).unwrap();
    let [PimNote::Partial(note)] = added.notes.as_slice() else {
        panic!("not one partial note: {:?}", added.notes);
    };
    assert!(note.contains(detail), "{note}");

    let id = opened.id_of("Alice");
    let err = opened.update(&id, &card("alice", "A", ""), None);
    let err = err.unwrap_err();
    assert_eq!(err.text, "Stage the pimdir action");
    assert!(matches!(
        origin(&err),
        PimdirPimError::Store(PimdirError::Unsupported(_))
    ));
}

/// The store holds two accounts of mail and one of contacts: contacts have
/// one account, whose collections, producer and performers are used, and
/// mail alone is ambiguous.
#[test]
fn the_account_is_the_one_of_the_domain_called() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    synced(root, "imap", Some("work"), "work/INBOX", MAIL_KIND);
    synced(root, "imap2", Some("home"), "home/INBOX", MAIL_KIND);
    synced(root, "carddav", Some("cards"), BOOK, CARD_KIND);
    declare(
        root,
        Some("cards"),
        &[
            (CONTACTS_CARD_ADD, PimdirSupport::Full, None),
            (COLLECTION_CREATE, PimdirSupport::Full, None),
        ],
    );

    let mut opened = Opened::new(root, None);
    assert_eq!(opened.addressbooks().unwrap().len(), 1);
    opened.add(BOOK, &card("eve", "Eve", "")).unwrap();
    drain(root);
    assert_eq!(names(&opened.list(0, None).unwrap().items), ["Eve"]);

    let session = &opened.session;
    let account = session.account(PimDomain::Contact).unwrap();
    assert_eq!(account.as_deref(), Some("cards"));
    let (sources, _) = session
        .performers(PimDomain::Contact, COLLECTION_CREATE)
        .unwrap();
    assert_eq!(sources, ["carddav"]);

    let err = session.account(PimDomain::Mail).unwrap_err();
    let PimdirPimError::AccountAmbiguous { domain, accounts } = &err else {
        panic!("not an ambiguous account: {err:?}");
    };
    assert_eq!(*domain, PimDomain::Mail);
    assert_eq!(*accounts, [Some("home".into()), Some("work".into())]);
    assert_eq!(
        err.to_string(),
        "The pimdir store holds several accounts of mail (home, work)"
    );
}

#[test]
fn several_accounts_of_contacts_are_refused_until_one_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    synced(root, "carddav", Some("work"), BOOK, CARD_KIND);
    synced(root, "carddav2", Some("home"), TEAM, CARD_KIND);

    let err = Opened::new(root, None).addressbooks().unwrap_err();
    assert_eq!(
        err.text,
        "The pimdir store holds several accounts of contacts (home, work)"
    );

    let books = Opened::new(root, Some("home")).addressbooks().unwrap();
    assert_eq!(books.len(), 1);
    assert_eq!(books[0].id, TEAM);

    let config = PimdirPimConfig {
        account: Some("nope".into()),
        ..Opened::new(root, None).config
    };
    let Err(PimdirPimError::AccountUnknown { account, held }) = PimdirPimSession::open(&config)
    else {
        panic!("an unknown account was opened");
    };
    assert_eq!(account, "nope");
    assert_eq!(held, [Some("home".into()), Some("work".into())]);
}

/// How the sources serve a write moves the declared row, but one the
/// backend refuses on any store stands.
#[test]
fn the_sources_support_what_the_backend_serves() {
    let (dir, opened) = store();
    declare(
        dir.path(),
        None,
        &[
            (CONTACTS_CARD_ADD, PimdirSupport::Full, None),
            (COLLECTION_CREATE, PimdirSupport::Full, None),
        ],
    );

    let support = |capability| opened.session.store_support(capability).unwrap();
    let level = |capability| support(capability).unwrap().level;
    assert_eq!(level(PimCapability::CardAdd), PimdirStoreLevel::Full);
    assert_eq!(level(PimCapability::CardUpdate), PimdirStoreLevel::None);
    assert_eq!(support(PimCapability::AddressbookCreate), None);
}

#[test]
fn a_note_of_a_level_is_short() {
    for (capability, support) in PimdirPimConfig::CAPABILITIES {
        if capability.domain() == PimDomain::Contact {
            let note = support.note().unwrap_or_default();
            assert!(note.chars().count() <= 50, "{capability}: {note}");
        }
    }

    let supports = |capability| opened_config().support(capability);
    assert_eq!(supports(PimCapability::CardRead), Some(PimSupport::Full));
}

/// A configuration opening nothing.
fn opened_config() -> PimdirPimConfig {
    PimdirPimConfig {
        root: Default::default(),
        account: None,
        producer: String::new(),
        outbox: None,
        copy: false,
    }
}

/// A write lock held past the store's patience refuses a write as busy,
/// the reads going on.
#[test]
fn a_busy_store_reads_and_refuses_a_write_as_busy() {
    let (dir, mut opened) = store();
    let held = rusqlite::Connection::open(dir.path().join("pimdir.db")).unwrap();
    held.execute_batch("BEGIN IMMEDIATE").unwrap();

    assert_eq!(opened.list(0, None).unwrap().items.len(), 4);

    let err = opened.add(BOOK, &card("eve", "Eve", "")).unwrap_err();
    assert_eq!(code(&err), "busy");
    assert!(matches!(
        origin(&err),
        PimdirPimError::Store(PimdirError::Busy)
    ));
    held.execute_batch("ROLLBACK").unwrap();

    opened.add(BOOK, &card("eve", "Eve", "")).unwrap();
}

/// A queued row that does not decode is the owner's to park: the reads
/// skip it and it lists opaque among the pending ones.
#[test]
fn a_queued_row_that_does_not_decode_fails_no_read() {
    let (dir, mut opened) = store();
    let id = opened.id_of("Alice");
    rusqlite::Connection::open(dir.path().join("pimdir.db"))
        .unwrap()
        .execute(
            "INSERT INTO queue(created_at, producer, collection, action, payload) \
             VALUES('2026-12-21T00:00:00.000Z', 'foreign', ?1, 'update', 'not json')",
            [BOOK],
        )
        .unwrap();
    opened.delete(&id, None).unwrap();

    let listed = opened.list(0, None).unwrap();
    assert_eq!(names(&listed.items), ["Bob", "Carol", "Dan"]);

    let pending = opened.session.reader.pending_actions(BOOK).unwrap();
    assert_eq!(pending.len(), 2);
    assert!(matches!(pending[0].action, PimdirAction::Unknown { .. }));
}

#[test]
fn a_root_without_a_store_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let config = PimdirPimConfig {
        root: dir.path().to_path_buf(),
        ..opened_config()
    };

    let Err(err) = PimdirPimSession::open(&config) else {
        panic!("a store was made up");
    };
    assert!(matches!(&err, PimdirPimError::Uncreated(root) if root == dir.path()));
    assert!(err.source().is_none());
}

#[cfg(all(feature = "search", feature = "indexer"))]
mod search {
    use io_pim::{
        collection::{PimItemHits, PimItemSearchParams, PimItemSummary},
        contact::{PimCardSearch, PimCardSearchParams, PimCardSearchSort},
        error::PimError,
    };
    use io_pimdir::{
        client::{
            PimdirError,
            pim::{PimdirItemDomain, PimdirPimError},
            search::{
                PimdirIndex, PimdirIndexRefreshOptions, PimdirSearchClock, PimdirSearchMatched,
                PimdirSearchOptions,
            },
        },
        search::{plan::PimdirSearchSort, query::PimdirQuery},
    };
    use tempfile::TempDir;

    use crate::{BOOK, IO, Opened, TEAM, card, code, drain, names, now, origin, store};

    /// [`store`] with Tom in `team`, indexed.
    fn indexed() -> (TempDir, Opened) {
        let (dir, mut opened) = store();
        opened
            .add(TEAM, &card("tom", "Tom", "NOTE:offsite\r\n"))
            .unwrap();
        drain(dir.path());
        refresh(&dir);
        (dir, opened)
    }

    fn refresh(dir: &TempDir) {
        PimdirIndex::open(dir.path())
            .unwrap()
            .refresh(&PimdirIndexRefreshOptions::default())
            .unwrap();
    }

    fn search(
        opened: &mut Opened,
        search: PimItemSearchParams<'_>,
    ) -> Result<PimItemHits, PimError> {
        let params = PimCardSearchParams {
            search,
            sort: PimCardSearchSort::Title,
        };
        now(opened.config.card_search(IO, &mut opened.session, &params))
    }

    fn asked(query: &str) -> PimItemSearchParams<'_> {
        PimItemSearchParams {
            query,
            collection: None,
            size: None,
            page: 1,
            token: None,
        }
    }

    /// A search runs over every address book, or one; a hit carries what
    /// the store keeps of the card, beside its contents when local.
    #[test]
    fn a_search_reads_one_address_book_or_every_one() {
        let (_dir, mut opened) = indexed();

        let found = search(&mut opened, asked("kind:contact")).unwrap();
        assert_eq!(names(&found.items), ["Alice", "Bob", "Carol", "Dan", "Tom"]);
        assert_eq!((found.page, found.next), (Some(1), None));
        assert!(found.items.iter().all(|item| {
            matches!(&item.summary, Some(PimItemSummary::Card(card)) if !card.full_name.is_empty())
        }));
        assert_eq!(found.items[3].contents, None);
        assert_eq!(found.items[4].collection, TEAM);

        let mut team = asked("kind:contact");
        team.collection = Some(TEAM);
        let found = search(&mut opened, team).unwrap();
        assert_eq!(names(&found.items), ["Tom"]);

        let mut nope = asked("tom");
        nope.collection = Some("nope");
        let err = search(&mut opened, nope).unwrap_err();
        assert_eq!(code(&err), "addressbook-not-found");
    }

    /// The numbered pages and the ones their tokens reach are the same.
    #[test]
    fn a_page_is_reached_by_number_or_token() {
        let (_dir, mut opened) = indexed();
        let mut paged = asked("kind:contact");
        paged.size = Some(2);

        let first = search(&mut opened, paged).unwrap();
        assert_eq!(names(&first.items), ["Alice", "Bob"]);
        let token = first.next.unwrap();

        let mut second = paged;
        second.page = 2;
        let numbered = search(&mut opened, second).unwrap();
        assert_eq!(names(&numbered.items), ["Carol", "Dan"]);
        assert_eq!(numbered.page, Some(2));

        let mut after = paged;
        after.token = Some(&token);
        let reached = search(&mut opened, after).unwrap();
        assert_eq!(reached.items, numbered.items);
        assert_eq!((reached.page, reached.next), (None, numbered.next));

        let mut past = paged;
        past.page = 9;
        let found = search(&mut opened, past).unwrap();
        assert!(found.items.is_empty());
        assert_eq!((found.page, found.next), (Some(9), None));

        let mut broken = paged;
        broken.token = Some("2");
        let err = search(&mut opened, broken).unwrap_err();
        assert_eq!(code(&err), "page-token-invalid");
        assert_eq!(err.text, "Invalid page token 2");
    }

    /// A term reading bodies is not wholly answered while one is not
    /// local; one reading summaries is.
    #[test]
    fn a_search_says_whether_it_saw_every_card() {
        let (_dir, mut opened) = indexed();

        let found = search(&mut opened, asked("offsite")).unwrap();
        assert_eq!(names(&found.items), ["Tom"]);
        assert!(!found.complete, "Dan has no local body");

        let mut team = asked("offsite");
        team.collection = Some(TEAM);
        assert!(search(&mut opened, team).unwrap().complete);
    }

    /// A card whose body reads as no vCard is an error in place of a hit.
    #[test]
    fn a_hit_reading_as_no_card_is_an_error() {
        let (dir, mut opened) = indexed();
        opened
            .add(BOOK, b"UID:odd\r\nFN:Bad\r\nEND:VCARD\r\n")
            .unwrap();
        drain(dir.path());
        refresh(&dir);

        let mut book = asked("kind:contact");
        book.collection = Some(BOOK);
        let found = search(&mut opened, book).unwrap();
        assert_eq!(names(&found.items), ["Alice", "Bob", "Carol", "Dan"]);

        let [(Some(_), err)] = found.errors.as_slice() else {
            panic!("not one error: {:?}", found.errors);
        };
        assert_eq!(code(err), "card-unreadable");
        assert_eq!(err.text, "Cannot parse the card body as a vCard");
        assert_eq!(err.sources, ["No BEGIN:VCARD"]);
    }

    /// A refusal of the query or a store without index keeps the store's
    /// failure.
    #[test]
    fn a_failed_search_keeps_the_failure_of_the_store() {
        let (dir, mut opened) = store();

        let err = search(&mut opened, asked("(")).unwrap_err();
        assert!(matches!(
            origin(&err),
            PimdirPimError::Store(PimdirError::Query(_))
        ));

        let err = search(&mut opened, asked("tom")).unwrap_err();
        let root = dir.path().display();
        assert_eq!(
            err.text,
            format!("Open the pimdir search index of `{root}`")
        );
        let PimdirPimError::Store(failure) = origin(&err) else {
            panic!("not a store failure: {err:?}");
        };
        assert_eq!(failure.code(), "index-missing");
    }

    /// The operations of the session say more than the capability: what
    /// matched, a passage, and a count.
    #[test]
    fn the_session_says_what_matched_and_counts() {
        let (_dir, opened) = indexed();
        let session = &opened.session;
        let query = || PimdirQuery::parse("offsite").unwrap();
        let options = PimdirSearchOptions {
            sort: PimdirSearchSort::Relevance,
            ..Default::default()
        };

        let page = session.search_cards(query(), None, &options, 0).unwrap();
        let [hit] = page.hits.as_slice() else {
            panic!("not one hit: {:?}", page.hits);
        };
        assert_eq!(hit.matched, Some(PimdirSearchMatched::Body));
        assert!(hit.snippet.as_deref().unwrap().contains("offsite"));

        let clock = PimdirSearchClock::default();
        let contact = PimdirItemDomain::Contact;
        let count = session
            .count_matches(contact, query(), None, &clock)
            .unwrap();
        assert_eq!(count.count, 1);
        assert_eq!(count.coverage.is_complete(), page.coverage.is_complete());
    }
}
