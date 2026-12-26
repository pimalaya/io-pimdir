//! # PIM backend
//!
//! The io-pim backend of a store: [`PimdirPimConfig`] serves io-pim's
//! capabilities on a [`PimdirPimSession`], the store opened as the session
//! an endpoint keeps, so an application lists, searches, reads and writes
//! a store's items as it does any binding's. The features `mail`, `contact`
//! and `calendar` turn the domains on; the capabilities of a domain left
//! out are refused as unsupported.
//!
//! Reads take the lockless reader role with the queue overlaid, so an
//! action the process staged shows on the next read rather than wait for
//! the owner to apply it, and a sync in flight neither blocks the reader
//! nor is blocked by it.
//!
//! Writes are staged on the queue for the store's owner to apply and push.
//! A producer is opened for each batch, the shared lock held for one
//! enqueue.
//!
//! One store holds every domain a sync caches, for several accounts: the
//! account of a call is resolved among the collections of its domain
//! ([`PimdirPimSession::account`]).
//!
//! The operations are methods of the session, for an application to run
//! its own commands on it beside the capabilities. They fail with
//! [`PimdirPimError`], which the capabilities hand over inside io-pim's
//! [`PimError`], as its origin, for the application to reword what names
//! its own configuration or commands.
//!
//! The capabilities block inside their futures: an async application runs
//! them on a thread of its own.

#[cfg(feature = "calendar")]
#[cfg_attr(docsrs, doc(cfg(feature = "calendar")))]
pub mod calendar;
#[cfg(feature = "contact")]
#[cfg_attr(docsrs, doc(cfg(feature = "contact")))]
pub mod contact;
#[cfg(any(feature = "contact", feature = "calendar"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "contact", feature = "calendar"))))]
pub mod item;
#[cfg(feature = "mail")]
#[cfg_attr(docsrs, doc(cfg(feature = "mail")))]
pub mod mail;

use alloc::{
    boxed::Box,
    collections::BTreeSet,
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::cell::OnceCell;

use std::{error::Error, fmt, io, path::PathBuf};

use io_free::io::Io;
use io_pim::{
    capability::{
        PimCapabilities, PimCapability as C, PimDomain,
        PimSupport::{self, Full},
        pim_capability_support,
    },
    error::{self as pim, PimError, PimErrorCode},
    session::{PimBackend, PimSession, PimSessionOpen},
};
use secrecy::SecretString;

use crate::{
    capability,
    client::{
        PimdirError,
        blobs::PimdirBlobs,
        producer::PimdirProducer,
        reader::{PimdirCollection, PimdirReader},
    },
    codec::PimdirStoreIdentity,
    collection,
};

/// The mail media type a collection carries to be a mailbox.
pub const MAIL_KIND: &str = "message/rfc822";

/// The media type a collection carries to be an address book.
pub const CARD_KIND: &str = "text/vcard";

/// The media type a collection carries to be a calendar.
pub const CALENDAR_KIND: &str = "text/calendar";

/// How many items a keyset page pulls when a whole collection is read.
pub const SCAN_BATCH: usize = 500;

/// The rows of each domain compiled.
const DOMAINS: &[&[(C, PimSupport)]] = &[
    #[cfg(feature = "mail")]
    mail::CAPABILITIES,
    #[cfg(feature = "contact")]
    contact::CAPABILITIES,
    #[cfg(all(feature = "contact", feature = "search"))]
    contact::search::CAPABILITIES,
    #[cfg(feature = "calendar")]
    calendar::CAPABILITIES,
    #[cfg(all(feature = "calendar", feature = "search"))]
    calendar::search::CAPABILITIES,
];

/// The rows of every domain compiled, in one list.
const ROWS: [(C, PimSupport); row_count(DOMAINS)] = row_list(DOMAINS);

/// A domain whose items are raw bodies, a vCard or an iCalendar, which the
/// backend serves in one way ([`item`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirItemDomain {
    /// The address books and their cards.
    Contact,
    /// The calendars and their events.
    Calendar,
}

impl PimdirItemDomain {
    /// What a collection of the domain is called.
    fn collection(self) -> &'static str {
        match self {
            Self::Contact => "address book",
            Self::Calendar => "calendar",
        }
    }

    /// What an item of the domain is called.
    fn item(self) -> &'static str {
        match self {
            Self::Contact => "card",
            Self::Calendar => "item",
        }
    }

    /// [`Self::item`], opening a sentence.
    fn titled_item(self) -> &'static str {
        match self {
            Self::Contact => "Card",
            Self::Calendar => "Item",
        }
    }

    /// The code of an item that cannot be read.
    fn unreadable(self) -> PimErrorCode {
        match self {
            Self::Contact => PimErrorCode::CardUnreadable,
            Self::Calendar => PimErrorCode::EventUnreadable,
        }
    }
}

impl From<PimdirItemDomain> for PimDomain {
    fn from(domain: PimdirItemDomain) -> Self {
        match domain {
            PimdirItemDomain::Contact => Self::Contact,
            PimdirItemDomain::Calendar => Self::Calendar,
        }
    }
}

/// A failure of the backend: a failure of the store, or a refusal of the
/// operation, under the steps it met it in.
///
/// Its [`fmt::Display`] is the store's wording, naming no application; an
/// application rewording what names its own configuration matches on the
/// variants.
#[derive(Debug)]
pub enum PimdirPimError {
    /// The failure `cause` met during the step `text`.
    Context {
        /// The step.
        text: String,
        /// The failure.
        cause: Box<PimdirPimError>,
    },
    /// The store failed.
    Store(PimdirError),
    /// A body could not be read off the blob tree.
    Blob(io::Error),
    /// No store lives at the root.
    Uncreated(PathBuf),
    /// The store holds collections, none of the account named.
    AccountUnknown {
        /// The account named.
        account: String,
        /// The accounts the store holds, `None` the ungrouped one.
        held: Vec<Option<String>>,
    },
    /// The store holds several accounts of a domain, and none is named.
    AccountAmbiguous {
        /// The domain.
        domain: PimDomain,
        /// The accounts, `None` the ungrouped one.
        accounts: Vec<Option<String>>,
    },
    /// Several mailboxes carry the role a mailbox names.
    RoleAmbiguous {
        /// The role.
        role: String,
        /// The mailboxes carrying it, in store order.
        ids: Vec<String>,
    },
    /// The mailbox is not one of the account's.
    MailboxNotFound {
        /// The mailbox as named.
        mailbox: String,
        /// The account's mailboxes, sorted.
        held: Vec<String>,
    },
    /// The message is not in the mailbox, or the id names none.
    MessageNotFound(String),
    /// The message is listed but its body is not local yet.
    BodyPending {
        /// The message.
        id: String,
        /// The mailbox as named.
        mailbox: String,
    },
    /// The mailbox a creation would make is listed or has its creation
    /// queued, as worded.
    MailboxDuplicate(String),
    /// The flags of the message were never synced, so only a set replaces
    /// them.
    FlagsUnsynced,
    /// A send names no mailbox to queue the message under.
    OutboxMissing,
    /// The collection is not one of the account's of its domain.
    CollectionNotFound {
        /// The domain of the items it would hold.
        domain: PimdirItemDomain,
        /// The collection as named.
        collection: String,
        /// The account's collections of the domain, sorted.
        held: Vec<String>,
    },
    /// The account holds a collection of that id already.
    CollectionDuplicate {
        /// The domain of its items.
        domain: PimdirItemDomain,
        /// The collection.
        collection: String,
    },
    /// No source syncs the collection, so nobody would push a write there.
    CollectionUnsynced {
        /// The domain of its items.
        domain: PimdirItemDomain,
        /// The collection.
        collection: String,
    },
    /// The id is not a number, so it names no item.
    ItemIdInvalid {
        /// The domain of the item.
        domain: PimdirItemDomain,
        /// The id as given.
        id: String,
    },
    /// The collection does not hold the item.
    ItemNotFound {
        /// The domain of the item.
        domain: PimdirItemDomain,
        /// The item.
        id: String,
        /// The collection.
        collection: String,
    },
    /// The item is listed but its body is not local yet.
    ItemPending {
        /// The domain of the item.
        domain: PimdirItemDomain,
        /// The item.
        id: String,
        /// The collection.
        collection: String,
    },
    /// The item is no longer at the version the write names.
    ItemStale {
        /// The domain of the item.
        domain: PimdirItemDomain,
        /// The item.
        id: String,
        /// The collection.
        collection: String,
        /// Its version, `None` when its body is not local.
        version: Option<String>,
        /// The version named, unquoted.
        expected: String,
    },
    /// The body of an item cannot be read, as worded.
    ItemUnreadable {
        /// The domain of the item.
        domain: PimdirItemDomain,
        /// What could not be done.
        text: String,
        /// Why.
        cause: Box<dyn Error + Send + Sync>,
    },
    /// The token names no page of a search.
    PageTokenInvalid(String),
    /// Several sources can perform the intent and none is chosen.
    PerformerAmbiguous {
        /// The intent's Annex B name.
        capability: String,
        /// The sources able to perform it.
        candidates: Vec<String>,
    },
    /// No source syncs the collection, so none performs the intent there.
    PerformerMissing {
        /// The collection.
        collection: String,
        /// The intent's Annex B name.
        capability: String,
    },
    /// Several sources sync the collection and none declares the intent.
    PerformerUndeclared {
        /// The collection.
        collection: String,
        /// The intent's Annex B name.
        capability: String,
        /// The sources syncing it.
        sources: Vec<String>,
    },
    /// The sources declare no capabilities, so the owner never performs
    /// the intent, as worded.
    Unserved(String),
    /// The operation refuses its input or the store as they are, as
    /// worded.
    Refused(String),
}

impl PimdirPimError {
    /// This failure met during the step `text`.
    pub fn context(self, text: impl Into<String>) -> Self {
        let cause = Box::new(self);
        let text = text.into();
        Self::Context { text, cause }
    }

    /// The store failure `err` met during the step `text`.
    pub fn store(err: PimdirError, text: impl Into<String>) -> Self {
        Self::Store(err).context(text)
    }

    /// io-pim's code of the failure.
    pub fn code(&self) -> PimErrorCode {
        match self {
            Self::Context { cause, .. } => cause.code(),
            Self::Store(PimdirError::Busy) => PimErrorCode::Busy,
            Self::Store(PimdirError::Duplicate { .. }) => PimErrorCode::ItemDuplicate,
            Self::MailboxNotFound { .. } => PimErrorCode::MailboxNotFound,
            Self::MessageNotFound(_) => PimErrorCode::MessageNotFound,
            Self::MailboxDuplicate(_) => PimErrorCode::MailboxDuplicate,
            Self::CollectionNotFound { domain, .. } => match domain {
                PimdirItemDomain::Contact => PimErrorCode::AddressbookNotFound,
                PimdirItemDomain::Calendar => PimErrorCode::CalendarNotFound,
            },
            Self::CollectionDuplicate { domain, .. } => match domain {
                PimdirItemDomain::Contact => PimErrorCode::AddressbookDuplicate,
                PimdirItemDomain::Calendar => PimErrorCode::CalendarDuplicate,
            },
            Self::ItemIdInvalid { domain, .. } | Self::ItemNotFound { domain, .. } => {
                match domain {
                    PimdirItemDomain::Contact => PimErrorCode::CardNotFound,
                    PimdirItemDomain::Calendar => PimErrorCode::EventNotFound,
                }
            }
            Self::BodyPending { .. } | Self::ItemPending { .. } => PimErrorCode::BodyPending,
            Self::ItemStale { .. } => PimErrorCode::PreconditionFailed,
            Self::ItemUnreadable { domain, .. } => domain.unreadable(),
            Self::PageTokenInvalid(_) => PimErrorCode::PageTokenInvalid,
            Self::Unserved(_) => PimErrorCode::Unsupported,
            _ => PimErrorCode::Backend,
        }
    }
}

impl fmt::Display for PimdirPimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Context { text, .. } => f.write_str(text),
            Self::Store(err) => err.fmt(f),
            Self::Blob(err) => err.fmt(f),
            Self::Uncreated(root) => {
                let root = root.display();
                write!(f, "No pimdir store at `{root}`: run a sync to create one")
            }
            Self::AccountUnknown { account, .. } => {
                write!(f, "The pimdir store holds no account `{account}`")
            }
            Self::AccountAmbiguous { domain, accounts } => {
                let items = match domain {
                    PimDomain::Mail => "mail",
                    PimDomain::Contact => "contacts",
                    PimDomain::Calendar => "calendars",
                };
                let names = account_names(accounts);
                write!(
                    f,
                    "The pimdir store holds several accounts of {items} ({names})"
                )
            }
            Self::RoleAmbiguous { role, ids } => {
                let ids = ids.join(", ");
                write!(f, "Several mailboxes carry the `{role}` role ({ids})")
            }
            Self::MailboxNotFound { mailbox, held } => write!(
                f,
                "Mailbox `{mailbox}` not found in the pimdir store, which holds: {}",
                held.join(", "),
            ),
            Self::MessageNotFound(text) => f.write_str(text),
            Self::BodyPending { id, mailbox } => write!(
                f,
                "Message `{id}` in `{mailbox}` is not downloaded yet (body not fetched); \
                 run a sync to hydrate it"
            ),
            Self::MailboxDuplicate(text) => f.write_str(text),
            Self::FlagsUnsynced => {
                f.write_str("its flags were never synced: sync first, or replace them whole")
            }
            Self::OutboxMissing => {
                f.write_str("A pimdir account queues a sent message under a mailbox: name one")
            }
            Self::CollectionNotFound {
                domain,
                collection,
                held,
            } => {
                let noun = match domain {
                    PimdirItemDomain::Contact => "Addressbook",
                    PimdirItemDomain::Calendar => "Calendar",
                };
                let held = held.join(", ");
                write!(
                    f,
                    "{noun} `{collection}` not found; this account holds: {held}"
                )
            }
            Self::CollectionDuplicate { domain, collection } => {
                let noun = domain.collection();
                write!(f, "Cannot create {noun} `{collection}`: it exists already")
            }
            Self::CollectionUnsynced { domain, collection } => match domain {
                PimdirItemDomain::Contact => write!(
                    f,
                    "No source syncs address book `{collection}` yet, so a card written there \
                     would be pushed by nobody: run a sync first, or write into a synced address \
                     book"
                ),
                PimdirItemDomain::Calendar => write!(
                    f,
                    "No source syncs calendar `{collection}` yet, so none would push this write: \
                     run a sync first"
                ),
            },
            Self::ItemIdInvalid { domain, id } => {
                let noun = domain.item();
                write!(f, "Invalid {noun} id `{id}` (expected a number)")
            }
            Self::ItemNotFound {
                domain,
                id,
                collection,
            } => {
                let (item, held) = (domain.titled_item(), domain.collection());
                write!(f, "{item} `{id}` not found in {held} `{collection}`")
            }
            Self::ItemPending {
                domain,
                id,
                collection,
            } => {
                let place = match domain {
                    PimdirItemDomain::Contact => "in",
                    PimdirItemDomain::Calendar => "in calendar",
                };
                write!(
                    f,
                    "{} `{id}` {place} `{collection}` is not downloaded yet (body not fetched); \
                     run a sync to hydrate it",
                    domain.titled_item(),
                )
            }
            Self::ItemStale {
                domain,
                id,
                collection,
                version,
                expected,
            } => {
                let (noun, missing) = match domain {
                    PimdirItemDomain::Contact => ("addressbook", "none (body not local)"),
                    PimdirItemDomain::Calendar => ("calendar", "none (body not fetched)"),
                };
                write!(
                    f,
                    "Precondition failed: {} `{id}` in {noun} `{collection}` is at version `{}`, \
                     not `{expected}`; read it again",
                    domain.item(),
                    version.as_deref().unwrap_or(missing),
                )
            }
            Self::ItemUnreadable { text, .. } => f.write_str(text),
            Self::PageTokenInvalid(token) => write!(f, "Invalid page token {token}"),
            Self::PerformerAmbiguous {
                capability,
                candidates,
            } => write!(
                f,
                "Several sources can perform {capability} for this account ({}): choose one",
                candidates.join(", "),
            ),
            Self::PerformerMissing {
                collection,
                capability,
            } => write!(
                f,
                "No source syncs `{collection}` yet, so none performs {capability} there: run a \
                 sync first"
            ),
            Self::PerformerUndeclared {
                collection,
                capability,
                sources,
            } => write!(
                f,
                "Several sources sync `{collection}` ({}) and none declares {capability}: their \
                 sync engine has to declare who performs it",
                sources.join(", "),
            ),
            Self::Unserved(text) | Self::Refused(text) => f.write_str(text),
        }
    }
}

impl Error for PimdirPimError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Context { cause, .. } => Some(cause.as_ref()),
            Self::Store(err) => err.source(),
            Self::ItemUnreadable { cause, .. } => Some(cause.as_ref()),
            Self::Blob(err) => err.source(),
            _ => None,
        }
    }
}

impl From<PimdirPimError> for PimError {
    /// io-pim's error of the failure, the failure kept as its origin.
    fn from(err: PimdirPimError) -> Self {
        PimError::originated(err.code(), err)
    }
}

/// The result of an operation of the backend.
pub type Result<T> = core::result::Result<T, PimdirPimError>;

/// The error of each message an operation did not reach, by its id when
/// it has one.
pub type PimdirItemErrors = Vec<(Option<String>, PimError)>;
/// A store as io-pim's capabilities read it, and what the next send reads
/// beside its params.
///
/// The store is opened as the session of the endpoint holding it, and kept
/// until a call fails.
#[derive(Clone, Debug)]
pub struct PimdirPimConfig {
    /// The store directory, holding `pimdir.db` and `objects/`.
    pub root: PathBuf,
    /// The account whose collections are read (STORAGE §9.2), `None` to
    /// take the one account the store holds of the domain called.
    pub account: Option<String>,
    /// The producer name recorded on every action staged, so the owner's
    /// queue says which process staged a row.
    pub producer: String,
    /// The mailbox the next sent message is queued under.
    pub outbox: Option<String>,
    /// Whether the copy of the next sent message is asked.
    pub copy: bool,
}

/// The store opened: the reader with the queue overlaid, the blobs, the
/// account read, and whether the last send carried its copy.
pub struct PimdirPimSession {
    /// The reader, the queue overlaid.
    pub reader: PimdirReader,
    /// The bodies.
    pub blobs: PimdirBlobs,
    /// The store directory, opened as a producer for each staged write.
    pub root: PathBuf,
    /// The account named by the configuration, which
    /// [`account`](Self::account) reads or stands in for.
    pub configured: Option<String>,
    /// The producer name of the staged actions.
    pub producer: String,
    /// Whether the last send carried its copy, filed by the owner.
    pub carried: bool,
    /// The one account found of each domain, kept for the session.
    derived: [OnceCell<Option<String>>; 3],
}

impl PimdirPimSession {
    /// Opens the store at the configured root, read-only.
    ///
    /// The store has to exist: a reader of a replica a sync populates
    /// would otherwise answer a mistyped root with an empty listing rather
    /// than say the path is wrong. So does the account named, in a store
    /// holding collections.
    pub fn open(config: &PimdirPimConfig) -> Result<Self> {
        let root = config.root.clone();

        if !root.join("pimdir.db").exists() {
            return Err(PimdirPimError::Uncreated(root));
        }

        let reader = PimdirReader::open(&root)
            .map_err(|err| {
                let context = format!("Open pimdir store `{}`", root.display());
                PimdirPimError::store(err, context)
            })?
            .with_pending();

        if let Some(account) = &config.account {
            let held = accounts_of(&reader, None)?;

            if !held.is_empty() && !held.contains(&config.account) {
                let account = account.clone();
                return Err(PimdirPimError::AccountUnknown { account, held });
            }
        }

        let blobs = PimdirBlobs::open(&root);

        Ok(Self {
            reader,
            blobs,
            root,
            configured: config.account.clone(),
            producer: config.producer.clone(),
            carried: false,
            derived: Default::default(),
        })
    }

    /// The account grouping the collections of `domain` (STORAGE §9.2): the
    /// configured one, else the only one holding any, `None` in a store
    /// grouping them under none.
    ///
    /// Several are refused rather than guessed. The accounts of the other
    /// domains do not count: a store of two mail accounts and one of
    /// contacts has one account of contacts.
    pub fn account(&self, domain: PimDomain) -> Result<Option<String>> {
        if self.configured.is_some() {
            return Ok(self.configured.clone());
        }

        let derived = &self.derived[domain as usize];
        if let Some(account) = derived.get() {
            return Ok(account.clone());
        }

        let accounts = accounts_of(&self.reader, Some(media_type(domain)))?;

        match accounts.as_slice() {
            [] => Ok(None),
            [account] => Ok(derived.get_or_init(|| account.clone()).clone()),
            _ => Err(PimdirPimError::AccountAmbiguous { domain, accounts }),
        }
    }

    /// The collections of `domain` in its account, in store order.
    pub fn collections(&self, domain: PimDomain) -> Result<Vec<PimdirCollection>> {
        let account = self.account(domain)?;
        let held = self.reader.list_collections_by_account(account.as_deref());
        let held = held.map_err(|err| match domain {
            PimDomain::Mail => PimdirPimError::store(err, "List pimdir collections"),
            PimDomain::Contact | PimDomain::Calendar => PimdirPimError::Store(err),
        })?;

        Ok(held
            .into_iter()
            .filter(|held| collection::media_type(&held.kind) == media_type(domain))
            .collect())
    }

    /// Opens a producer on the account of `domain`, for the length of one
    /// staging batch.
    ///
    /// A producer holds the store's shared lock, so it is opened for the
    /// writes it stages and dropped as they land.
    pub fn producer(&self, domain: PimDomain) -> Result<PimdirProducer> {
        let account = self.account(domain)?;
        let producer = PimdirProducer::open(&self.root, self.producer.as_str()).map_err(|err| {
            let root = self.root.display();
            let context = match domain {
                PimDomain::Mail => format!("Open pimdir producer `{root}`"),
                PimDomain::Contact | PimDomain::Calendar => {
                    format!("Stage into pimdir store `{root}`")
                }
            };
            PimdirPimError::store(err, context)
        })?;

        Ok(match account {
            Some(account) => producer.for_account(account),
            None => producer,
        })
    }

    /// The store's identity, its id and incarnation (STORAGE §4.5), which a
    /// row's handle names.
    pub fn store_identity(&self) -> Result<PimdirStoreIdentity> {
        let cursor = self
            .reader
            .change_cursor()
            .map_err(|err| PimdirPimError::store(err, "Read the pimdir store identity"))?;

        Ok(PimdirStoreIdentity {
            store_id: cursor.store_id,
            incarnation: cursor.incarnation,
        })
    }

    /// The source performing an intent `capability` (STORAGE §15.6) of
    /// `domain`, `None` when `collection`'s sources declare nothing.
    ///
    /// Several candidates and no recorded choice are the user's to settle:
    /// the backend never picks one.
    pub fn performer(
        &self,
        domain: PimDomain,
        producer: &PimdirProducer,
        collection: &str,
        capability: &str,
    ) -> Result<Option<String>> {
        let declared = producer
            .capabilities(collection)
            .map_err(|err| {
                let context = format!("Read the capabilities of `{collection}`");
                PimdirPimError::store(err, context)
            })?
            .iter()
            .any(|source| source.declared.is_some())
            || !self.performers(domain, capability)?.0.is_empty();
        if !declared {
            return Ok(None);
        }

        match producer.performer(collection, capability, None) {
            Ok(source) => Ok(Some(source)),
            Err(PimdirError::Ambiguous { candidates, .. }) => {
                Err(PimdirPimError::PerformerAmbiguous {
                    capability: capability.to_string(),
                    candidates,
                })
            }
            Err(err) => Err(PimdirPimError::Store(err)),
        }
    }

    /// The one source syncing `collection` when its sources declare nothing
    /// (STORAGE §15.6, Annex B.2), ungated but named in the payload.
    ///
    /// None or several are refused rather than guessed.
    pub(crate) fn undeclared_performer(
        &self,
        producer: &PimdirProducer,
        collection: &str,
        capability: &str,
    ) -> Result<String> {
        let sources: Vec<String> = producer
            .capabilities(collection)
            .map_err(|err| {
                let context = format!("Read the sources of `{collection}`");
                PimdirPimError::store(err, context)
            })?
            .into_iter()
            .map(|source| source.source)
            .collect();

        match sources.as_slice() {
            [source] => Ok(source.clone()),
            [] => Err(PimdirPimError::PerformerMissing {
                collection: collection.to_string(),
                capability: capability.to_string(),
            }),
            _ => Err(PimdirPimError::PerformerUndeclared {
                collection: collection.to_string(),
                capability: capability.to_string(),
                sources,
            }),
        }
    }

    /// The sources able to perform `capability` for the account of
    /// `domain`, and the one the user chose among them, if any.
    pub fn performers(
        &self,
        domain: PimDomain,
        capability: &str,
    ) -> Result<(Vec<String>, Option<String>)> {
        let account = self.account(domain)?;

        self.reader
            .performers(account.as_deref(), capability)
            .map_err(|err| PimdirPimError::store(err, format!("Read who performs {capability}")))
    }

    /// How the store serves a write per its sources' declarations (STORAGE
    /// §15.6); `None` where the declared row stands, one the backend refuses
    /// on any store among them.
    ///
    /// An intent is served when a source performs it. An item write runs
    /// the gate in each collection of its domain: refused in all is `none`,
    /// in some or in part is `partial`.
    pub fn store_support(&self, capability: C) -> Result<Option<PimdirStoreSupport>> {
        let Some(name) = annex_b_name(capability) else {
            return Ok(None);
        };

        let served = pim_capability_support(&ROWS, capability).is_some_and(PimSupport::is_served);
        if !served {
            return Ok(None);
        }

        let domain = capability.domain();
        let collections = self.collections(domain)?;
        let mut declared = false;
        let mut refusals = Vec::new();
        let mut partials = BTreeSet::new();

        for collection in &collections {
            let sources = self.reader.capabilities(&collection.id).map_err(|err| {
                let context = format!("Read the capabilities of `{}`", collection.id);
                PimdirPimError::store(err, context)
            })?;
            declared |= sources.iter().any(|source| source.declared.is_some());

            match capability::check(&[name.to_string()], &sources) {
                Ok(passed) => partials.extend(passed.into_iter().map(|partial| {
                    let detail = partial.detail.unwrap_or_else(|| String::from("in part"));
                    format!("{}: {detail}", partial.source)
                })),
                Err(refusal) => refusals.push(refusal.to_string()),
            }
        }

        if !declared {
            return Ok(None);
        }

        if name.starts_with("collection.") || name.starts_with("mail.submit") {
            let (candidates, _) = self.performers(domain, name)?;
            let support = if candidates.is_empty() {
                PimdirStoreSupport {
                    level: PimdirStoreLevel::None,
                    detail: Some(format!("no source of the store performs `{name}`")),
                }
            } else {
                PimdirStoreSupport {
                    level: PimdirStoreLevel::Full,
                    detail: None,
                }
            };
            return Ok(Some(support));
        }

        let nouns = match domain {
            PimDomain::Mail => "mailboxes",
            PimDomain::Contact => "address books",
            PimDomain::Calendar => "calendars",
        };
        let support = match refusals.first() {
            Some(refusal) if refusals.len() == collections.len() => PimdirStoreSupport {
                level: PimdirStoreLevel::None,
                detail: Some(refusal.clone()),
            },
            Some(refusal) => PimdirStoreSupport {
                level: PimdirStoreLevel::Partial,
                detail: Some(format!(
                    "refused in {} of {} {nouns}: {refusal}",
                    refusals.len(),
                    collections.len()
                )),
            },
            None if !partials.is_empty() => PimdirStoreSupport {
                level: PimdirStoreLevel::Partial,
                detail: Some(partials.into_iter().collect::<Vec<_>>().join("; ")),
            },
            None => PimdirStoreSupport {
                level: PimdirStoreLevel::Full,
                detail: None,
            },
        };

        Ok(Some(support))
    }

    /// The live item count of `collection`.
    pub fn count_items(&self, collection: &str) -> Result<u64> {
        self.reader.count_items(collection).map_err(|err| {
            let context = format!("Count items in `{collection}`");
            PimdirPimError::store(err, context)
        })
    }

    /// Whether the queue overlays nothing on `collection`, so the store's
    /// counts of committed rows serve.
    pub fn overlay_quiet(&self, collection: &str) -> Result<bool> {
        self.reader.overlay_quiet(collection).map_err(|err| {
            let context = format!("Read the queue of `{collection}`");
            PimdirPimError::store(err, context)
        })
    }
}

/// Stateless beyond the store: each call reads it anew.
impl PimSession for PimdirPimSession {}

impl PimBackend for PimdirPimConfig {
    type Session = PimdirPimSession;
}

impl<V> PimSessionOpen<V> for PimdirPimConfig {
    /// Opens the store, as [`PimdirPimSession::open`] does.
    async fn session_open(
        &self,
        _io: Io<V>,
        _secret: Option<SecretString>,
    ) -> pim::Result<Self::Session> {
        Ok(PimdirPimSession::open(self)?)
    }

    /// Drops the store.
    async fn session_close(&self, _io: Io<V>, _session: Self::Session) -> pim::Result<()> {
        Ok(())
    }
}

/// pimdir: reads answered locally, writes queued for the sync engine, one
/// no source performs refused at once (`unsupported`, `no-performer`).
impl PimCapabilities for PimdirPimConfig {
    const CAPABILITIES: &'static [(C, PimSupport)] = &ROWS;
}

/// Leaves the capabilities named refused, as io-pim refuses them by
/// default, so an enum of backends naming a domain takes the config
/// whatever the features.
#[cfg(not(all(
    feature = "mail",
    feature = "contact",
    feature = "calendar",
    feature = "search"
)))]
macro_rules! unserved {
    ($($capability:path),* $(,)?) => {
        $(impl<V> $capability for PimdirPimConfig {})*
    };
}

#[cfg(not(feature = "mail"))]
unserved! {
    io_pim::mail::envelope::PimEnvelopeList<V>,
    io_pim::mail::flag::PimFlagWrite<V>,
    io_pim::mail::mailbox::PimMailboxCreate<V>,
    io_pim::mail::mailbox::PimMailboxDelete<V>,
    io_pim::mail::mailbox::PimMailboxList<V>,
    io_pim::mail::mailbox::PimMailboxRename<V>,
    io_pim::mail::message::PimMessageAdd<V>,
    io_pim::mail::message::PimMessageCopy<V>,
    io_pim::mail::message::PimMessageGet<V>,
    io_pim::mail::message::PimMessageMove<V>,
    io_pim::mail::message::PimMessageTrash<V>,
    io_pim::mail::message::PimSubmit<V>,
    io_pim::mail::search::PimEnvelopeSearch<V>,
    io_pim::mail::vacation::PimVacationGet<V>,
    io_pim::mail::vacation::PimVacationSet<V>,
}

#[cfg(not(feature = "contact"))]
unserved! {
    io_pim::contact::PimAddressbookCreate<V>,
    io_pim::contact::PimAddressbookDelete<V>,
    io_pim::contact::PimAddressbookList<V>,
    io_pim::contact::PimAddressbookUpdate<V>,
    io_pim::contact::PimCardAdd<V>,
    io_pim::contact::PimCardDelete<V>,
    io_pim::contact::PimCardGet<V>,
    io_pim::contact::PimCardList<V>,
    io_pim::contact::PimCardUpdate<V>,
}

#[cfg(not(all(feature = "contact", feature = "search")))]
unserved! {
    io_pim::contact::PimCardSearch<V>,
}

#[cfg(not(feature = "calendar"))]
unserved! {
    io_pim::calendar::PimCalendarCreate<V>,
    io_pim::calendar::PimCalendarDelete<V>,
    io_pim::calendar::PimCalendarList<V>,
    io_pim::calendar::PimCalendarUpdate<V>,
    io_pim::calendar::PimEventAdd<V>,
    io_pim::calendar::PimEventDelete<V>,
    io_pim::calendar::PimEventGet<V>,
    io_pim::calendar::PimEventList<V>,
    io_pim::calendar::PimEventUpdate<V>,
}

#[cfg(not(all(feature = "calendar", feature = "search")))]
unserved! {
    io_pim::calendar::PimEventSearch<V>,
}

/// How the store serves a write, per what its sources declare.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirStoreSupport {
    /// The level.
    pub level: PimdirStoreLevel,
    /// What the level leaves out, `None` for a full one.
    pub detail: Option<String>,
}

/// The level a store serves a write at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirStoreLevel {
    /// Served.
    Full,
    /// Served in part.
    Partial,
    /// Not served.
    None,
}

/// The media type of the collections of `domain`.
fn media_type(domain: PimDomain) -> &'static str {
    match domain {
        PimDomain::Mail => MAIL_KIND,
        PimDomain::Contact => CARD_KIND,
        PimDomain::Calendar => CALENDAR_KIND,
    }
}

/// The accounts holding a collection of `kind`, of any kind without.
fn accounts_of(reader: &PimdirReader, kind: Option<&str>) -> Result<Vec<Option<String>>> {
    let accounts = reader.accounts_of(kind);
    accounts.map_err(|err| match kind {
        Some(CALENDAR_KIND) => PimdirPimError::store(err, "List pimdir collections"),
        _ => PimdirPimError::store(err, "List pimdir accounts"),
    })
}

/// The names of `accounts`, joined.
fn account_names(accounts: &[Option<String>]) -> String {
    let names = accounts
        .iter()
        .map(|account| account.as_deref().unwrap_or("<ungrouped>"));
    Vec::from_iter(names).join(", ")
}

/// The Annex B name of a write, as a store's sources declare it (`mailbox.`
/// read as `collection.`, the trash a move).
///
/// `None` for a read, answered locally, and an account feature, not held.
fn annex_b_name(capability: C) -> Option<&'static str> {
    let name = match capability {
        C::MailboxCreate => "collection.create",
        C::MailboxRename => "collection.rename",
        C::MailboxDelete => "collection.delete",
        C::MessageAdd | C::MessageFile => "mail.message.add",
        C::MessageCopy => "mail.message.copy",
        C::MessageMove | C::MessageTrash => "mail.message.move",
        C::MessageRemove => "mail.message.remove",
        C::FlagsSeen => "mail.flags.seen",
        C::FlagsAnswered => "mail.flags.answered",
        C::FlagsFlagged => "mail.flags.flagged",
        C::FlagsDraft => "mail.flags.draft",
        C::FlagsImportant => "mail.flags.important",
        C::FlagsJunk => "mail.flags.junk",
        C::Submit => "mail.submit",
        C::SubmitCopy => "mail.submit.copy",
        C::AddressbookCreate | C::CalendarCreate => "collection.create",
        C::AddressbookUpdate | C::CalendarUpdate => "collection.rename",
        C::AddressbookDelete | C::CalendarDelete => "collection.delete",
        C::CardAdd => "contacts.card.add",
        C::CardUpdate | C::CardUpdateIfMatch => "contacts.card.update",
        C::CardDelete | C::CardDeleteIfMatch => "contacts.card.remove",
        C::EventAdd => "calendar.item.add",
        C::EventUpdate | C::EventUpdateIfMatch => "calendar.item.update",
        C::EventDelete | C::EventDeleteIfMatch => "calendar.item.remove",
        C::EventAddOnlineMeeting => "calendar.online-meeting",
        C::EventUpdateSendUpdates => "calendar.scheduling",
        C::MailboxList
        | C::EnvelopeList
        | C::EnvelopeSearch
        | C::Search(_)
        | C::MessageRead
        | C::AttachmentList
        | C::Vacation
        | C::AddressbookList
        | C::AddressbookCreateId
        | C::AddressbookUpdateDescription
        | C::AddressbookUpdateColor
        | C::CardList
        | C::CardRead
        | C::CardSearch
        | C::CardSearchSort
        | C::CalendarList
        | C::CalendarCreateId
        | C::CalendarUpdateDescription
        | C::CalendarUpdateColor
        | C::EventList
        | C::EventRead
        | C::EventSearch => return None,
    };

    Some(name)
}

/// How many rows `domains` hold together.
const fn row_count(domains: &[&[(C, PimSupport)]]) -> usize {
    let mut count = 0;
    let mut domain = 0;
    while domain < domains.len() {
        count += domains[domain].len();
        domain += 1;
    }
    count
}

/// The rows of `domains`, in their order, `N` being their count.
const fn row_list<const N: usize>(domains: &[&[(C, PimSupport)]]) -> [(C, PimSupport); N] {
    let mut rows = [(C::MailboxList, Full); N];
    let mut at = 0;
    let mut domain = 0;
    while domain < domains.len() {
        let mut row = 0;
        while row < domains[domain].len() {
            rows[at] = domains[domain][row];
            at += 1;
            row += 1;
        }
        domain += 1;
    }
    rows
}

#[cfg(test)]
mod tests {
    use io_pim::capability::PimCapability;

    use crate::{capability, client::pim::annex_b_name};

    #[test]
    fn the_annex_b_names_are_pimdirs() {
        let names = [
            (PimCapability::MailboxCreate, capability::COLLECTION_CREATE),
            (PimCapability::MessageTrash, capability::MAIL_MESSAGE_MOVE),
            (PimCapability::FlagsJunk, capability::MAIL_FLAGS_JUNK),
            (PimCapability::SubmitCopy, capability::MAIL_SUBMIT_COPY),
            (PimCapability::CardAdd, capability::CONTACTS_CARD_ADD),
            (
                PimCapability::CardUpdateIfMatch,
                capability::CONTACTS_CARD_UPDATE,
            ),
            (PimCapability::CardDelete, capability::CONTACTS_CARD_REMOVE),
            (PimCapability::EventAdd, capability::CALENDAR_ITEM_ADD),
            (PimCapability::EventUpdate, capability::CALENDAR_ITEM_UPDATE),
            (PimCapability::EventDelete, capability::CALENDAR_ITEM_REMOVE),
        ];

        for (served, name) in names {
            assert_eq!(annex_b_name(served), Some(name), "{served}");
        }
    }
}
