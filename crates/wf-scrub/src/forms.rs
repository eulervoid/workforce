//! Forms that gitleaks has no rule for, or one that fits files rather than transcripts.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::Found;

/// How far a private key that has not ended is looked for: longer than any key.
const MAX_PRIVATE_KEY: usize = 64 * 1024;

const KEY_BEGINS: &str = r"-----BEGIN[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----";
const KEY_ENDS: &str = r"-----END[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----";

/// A private key up to its end. gitleaks finds none without one, as in output that was cut, so
/// that one goes on as long as its lines are those of a key, also when they are numbered, quoted or
/// escaped.
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    compiled(&format!(
        r#"{KEY_BEGINS}(?:[A-Za-z0-9+/=\s\\:,.()"'|>→-]{{64,}}?{KEY_ENDS}|(?:(?:\s|\\[nrt]|[0-9]+[→|:]|[|>+"',-])*[A-Za-z0-9+/=]{{16,}})+)"#
    ))
});

static KEY_BEGINNING: LazyLock<Regex> = LazyLock::new(|| compiled(KEY_BEGINS));
static KEY_END: LazyLock<Regex> = LazyLock::new(|| compiled(KEY_ENDS));

/// Credentials of a form of their own, each in the first group.
static CREDENTIALS: LazyLock<[(&str, Regex); 4]> = LazyLock::new(|| {
    [
        (
            "password in a url",
            compiled(r#"\b[A-Za-z][A-Za-z0-9+.-]*://[^\s/?#:@"'<>`]*:([^\s/?#@"'<>`]+)@"#),
        ),
        (
            "token in a url",
            compiled(r#"\b[A-Za-z][A-Za-z0-9+.-]*://([^\s/?#:@"'<>`]{20,})@"#),
        ),
        (
            "token in a url",
            compiled(
                r#"(?i)[?&](?:access_token|api_?key|auth_token|client_secret|id_token|password|refresh_token|sig|signature|token|x-amz-signature|x-goog-signature)=([^\s&#"'<>`\\]{8,})"#,
            ),
        ),
        (
            "authorization header",
            compiled(
                r#"(?i)\bauthorization\\?["']?\s*[:=]\s*\\?["']?(?:basic|bearer|token)\s+([A-Za-z0-9._~+/=-]{8,})"#,
            ),
        ),
    ]
});

/// A stand-in for a credential: `$TOKEN`, `${TOKEN}`, `<token>`, `{token}`, `***`, `[redacted: ...]`.
static STAND_IN: LazyLock<Regex> =
    LazyLock::new(|| compiled(r"^(?:\$.*|%[A-Za-z_]+%|<.*|\{.*|\[.*|\*+|\.+|x+|X+)$"));

static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    compiled(
        r"\b[A-Za-z0-9][A-Za-z0-9._%+-]{0,63}@(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)+[A-Za-z]{2,24}\b",
    )
});

/// The user of a URL with its `@`, which with the host after it looks like an address.
static URL_USER: LazyLock<Regex> =
    LazyLock::new(|| compiled(r#"\b[A-Za-z][A-Za-z0-9+.-]*://[^\s/?#@"'`]*@"#));

/// Endings of names that have an `@` and are no address, such as `icon@2x.png`.
const NO_DOMAINS: &[&str] = &[
    "gif", "jpeg", "jpg", "mount", "png", "scope", "service", "slice", "socket", "svg", "target",
    "timer", "webp",
];

/// Domains that belong to nobody (RFC 2606 and 6761), and so do their addresses.
const RESERVED_DOMAINS: &[&str] = &[
    "example.com",
    "example.net",
    "example.org",
    "example",
    "invalid",
    "localhost",
    "test",
];

/// The names of addresses that are no person's.
const NO_PERSONS: &[&str] = &["git", "no-reply", "noreply"];

fn compiled(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a pattern the tests use")
}

/// What `regex` matches in `text`, or its first group if it has one.
pub(crate) fn matches(regex: &Regex, kind: &str, text: &str) -> Vec<Found> {
    let secret = |captures: Captures<'_>| captures.get(1).or(captures.get(0)).map(|at| at.range());
    regex
        .captures_iter(text)
        .filter_map(secret)
        .map(|range| Found {
            range,
            kind: kind.to_string(),
        })
        .collect()
}

pub(crate) fn credentials(text: &str) -> Vec<Found> {
    let mut found = matches(&PRIVATE_KEY, "private key", text);
    for (kind, regex) in &*CREDENTIALS {
        found.extend(
            matches(regex, kind, text)
                .into_iter()
                .filter(|found| !STAND_IN.is_match(&text[found.range.clone()])),
        );
    }
    found
}

/// The addresses in `text` that are a person's and not in `published`.
pub(crate) fn emails(text: &str, published: &BTreeSet<String>) -> Vec<Found> {
    if !text.contains('@') {
        return Vec::new();
    }
    let is_private = |address: &str| {
        let address = address.to_lowercase();
        let Some((name, domain)) = address.split_once('@') else {
            return false;
        };
        let is_reserved = RESERVED_DOMAINS.iter().any(|reserved| {
            domain
                .strip_suffix(reserved)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        });
        let ending = domain.rsplit('.').next().unwrap_or_default();
        !is_reserved
            && !NO_DOMAINS.contains(&ending)
            && !NO_PERSONS.contains(&name)
            && !published.contains(&address)
    };
    let url_users: Vec<_> = URL_USER.find_iter(text).map(|user| user.range()).collect();
    matches(&EMAIL, "e-mail address", text)
        .into_iter()
        .filter(|found| is_private(&text[found.range.clone()]))
        .filter(|found| {
            !url_users
                .iter()
                .any(|user| user.contains(&found.range.start))
        })
        .collect()
}

/// Patterns with the user name in the path of `home` as their group: in the path as it is, and
/// with dashes for its slashes, as harnesses name directories after a path. None for a home that is
/// named after nobody.
pub(crate) fn home_patterns(home: &Path) -> Vec<Regex> {
    let (Some(parent), Some(name)) = (
        home.parent().and_then(Path::to_str),
        home.file_name().and_then(|name| name.to_str()),
    ) else {
        return Vec::new();
    };
    // `/root`, and homes in containers such as `/app`.
    if parent == "/" {
        return Vec::new();
    }
    let dashed = |text: &str| text.replace(|character: char| !character.is_alphanumeric(), "-");
    let path = format!(
        r"{}/({})(?:[^\w.-]|[.-]+(?:\W|$)|$)",
        regex::escape(parent),
        regex::escape(name)
    );
    let directory = format!(
        r"{}-({})(?:\W|$)",
        regex::escape(&dashed(parent)),
        regex::escape(&dashed(name))
    );
    [path, directory]
        .iter()
        .map(|text| compiled(text))
        .collect()
}

/// Where a private key begins in `text` that has not ended, unless it is longer than any key.
pub(crate) fn open_private_key(text: &str) -> Option<usize> {
    let begins = KEY_BEGINNING.find_iter(text).last()?;
    let ended = KEY_END.is_match(&text[begins.end()..]);
    (!ended && text.len() - begins.start() <= MAX_PRIVATE_KEY).then_some(begins.start())
}
