//! # PIM
//!
//! The io-pim side of a store: [`pim_search_hit`], whether a message read
//! as [`PimdirMail`] is a hit of an io-pim search filter, evaluated with
//! the store's own mail matcher, so a binding holding raw messages (a
//! Maildir, an mbox) answers the hit set an index holding them answers;
//! and [`pim_search_flags`], the flags of such a message as the matcher
//! reads them.

use alloc::{string::String, vec::Vec};

use io_pim::mail::{
    flag::PimFlag,
    search::{PimSearchFilter, PimSearchText},
};
use jiff::tz::TimeZone;

use crate::{
    search::{
        mail::{self, PimdirMail},
        query::{
            PimdirQueryPredicate, PimdirQueryText, PimdirQueryTextField, YEAR_LAST, YEAR_ZERO,
        },
    },
    summary::PimdirAddressRole,
};

/// Whether `mail` is a hit of `filter`.
///
/// A text condition reads the fields the indexer extracts (SEARCH §6):
/// [`PimSearchFilter::Text`] any of them, `Subject` the title, `Body` the
/// body, an address condition the addresses of its role (any for
/// `Address`), an address holding an `@` whole. A flag is the spelling a
/// message's flags hold, see [`pim_search_flags`]. A date reads the
/// message's date key, an undated message in no range: a day spans
/// `[start, end)` of its [`PimSearchDay`], an instant to the second.
///
/// [`PimSearchDay`]: io_pim::mail::search::PimSearchDay
pub fn pim_search_hit(filter: &PimSearchFilter, mail: &PimdirMail) -> bool {
    use PimSearchFilter as Q;

    let text = |field, text| PimdirQueryPredicate::Text {
        field,
        text: query_text(text),
    };
    let address = |role, text| PimdirQueryPredicate::Address {
        role,
        text: query_text(text),
    };

    let predicate = match filter {
        Q::And(left, right) => return pim_search_hit(left, mail) && pim_search_hit(right, mail),
        Q::Or(left, right) => return pim_search_hit(left, mail) || pim_search_hit(right, mail),
        Q::Not(inner) => return !pim_search_hit(inner, mail),
        Q::Date(day) => return dated(mail, Some(day.start), Some(day.end)),
        Q::AfterDate(day) => return dated(mail, Some(day.end), None),
        Q::BeforeDate(day) => return dated(mail, None, Some(day.start)),
        Q::AfterInstant(instant) => {
            return dated(mail, Some(instant.timestamp().saturating_add(1)), None);
        }
        Q::BeforeInstant(instant) => {
            let fraction = i64::from(instant.timestamp_subsec_nanos() > 0);
            return dated(
                mail,
                None,
                Some(instant.timestamp().saturating_add(fraction)),
            );
        }
        Q::Text(t) => text(PimdirQueryTextField::Any, t),
        Q::Subject(t) => text(PimdirQueryTextField::Title, t),
        Q::Body(t) => text(PimdirQueryTextField::Body, t),
        Q::From(t) => address(Some(PimdirAddressRole::From), t),
        Q::To(t) => address(Some(PimdirAddressRole::To), t),
        Q::Cc(t) => address(Some(PimdirAddressRole::Cc), t),
        Q::Bcc(t) => address(Some(PimdirAddressRole::Bcc), t),
        Q::Address(t) => address(None, t),
        Q::Flag(flag) => PimdirQueryPredicate::Flag(flag.raw.clone()),
        Q::Attachment => PimdirQueryPredicate::HasAttachment,
        Q::MessageId(id) => PimdirQueryPredicate::Mid(id.clone()),
    };

    mail::term(&predicate, mail, 0, &TimeZone::UTC)
}

/// The flags of a message as [`pim_search_hit`] reads them: an IANA
/// keyword in its canonical spelling, any other flag as spelled.
pub fn pim_search_flags(flags: &[PimFlag]) -> Vec<String> {
    flags
        .iter()
        .map(|flag| match flag.iana {
            Some(iana) => PimFlag::from_iana(iana).raw,
            None => flag.raw.clone(),
        })
        .collect()
}

/// The text of a condition as the query language holds it.
fn query_text(text: &PimSearchText) -> PimdirQueryText {
    PimdirQueryText {
        text: text.text.clone(),
        phrase: text.phrase,
        prefix: text.prefix,
    }
}

/// Whether `mail` is dated within `[since, until)`, a bound no four-digit
/// year states open, as a date range of the query language bounds it.
fn dated(mail: &PimdirMail, since: Option<i64>, until: Option<i64>) -> bool {
    let since = since.filter(|since| *since >= YEAR_ZERO);
    let until = until.filter(|until| *until <= YEAR_LAST);
    mail::dated(mail, since, until.map(|until| until.max(YEAR_ZERO)))
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, string::ToString, vec, vec::Vec};

    use chrono::{DateTime, NaiveDate};
    use io_pim::mail::{
        flag::{PimFlag, PimFlagIana},
        search::{PimSearchDay, PimSearchFilter as Q, PimSearchText},
    };
    use jiff::tz::TimeZone;

    use crate::{
        pim::*,
        search::{mail::PimdirMail, query::PimdirQuery},
    };

    /// 2026-11-24T00:00:00Z.
    const DAY_START: i64 = 1_795_478_400;

    const DAY_END: i64 = DAY_START + 86_400;

    /// A message dated `date`, its fields each holding a word of its own.
    fn raw(date: &str) -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"Message-ID: <m1@example.org>\r\n\
              From: Alice <alice@example.org>\r\n\
              To: Bob <bob@example.org>\r\n\
              Cc: Carol <carol@example.org>\r\n\
              Bcc: Dave <dave@example.org>\r\n\
              Subject: Weekly report\r\n",
        );
        raw.extend_from_slice(b"Date: ");
        raw.extend_from_slice(date.as_bytes());
        raw.extend_from_slice(
            b"\r\nMIME-Version: 1.0\r\n\
              Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
              --b\r\n\
              Content-Type: text/plain\r\n\r\n\
              The plain version at my desk\r\n\
              --b\r\n\
              Content-Type: application/pdf\r\n\
              Content-Disposition: attachment; filename=\"r.pdf\"\r\n\
              Content-Transfer-Encoding: base64\r\n\r\n\
              JVBERi0=\r\n\
              --b--\r\n",
        );
        raw
    }

    /// The message at 2026-11-24T00:00:00Z, read and flagged seen.
    fn mail() -> PimdirMail {
        mail_at("Tue, 24 Nov 2026 00:00:00 +0000")
    }

    fn mail_at(date: &str) -> PimdirMail {
        let flags = pim_search_flags(&[PimFlag::from_raw("\\seen"), PimFlag::from_raw("work")]);
        PimdirMail::read(&raw(date), flags)
    }

    fn word(text: &str) -> PimSearchText {
        PimSearchText {
            text: text.to_string(),
            phrase: false,
            prefix: false,
        }
    }

    fn hit(filter: &Q) -> bool {
        pim_search_hit(filter, &mail())
    }

    /// Whether `query` is a hit of `mail` as the store's matcher answers it
    /// in UTC.
    fn matched(query: &str, mail: &PimdirMail) -> bool {
        let query = PimdirQuery::parse(query).unwrap();
        let hits = query.match_mails(core::slice::from_ref(mail), 0, &TimeZone::UTC);
        hits.unwrap() == [true]
    }

    fn day(start: i64) -> PimSearchDay {
        let day = DateTime::from_timestamp(start, 0).unwrap().date_naive();
        PimSearchDay {
            day,
            start,
            end: start + 86_400,
        }
    }

    #[test]
    fn a_text_reads_any_field() {
        assert!(hit(&Q::Text(word("weekly"))));
        assert!(hit(&Q::Text(word("desk"))));
        assert!(hit(&Q::Text(word("alice"))));
        assert!(!hit(&Q::Text(word("nothing"))));
    }

    #[test]
    fn a_prefix_and_a_phrase_read_as_the_query_language_reads_them() {
        let prefix = PimSearchText {
            prefix: true,
            ..word("rep")
        };
        assert!(hit(&Q::Text(prefix)));
        let phrase = PimSearchText {
            phrase: true,
            ..word("plain version")
        };
        assert!(hit(&Q::Text(phrase)));
        let reversed = PimSearchText {
            phrase: true,
            ..word("version plain")
        };
        assert!(!hit(&Q::Text(reversed)));
    }

    #[test]
    fn a_subject_reads_the_title_alone() {
        assert!(hit(&Q::Subject(word("report"))));
        assert!(!hit(&Q::Subject(word("desk"))));
    }

    #[test]
    fn a_body_reads_the_body_alone() {
        assert!(hit(&Q::Body(word("desk"))));
        assert!(!hit(&Q::Body(word("weekly"))));
    }

    #[test]
    fn an_address_reads_its_role() {
        assert!(hit(&Q::From(word("alice"))));
        assert!(hit(&Q::From(word("alice@example.org"))));
        assert!(hit(&Q::From(word("@example.org"))));
        assert!(!hit(&Q::From(word("bob"))));
        assert!(hit(&Q::To(word("bob"))));
        assert!(!hit(&Q::To(word("carol"))));
        assert!(hit(&Q::Cc(word("carol@example.org"))));
        assert!(!hit(&Q::Cc(word("dave"))));
        assert!(hit(&Q::Bcc(word("dave"))));
        assert!(!hit(&Q::Bcc(word("alice"))));
    }

    #[test]
    fn an_address_without_a_role_reads_every_role() {
        for name in ["alice", "bob@example.org", "carol", "dave"] {
            assert!(hit(&Q::Address(word(name))), "{name}");
        }
        assert!(!hit(&Q::Address(word("eve"))));
    }

    /// A flag reads the spelling the message's flags hold, a keyword in
    /// its canonical one.
    #[test]
    fn a_flag_reads_its_spelling() {
        assert!(hit(&Q::Flag(PimFlag::from_iana(PimFlagIana::Seen))));
        assert!(hit(&Q::Flag(PimFlag::from_raw("work"))));
        assert!(!hit(&Q::Flag(PimFlag::from_raw("\\seen"))));
        assert!(!hit(&Q::Flag(PimFlag::from_raw("\\Flagged"))));
    }

    #[test]
    fn an_attachment_reads_the_attachment_mark() {
        assert!(hit(&Q::Attachment));
        let plain = b"Subject: x\r\nDate: Tue, 24 Nov 2026 00:00:00 +0000\r\n\r\nbody\r\n";
        let plain = PimdirMail::read(plain, vec![]);
        assert!(!pim_search_hit(&Q::Attachment, &plain));
    }

    #[test]
    fn a_message_id_reads_the_bare_id() {
        assert!(hit(&Q::MessageId("m1@example.org".into())));
        assert!(!hit(&Q::MessageId("m2@example.org".into())));
    }

    #[test]
    fn operators_join_conditions() {
        let yes = || Box::new(Q::From(word("alice")));
        let no = || Box::new(Q::From(word("eve")));
        assert!(hit(&Q::And(yes(), yes())));
        assert!(!hit(&Q::And(yes(), no())));
        assert!(hit(&Q::Or(no(), yes())));
        assert!(!hit(&Q::Or(no(), no())));
        assert!(hit(&Q::Not(no())));
        assert!(!hit(&Q::Not(yes())));
    }

    /// A day spans `[start, end)`: a message at its first second is in it,
    /// one at the next day's first second is not.
    #[test]
    fn a_day_spans_its_start_to_the_next_start() {
        assert!(hit(&Q::Date(day(DAY_START))));
        assert!(!hit(&Q::Date(day(DAY_START - 86_400))));
        let last = mail_at("Tue, 24 Nov 2026 23:59:59 +0000");
        assert!(pim_search_hit(&Q::Date(day(DAY_START)), &last));
        let next = mail_at("Wed, 25 Nov 2026 00:00:00 +0000");
        assert!(!pim_search_hit(&Q::Date(day(DAY_START)), &next));
    }

    /// A day's span, not its calendar date, bounds it: the day of a zone
    /// five hours behind UTC.
    #[test]
    fn a_day_reads_its_span_in_the_users_zone() {
        let day = PimSearchDay {
            day: NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(),
            start: DAY_START - 19 * 3_600,
            end: DAY_START + 5 * 3_600,
        };
        assert!(hit(&Q::Date(day)));
        assert!(!hit(&Q::AfterDate(day)));
        assert!(!hit(&Q::BeforeDate(day)));
    }

    #[test]
    fn after_a_day_starts_at_its_end() {
        assert!(hit(&Q::AfterDate(day(DAY_START - 86_400))));
        assert!(!hit(&Q::AfterDate(day(DAY_START))));
    }

    #[test]
    fn before_a_day_ends_at_its_start() {
        assert!(hit(&Q::BeforeDate(day(DAY_END))));
        assert!(!hit(&Q::BeforeDate(day(DAY_START))));
    }

    #[test]
    fn after_an_instant_excludes_it() {
        let at = |seconds| DateTime::from_timestamp(seconds, 0).unwrap().fixed_offset();
        assert!(hit(&Q::AfterInstant(at(DAY_START - 1))));
        assert!(!hit(&Q::AfterInstant(at(DAY_START))));
    }

    #[test]
    fn before_an_instant_excludes_it() {
        let at = |seconds, nanos| {
            let instant = DateTime::from_timestamp(seconds, nanos).unwrap();
            instant.fixed_offset()
        };
        assert!(hit(&Q::BeforeInstant(at(DAY_START + 1, 0))));
        assert!(!hit(&Q::BeforeInstant(at(DAY_START, 0))));
        assert!(hit(&Q::BeforeInstant(at(DAY_START, 1))));
    }

    #[test]
    fn an_undated_message_is_in_no_range() {
        let undated = b"Subject: x\r\n\r\nbody\r\n";
        let undated = PimdirMail::read(undated, vec![]);
        assert!(!pim_search_hit(&Q::AfterDate(day(DAY_START)), &undated));
        assert!(!pim_search_hit(&Q::BeforeDate(day(DAY_START)), &undated));
        assert!(pim_search_hit(
            &Q::Not(Box::new(Q::Date(day(DAY_START)))),
            &undated
        ));
    }

    /// The filter a query lowers to answers as the query does.
    #[test]
    fn a_filter_answers_as_its_query() {
        let mails = [
            mail(),
            mail_at("Tue, 24 Nov 2026 23:59:59 +0000"),
            mail_at("Wed, 25 Nov 2026 00:00:00 +0000"),
            mail_at("Mon, 23 Nov 2026 23:59:59 +0000"),
        ];
        let at = |seconds| DateTime::from_timestamp(seconds, 0).unwrap().fixed_offset();
        let cases = [
            ("date:2026-11-24", Q::Date(day(DAY_START))),
            ("date:2026-11-24..", Q::AfterDate(day(DAY_START - 86_400))),
            ("date:..2026-11-24", Q::BeforeDate(day(DAY_END))),
            (
                "date:2026-11-24T00:00:00Z..",
                Q::AfterInstant(at(DAY_START - 1)),
            ),
            (
                "date:..2026-11-24T00:00:00Z",
                Q::BeforeInstant(at(DAY_START + 1)),
            ),
            ("is:read", Q::Flag(PimFlag::from_raw("\\Seen"))),
            ("tag:work", Q::Flag(PimFlag::from_raw("work"))),
            ("with:dave", Q::Address(word("dave"))),
            ("subject:report", Q::Subject(word("report"))),
            ("has:attachment", Q::Attachment),
            (
                "mid:<m1@example.org>",
                Q::MessageId("m1@example.org".into()),
            ),
        ];
        for (query, filter) in cases {
            for (at, mail) in mails.iter().enumerate() {
                let want = matched(query, mail);
                assert_eq!(want, pim_search_hit(&filter, mail), "{query} {at}");
            }
        }
    }
}
