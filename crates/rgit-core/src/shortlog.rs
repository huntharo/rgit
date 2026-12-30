//! Summarize reachable commits by canonical identities and message trailers.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashSet},
};

use crate::{
    BStr, Error, ObjectKind, Repository,
    history_filter::FilterOptions,
    inspection::{InspectionObjects, store_corrupt},
    log_show::Commit,
    mailmap::{Contact, Mailmap},
    rev_list::RevListOptions,
    trailers,
};

pub struct AuthorSummary {
    pub author: Vec<u8>,
    pub count: usize,
    pub subjects: Vec<Vec<u8>>,
}

pub enum Group<'a> {
    Author,
    Committer,
    Trailer(&'a [u8]),
}

#[derive(Default)]
pub struct ShortlogOptions<'a> {
    pub include_email: bool,
    pub by_count: bool,
    pub summary_only: bool,
    pub groups: &'a [Group<'a>],
}

impl Repository {
    pub fn shortlog(
        &self,
        revision: &BStr,
        include_email: bool,
        by_count: bool,
        summary_only: bool,
    ) -> Result<Vec<AuthorSummary>, Error> {
        self.shortlog_grouped(
            &[revision],
            &ShortlogOptions {
                include_email,
                by_count,
                summary_only,
                groups: &[],
            },
            &Mailmap::default(),
            &trailers::Config::default(),
        )
    }

    pub fn shortlog_grouped(
        &self,
        revisions: &[&BStr],
        options: &ShortlogOptions<'_>,
        mailmap: &Mailmap,
        config: &trailers::Config,
    ) -> Result<Vec<AuthorSummary>, Error> {
        self.shortlog_grouped_limited(revisions, options, mailmap, config, None)
    }

    /// Limit commits before expanding groups or de-duplicating contacts.
    pub fn shortlog_grouped_limited(
        &self,
        revisions: &[&BStr],
        options: &ShortlogOptions<'_>,
        mailmap: &Mailmap,
        config: &trailers::Config,
        max_count: Option<usize>,
    ) -> Result<Vec<AuthorSummary>, Error> {
        let walk = RevListOptions {
            max_count,
            ..Default::default()
        };
        self.shortlog_with_options(revisions, options, &walk, None, mailmap, config)
    }

    /// Summarize commits matching `revisions`, `walk` revision selectors/options,
    /// and optional history `filters`.
    pub fn shortlog_with_options(
        &self,
        revisions: &[&BStr],
        options: &ShortlogOptions<'_>,
        walk: &RevListOptions,
        filters: Option<&FilterOptions>,
        mailmap: &Mailmap,
        config: &trailers::Config,
    ) -> Result<Vec<AuthorSummary>, Error> {
        let revisions = if revisions.is_empty() && !walk.has_ref_selectors() {
            &[BStr::new(b"HEAD")][..]
        } else {
            revisions
        };
        let rows = self.shortlog_commits(revisions, walk, filters)?;
        let groups = if options.groups.is_empty() {
            &[Group::Author][..]
        } else {
            options.groups
        };
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut authors = BTreeMap::new();
        // Summary mode discards each message immediately. Charge retained
        // names and subjects so long histories can stream through the limit.
        let mut bytes = 0usize;
        if rows.len() > 1024 {
            objects.expect_long_walk();
        }
        for row in rows {
            let (kind, data) = objects.read(row.id)?;
            if kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: kind,
                });
            }
            let commit = Commit::parse(&data, self.object_hash())?;
            let mut seen = HashSet::new();
            let mut trailers = None;
            for group in groups {
                let contacts = match group {
                    Group::Author => vec![Contact {
                        name: commit.author.name,
                        email: commit.author.email,
                    }],
                    Group::Committer => vec![Contact {
                        name: commit.committer.name,
                        email: commit.committer.email,
                    }],
                    Group::Trailer(key) => {
                        let entries = trailers.get_or_insert_with(|| {
                            trailers::message_trailers(commit.message, config)
                        });
                        let mut contacts = Vec::new();
                        for entry in entries
                            .iter()
                            .filter(|entry| entry.key.eq_ignore_ascii_case(key))
                        {
                            if let Ok(contact) = Contact::parse(&entry.value) {
                                contacts.push(contact);
                            } else {
                                seen.insert(entry.value.to_vec());
                            }
                        }
                        contacts
                    }
                };
                seen.extend(contacts.into_iter().map(|contact| {
                    let contact = mailmap.resolve(contact);
                    let mut name = contact.display(options.include_email);
                    if options.include_email && contact.name.is_empty() {
                        name.insert(0, b' ');
                    }
                    name
                }));
            }
            let subject = (!options.summary_only).then(|| {
                let mut subject = first_paragraph(commit.message, <[u8]>::trim_ascii_end);
                if subject.is_empty() {
                    return b"<none>".to_vec();
                }
                if subject.starts_with(b"[PATCH")
                    && let Some(end) = subject.iter().position(|&byte| byte == b']')
                {
                    subject = subject[end + 1..].trim_ascii_start().to_vec();
                }
                subject
            });
            for author in seen {
                let group = authors.entry(author.clone()).or_insert_with(|| {
                    bytes = bytes.saturating_add(author.len().saturating_mul(2));
                    AuthorSummary {
                        author,
                        count: 0,
                        subjects: Vec::new(),
                    }
                });
                group.count += 1;
                if let Some(subject) = &subject {
                    bytes = bytes.saturating_add(subject.len());
                    group.subjects.push(subject.clone());
                }
                if bytes > 512 * 1024 * 1024 {
                    return Err(store_corrupt("Shortlog history limit exceeded"));
                }
            }
        }
        let mut authors: Vec<_> = authors.into_values().collect();
        if options.by_count {
            authors.sort_by_key(|group| Reverse(group.count));
        }
        for group in &mut authors {
            group.subjects.reverse();
        }
        Ok(authors)
    }
}

pub(crate) fn subject(message: &[u8]) -> Vec<u8> {
    first_paragraph(message, <[u8]>::trim_ascii)
}

fn first_paragraph(message: &[u8], trim: fn(&[u8]) -> &[u8]) -> Vec<u8> {
    message
        .split(|&b| b == b'\n')
        .map(trim)
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(&b' ')
}
