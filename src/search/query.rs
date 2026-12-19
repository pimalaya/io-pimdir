//! # Query
//!
//! The query language of SEARCH §8.3, parsed to an AST a consumer may
//! also build by hand (a client compiling its own filter into it), and
//! the structured refusal of SEARCH §8.4.
//!
//! Terms are whitespace-separated and conjoined; `and`, `or` and `not`
//! are operators in any case, and a `-` starting a term is `not`. `not`
//! binds tighter than `and`, explicit or by juxtaposition, which binds
//! tighter than `or`; parentheses group. A term is free text, a phrase or
//! `field:value`, the field being the text before the first colon. Outside
//! quotes every word holding a colon is a field term, so an unknown name
//! is refused rather than searched as text. A phrase is literal: nothing
//! inside it is an operator, a field or a wildcard. A trailing `*` after
//! two characters or more is a prefix wildcard on free text and on a text
//! field's value; anywhere else it is refused. Nothing here is FTS5
//! syntax: the compiler escapes every token.
//!
//! A query is bounded (SEARCH §8.3): [`LENGTH_MAX`] scalar values,
//! [`GROUPS_MAX`] groups open at once and [`TERMS_MAX`] terms, each refused
//! as `limit-exceeded`. A refused query answers one fault, found in four
//! passes: the length, the phrases, the parentheses with their nesting,
//! then the terms and operators in reading order, their count among them.
//! The descent recurses once per group, so the nesting bound, checked
//! before it runs, bounds its depth. Offsets are Unicode scalar values into
//! the query, half open, so an agent can point at the part it has to
//! correct.

use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::fmt;

use jiff::{Timestamp, civil::Date, tz::TimeZone};

use crate::{
    property,
    reference::PimdirReferenceRole,
    search::coverage::PimdirSearchReads,
    summary::{PimdirAddressRole, time},
};

/// The most Unicode scalar values a query holds (SEARCH §8.3), refused
/// from the first one past it to the end.
pub const LENGTH_MAX: usize = 1024;

/// The most groups a query holds open at once (SEARCH §8.3), the `(`
/// opening one more refused.
pub const GROUPS_MAX: usize = 32;

/// The most terms a query holds (SEARCH §8.3), the first one past it
/// refused before its own checks.
pub const TERMS_MAX: usize = 128;

/// The most digits a relative amount holds (`relative`, SEARCH §8.3), a
/// longer one refused as `invalid-date`.
pub(crate) const RELATIVE_DIGITS_MAX: usize = 6;

/// The most digits a change stamp holds (`stamp`, SEARCH §8.3), every such
/// stamp fitting an `i64`, a longer one refused as `invalid-value`.
pub(crate) const STAMP_DIGITS_MAX: usize = 18;

/// Every field of SEARCH §8's table, in its order.
pub(crate) const FIELDS: &[&str] = &[
    "subject",
    "title",
    "summary",
    "body",
    "from",
    "to",
    "cc",
    "bcc",
    "attendee",
    "organizer",
    "email",
    "with",
    "person",
    "tag",
    "flag",
    "is",
    "has",
    "kind",
    "status",
    "priority",
    "category",
    "label",
    "property",
    "account",
    "collection",
    "folder",
    "date",
    "when",
    "thread",
    "id",
    "mid",
    "linked",
    "attachment",
    "mimetype",
    "location",
    "changed",
];

/// The fields whose value is text, so takes a trailing wildcard unless it
/// is an address (SEARCH §8.3, [`ADDRESS_FIELDS`]).
const TEXT_FIELDS: &[&str] = &[
    "subject",
    "title",
    "summary",
    "body",
    "from",
    "to",
    "cc",
    "bcc",
    "attendee",
    "organizer",
    "email",
    "with",
    "person",
    "attachment",
    "mimetype",
    "location",
];

/// The role fields and `with:`, whose value holding an `@` is an address,
/// not text (SEARCH §8.3): in any other text field an `@` is a character
/// as another.
const ADDRESS_FIELDS: &[&str] = &[
    "from",
    "to",
    "cc",
    "bcc",
    "attendee",
    "organizer",
    "email",
    "with",
];

/// `is-value` (SEARCH §8.3).
const IS_VALUES: &[&str] = &[
    "unread",
    "read",
    "flagged",
    "answered",
    "draft",
    "encrypted",
];

/// `has-value` (SEARCH §8.3).
const HAS_VALUES: &[&str] = &[
    "body",
    "attachment",
    "phone",
    "address",
    "birthday",
    "photo",
];

/// `status-value` (SEARCH §8.3): RFC 5545's `VTODO` set, lowercased.
const STATUS_VALUES: &[&str] = &["needs-action", "in-process", "completed", "cancelled"];

/// `priority-value` (SEARCH §8.3).
const PRIORITY_VALUES: &[&str] = &["high", "medium", "low", "none"];

/// The forms of `date-value` (SEARCH §8.3).
const DATE_FORMS: &[&str] = &[
    "YYYY",
    "YYYY-MM",
    "YYYY-MM-DD",
    "YYYY-MM-DDThh:mm",
    "YYYY-MM-DDThh:mm:ss",
    "YYYY-MM-DDThh:mmZ",
    "YYYY-MM-DDThh:mm+hh:mm",
    "today",
    "yesterday",
    "<n>min",
    "<n>h",
    "<n>d",
    "<n>w",
    "<n>mo",
    "<n>y",
    "<point>..<point>",
    "<point>..",
    "..<point>",
];

/// The forms of `stamp-value` (SEARCH §8.3).
const STAMP_FORMS: &[&str] = &["<stamp>", "<stamp>..<stamp>", "<stamp>..", "..<stamp>"];

/// What starts a term.
const TERM_START: &[&str] = &["term", "\"phrase\"", "field:value", "(", "not", "-"];

/// A parsed query (SEARCH §8).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirQuery {
    /// Every operand matches.
    And(Vec<PimdirQuery>),
    /// Any operand matches.
    Or(Vec<PimdirQuery>),
    /// The operand does not match.
    Not(Box<PimdirQuery>),
    /// A parenthesised group, matching as its operand does. One that is
    /// itself a conjunct of the whole query is read through, a negated
    /// one or one beside an `or` is not (SEARCH §8.2,
    /// [`conjuncts`](Self::conjuncts)).
    Group(Box<PimdirQuery>),
    /// One term.
    Term(PimdirQueryTerm),
}

impl PimdirQuery {
    /// Parses a query, or refuses it with what to correct (SEARCH §8.4).
    pub fn parse(query: &str) -> Result<Self, PimdirQueryError> {
        let chars: Vec<char> = query.chars().collect();
        if chars.len() > LENGTH_MAX {
            return Err(PimdirQueryError::new(
                PimdirQueryErrorCode::LimitExceeded,
                format!("The query holds more than {LENGTH_MAX} characters"),
                LENGTH_MAX,
                chars.len(),
                &[],
            ));
        }

        let tokens = lex(&chars)?;
        if tokens.is_empty() {
            return Err(PimdirQueryError::new(
                PimdirQueryErrorCode::EmptyQuery,
                "The query holds no term",
                0,
                chars.len(),
                TERM_START,
            ));
        }
        balance(&tokens)?;

        let mut parser = Parser {
            chars: &chars,
            tokens,
            at: 0,
            terms: 0,
        };
        parser.disjunction(None)
    }

    /// Every term of the query, depth first, with whether an odd number
    /// of negations applies to it.
    pub fn terms(&self) -> Vec<(&PimdirQueryTerm, bool)> {
        let mut terms = Vec::new();
        let mut pending = vec![(self, false)];
        while let Some((node, negated)) = pending.pop() {
            match node {
                Self::And(operands) | Self::Or(operands) => {
                    pending.extend(operands.iter().rev().map(|op| (op, negated)));
                }
                Self::Not(operand) => pending.push((operand, !negated)),
                Self::Group(operand) => pending.push((operand, negated)),
                Self::Term(term) => terms.push((term, negated)),
            }
        }
        terms
    }

    /// The terms standing as conjuncts of the whole query (SEARCH §8.2):
    /// the query itself when it is one term, else the terms its top-level
    /// `and` joins, written or not, in reading order. A group is read
    /// through: one that is itself such a conjunct lends the query its
    /// own conjuncts, at any depth, so `(collection:a) x` and
    /// `collection:a x` have one scope. A term negated, beside an `or`,
    /// or inside a group that is negated or stands beside an `or`, is
    /// none, so it rules no collection out of the query's and bounds no
    /// date range of its coverage.
    pub fn conjuncts(&self) -> Vec<&PimdirQueryTerm> {
        let mut terms = Vec::new();
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            match node {
                Self::And(operands) => pending.extend(operands.iter().rev()),
                Self::Group(operand) => pending.push(operand),
                Self::Term(term) => terms.push(term),
                Self::Or(_) | Self::Not(_) => {}
            }
        }
        terms
    }

    /// The query narrowed to `kind`, `account` and `collection`, each
    /// given: their terms joined to its top-level `and`, where they stand
    /// as conjuncts that scope its coverage (SEARCH §8.2). A query of
    /// another shape becomes the first operand of that `and`.
    pub fn scoped(
        self,
        kind: Option<PimdirQueryKind>,
        account: Option<&str>,
        collection: Option<&str>,
    ) -> Self {
        let mut conjuncts = match self {
            Self::And(conjuncts) => conjuncts,
            query => vec![query],
        };

        let predicates = [
            kind.map(PimdirQueryPredicate::Kind),
            account.map(|account| PimdirQueryPredicate::Account(account.into())),
            collection.map(|collection| PimdirQueryPredicate::Collection(collection.into())),
        ];
        let terms = predicates.into_iter().flatten().map(|predicate| {
            Self::Term(PimdirQueryTerm {
                predicate,
                start: 0,
                end: 0,
            })
        });

        conjuncts.extend(terms);
        Self::And(conjuncts)
    }

    /// The bodies the query's terms read (SEARCH §8.2), wherever each
    /// stands, negated or not: what tells whether a body out of sight
    /// counts against the answer, which a coverage holding it says by
    /// its `is_complete`.
    ///
    /// A text term reads every kind's, the value of a role field or of
    /// `with:` holding `@` being an address, a seek of the store reading
    /// none; `date:` and `when:` a calendar item's, by its occurrences;
    /// `has:attachment` a calendar item's, a message's mark being the
    /// store's, a guess while the message holds no body
    /// ([`mark`](PimdirSearchReads::mark)); `thread:` a message's, whose
    /// `References` name its thread where its summary names a parent
    /// alone; `has:phone`, `has:address`, `has:birthday`, `has:photo` and
    /// `category:` a card's; `is:encrypted` a message's; `label:` and
    /// `property:` none, the store answering them whole. Free text,
    /// `body:`, `attachment:` and `mimetype:` are matched in the fields
    /// an encrypted body gives none of.
    pub fn reads(&self) -> PimdirSearchReads {
        let mut reads = PimdirSearchReads::default();
        for (term, _) in self.terms() {
            reads.mark |= term.predicate == PimdirQueryPredicate::HasAttachment;
            let kinds: &[&str] = match &term.predicate {
                PimdirQueryPredicate::Text { field, .. } => {
                    reads.content |= matches!(
                        field,
                        PimdirQueryTextField::Any
                            | PimdirQueryTextField::Body
                            | PimdirQueryTextField::Attachment
                    );
                    &[MAIL, CARD, CALENDAR]
                }
                PimdirQueryPredicate::Address { text, .. } if text.text.contains('@') => &[],
                PimdirQueryPredicate::Address { .. } | PimdirQueryPredicate::Person(_) => {
                    &[MAIL, CARD, CALENDAR]
                }
                PimdirQueryPredicate::Date(_) | PimdirQueryPredicate::HasAttachment => &[CALENDAR],
                PimdirQueryPredicate::HasProperty(_) | PimdirQueryPredicate::Category(_) => &[CARD],
                PimdirQueryPredicate::Encrypted | PimdirQueryPredicate::Thread(_) => &[MAIL],
                PimdirQueryPredicate::Label(_) | PimdirQueryPredicate::Property { .. } => &[],
                _ => &[],
            };
            reads
                .kinds
                .extend(kinds.iter().map(|kind| String::from(*kind)));
        }
        reads
    }
}

/// The media type of a mail collection, whose bodies search reads.
const MAIL: &str = "message/rfc822";

/// The media type of a contact collection.
const CARD: &str = "text/vcard";

/// The media type of a calendar collection.
const CALENDAR: &str = "text/calendar";

/// One term and where the query states it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirQueryTerm {
    /// What the term asks.
    pub predicate: PimdirQueryPredicate,
    /// The term's first offset, in Unicode scalar values.
    pub start: usize,
    /// The offset after its last.
    pub end: usize,
}

/// What one term asks (SEARCH §8).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirQueryPredicate {
    /// Text in a field: free text, `subject:`, `body:`, `attachment:`,
    /// `location:`.
    Text {
        /// The field searched.
        field: PimdirQueryTextField,
        /// The text.
        text: PimdirQueryText,
    },
    /// A person in one address role (`from:` and the others), or in any
    /// with `None` (`with:`): a seek on the address when the value holds
    /// an `@`, the role's text otherwise.
    Address {
        /// The role, `None` for any.
        role: Option<PimdirAddressRole>,
        /// The address, domain or name.
        text: PimdirQueryText,
    },
    /// Contacts whose name matches, expanded to their addresses
    /// (`person:`).
    Person(PimdirQueryText),
    /// A store flag one placement carries (`tag:`, `flag:`, `is:`).
    Flag(String),
    /// A body recorded `encrypted` (`is:encrypted`).
    Encrypted,
    /// A stored body (`has:body`).
    HasBody,
    /// An attachment (`has:attachment`).
    HasAttachment,
    /// A card holding a property (`has:phone`, `has:address`,
    /// `has:birthday`, `has:photo`), as its extraction recorded it.
    HasProperty(PimdirQueryProperty),
    /// One kind (`kind:`).
    Kind(PimdirQueryKind),
    /// A task's `STATUS`, uppercased as the summary holds it (`status:`).
    Status(String),
    /// A task's `PRIORITY` band (`priority:`).
    Priority(PimdirQueryPriority),
    /// One of a task's or a card's `CATEGORIES`, whole, as written
    /// (`category:`).
    Category(String),
    /// An item's label (`label:`, STORAGE §4.3), as written: a value held
    /// under [`LABEL`](property::LABEL) whose [`fold`](property::fold) is
    /// this one's, read from the store.
    Label(String),
    /// An item's property (`property:`, STORAGE §4.3): `value` held under
    /// `key`, compared byte for byte, read from the store.
    Property {
        /// The key, `<namespace>/<name>`.
        key: String,
        /// The value, whole.
        value: String,
    },
    /// One account (`account:`).
    Account(String),
    /// One collection, by id or by name (`collection:`, `folder:`).
    Collection(String),
    /// A date range (`date:`, `when:`).
    Date(PimdirQueryDateRange),
    /// A range of change stamps (`changed:`), both ends included.
    Changed {
        /// The lowest stamp, `None` open.
        since: Option<i64>,
        /// The highest stamp, `None` open.
        until: Option<i64>,
    },
    /// One thread (`thread:`).
    Thread(String),
    /// One item (`id:`).
    Id(PimdirQueryId),
    /// A message's `Message-ID`, without its angle brackets (`mid:`).
    Mid(String),
    /// The items at the other end of an item's references (`linked:`).
    Linked {
        /// The role narrowed to, `None` for any.
        role: Option<PimdirReferenceRole>,
        /// The item at this end.
        id: PimdirQueryId,
    },
}

impl PimdirQueryPredicate {
    /// The name a client's capability table keys the predicate on.
    ///
    /// The field it was written with (`subject:` and `title:` alike are
    /// `title`), `text` for free text, `is.*` and `has.*` for each value,
    /// `tag` for another flag, and `date.instant` for a range reaching
    /// below the day (an instant, an amount of minutes or hours).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Text { field, .. } => match field {
                PimdirQueryTextField::Any => "text",
                PimdirQueryTextField::Title => "title",
                PimdirQueryTextField::Body => "body",
                PimdirQueryTextField::Attachment => "attachment",
                PimdirQueryTextField::Place => "location",
            },
            Self::Address { role: None, .. } => "with",
            Self::Address {
                role: Some(role), ..
            } => role.as_str(),
            Self::Person(_) => "person",
            Self::Flag(flag) => match flag.as_str() {
                "\\Seen" => "is.read",
                "\\Flagged" => "is.flagged",
                "\\Answered" => "is.answered",
                "\\Draft" => "is.draft",
                _ => "tag",
            },
            Self::Encrypted => "is.encrypted",
            Self::HasBody => "has.body",
            Self::HasAttachment => "has.attachment",
            Self::HasProperty(property) => match property {
                PimdirQueryProperty::Phone => "has.phone",
                PimdirQueryProperty::Address => "has.address",
                PimdirQueryProperty::Birthday => "has.birthday",
                PimdirQueryProperty::Photo => "has.photo",
            },
            Self::Kind(_) => "kind",
            Self::Status(_) => "status",
            Self::Priority(_) => "priority",
            Self::Category(_) => "category",
            Self::Label(_) => "label",
            Self::Property { .. } => "property",
            Self::Account(_) => "account",
            Self::Collection(_) => "collection",
            Self::Date(range) => {
                let fine = |point: &Option<PimdirQueryDate>| {
                    matches!(
                        point,
                        Some(PimdirQueryDate::Instant { .. })
                            | Some(PimdirQueryDate::Relative {
                                unit: PimdirQueryDateUnit::Minute | PimdirQueryDateUnit::Hour,
                                ..
                            })
                    )
                };
                match fine(&range.start) || fine(&range.end) {
                    true => "date.instant",
                    false => "date",
                }
            }
            Self::Changed { .. } => "changed",
            Self::Thread(_) => "thread",
            Self::Id(_) => "id",
            Self::Mid(_) => "mid",
            Self::Linked { .. } => "linked",
        }
    }
}

/// The index field a text term searches (SEARCH §6).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirQueryTextField {
    /// Every field: free text.
    Any,
    /// The `title` field: `subject:`, `title:`, `summary:`.
    Title,
    /// The `body` field: `body:`.
    Body,
    /// The `attachment` field: `attachment:`, `mimetype:`.
    Attachment,
    /// The `place` field: `location:`.
    Place,
}

/// A text value: a word, maybe a prefix, or a quoted phrase.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirQueryText {
    /// The text, without its quotes or its wildcard.
    pub text: String,
    /// Whether it was quoted.
    pub phrase: bool,
    /// Whether a trailing `*` makes it a prefix.
    pub prefix: bool,
}

/// The card properties `has:` asks for (SEARCH §6, §8): a card holding
/// at least one `TEL`, `ADR`, `BDAY`, `PHOTO`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirQueryProperty {
    /// A `TEL` (`has:phone`).
    Phone,
    /// An `ADR` (`has:address`).
    Address,
    /// A `BDAY` (`has:birthday`).
    Birthday,
    /// A `PHOTO` (`has:photo`).
    Photo,
}

impl PimdirQueryProperty {
    /// The value `has:` names it by, as `holding` takes it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::Address => "address",
            Self::Birthday => "birthday",
            Self::Photo => "photo",
        }
    }
}

/// The bands `priority:` names (SEARCH §8, RFC 5545 §3.8.1.9).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirQueryPriority {
    /// `PRIORITY` 1 to 4.
    High,
    /// `PRIORITY` 5.
    Medium,
    /// `PRIORITY` 6 to 9.
    Low,
    /// No `PRIORITY`, or 0.
    None,
}

impl PimdirQueryPriority {
    /// The band a `priority-value` names.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// The kinds `kind:` names (SEARCH §8).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirQueryKind {
    /// `message/rfc822`.
    Mail,
    /// `text/vcard`.
    Contact,
    /// A `text/calendar` `VEVENT`.
    Event,
    /// A `text/calendar` `VTODO`.
    Task,
    /// A `text/calendar` `VJOURNAL`.
    Journal,
    /// `application/octet-stream`.
    File,
}

impl PimdirQueryKind {
    /// Every kind, in the order `kind-value` lists them.
    pub const ALL: [Self; 6] = [
        Self::Mail,
        Self::Contact,
        Self::Event,
        Self::Task,
        Self::Journal,
        Self::File,
    ];

    /// The name `kind:` takes.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Mail => "mail",
            Self::Contact => "contact",
            Self::Event => "event",
            Self::Task => "task",
            Self::Journal => "journal",
            Self::File => "file",
        }
    }

    /// The inverse of [`as_str`](Self::as_str).
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }

    /// Whether items of the kind carry a date a range compares: contacts
    /// and files do not (SEARCH §8.1).
    pub fn is_dated(&self) -> bool {
        !matches!(self, Self::Contact | Self::File)
    }
}

/// A date range (SEARCH §8.1): from the start of `start`'s span to the
/// end of `end`'s, so a single point is the range covering it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirQueryDateRange {
    /// The first point, `None` open.
    pub start: Option<PimdirQueryDate>,
    /// The last point, `None` open.
    pub end: Option<PimdirQueryDate>,
    /// Whether the value is one point, not a range around `..`.
    pub point: bool,
}

/// One point of a date range (SEARCH §8.1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirQueryDate {
    /// A calendar year.
    Year(u16),
    /// A calendar month.
    Month {
        /// The year.
        year: u16,
        /// The month, 1 to 12.
        month: u8,
    },
    /// A calendar day.
    Day {
        /// The year.
        year: u16,
        /// The month, 1 to 12.
        month: u8,
        /// The day, 1 to the month's last.
        day: u8,
    },
    /// An instant, spanning its minute or its second.
    Instant {
        /// The year.
        year: u16,
        /// The month, 1 to 12.
        month: u8,
        /// The day, 1 to the month's last.
        day: u8,
        /// The hour, 0 to 23.
        hour: u8,
        /// The minute, 0 to 59.
        minute: u8,
        /// The second, 0 to 59, `None` for an instant spanning its minute.
        second: Option<u8>,
        /// Its offset from UTC in minutes, `None` for the query's zone.
        offset: Option<i16>,
    },
    /// `today`: the calendar day holding the query's now.
    Today,
    /// `yesterday`: the calendar day before it.
    Yesterday,
    /// An amount back from now, `3d`, `2w`, `1y`: the instant that long
    /// before the query's now.
    Relative {
        /// The amount.
        amount: u32,
        /// The unit.
        unit: PimdirQueryDateUnit,
    },
}

/// The unit of a relative date (SEARCH §8.1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PimdirQueryDateUnit {
    /// `min`: minutes.
    Minute,
    /// `h`: hours.
    Hour,
    /// `d`: days of 24 hours.
    Day,
    /// `w`: weeks of seven days.
    Week,
    /// `mo`: calendar months, a day the month lacks landing on its last.
    Month,
    /// `y`: calendar years, a 29 February landing on the 28th.
    Year,
}

impl PimdirQueryDate {
    /// Whether the point resolves against a now (keywords and relative
    /// amounts), rather than standing on its own.
    #[expect(dead_code)]
    pub(crate) fn is_relative(&self) -> bool {
        matches!(self, Self::Today | Self::Yesterday | Self::Relative { .. })
    }

    /// The first day of an absolute point's span, `YYYY-MM-DD`.
    #[cfg(test)]
    pub(crate) fn first_day(&self) -> Option<String> {
        match self {
            Self::Year(year) => Some(format!("{year:04}-01-01")),
            Self::Month { year, month } => Some(format!("{year:04}-{month:02}-01")),
            Self::Day { year, month, day } => Some(format!("{year:04}-{month:02}-{day:02}")),
            _ => None,
        }
    }

    /// The day after the last of an absolute point's span, `YYYY-MM-DD`.
    #[cfg(test)]
    pub(crate) fn day_after(&self) -> Option<String> {
        match *self {
            Self::Year(year) => Some(format!("{:04}-01-01", year + 1)),
            Self::Day { year, month, day } if day < days_in(year, month) => {
                Some(format!("{year:04}-{month:02}-{:02}", day + 1))
            }
            Self::Day { year, month, .. } | Self::Month { year, month } => {
                let (year, month) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                Some(format!("{year:04}-{month:02}-01"))
            }
            _ => None,
        }
    }
}

impl PimdirQueryDateRange {
    /// The instants the range spans (SEARCH §8.1), `[since, until)` in Unix
    /// seconds, either side `None` open: from the start of its first point's
    /// span to the end of its last's, a calendar point spanning its day,
    /// month or year in `zone`, an instant its minute or second, `today`
    /// and `yesterday` theirs around `now`, and a relative amount the
    /// instant that long before `now`, its span alone running to `now`.
    ///
    /// A bound no instant of a four-digit year states is open: a start
    /// before `0000-01-01T00:00:00Z` and an end past
    /// `9999-12-31T23:59:59Z`. An end before year 0 is its first instant,
    /// the range then holding nothing. A relative amount ends at `now` only
    /// as a single point, so `2w..2w` is empty.
    pub fn bounds(&self, now: i64, zone: &TimeZone) -> (Option<i64>, Option<i64>) {
        let since = self.start.as_ref().map(|point| span(point, now, zone).0);
        let until = self.end.as_ref().map(|point| match point {
            PimdirQueryDate::Relative { .. } if self.point => now,
            point => span(point, now, zone).1,
        });
        let since = since.filter(|since| *since >= YEAR_ZERO);
        let until = until.filter(|until| *until <= YEAR_LAST);
        (since, until.map(|until| until.max(YEAR_ZERO)))
    }
}

/// Seconds in a day.
const DAY: i64 = 86_400;

/// The first instant of year 0, the earliest an RFC 3339 instant spells:
/// `0000-01-01T00:00:00Z`.
pub(crate) const YEAR_ZERO: i64 = -62_167_219_200;

/// The last instant a four-digit year states: `9999-12-31T23:59:59Z`.
pub(crate) const YEAR_LAST: i64 = 253_402_300_799;

/// The span of one date point, `[start, end)` in Unix seconds, its days
/// read in `zone`; a relative amount spans its instant, which may lie
/// before year 0.
fn span(point: &PimdirQueryDate, now: i64, zone: &TimeZone) -> (i64, i64) {
    let day = |year: u16, month: u8, day: u8| {
        time::days_from_civil(i32::from(year), u32::from(month), u32::from(day))
    };
    let start = |days: i64| start_of_day(days, zone);
    let today = Timestamp::from_second(now).map_or(now.div_euclid(DAY), |instant| {
        let date = instant.to_zoned_datetime(zone.clone()).date();
        time::days_from_civil(
            i32::from(date.year()),
            date.month() as u32,
            date.day() as u32,
        )
    });

    match *point {
        PimdirQueryDate::Year(year) => (start(day(year, 1, 1)), start(day(year + 1, 1, 1))),
        PimdirQueryDate::Month { year, month } => {
            let next = match month {
                12 => day(year + 1, 1, 1),
                month => day(year, month + 1, 1),
            };
            (start(day(year, month, 1)), start(next))
        }
        PimdirQueryDate::Day {
            year,
            month,
            day: date,
        } => {
            let first = day(year, month, date);
            (start(first), start(first + 1))
        }
        PimdirQueryDate::Instant {
            year,
            month,
            day: date,
            hour,
            minute,
            second,
            offset,
        } => {
            let clock = i64::from(hour) * 3600 + i64::from(minute) * 60;
            let clock = clock + i64::from(second.unwrap_or(0));
            let first = match offset {
                Some(offset) => day(year, month, date) * DAY + clock - i64::from(offset) * 60,
                None => local(day(year, month, date), clock, zone),
            };
            let length = if second.is_some() { 1 } else { 60 };
            (first, first + length)
        }
        PimdirQueryDate::Today => (start(today), start(today + 1)),
        PimdirQueryDate::Yesterday => (start(today - 1), start(today)),
        PimdirQueryDate::Relative { amount, unit } => {
            let amount = i64::from(amount);
            let months = |months: i64| {
                let (year, month, date) = time::civil_from_days(now.div_euclid(DAY));
                let months = i64::from(year) * 12 + i64::from(month) - 1 - months;
                let (year, month) = (months.div_euclid(12), months.rem_euclid(12) as u32 + 1);
                match i32::try_from(year) {
                    Ok(year) if year >= 0 => {
                        let date = date.min(time::days_in_month(year, month));
                        time::days_from_civil(year, month, date) * DAY + now.rem_euclid(DAY)
                    }
                    _ => YEAR_ZERO - 1,
                }
            };
            let instant = match unit {
                PimdirQueryDateUnit::Minute => now - amount * 60,
                PimdirQueryDateUnit::Hour => now - amount * 3600,
                PimdirQueryDateUnit::Day => now - amount * DAY,
                PimdirQueryDateUnit::Week => now - amount * 7 * DAY,
                PimdirQueryDateUnit::Month => months(amount),
                PimdirQueryDateUnit::Year => months(amount * 12),
            };
            (instant, instant)
        }
    }
}

/// The instant of a civil time in `zone`, a skipped one read at the earlier
/// offset and a repeated one as its first (SEARCH §8.1).
fn local(days: i64, clock: i64, zone: &TimeZone) -> i64 {
    let (year, month, day) = time::civil_from_days(days);
    i16::try_from(year)
        .ok()
        .and_then(|year| Date::new(year, month as i8, day as i8).ok())
        .and_then(|date| {
            let (hour, minute, second) = (clock / 3600, clock / 60 % 60, clock % 60);
            date.at(hour as i8, minute as i8, second as i8, 0)
                .to_zoned_datetime(zone.clone())
                .ok()
        })
        .map_or(days * DAY + clock, |zoned| zoned.timestamp().as_second())
}

/// The first instant of a day counted from 1970-01-01 in `zone`, its UTC
/// midnight past the years jiff places.
fn start_of_day(days: i64, zone: &TimeZone) -> i64 {
    let (year, month, day) = time::civil_from_days(days);
    i16::try_from(year)
        .ok()
        .and_then(|year| Date::new(year, month as i8, day as i8).ok())
        .and_then(|date| date.to_zoned_datetime(zone.clone()).ok())
        .and_then(|zoned| zoned.start_of_day().ok())
        .map_or(days * DAY, |zoned| zoned.timestamp().as_second())
}
/// An item named by `id:` or `linked:` (SEARCH §8): a value of digits,
/// naming a public id and a link id at once, or any other link id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PimdirQueryId {
    /// A value of ASCII digits alone, as written: the item whose public
    /// id `seq` (STORAGE §9.1) it reads as, and every item whose link id
    /// it is, a hit set rather than a guess.
    Digits(String),
    /// Any other value: a link id.
    Link(String),
}

impl PimdirQueryId {
    fn parse(value: &str) -> Self {
        match !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
            true => Self::Digits(value.into()),
            false => Self::Link(value.into()),
        }
    }

    /// The public id a value of digits reads as, `None` for a link id or
    /// digits past the range of a `seq`.
    pub fn seq(&self) -> Option<i64> {
        match self {
            Self::Digits(digits) => digits.parse().ok(),
            Self::Link(_) => None,
        }
    }

    /// The value as written, the link id it names.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Digits(value) | Self::Link(value) => value,
        }
    }
}

/// A refused query (SEARCH §8.4): what is wrong, where, and what would be
/// accepted there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PimdirQueryError {
    /// What kind of fault it is.
    pub code: PimdirQueryErrorCode,
    /// The fault, as a sentence for a person.
    pub message: String,
    /// The first offset at fault, in Unicode scalar values.
    pub start: usize,
    /// The offset after the last at fault.
    pub end: usize,
    /// What would have been valid at `start`.
    pub expected: Vec<String>,
    /// Every field name, for a field refused.
    pub fields: Vec<String>,
}

impl PimdirQueryError {
    /// A refusal of `code` over `start..end`, expecting `expected`,
    /// listing every field when a field is what is refused.
    pub fn new(
        code: PimdirQueryErrorCode,
        message: impl Into<String>,
        start: usize,
        end: usize,
        expected: &[&str],
    ) -> Self {
        let fields = match code {
            PimdirQueryErrorCode::UnknownField => FIELDS.iter().map(ToString::to_string).collect(),
            _ => Vec::new(),
        };

        Self {
            code,
            message: message.into(),
            start,
            end,
            expected: expected.iter().map(ToString::to_string).collect(),
            fields,
        }
    }
}

impl fmt::Display for PimdirQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at {}..{}: {}",
            self.code.as_str(),
            self.start,
            self.end,
            self.message
        )
    }
}

impl core::error::Error for PimdirQueryError {}

/// The faults a refusal names (SEARCH §8.4), each spelled as its code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PimdirQueryErrorCode {
    /// No term in the query, or in a group: `empty-query`.
    EmptyQuery,
    /// A field not in SEARCH §8's table: `unknown-field`.
    UnknownField,
    /// An empty value, or one out of the field's set: `invalid-value`.
    InvalidValue,
    /// A date value no `date-value` reads: `invalid-date`.
    InvalidDate,
    /// A quote never closed: `unterminated-phrase`.
    UnterminatedPhrase,
    /// A parenthesis never closed, or closing nothing:
    /// `unbalanced-parenthesis`.
    UnbalancedParenthesis,
    /// An operator missing a side: `dangling-operator`.
    DanglingOperator,
    /// A text or a value spelling a form a later version gives a meaning
    /// (SEARCH §8.3): `reserved-form`.
    ReservedForm,
    /// A `*` other than a trailing prefix wildcard: `invalid-wildcard`.
    InvalidWildcard,
    /// A query past a bound of SEARCH §8.3, its length, its nesting or
    /// its terms: `limit-exceeded`.
    LimitExceeded,
}

impl PimdirQueryErrorCode {
    /// The code as the refusal object spells it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EmptyQuery => "empty-query",
            Self::UnknownField => "unknown-field",
            Self::InvalidValue => "invalid-value",
            Self::InvalidDate => "invalid-date",
            Self::UnterminatedPhrase => "unterminated-phrase",
            Self::UnbalancedParenthesis => "unbalanced-parenthesis",
            Self::DanglingOperator => "dangling-operator",
            Self::ReservedForm => "reserved-form",
            Self::InvalidWildcard => "invalid-wildcard",
            Self::LimitExceeded => "limit-exceeded",
        }
    }
}

/// One lexed token and its span.
#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TokenKind {
    Open,
    Close,
    And,
    Or,
    /// `not`, or a `-` starting a term; `bare` for a `-` followed by
    /// whitespace, a `)` or the end, which negates nothing.
    Not {
        bare: bool,
    },
    /// A quoted phrase, its text between the quotes.
    Phrase(String),
    /// A word holding no colon.
    Text(String),
    /// A word holding a colon: the offset of the first one, and whether
    /// the value is the phrase right after it.
    Field {
        colon: usize,
        phrase: bool,
    },
}

/// The first pass: splits the query into tokens, longest first, refusing
/// a phrase never closed.
fn lex(chars: &[char]) -> Result<Vec<Token>, PimdirQueryError> {
    let unterminated = |start: usize| {
        PimdirQueryError::new(
            PimdirQueryErrorCode::UnterminatedPhrase,
            "This quote is never closed",
            start,
            chars.len(),
            &["\""],
        )
    };
    let close = |open: usize| {
        chars[open + 1..]
            .iter()
            .position(|c| *c == '"')
            .map(|len| open + 1 + len)
    };

    let mut tokens = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let start = at;
        let kind = match chars[at] {
            c if is_space(c) => {
                at += 1;
                continue;
            }
            '(' => TokenKind::Open,
            ')' => TokenKind::Close,
            '-' => TokenKind::Not {
                bare: chars
                    .get(at + 1)
                    .is_none_or(|next| is_space(*next) || *next == ')'),
            },
            '"' => {
                let end = close(at).ok_or_else(|| unterminated(at))?;
                at = end;
                TokenKind::Phrase(chars[start + 1..end].iter().collect())
            }
            _ => {
                while at + 1 < chars.len() && !is_separator(chars[at + 1]) {
                    at += 1;
                }
                let word: String = chars[start..=at].iter().collect();
                match chars[start..=at].iter().position(|c| *c == ':') {
                    Some(colon) => {
                        let colon = start + colon;
                        let phrase = colon == at && chars.get(at + 1) == Some(&'"');
                        if phrase {
                            at = close(at + 1).ok_or_else(|| unterminated(at + 1))?;
                        }
                        TokenKind::Field { colon, phrase }
                    }
                    None => match word.to_lowercase().as_str() {
                        "and" => TokenKind::And,
                        "or" => TokenKind::Or,
                        "not" => TokenKind::Not { bare: false },
                        _ => TokenKind::Text(word),
                    },
                }
            }
        };
        at += 1;
        tokens.push(Token {
            kind,
            start,
            end: at,
        });
    }

    Ok(tokens)
}

/// `ws` of SEARCH §8.3.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// Whether a character ends a word.
fn is_separator(c: char) -> bool {
    is_space(c) || matches!(c, '(' | ')' | '"')
}

/// The parentheses pass: refuses the leftmost parenthesis closing nothing,
/// never closed, or opening a group past [`GROUPS_MAX`] open at once.
fn balance(tokens: &[Token]) -> Result<(), PimdirQueryError> {
    let mut open = Vec::new();
    let mut faults = Vec::new();
    for token in tokens {
        match token.kind {
            TokenKind::Open => {
                if open.len() == GROUPS_MAX {
                    faults.push((token.start, PimdirQueryErrorCode::LimitExceeded));
                }
                open.push(token.start);
            }
            TokenKind::Close if open.pop().is_none() => {
                faults.push((token.start, PimdirQueryErrorCode::UnbalancedParenthesis));
            }
            _ => (),
        }
    }
    let unclosed = open
        .into_iter()
        .map(|start| (start, PimdirQueryErrorCode::UnbalancedParenthesis));
    faults.extend(unclosed);

    let Some((first, code)) = faults.into_iter().min_by_key(|(start, _)| *start) else {
        return Ok(());
    };
    let message = match code {
        PimdirQueryErrorCode::LimitExceeded => {
            format!("This parenthesis opens more than {GROUPS_MAX} groups at once")
        }
        _ => String::from("This parenthesis is never closed, or closes no group"),
    };
    Err(PimdirQueryError::new(code, message, first, first + 1, &[]))
}

/// The last pass: a recursive descent, `or` over `and` over `not`, each
/// term counted then checked as it is read.
struct Parser<'a> {
    chars: &'a [char],
    tokens: Vec<Token>,
    at: usize,
    /// The terms read so far.
    terms: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&TokenKind> {
        self.tokens.get(self.at).map(|token| &token.kind)
    }

    fn dangling(&self, at: usize) -> PimdirQueryError {
        let token = &self.tokens[at];
        PimdirQueryError::new(
            PimdirQueryErrorCode::DanglingOperator,
            "This operator is missing an operand",
            token.start,
            token.end,
            TERM_START,
        )
    }

    /// `disjunction`; `expected_by` is the operator a missing operand
    /// leaves dangling.
    fn disjunction(&mut self, expected_by: Option<usize>) -> Result<PimdirQuery, PimdirQueryError> {
        let mut operands = vec![self.conjunction(expected_by)?];
        while let Some(TokenKind::Or) = self.peek() {
            self.at += 1;
            operands.push(self.conjunction(Some(self.at - 1))?);
        }

        Ok(match operands.len() {
            1 => operands.pop().unwrap(),
            _ => PimdirQuery::Or(operands),
        })
    }

    fn conjunction(&mut self, expected_by: Option<usize>) -> Result<PimdirQuery, PimdirQueryError> {
        let mut operands = vec![self.negation(expected_by)?];
        loop {
            match self.peek() {
                Some(TokenKind::And) => {
                    self.at += 1;
                    operands.push(self.negation(Some(self.at - 1))?);
                }
                Some(
                    TokenKind::Open
                    | TokenKind::Phrase(_)
                    | TokenKind::Text(_)
                    | TokenKind::Field { .. }
                    | TokenKind::Not { .. },
                ) => operands.push(self.negation(None)?),
                _ => break,
            }
        }

        Ok(match operands.len() {
            1 => operands.pop().unwrap(),
            _ => PimdirQuery::And(operands),
        })
    }

    fn negation(&mut self, expected_by: Option<usize>) -> Result<PimdirQuery, PimdirQueryError> {
        let mut first = None;
        let mut count = 0;
        while let Some(TokenKind::Not { bare }) = self.peek() {
            if *bare {
                return Err(self.dangling(self.at));
            }
            first = first.or(Some(self.at));
            count += 1;
            self.at += 1;
        }

        let mut node = self.primary(first.or(expected_by))?;
        for _ in 0..count {
            node = PimdirQuery::Not(Box::new(node));
        }
        Ok(node)
    }

    fn primary(&mut self, expected_by: Option<usize>) -> Result<PimdirQuery, PimdirQueryError> {
        match self.peek() {
            None | Some(TokenKind::Close | TokenKind::And | TokenKind::Or) => {
                // NOTE: an empty query is refused before, so a missing
                // operand at the start of the query is an operator token.
                return Err(self.dangling(expected_by.unwrap_or(self.at)));
            }
            _ => (),
        }

        let token = self.tokens[self.at].clone();
        self.at += 1;
        if token.kind != TokenKind::Open {
            self.terms += 1;
            if self.terms > TERMS_MAX {
                return Err(PimdirQueryError::new(
                    PimdirQueryErrorCode::LimitExceeded,
                    format!("The query holds more than {TERMS_MAX} terms"),
                    token.start,
                    token.end,
                    &[],
                ));
            }
        }

        match token.kind.clone() {
            TokenKind::Open => {
                if let Some(TokenKind::Close) = self.peek() {
                    let end = self.tokens[self.at].end;
                    return Err(PimdirQueryError::new(
                        PimdirQueryErrorCode::EmptyQuery,
                        "This group holds no term",
                        token.start,
                        end,
                        TERM_START,
                    ));
                }
                let inner = self.disjunction(None)?;
                // NOTE: the parentheses balance, so this is the `)`.
                self.at += 1;
                Ok(PimdirQuery::Group(Box::new(inner)))
            }
            TokenKind::Phrase(text) => Ok(term(
                PimdirQueryPredicate::Text {
                    field: PimdirQueryTextField::Any,
                    text: PimdirQueryText {
                        text,
                        phrase: true,
                        prefix: false,
                    },
                },
                &token,
            )),
            TokenKind::Text(word) => {
                reserved(&word, token.start, token.end, false)?;
                let (text, prefix) = wildcard(&word, token.start, true)?;
                Ok(term(
                    PimdirQueryPredicate::Text {
                        field: PimdirQueryTextField::Any,
                        text: PimdirQueryText {
                            text: text.into(),
                            phrase: false,
                            prefix,
                        },
                    },
                    &token,
                ))
            }
            TokenKind::Field { colon, phrase } => field(self.chars, &token, colon, phrase),
            // NOTE: operators are consumed above, never read as a primary.
            _ => unreachable!("a term token"),
        }
    }
}

/// A term over a token's span.
fn term(predicate: PimdirQueryPredicate, token: &Token) -> PimdirQuery {
    PimdirQuery::Term(PimdirQueryTerm {
        predicate,
        start: token.start,
        end: token.end,
    })
}

/// Refuses a form SEARCH §8.3 keeps for a later operator: a word
/// beginning with `~` (a stemmed word), one of two characters or more
/// beginning with `/` (a regular expression), and a field's `value`
/// beginning with `{` (a subquery). A phrase is never one.
fn reserved(word: &str, start: usize, end: usize, value: bool) -> Result<(), PimdirQueryError> {
    let form = match word.chars().next() {
        Some('~') => "~ is kept for a stemmed word: quote it to search the text",
        Some('/') if word.chars().nth(1).is_some() => {
            "/ is kept for a regular expression: quote it to search the text"
        }
        Some('{') if value => "{ is kept for a subquery: quote it to search the text",
        _ => return Ok(()),
    };
    Err(PimdirQueryError::new(
        PimdirQueryErrorCode::ReservedForm,
        form,
        start,
        end,
        &[],
    ))
}

/// Checks a word's `*` (SEARCH §8.3): only as its last character after
/// two or more, and only where `allowed`. Answers the word without it and
/// whether it was there.
fn wildcard(word: &str, offset: usize, allowed: bool) -> Result<(&str, bool), PimdirQueryError> {
    let Some(star) = word.chars().position(|c| c == '*') else {
        return Ok((word, false));
    };

    let last = star + 1 == word.chars().count();
    if allowed && last && star >= 2 {
        return Ok((&word[..word.len() - 1], true));
    }
    Err(PimdirQueryError::new(
        PimdirQueryErrorCode::InvalidWildcard,
        match allowed {
            true => "A wildcard is the last character of a word, after two or more",
            false => "This value takes no wildcard",
        },
        offset + star,
        offset + star + 1,
        &[],
    ))
}

/// Reads a field term, checking its field, then an empty value, then a
/// reserved form, then the wildcard, then the value (SEARCH §8.4).
fn field(
    chars: &[char],
    token: &Token,
    colon: usize,
    phrase: bool,
) -> Result<PimdirQuery, PimdirQueryError> {
    let name: String = chars[token.start..colon].iter().collect();
    let name = name.as_str();
    if !FIELDS.contains(&name) {
        let lower = name.to_lowercase();
        let message = match FIELDS.contains(&lower.as_str()) {
            true => format!("{name:?} is no field: did you mean {lower}:? Fields are lowercase"),
            false => format!("{name:?} is no field: quote the word to search it as text"),
        };
        return Err(PimdirQueryError::new(
            PimdirQueryErrorCode::UnknownField,
            message,
            token.start,
            colon + 1,
            &[],
        ));
    }

    let value_start = colon + 1;
    let value: String = match phrase {
        true => chars[colon + 2..token.end - 1].iter().collect(),
        false => chars[value_start..token.end].iter().collect(),
    };
    if value_start == token.end {
        return Err(PimdirQueryError::new(
            PimdirQueryErrorCode::InvalidValue,
            format!("{name}: takes a value right after its colon"),
            token.start,
            token.end,
            &["value"],
        ));
    }

    if !phrase {
        reserved(&value, value_start, token.end, true)?;
    }

    let address = ADDRESS_FIELDS.contains(&name) && value.contains('@');
    let (stem, prefix) = match phrase {
        true => (value.as_str(), false),
        false => wildcard(&value, value_start, TEXT_FIELDS.contains(&name) && !address)?,
    };
    let text = PimdirQueryText {
        text: stem.into(),
        phrase,
        prefix,
    };
    let invalid = |code, expected: &[&str]| {
        let message = match code {
            PimdirQueryErrorCode::InvalidDate => format!("{value:?} is no date or date range"),
            _ => format!("{name}: does not take {value:?}"),
        };
        PimdirQueryError::new(code, message, value_start, token.end, expected)
    };

    let predicate = match name {
        "subject" | "title" | "summary" => PimdirQueryPredicate::Text {
            field: PimdirQueryTextField::Title,
            text,
        },
        "body" => PimdirQueryPredicate::Text {
            field: PimdirQueryTextField::Body,
            text,
        },
        "attachment" | "mimetype" => PimdirQueryPredicate::Text {
            field: PimdirQueryTextField::Attachment,
            text,
        },
        "location" => PimdirQueryPredicate::Text {
            field: PimdirQueryTextField::Place,
            text,
        },
        "from" | "to" | "cc" | "bcc" | "email" | "organizer" | "attendee" => {
            PimdirQueryPredicate::Address {
                role: PimdirAddressRole::parse(name),
                text,
            }
        }
        "with" => PimdirQueryPredicate::Address { role: None, text },
        "person" => PimdirQueryPredicate::Person(text),
        "tag" | "flag" => PimdirQueryPredicate::Flag(value),
        "is" => match value.as_str() {
            "unread" => {
                let seen = term(PimdirQueryPredicate::Flag("\\Seen".into()), token);
                return Ok(PimdirQuery::Not(Box::new(seen)));
            }
            "read" => PimdirQueryPredicate::Flag("\\Seen".into()),
            "flagged" => PimdirQueryPredicate::Flag("\\Flagged".into()),
            "answered" => PimdirQueryPredicate::Flag("\\Answered".into()),
            "draft" => PimdirQueryPredicate::Flag("\\Draft".into()),
            "encrypted" => PimdirQueryPredicate::Encrypted,
            _ => return Err(invalid(PimdirQueryErrorCode::InvalidValue, IS_VALUES)),
        },
        "has" => match value.as_str() {
            "body" => PimdirQueryPredicate::HasBody,
            "attachment" => PimdirQueryPredicate::HasAttachment,
            "phone" => PimdirQueryPredicate::HasProperty(PimdirQueryProperty::Phone),
            "address" => PimdirQueryPredicate::HasProperty(PimdirQueryProperty::Address),
            "birthday" => PimdirQueryPredicate::HasProperty(PimdirQueryProperty::Birthday),
            "photo" => PimdirQueryPredicate::HasProperty(PimdirQueryProperty::Photo),
            _ => return Err(invalid(PimdirQueryErrorCode::InvalidValue, HAS_VALUES)),
        },
        "kind" => match PimdirQueryKind::parse(&value) {
            Some(kind) => PimdirQueryPredicate::Kind(kind),
            None => {
                let kinds: Vec<&str> = PimdirQueryKind::ALL.iter().map(|k| k.as_str()).collect();
                return Err(invalid(PimdirQueryErrorCode::InvalidValue, &kinds));
            }
        },
        "status" => match STATUS_VALUES.contains(&value.as_str()) {
            true => PimdirQueryPredicate::Status(value.to_uppercase()),
            false => return Err(invalid(PimdirQueryErrorCode::InvalidValue, STATUS_VALUES)),
        },
        "priority" => match PimdirQueryPriority::parse(&value) {
            Some(priority) => PimdirQueryPredicate::Priority(priority),
            None => return Err(invalid(PimdirQueryErrorCode::InvalidValue, PRIORITY_VALUES)),
        },
        "category" => PimdirQueryPredicate::Category(value),
        "label" => match property::is_value(&value) {
            true => PimdirQueryPredicate::Label(value),
            false => {
                return Err(PimdirQueryError::new(
                    PimdirQueryErrorCode::InvalidValue,
                    "label: takes a value of 1 to 1024 bytes of UTF-8 holding no NUL",
                    value_start,
                    token.end,
                    &["value"],
                ));
            }
        },
        "property" => match value.split_once('=') {
            Some((key, held)) if property::is_key(key) && property::is_value(held) => {
                PimdirQueryPredicate::Property {
                    key: key.into(),
                    value: held.into(),
                }
            }
            _ => {
                return Err(PimdirQueryError::new(
                    PimdirQueryErrorCode::InvalidValue,
                    "property: takes <key>=<value>, a key <namespace>/<name> of a to z, 0 to 9, '.', '_' and '-' of at most 64 bytes, a value of 1 to 1024 bytes of UTF-8 holding no NUL",
                    value_start,
                    token.end,
                    &["<namespace>/<name>=<value>"],
                ));
            }
        },
        "account" => PimdirQueryPredicate::Account(value),
        "collection" | "folder" => PimdirQueryPredicate::Collection(value),
        "date" | "when" => match date_range(&value) {
            Some(range) => PimdirQueryPredicate::Date(range),
            None => return Err(invalid(PimdirQueryErrorCode::InvalidDate, DATE_FORMS)),
        },
        "changed" => match stamp_range(&value) {
            Some((since, until)) => PimdirQueryPredicate::Changed { since, until },
            None => return Err(invalid(PimdirQueryErrorCode::InvalidValue, STAMP_FORMS)),
        },
        "thread" => PimdirQueryPredicate::Thread(value),
        "id" => PimdirQueryPredicate::Id(PimdirQueryId::parse(&value)),
        "mid" => {
            let id = value.strip_prefix('<').and_then(|id| id.strip_suffix('>'));
            PimdirQueryPredicate::Mid(id.map_or(value.clone(), Into::into))
        }
        "linked" => {
            let (role, id) = match value.split_once(':') {
                Some((role, "")) if is_reference_role(role) => {
                    return Err(invalid(
                        PimdirQueryErrorCode::InvalidValue,
                        &["<role>:<id>"],
                    ));
                }
                Some((role, id)) if is_reference_role(role) => {
                    (Some(PimdirReferenceRole::parse(role)), id)
                }
                _ => (None, value.as_str()),
            };
            PimdirQueryPredicate::Linked {
                role,
                id: PimdirQueryId::parse(id),
            }
        }
        // NOTE: FIELDS lists exactly the names matched above.
        _ => unreachable!("{name} is a known field"),
    };

    Ok(term(predicate, token))
}

/// Whether `linked:` reads the text before a colon as a role: one pimdir
/// gives, or an application's `x-` one.
fn is_reference_role(role: &str) -> bool {
    matches!(
        role,
        "attachment" | "invitation" | "sender" | "parent" | "source" | "related"
    ) || role.strip_prefix("x-").is_some_and(|name| !name.is_empty())
}

/// Reads a range of `point`s: one, or two around `..` with either side
/// open but not both.
fn range<T>(value: &str, point: impl Fn(&str) -> Option<T>) -> Option<(Option<T>, Option<T>)>
where
    T: Clone,
{
    match value.split_once("..") {
        None => {
            let point = point(value)?;
            Some((Some(point.clone()), Some(point)))
        }
        Some(("", "")) => None,
        Some((start, end)) => {
            let side = |side: &str| match side {
                "" => Some(None),
                side => point(side).map(Some),
            };
            Some((side(start)?, side(end)?))
        }
    }
}

/// Reads a `date-value`.
fn date_range(value: &str) -> Option<PimdirQueryDateRange> {
    let (start, end) = range(value, date)?;
    Some(PimdirQueryDateRange {
        start,
        end,
        point: !value.contains(".."),
    })
}

/// Reads a `stamp-value`.
fn stamp_range(value: &str) -> Option<(Option<i64>, Option<i64>)> {
    range(value, |side| {
        (side.len() <= STAMP_DIGITS_MAX && side.bytes().all(|b| b.is_ascii_digit()))
            .then(|| side.parse().ok())
            .flatten()
    })
}

/// Reads a `point`: a year, a month, a day, a keyword or an amount.
fn date(value: &str) -> Option<PimdirQueryDate> {
    match value {
        "today" => return Some(PimdirQueryDate::Today),
        "yesterday" => return Some(PimdirQueryDate::Yesterday),
        _ => (),
    }

    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let units = [
        ("min", PimdirQueryDateUnit::Minute),
        ("mo", PimdirQueryDateUnit::Month),
        ("h", PimdirQueryDateUnit::Hour),
        ("d", PimdirQueryDateUnit::Day),
        ("w", PimdirQueryDateUnit::Week),
        ("y", PimdirQueryDateUnit::Year),
    ];
    let relative = units
        .into_iter()
        .find_map(|(suffix, unit)| Some((value.strip_suffix(suffix)?, unit)));
    if let Some((amount, unit)) = relative
        && digits(amount)
        && amount.len() <= RELATIVE_DIGITS_MAX
    {
        return Some(PimdirQueryDate::Relative {
            amount: amount.parse().ok()?,
            unit,
        });
    }

    if let Some((day, time)) = value.split_once('T') {
        return instant(day, time);
    }

    let number = |part: &str, len: usize| {
        (part.len() == len && digits(part))
            .then(|| part.parse::<u16>().ok())
            .flatten()
    };
    let mut parts = value.split('-');
    let year = number(parts.next()?, 4)?;
    let Some(month) = parts.next() else {
        return Some(PimdirQueryDate::Year(year));
    };
    let month = number(month, 2).filter(|m| (1..=12).contains(m))? as u8;
    match (parts.next(), parts.next()) {
        (None, _) => Some(PimdirQueryDate::Month { year, month }),
        (Some(day), None) => {
            let day = number(day, 2).filter(|d| *d >= 1 && *d <= days_in(year, month) as u16)?;
            Some(PimdirQueryDate::Day {
                year,
                month,
                day: day as u8,
            })
        }
        _ => None,
    }
}

/// Reads an `instant` from its day and the time after its `T`.
fn instant(day: &str, time: &str) -> Option<PimdirQueryDate> {
    let PimdirQueryDate::Day { year, month, day } = date(day)? else {
        return None;
    };
    let two = |part: &str, max: u8| {
        (part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<u8>().ok())
            .flatten()
            .filter(|n| *n <= max)
    };

    let (clock, offset) = match time.strip_suffix('Z') {
        Some(clock) => (clock, Some(0)),
        None => match time
            .len()
            .checked_sub(6)
            .and_then(|at| time.split_at_checked(at))
        {
            Some((clock, zone)) if zone.starts_with(['+', '-']) => {
                let (hours, minutes) = zone[1..].split_once(':')?;
                let minutes = i16::from(two(hours, 23)?) * 60 + i16::from(two(minutes, 59)?);
                let sign = if zone.starts_with('-') { -1 } else { 1 };
                (clock, Some(sign * minutes))
            }
            _ => (time, None),
        },
    };

    let mut parts = clock.split(':');
    let hour = two(parts.next()?, 23)?;
    let minute = two(parts.next()?, 59)?;
    let second = match parts.next() {
        Some(second) => Some(two(second, 59)?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }

    Some(PimdirQueryDate::Instant {
        year,
        month,
        day,
        hour,
        minute,
        second,
        offset,
    })
}

/// The days of a month in the proleptic Gregorian calendar.
fn days_in(year: u16, month: u8) -> u8 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

#[cfg(test)]
mod tests {
    use crate::search::query::*;

    fn refusal(query: &str) -> (&'static str, usize, usize) {
        let err = PimdirQuery::parse(query).unwrap_err();
        (err.code.as_str(), err.start, err.end)
    }

    #[test]
    fn precedence_is_not_then_and_then_or() {
        let parsed = PimdirQuery::parse("a b or not c and -d").unwrap();
        let PimdirQuery::Or(operands) = parsed else {
            panic!("or at the root");
        };
        assert!(matches!(&operands[0], PimdirQuery::And(and) if and.len() == 2));
        let PimdirQuery::And(right) = &operands[1] else {
            panic!("and under or");
        };
        assert!(
            right
                .iter()
                .all(|operand| matches!(operand, PimdirQuery::Not(_)))
        );
    }

    #[test]
    fn a_dash_starts_a_negation_only_at_a_term_start() {
        let parsed = PimdirQuery::parse("stand-up from:-x").unwrap();
        let terms = parsed.terms();
        assert!(terms.iter().all(|(_, negated)| !negated));
        assert_eq!(refusal("not -"), ("dangling-operator", 4, 5));
        assert_eq!(refusal("not not"), ("dangling-operator", 0, 3));
    }

    #[test]
    fn a_field_in_another_case_is_pointed_at_its_lowercase_name() {
        let err = PimdirQuery::parse("Subject:boiler").unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.start, err.end),
            ("unknown-field", 0, 8)
        );
        assert!(err.message.contains("did you mean subject:?"));
        assert!(err.expected.is_empty() && err.fields.len() == FIELDS.len());

        let err = PimdirQuery::parse("foo:bar").unwrap_err();
        assert!(err.message.contains("quote the word"));
    }

    /// Each bound of SEARCH §8.3 holds at its value and refuses one past
    /// it: the length whatever else the query holds, the nesting beside an
    /// unbalanced parenthesis by the leftmost, the count before the term's
    /// own checks.
    #[test]
    fn a_query_is_bounded_in_the_stated_pass_order() {
        let groups = |n: usize| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        assert!(PimdirQuery::parse(&groups(GROUPS_MAX)).is_ok());
        assert_eq!(
            refusal(&groups(GROUPS_MAX + 1)),
            ("limit-exceeded", GROUPS_MAX, GROUPS_MAX + 1)
        );
        let unbalanced = format!(") {}", groups(GROUPS_MAX + 1));
        assert_eq!(refusal(&unbalanced), ("unbalanced-parenthesis", 0, 1));
        let unbalanced = format!("{} )", groups(GROUPS_MAX + 1));
        assert_eq!(
            refusal(&unbalanced),
            ("limit-exceeded", GROUPS_MAX, GROUPS_MAX + 1)
        );

        let terms = |n: usize| vec!["a"; n].join(" ");
        assert!(PimdirQuery::parse(&terms(TERMS_MAX)).is_ok());
        let past = format!("{} x:y", terms(TERMS_MAX));
        assert_eq!(
            refusal(&past),
            ("limit-exceeded", 2 * TERMS_MAX, 2 * TERMS_MAX + 3)
        );

        let long = format!("\"{}", "a".repeat(LENGTH_MAX));
        assert_eq!(
            refusal(&long),
            ("limit-exceeded", LENGTH_MAX, LENGTH_MAX + 1)
        );
        assert!(PimdirQuery::parse(&"a".repeat(LENGTH_MAX)).is_ok());
        assert_eq!(
            refusal(&"not ".repeat(LENGTH_MAX / 4)).0,
            "dangling-operator",
            "a run of negations is read without recursing"
        );
    }

    #[test]
    fn dates_and_stamps_read_their_forms() {
        let range = |query: &str| match PimdirQuery::parse(query).unwrap() {
            PimdirQuery::Term(PimdirQueryTerm {
                predicate: PimdirQueryPredicate::Date(range),
                ..
            }) => (
                range.start.as_ref().and_then(PimdirQueryDate::first_day),
                range.end.as_ref().and_then(PimdirQueryDate::day_after),
            ),
            _ => panic!("a date term"),
        };
        assert_eq!(
            range("date:2024-02-29"),
            (Some("2024-02-29".into()), Some("2024-03-01".into()))
        );
        assert_eq!(range("date:..2026-12"), (None, Some("2027-01-01".into())));
        assert_eq!(
            range("date:2026"),
            (Some("2026-01-01".into()), Some("2027-01-01".into()))
        );
        assert_eq!(refusal("date:2026-02-29"), ("invalid-date", 5, 15));
        assert_eq!(refusal("date:3m"), ("invalid-date", 5, 7));
        assert_eq!(refusal("changed:1..x"), ("invalid-value", 8, 12));
        assert_eq!(refusal("kind:\"mail\" is:\"x\""), ("invalid-value", 15, 18));

        // NOTE: `relative = 1*6DIGIT` and `stamp = 1*18DIGIT`.
        assert!(PimdirQuery::parse("date:999999y..000001d").is_ok());
        assert_eq!(refusal("date:1000000w"), ("invalid-date", 5, 13));
        assert_eq!(refusal("date:2026..0000001d"), ("invalid-date", 5, 19));
        assert_eq!(
            PimdirQuery::parse("changed:..999999999999999999").map(|query| query.terms().len()),
            Ok(1)
        );
        assert_eq!(
            refusal("changed:1..1000000000000000000"),
            ("invalid-value", 8, 30)
        );
        assert_eq!(
            refusal("changed:0000000000000000001"),
            ("invalid-value", 8, 27)
        );
    }

    #[test]
    fn a_group_that_is_a_conjunct_is_read_through() {
        let conjuncts = |query: &str| -> Vec<(usize, usize)> {
            PimdirQuery::parse(query)
                .unwrap()
                .conjuncts()
                .iter()
                .map(|term| (term.start, term.end))
                .collect()
        };

        assert_eq!(conjuncts("kind:mail"), [(0, 9)]);
        assert_eq!(conjuncts("kind:mail and a b"), [(0, 9), (14, 15), (16, 17)]);
        assert_eq!(conjuncts("(kind:mail)"), [(1, 10)], "the whole query");
        assert_eq!(conjuncts("(kind:mail) a"), [(1, 10), (12, 13)]);
        assert_eq!(conjuncts("(kind:mail a) b"), [(1, 10), (11, 12), (14, 15)]);
        assert_eq!(
            conjuncts("((kind:mail) (a and (b)))"),
            [(2, 11), (14, 15), (21, 22)],
            "at any depth, in reading order"
        );
        assert_eq!(conjuncts("kind:mail or a"), [], "beside an or");
        assert_eq!(conjuncts("kind:mail a or b"), []);
        assert_eq!(conjuncts("(kind:mail or a) b"), [(17, 18)]);
        assert_eq!(conjuncts("(kind:mail) or a"), [], "a group beside an or");
        assert_eq!(conjuncts("-kind:mail a"), [(11, 12)], "negated");
        assert_eq!(conjuncts("-(kind:mail) a"), [(13, 14)], "a negated group");
        assert_eq!(conjuncts("(-kind:mail a) b"), [(12, 13), (15, 16)]);
        assert_eq!(conjuncts("not kind:mail"), []);

        // NOTE: a group matches as its operand does.
        let grouped = PimdirQuery::parse("not (a or b)").unwrap();
        assert!(matches!(
            &grouped,
            PimdirQuery::Not(inner) if matches!(&**inner, PimdirQuery::Group(_))
        ));
        assert_eq!(
            grouped
                .terms()
                .iter()
                .map(|(_, negated)| *negated)
                .collect::<Vec<_>>(),
            [true, true]
        );
    }

    #[test]
    fn a_term_reads_the_bodies_of_its_kinds() {
        let reads = |query: &str| {
            let reads = PimdirQuery::parse(query).unwrap().reads();
            let kinds: Vec<&str> = [MAIL, CARD, CALENDAR]
                .into_iter()
                .filter(|kind| reads.kinds.contains(*kind))
                .collect();
            assert_eq!(reads.mark, query.contains("has:attachment"), "{query}");
            (kinds, reads.content)
        };
        let every = vec![MAIL, CARD, CALENDAR];

        for query in [
            "word",
            "\"a phrase\"",
            "body:x",
            "attachment:x",
            "mimetype:x",
        ] {
            assert_eq!(reads(query), (every.clone(), true), "{query}");
        }
        for query in [
            "subject:x",
            "from:jane",
            "with:jane",
            "person:jane",
            "location:x",
            "subject:jane@example.org",
            "person:jane@example.org",
            "location:jane@example.org",
        ] {
            assert_eq!(reads(query), (every.clone(), false), "{query}");
        }
        for query in ["from:jane@example.org", "with:@example.org"] {
            assert_eq!(
                reads(query),
                (vec![], false),
                "{query}: a seek of the store"
            );
        }
        for query in ["date:2026", "when:today", "has:attachment"] {
            assert_eq!(reads(query), (vec![CALENDAR], false), "{query}");
        }
        for query in [
            "has:phone",
            "has:address",
            "has:birthday",
            "has:photo",
            "category:x",
        ] {
            assert_eq!(reads(query), (vec![CARD], false), "{query}");
        }
        for query in ["is:encrypted", "thread:a", "-thread:a"] {
            assert_eq!(reads(query), (vec![MAIL], false), "{query}");
        }
        for query in [
            "is:read",
            "is:unread",
            "tag:x",
            "has:body",
            "kind:mail",
            "status:completed",
            "priority:high",
            "account:a collection:b",
            "changed:1..",
            "id:1",
            "linked:1",
        ] {
            assert_eq!(reads(query), (vec![], false), "{query}");
        }

        assert_eq!(
            reads("kind:mail (not body:x or has:phone)"),
            (every, true),
            "wherever a term stands, negated or not"
        );
    }

    /// An `@` makes an address of the value of a role field or of `with:`
    /// alone (SEARCH §8.3): in any other text field it is a character, so
    /// the value is a text term and may end with the wildcard.
    #[test]
    fn an_at_sign_is_an_address_in_a_role_field_alone() {
        let prefix = |query: &str| match PimdirQuery::parse(query).unwrap() {
            PimdirQuery::Term(term) => match term.predicate {
                PimdirQueryPredicate::Text { text, .. } | PimdirQueryPredicate::Person(text) => {
                    (text.text, text.prefix)
                }
                predicate => panic!("{query}: a text term, got {predicate:?}"),
            },
            parsed => panic!("{query}: one term, got {parsed:?}"),
        };

        for field in [
            "subject",
            "title",
            "summary",
            "body",
            "person",
            "attachment",
            "mimetype",
            "location",
        ] {
            let query = format!("{field}:ledger@exa*");
            assert_eq!(prefix(&query), ("ledger@exa".into(), true), "{query}");
        }
        for field in [
            "from",
            "to",
            "cc",
            "bcc",
            "attendee",
            "organizer",
            "email",
            "with",
        ] {
            let query = format!("{field}:ledger@exa*");
            let at = query.chars().count() - 1;
            assert_eq!(refusal(&query), ("invalid-wildcard", at, at + 1), "{query}");
        }
    }

    #[test]
    fn a_linked_value_reads_a_role_only_when_it_names_one() {
        let linked = |query: &str| match &PimdirQuery::parse(query).unwrap() {
            PimdirQuery::Term(term) => match &term.predicate {
                PimdirQueryPredicate::Linked { role, id } => (
                    role.as_ref().map(|role| role.as_str().to_string()),
                    id.clone(),
                ),
                _ => panic!("a linked term"),
            },
            _ => panic!("one term"),
        };
        assert_eq!(
            linked("linked:x-cal:a"),
            (Some("x-cal".into()), PimdirQueryId::Link("a".into()))
        );
        assert_eq!(
            linked("linked:x-:a"),
            (None, PimdirQueryId::Link("x-:a".into()))
        );
        assert_eq!(
            linked("linked:sender:007"),
            (Some("sender".into()), PimdirQueryId::Digits("007".into()))
        );
        let refused = PimdirQuery::parse("linked:sender:").unwrap_err();
        assert_eq!(
            (refused.code.as_str(), refused.start, refused.end),
            ("invalid-value", 7, 14)
        );
        assert_eq!(PimdirQueryId::Digits("007".into()).seq(), Some(7));
        assert_eq!(
            PimdirQueryId::Digits("99999999999999999999".into()).seq(),
            None
        );
    }

    #[test]
    fn a_scope_stands_as_conjuncts_of_the_whole_query() {
        let predicates = |query: &PimdirQuery| -> Vec<PimdirQueryPredicate> {
            let conjuncts = query.conjuncts().into_iter();
            conjuncts.map(|term| term.predicate.clone()).collect()
        };
        let kind = PimdirQueryPredicate::Kind(PimdirQueryKind::Contact);
        let account = PimdirQueryPredicate::Account("work".into());
        let collection = PimdirQueryPredicate::Collection("Cards".into());

        let either = PimdirQuery::parse("a or b").unwrap();
        let scoped = either.scoped(Some(PimdirQueryKind::Contact), Some("work"), Some("Cards"));
        assert_eq!(predicates(&scoped), [kind.clone(), account, collection]);

        let both = PimdirQuery::parse("a b").unwrap();
        let terms = predicates(&both);
        let scoped = both.scoped(Some(PimdirQueryKind::Contact), None, None);
        let PimdirQuery::And(operands) = &scoped else {
            panic!("and at the root");
        };
        assert_eq!(operands.len(), 3);
        assert_eq!(predicates(&scoped), [terms, vec![kind]].concat());
    }

    #[test]
    fn a_predicate_names_the_field_a_client_serves() {
        let names = [
            ("meeting", "text"),
            ("subject:x", "title"),
            ("summary:x", "title"),
            ("from:a@b", "from"),
            ("with:jane", "with"),
            ("is:read", "is.read"),
            ("tag:work", "tag"),
            ("has:attachment", "has.attachment"),
            ("mid:<a@b>", "mid"),
            ("label:x", "label"),
            ("property:a/b=c", "property"),
            ("date:2026-08", "date"),
            ("date:3d", "date"),
            ("date:5h", "date.instant"),
            ("date:2026-08-01..2026-08-01T10:00Z", "date.instant"),
        ];
        for (query, name) in names {
            let parsed = PimdirQuery::parse(query).unwrap();
            let [(term, _)] = parsed.terms()[..] else {
                panic!("{query}: one term");
            };
            assert_eq!(term.predicate.name(), name, "{query}");
        }
    }
}
