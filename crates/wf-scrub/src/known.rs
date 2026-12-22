//! Finding known values, as they are and in their usual encodings.

use aho_corasick::{AhoCorasick, MatchKind};
use data_encoding::{BASE64, BASE64URL, HEXLOWER, HEXUPPER};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::{Found, KnownValue, MIN_KNOWN_LENGTH};

/// What `encodeURIComponent` and most others leave as it is, besides letters and digits.
const URL_ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub(crate) struct KnownValues {
    forms: AhoCorasick,
    /// The kind of each form.
    kinds: Vec<String>,
}

impl KnownValues {
    pub(crate) fn new(known: &[KnownValue]) -> Self {
        let mut forms = Vec::new();
        let mut kinds = Vec::new();
        for KnownValue { kind, value } in known {
            // A value of several lines is mostly shown with each of them indented or numbered.
            let lines = value.lines().map(str::trim);
            for part in std::iter::once(value.trim()).chain(lines) {
                if part.len() < MIN_KNOWN_LENGTH {
                    continue;
                }
                for form in encodings(part) {
                    forms.push(form);
                    kinds.push(kind.clone());
                }
            }
        }
        Self {
            forms: AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(forms)
                .expect("the values of a few variables"),
            kinds,
        }
    }

    pub(crate) fn find<'a>(&'a self, text: &'a str) -> impl Iterator<Item = Found> + 'a {
        self.forms.find_iter(text).map(|known| Found {
            range: known.range(),
            kind: self.kinds[known.pattern().as_usize()].clone(),
        })
    }
}

/// `value` as it is, escaped in JSON, in base64, in hex and in a URL.
fn encodings(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let url_encoded = utf8_percent_encode(value, URL_ENCODED).to_string();
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    let mut encodings = vec![
        value.to_string(),
        escaped,
        lowercase_escapes(&url_encoded),
        url_encoded,
        HEXLOWER.encode(bytes),
        HEXUPPER.encode(bytes),
    ];
    for alphabet in [BASE64, BASE64URL] {
        encodings.push(alphabet.encode(bytes));
        encodings.extend((0..3).map(|offset| base64_within(&alphabet, bytes, offset)));
    }
    encodings
}

/// `%2F` as `%2f`, in all of `url_encoded`.
fn lowercase_escapes(url_encoded: &str) -> String {
    let mut parts = url_encoded.split('%');
    let mut lowercase = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let (escape, rest) = part.split_at(2);
        lowercase.push('%');
        lowercase.push_str(&escape.to_lowercase());
        lowercase.push_str(rest);
    }
    lowercase
}

/// What every text that has `value` in it `offset` bytes after a multiple of 3 has in common in
/// base64, such as the `user:password` of a basic authorization: the characters that only `value`
/// decides.
fn base64_within(alphabet: &data_encoding::Encoding, value: &[u8], offset: usize) -> String {
    let mut shifted = vec![0; offset];
    shifted.extend_from_slice(value);
    let encoded = alphabet.encode(&shifted);
    let first = (offset * 8).div_ceil(6);
    let last = shifted.len() * 8 / 6;
    encoded[first..last].to_string()
}
