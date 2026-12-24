//! Derived references (`#item`, `#item/comment`) and mentions (`@principal/agent/session`) in Markdown text.
//!
//! The parser only finds candidate tokens, skipping code. Whether a token resolves to an item or
//! principal depends on the whole state, so resolution happens at query time in `State`.
//! Bump [`PARSER_VERSION`] whenever parsing changes; snapshots from older parsers are discarded.

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};

use crate::id::MIN_PREFIX_LEN;

pub const PARSER_VERSION: u16 = 7;

/// `@ada`, `@ada/coder` or `@ada/coder/s4k2`, as written.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Mention {
    /// One segment. A principal handle, or the short form of an agent name.
    Short(String),
    Agent {
        principal: String,
        agent: String,
    },
    /// A session of an agent, by a prefix of its id.
    Session {
        principal: String,
        agent: String,
        session: String,
    },
}

impl std::fmt::Display for Mention {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mention::Short(name) => write!(formatter, "@{name}"),
            Mention::Agent { principal, agent } => write!(formatter, "@{principal}/{agent}"),
            Mention::Session {
                principal,
                agent,
                session,
            } => write!(formatter, "@{principal}/{agent}/{session}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Token {
    /// A candidate item id prefix, lowercase base32, at least [`MIN_PREFIX_LEN`] long.
    ItemRef(String),
    /// `#k3f9a2/c7f2`: candidate id prefixes of an item and of a comment on it.
    CommentRef {
        item: String,
        comment: String,
    },
    Mention(Mention),
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "pulldown-cmark's `Event` has variants this function does not read"
)]
pub fn parse(markdown: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut prose = String::new();
    let mut code_block_depth = 0usize;

    for event in Parser::new(markdown) {
        match event {
            Event::Text(text) if code_block_depth == 0 => prose.push_str(&text),
            Event::Text(_) => {}
            Event::Start(Tag::CodeBlock(_)) => {
                scan(&std::mem::take(&mut prose), &mut tokens);
                code_block_depth += 1;
            }
            Event::End(TagEnd::CodeBlock) => code_block_depth -= 1,
            Event::SoftBreak | Event::HardBreak => prose.push('\n'),
            _ => scan(&std::mem::take(&mut prose), &mut tokens),
        }
    }
    scan(&prose, &mut tokens);
    tokens
}

fn is_boundary_before(previous: Option<char>) -> bool {
    previous.is_none_or(|character| {
        character.is_whitespace() || matches!(character, '(' | '[' | '{' | '"' | '\'')
    })
}

fn is_base32(character: char) -> bool {
    character.is_ascii_lowercase() || ('2'..='7').contains(&character)
}

fn scan(text: &str, tokens: &mut Vec<Token>) {
    for (_, token) in find_in_prose(text) {
        if !tokens.contains(&token) {
            tokens.push(token);
        }
    }
}

/// The mentions in `prose`, a run of Markdown text without markup or code, and where they are,
/// as [`parse`] finds them.
pub fn mentions_in_prose(prose: &str) -> Vec<(std::ops::Range<usize>, Mention)> {
    find_in_prose(prose)
        .into_iter()
        .filter_map(|(start, token)| match token {
            Token::Mention(mention) => {
                let end = start + mention.to_string().len();
                Some((start..end, mention))
            }
            Token::ItemRef(_) | Token::CommentRef { .. } => None,
        })
        .collect()
}

/// Each token in `text`, and where it starts.
fn find_in_prose(text: &str) -> Vec<(usize, Token)> {
    let mut found = Vec::new();
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let mut index = 0;
    while index < characters.len() {
        let (start, character) = characters[index];
        let previous = index.checked_sub(1).map(|before| characters[before].1);
        if matches!(character, '#' | '@') && is_boundary_before(previous) {
            let rest = &text[start + 1..];
            let (token, consumed) = match character {
                '#' => parse_item_ref(rest),
                _ => parse_mention(rest),
            };
            if let Some(token) = token {
                found.push((start, token));
            }
            index += 1 + rest[..consumed].chars().count();
        } else {
            index += 1;
        }
    }
    found
}

/// `text` with each `#item` or `#item/comment` reference that `rewrite` gives a new form for
/// written in that form, wherever the scanner of [`parse`] would find one, in code too.
pub(crate) fn rewrite_item_refs(text: &str, rewrite: impl Fn(&Token) -> Option<String>) -> String {
    let mut rewritten = String::with_capacity(text.len());
    let mut copied = 0;
    let mut previous = None;
    for (start, character) in text.char_indices() {
        let at_boundary = is_boundary_before(previous);
        previous = Some(character);
        if character != '#' || !at_boundary || start < copied {
            continue;
        }
        let rest = &text[start + 1..];
        let (Some(token), consumed) = parse_item_ref(rest) else {
            continue;
        };
        if let Some(new) = rewrite(&token) {
            rewritten.push_str(&text[copied..start]);
            rewritten.push('#');
            rewritten.push_str(&new);
            copied = start + 1 + consumed;
        }
    }
    rewritten.push_str(&text[copied..]);
    rewritten
}

/// The references and mentions in a text that is no Markdown, such as a commit message, and where
/// they are: in code too, and after any punctuation but that of paths and addresses.
pub(crate) fn find(text: &str) -> Vec<(std::ops::Range<usize>, Token)> {
    let mut found = Vec::new();
    let mut read = 0;
    let mut previous: Option<char> = None;
    for (start, character) in text.char_indices() {
        let at_boundary = previous.is_none_or(|previous| {
            !previous.is_alphanumeric() && !matches!(previous, '/' | '.' | '-' | '_' | '&')
        });
        previous = Some(character);
        if !at_boundary || start < read {
            continue;
        }
        let rest = &text[start + character.len_utf8()..];
        let (token, consumed) = match character {
            '#' => parse_item_ref(rest),
            '@' => parse_mention(rest),
            _ => continue,
        };
        read = start + 1 + consumed;
        if let Some(token) = token {
            found.push((start..read, token));
        }
    }
    found
}

fn run_length(text: &str, allowed: impl Fn(char) -> bool) -> usize {
    text.char_indices()
        .find(|(_, character)| !allowed(*character))
        .map_or(text.len(), |(position, _)| position)
}

/// The length of the id prefix at the start of `text`, and whether it is one: it may have digits
/// that base32 lacks, so `#abc1` is skipped whole instead of read as `#abc`.
fn id_prefix(text: &str) -> (usize, bool) {
    let length = run_length(text, |character| {
        character.is_ascii_lowercase() || character.is_ascii_digit()
    });
    let candidate = &text[..length];
    (
        length,
        candidate.len() >= MIN_PREFIX_LEN && candidate.chars().all(is_base32),
    )
}

/// `#item`, or `#item/comment`. A `/` not followed by a comment id ends the item reference.
fn parse_item_ref(rest: &str) -> (Option<Token>, usize) {
    let (length, valid) = id_prefix(rest);
    if !valid {
        return (None, length);
    }
    let item = rest[..length].to_string();
    if let Some(after) = rest[length..].strip_prefix('/') {
        let (comment_length, comment_valid) = id_prefix(after);
        if comment_valid {
            let comment = after[..comment_length].to_string();
            return (
                Some(Token::CommentRef { item, comment }),
                length + 1 + comment_length,
            );
        }
    }
    (Some(Token::ItemRef(item)), length)
}

fn parse_mention(rest: &str) -> (Option<Token>, usize) {
    let length = run_length(rest, |character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '-' | '_' | '/')
    });
    let candidate = rest[..length].trim_end_matches(['/', '-', '_']);
    let segments: Vec<&str> = candidate.split('/').collect();
    let well_formed = segments.iter().all(|segment| {
        segment
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
    });
    if !well_formed {
        return (None, length);
    }
    let owned = |segment: &&str| segment.to_string();
    let mention = match segments.as_slice() {
        [name] => Mention::Short(owned(name)),
        [principal, agent] => Mention::Agent {
            principal: owned(principal),
            agent: owned(agent),
        },
        [principal, agent, session] => Mention::Session {
            principal: owned(principal),
            agent: owned(agent),
            session: owned(session),
        },
        _ => return (None, length),
    };
    (Some(Token::Mention(mention)), length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_references_are_rewritten_where_they_are_found() {
        let rewritten = rewrite_item_refs(
            "see #abcd, #abcd/efgh and (#abcd); not a#abcd or #wxyz\n```\n#abcd\n```",
            |token| match token {
                Token::ItemRef(item) if item == "abcd" => Some("k3f9a2".into()),
                Token::CommentRef { item, comment } if item == "abcd" && comment == "efgh" => {
                    Some("k3f9a2/c7f2".into())
                }
                Token::ItemRef(_) | Token::CommentRef { .. } | Token::Mention(_) => None,
            },
        );
        assert_eq!(
            rewritten,
            "see #k3f9a2, #k3f9a2/c7f2 and (#k3f9a2); not a#abcd or #wxyz\n```\n#k3f9a2\n```"
        );
    }

    fn item(prefix: &str) -> Token {
        Token::ItemRef(prefix.to_string())
    }

    fn short(name: &str) -> Token {
        Token::Mention(Mention::Short(name.to_string()))
    }

    #[test]
    fn finds_refs_and_mentions_in_prose() {
        let tokens = parse("see #q7x2, @coder please keep it small. cc @ada/reviewer");
        assert_eq!(
            tokens,
            Vec::from([
                item("q7x2"),
                short("coder"),
                Token::Mention(Mention::Agent {
                    principal: "ada".into(),
                    agent: "reviewer".into()
                })
            ])
        );
    }

    #[test]
    fn finds_comment_refs() {
        assert_eq!(
            parse("as #k3f7a2/c7f2 says, see #k3f7a2/ and #k3f7a2/c7"),
            Vec::from([
                Token::CommentRef {
                    item: "k3f7a2".into(),
                    comment: "c7f2".into()
                },
                item("k3f7a2"),
            ])
        );
    }

    #[test]
    fn three_segments_name_a_session() {
        assert_eq!(
            parse("@ada/coder/s4k2 is stuck"),
            Vec::from([Token::Mention(Mention::Session {
                principal: "ada".into(),
                agent: "coder".into(),
                session: "s4k2".into()
            })])
        );
    }

    #[test]
    fn mentions_in_prose_say_where_they_are() {
        let prose = "é @ada: ask @ada/coder- or me@example.com";
        let found: Vec<(&str, String)> = mentions_in_prose(prose)
            .into_iter()
            .map(|(range, mention)| (&prose[range], mention.to_string()))
            .collect();
        assert_eq!(
            found,
            [
                ("@ada", "@ada".to_string()),
                ("@ada/coder", "@ada/coder".to_string())
            ]
        );
    }

    #[test]
    fn skips_code() {
        let text =
            "inline `#abcd @nobody` and\n\n```\n#efgh @ghost\n```\n\n    #ijkl\n\nreal #mnop";
        assert_eq!(parse(text), Vec::from([item("mnop")]));
    }

    #[test]
    fn ignores_non_tokens() {
        let text = "#ab too short, #abc1 bad digits, mail me@example.com, \
                    https://example.com/#anchor, @-bad, @/x, #";
        assert_eq!(parse(text), Vec::new());
    }

    #[test]
    fn works_inside_markdown_structure() {
        let text = "# Heading #abcd\n\n- list **@coder**\n- [link #efgh](http://x)\n> quote #mnop";
        assert_eq!(
            parse(text),
            Vec::from([item("abcd"), short("coder"), item("efgh"), item("mnop")])
        );
    }

    #[test]
    fn a_ref_at_the_start_of_a_line_is_not_a_heading() {
        assert_eq!(parse("#k3f7a2"), Vec::from([item("k3f7a2")]));
    }

    #[test]
    fn trims_trailing_separators() {
        assert_eq!(
            parse("(@ada/) and @coder-"),
            Vec::from([short("ada"), short("coder")])
        );
    }

    #[test]
    fn too_many_segments_is_plain_text() {
        assert_eq!(parse("@a/b/c/d"), Vec::new());
    }

    #[test]
    fn tokens_keep_the_order_of_the_text() {
        assert_eq!(
            parse("@zoe then @ada, @zoe"),
            Vec::from([short("zoe"), short("ada")])
        );
    }
}
