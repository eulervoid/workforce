//! Scrubs keys and personal data from text before it is written where others read it: transcripts
//! and what agents write into the log (SPEC §13). Each is replaced by its kind, such as
//! `[redacted: github token]`. Pure: text in, text out.
//!
//! Scrubbing finds what it knows, in this order, which decides the kind where two overlap:
//! 1. known values, exactly and in their usual encodings;
//! 2. the patterns the machine config adds;
//! 3. known forms of keys and tokens: the rules of gitleaks, private keys, URLs with credentials;
//! 4. personal data with a form: e-mail addresses, and the user name in the path of the home
//!    directory.
//!
//! A key without a known form, or a name in prose, is not found.

mod forms;
mod gitleaks;
mod known;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::PathBuf;

use regex::Regex;
use serde::{Deserialize, Serialize};

use known::KnownValues;

/// A shorter known value is not scrubbed: values such as `1`, `true` or `debug` are in every text.
pub const MIN_KNOWN_LENGTH: usize = 8;

/// What to scrub besides the known forms.
#[derive(Clone, Debug, Default)]
pub struct ScrubRules {
    pub known: Vec<KnownValue>,
    pub patterns: Vec<Pattern>,
    /// What is left as it is although it has a known form, is personal data or matches a pattern:
    /// whatever one of these matches from its start to its end.
    pub exceptions: Vec<Regex>,
    /// The home directory, whose last component is a user name.
    pub home: Option<PathBuf>,
    /// The e-mail addresses that are public already, in lowercase.
    pub published_emails: BTreeSet<String>,
}

/// A value that is a secret, such as that of an environment variable.
#[derive(Clone, PartialEq, Eq)]
pub struct KnownValue {
    /// What it is called where it was.
    pub kind: String,
    pub value: String,
}

/// Leaves the secret out of logs.
impl std::fmt::Debug for KnownValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("KnownValue")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// A form of secret the known ones lack.
#[derive(Clone, Debug)]
pub struct Pattern {
    pub kind: String,
    /// Matches the secret, or has it as its first group.
    pub regex: Regex,
}

/// How many times each kind was scrubbed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScrubCounts(BTreeMap<String, u64>);

impl ScrubCounts {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, u64)> {
        self.0.iter().map(|(kind, &count)| (kind.as_str(), count))
    }

    pub fn add(&mut self, other: ScrubCounts) {
        for (kind, count) in other.0 {
            *self.0.entry(kind).or_default() += count;
        }
    }
}

/// A part of a text to scrub.
struct Found {
    range: Range<usize>,
    kind: String,
}

pub struct Scrubber {
    known: KnownValues,
    patterns: Vec<Pattern>,
    exceptions: Vec<Regex>,
    home: Vec<Regex>,
    published_emails: BTreeSet<String>,
}

impl Default for Scrubber {
    fn default() -> Self {
        Self::new(ScrubRules::default())
    }
}

impl Scrubber {
    pub fn new(rules: ScrubRules) -> Self {
        Self {
            known: KnownValues::new(&rules.known),
            patterns: rules.patterns,
            exceptions: rules.exceptions,
            home: rules
                .home
                .as_deref()
                .map(forms::home_patterns)
                .unwrap_or_default(),
            published_emails: rules.published_emails,
        }
    }

    /// Scrubs `text` in place, and counts what was scrubbed.
    pub fn scrub(&self, text: &mut String) -> ScrubCounts {
        let mut counts = ScrubCounts::default();
        let found = self.find(text);
        if found.is_empty() {
            return counts;
        }
        let mut scrubbed = String::with_capacity(text.len());
        let mut end = 0;
        for Found { range, kind } in found {
            scrubbed.push_str(&text[end..range.start]);
            scrubbed.push_str(&format!("[redacted: {kind}]"));
            end = range.end;
            *counts.0.entry(kind).or_default() += 1;
        }
        scrubbed.push_str(&text[end..]);
        *text = scrubbed;
        counts
    }

    /// How much of the start of `text`, which goes on, can be scrubbed by itself: its whole
    /// lines, up to a private key that has not ended.
    pub fn complete_length(text: &str) -> usize {
        let lines = text.rfind(['\n', '\r']).map_or(0, |at| at + 1);
        forms::open_private_key(&text[..lines]).unwrap_or(lines)
    }

    /// What to scrub from `text`, from its start to its end, without overlaps.
    fn find(&self, text: &str) -> Vec<Found> {
        let mut found: Vec<Found> = self.known.find(text).collect();
        found.extend(
            self.patterns
                .iter()
                .flat_map(|pattern| forms::matches(&pattern.regex, &pattern.kind, text))
                .chain(forms::credentials(text))
                .chain(gitleaks::GITLEAKS.find(text))
                .chain(forms::emails(text, &self.published_emails))
                .chain(
                    self.home
                        .iter()
                        .flat_map(|home| forms::matches(home, "user name", text)),
                )
                .filter(|found| !self.is_exception(&text[found.range.clone()])),
        );
        merge(found)
    }

    fn is_exception(&self, secret: &str) -> bool {
        self.exceptions.iter().any(|exception| {
            exception
                .find_iter(secret)
                .any(|excepted| excepted.range() == (0..secret.len()))
        })
    }
}

/// `found` in the order of the text, with what overlaps made one of the kind that was found first.
fn merge(found: Vec<Found>) -> Vec<Found> {
    let mut ranked: Vec<(usize, Found)> = found
        .into_iter()
        .filter(|found| !found.range.is_empty())
        .enumerate()
        .collect();
    ranked.sort_by_key(|(rank, found)| (found.range.start, *rank));
    let mut merged: Vec<(usize, Found)> = Vec::new();
    for (rank, found) in ranked {
        match merged.last_mut() {
            Some((last_rank, last)) if found.range.start < last.range.end => {
                last.range.end = last.range.end.max(found.range.end);
                if rank < *last_rank {
                    *last_rank = rank;
                    last.kind = found.kind;
                }
            }
            _ => merged.push((rank, found)),
        }
    }
    merged.into_iter().map(|(_, found)| found).collect()
}

#[cfg(test)]
mod tests;
