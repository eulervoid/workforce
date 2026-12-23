//! The rules of [gitleaks](https://github.com/gitleaks/gitleaks), read from its own config file,
//! `rules/gitleaks.toml`, as it is in release v8.30.1. To update them, replace the file with that of
//! a newer release and run the tests.

use std::sync::{LazyLock, OnceLock};

use aho_corasick::AhoCorasick;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;

use crate::Found;

const CONFIG: &str = include_str!("../rules/gitleaks.toml");

/// Rules that are left out. `generic-api-key` takes any random-looking value after a word such as
/// `key` or `token` for a secret, which in a transcript about code is mostly a hash or an id.
const LEFT_OUT: &[&str] = &["generic-api-key"];

/// How large a compiled rule may be: some repeat a class hundreds of times.
const SIZE_LIMIT: usize = 100 * 1024 * 1024;

#[derive(Deserialize)]
struct Config {
    allowlist: Allowlist,
    rules: Vec<RuleConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuleConfig {
    id: String,
    /// `None` for a rule that only looks at the path of a file.
    regex: Option<String>,
    /// Only files at such a path are looked at.
    path: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    entropy: Option<f64>,
    secret_group: Option<usize>,
    #[serde(default)]
    allowlists: Vec<Allowlist>,
}

/// What is no secret although it looks like one.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Allowlist {
    #[serde(default)]
    regexes: Vec<String>,
    #[serde(default)]
    regex_target: AllowlistTarget,
    #[serde(default)]
    stopwords: Vec<String>,
}

/// What the regexes of an allowlist are matched with.
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AllowlistTarget {
    #[default]
    Secret,
    /// All that the regex of the rule matched.
    Match,
    Line,
}

struct Rule {
    kind: String,
    pattern: LazyRegex,
    /// How random a secret is at least, in bits per character.
    entropy: f64,
    secret_group: Option<usize>,
    allowed: Vec<Allowed>,
}

struct Allowed {
    target: AllowlistTarget,
    regexes: Vec<LazyRegex>,
    stopwords: Vec<String>,
}

/// A regex compiled when it is first needed: most rules never are.
struct LazyRegex {
    pattern: String,
    compiled: OnceLock<Regex>,
}

impl LazyRegex {
    fn new(pattern: String) -> Self {
        Self {
            pattern: translated(&pattern),
            compiled: OnceLock::new(),
        }
    }

    fn get(&self) -> &Regex {
        self.compiled.get_or_init(|| {
            RegexBuilder::new(&self.pattern)
                .size_limit(SIZE_LIMIT)
                .build()
                .expect("a test compiles every rule")
        })
    }
}

pub(crate) struct Gitleaks {
    rules: Vec<Rule>,
    /// The words of which a text has one if a rule can match in it, and for each the rule it is of.
    keywords: AhoCorasick,
    keyword_rules: Vec<usize>,
    allowed: Allowed,
}

pub(crate) static GITLEAKS: LazyLock<Gitleaks> = LazyLock::new(|| {
    let config: Config = toml::from_str(CONFIG).expect("a test reads the rules");
    Gitleaks::new(config)
});

impl Gitleaks {
    fn new(config: Config) -> Self {
        let mut rules = Vec::new();
        let mut keywords = Vec::new();
        let mut keyword_rules = Vec::new();
        for rule in config.rules {
            // Without the path of a file, a rule that needs one would match far too much.
            let (Some(pattern), None) = (rule.regex, rule.path) else {
                continue;
            };
            if LEFT_OUT.contains(&rule.id.as_str()) {
                continue;
            }
            for keyword in rule.keywords {
                keywords.push(keyword);
                keyword_rules.push(rules.len());
            }
            rules.push(Rule {
                kind: kind(&rule.id),
                pattern: LazyRegex::new(pattern),
                entropy: rule.entropy.unwrap_or(0.0),
                secret_group: rule.secret_group,
                allowed: rule.allowlists.into_iter().map(Allowed::new).collect(),
            });
        }
        Self {
            rules,
            keywords: AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .build(keywords)
                .expect("a few hundred words"),
            keyword_rules,
            allowed: Allowed::new(config.allowlist),
        }
    }

    /// The secrets in `text`.
    pub(crate) fn find<'a>(&'a self, text: &'a str) -> impl Iterator<Item = Found> + 'a {
        let mut possible: Vec<usize> = self
            .keywords
            .find_overlapping_iter(text)
            .map(|keyword| self.keyword_rules[keyword.pattern().as_usize()])
            .collect();
        possible.sort_unstable();
        possible.dedup();
        possible
            .into_iter()
            .flat_map(|index| self.find_by(&self.rules[index], text))
    }

    fn find_by<'a>(&'a self, rule: &'a Rule, text: &'a str) -> impl Iterator<Item = Found> + 'a {
        rule.pattern
            .get()
            .captures_iter(text)
            .filter_map(move |captures| {
                let whole = captures.get(0)?;
                // As gitleaks does: the group the rule names, or else the first that matched.
                let secret = match rule.secret_group {
                    Some(group) => captures.get(group)?,
                    None => captures
                        .iter()
                        .skip(1)
                        .flatten()
                        .find(|group| !group.is_empty())
                        .unwrap_or(whole),
                };
                let is_allowed = std::iter::once(&self.allowed)
                    .chain(&rule.allowed)
                    .any(|allowed| allowed.allows(text, whole.range(), secret.as_str()));
                (!is_allowed && entropy(secret.as_str()) >= rule.entropy).then(|| Found {
                    range: secret.range(),
                    kind: rule.kind.clone(),
                })
            })
    }
}

impl Allowed {
    fn new(config: Allowlist) -> Self {
        Self {
            target: config.regex_target,
            regexes: config.regexes.into_iter().map(LazyRegex::new).collect(),
            stopwords: config
                .stopwords
                .iter()
                .map(|word| word.to_lowercase())
                .collect(),
        }
    }

    /// Whether `secret`, which a rule matched as part of `whole` in `text`, is none.
    fn allows(&self, text: &str, whole: std::ops::Range<usize>, secret: &str) -> bool {
        let target = match self.target {
            AllowlistTarget::Secret => secret,
            AllowlistTarget::Match => &text[whole],
            AllowlistTarget::Line => {
                let start = text[..whole.start].rfind('\n').map_or(0, |at| at + 1);
                let end = text[whole.end..]
                    .find('\n')
                    .map_or(text.len(), |at| whole.end + at);
                &text[start..end]
            }
        };
        let lowercase = secret.to_lowercase();
        self.regexes
            .iter()
            .any(|regex| regex.get().is_match(target))
            || self.stopwords.iter().any(|word| lowercase.contains(word))
    }
}

/// `pattern`, written for Go, as Rust reads it the same:
/// - `\w`, `\d`, `\s` and `\b` know only ASCII, which also compiles many times faster;
/// - a `{` that begins no repetition stands for itself, which Rust takes for an error.
fn translated(pattern: &str) -> String {
    static REPETITION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\{[0-9]+(?:,[0-9]*)?\}").expect("a regex"));
    let mut translated = String::with_capacity(pattern.len());
    let mut characters = pattern.char_indices();
    while let Some((at, character)) = characters.next() {
        match character {
            '\\' => match characters.next() {
                // A class within a class adds to it.
                Some((_, 'w')) => translated.push_str("[0-9A-Za-z_]"),
                Some((_, 'd')) => translated.push_str("[0-9]"),
                Some((_, 's')) => translated.push_str(r"[\t\n\f\r ]"),
                Some((_, 'b')) => translated.push_str(r"(?-u:\b)"),
                Some((_, escaped)) => translated.extend(['\\', escaped]),
                None => translated.push('\\'),
            },
            '{' if !REPETITION.is_match(&pattern[at..]) => translated.push_str(r"\{"),
            _ => translated.push(character),
        }
    }
    translated
}

/// The name of a rule in words: `github-pat` is a `github token`.
fn kind(id: &str) -> String {
    id.split('-')
        .map(|word| if word == "pat" { "token" } else { word })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Shannon entropy of the characters of `text`, in bits per character.
fn entropy(text: &str) -> f64 {
    let mut counts = std::collections::HashMap::new();
    for character in text.chars() {
        *counts.entry(character).or_insert(0_u32) += 1;
    }
    let length = f64::from(counts.values().sum::<u32>());
    counts
        .values()
        .map(|&count| {
            let share = f64::from(count) / length;
            -share * share.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_compiles_and_has_a_keyword() {
        let gitleaks = &*GITLEAKS;
        assert!(gitleaks.rules.len() > 200);
        let allowed = gitleaks.rules.iter().flat_map(|rule| &rule.allowed);
        for allowed in allowed.chain([&gitleaks.allowed]) {
            for regex in &allowed.regexes {
                regex.get();
            }
        }
        for (index, rule) in gitleaks.rules.iter().enumerate() {
            rule.pattern.get();
            assert!(
                gitleaks.keyword_rules.contains(&index),
                "`{}` would never be looked for",
                rule.kind
            );
        }
    }

    #[test]
    fn the_name_of_a_rule_in_place_of_a_secret_is_none() {
        let scrubber = crate::Scrubber::default();
        for rule in &GITLEAKS.rules {
            let name = crate::in_capitals(&rule.kind);
            let text = format!(
                "{name}=[{name}]\n\"{name}\": \"[{name}]\"\ncurl -u \"a:[{name}]\" -H 'X-Key: [{name}]' h"
            );
            let mut again = text.clone();
            scrubber.scrub(&mut again);
            assert_eq!(again, text);
        }
    }
}
