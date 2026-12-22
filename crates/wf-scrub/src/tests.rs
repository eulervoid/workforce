use super::*;

/// Made-up keys, put together here so that no scanner of a forge finds one in this file.
fn github_token() -> String {
    ["ghp", "_", "a8Kd02mZqL4xVb7NwT1cYs9RfH3uJe6GpQ5o"].concat()
}

fn private_key() -> String {
    let lines = "MIIEvQmadeUpByATest0123456789abcdefghijklmnop\n".repeat(4);
    [
        "-----BEGIN ",
        "PRIVATE KEY-----\n",
        &lines,
        "-----END ",
        "PRIVATE KEY-----",
    ]
    .concat()
}

fn scrubbed(scrubber: &Scrubber, text: &str) -> String {
    let mut text = text.to_string();
    scrubber.scrub(&mut text);
    text
}

/// `text` scrubbed of known forms and personal data.
fn plain(text: &str) -> String {
    scrubbed(&Scrubber::default(), text)
}

fn knowing(kind: &str, value: &str) -> Scrubber {
    Scrubber::new(ScrubRules {
        known: vec![KnownValue {
            kind: kind.to_string(),
            value: value.to_string(),
        }],
        ..ScrubRules::default()
    })
}

#[test]
fn a_known_value_is_found_in_its_usual_encodings() {
    use data_encoding::{BASE64, BASE64URL, HEXLOWER, HEXUPPER};
    let value = "correct/horse+battery \"staple\"";
    let scrubber = knowing("value of PASSPHRASE", value);
    let texts = [
        value.to_string(),
        serde_json_string(value),
        "correct%2Fhorse%2Bbattery%20%22staple%22".to_string(),
        "correct%2fhorse%2bbattery%20%22staple%22".to_string(),
        BASE64.encode(value.as_bytes()),
        BASE64URL.encode(value.as_bytes()),
        HEXLOWER.encode(value.as_bytes()),
        HEXUPPER.encode(value.as_bytes()),
    ];
    for text in texts {
        assert_eq!(
            scrubbed(&scrubber, &format!("it is {text}, he said")),
            "it is [redacted: value of PASSPHRASE], he said",
            "{text}"
        );
    }
    for user in ["a", "ab", "abc"] {
        let basic = BASE64.encode(format!("{user}:{value}").as_bytes());
        let text = scrubbed(&scrubber, &basic);
        assert!(text.contains("[redacted: value of PASSPHRASE]"), "{text}");
        // At most the user and the characters it shares with the value are left.
        let left = text.replace("[redacted: value of PASSPHRASE]", "");
        assert!(left.len() <= 12, "{text}");
    }
}

fn serde_json_string(value: &str) -> String {
    value.replace('"', "\\\"")
}

#[test]
fn each_line_of_a_known_value_is_found_and_a_short_value_is_not() {
    let scrubber = knowing("value of NOTE", "first line of it\nsecond line of it\nend");
    assert_eq!(
        scrubbed(
            &scrubber,
            "  1  first line of it\n  2  second line of it\n  3  end"
        ),
        "  1  [redacted: value of NOTE]\n  2  [redacted: value of NOTE]\n  3  end"
    );
    assert_eq!(
        scrubbed(&knowing("value of LOG", "debug"), "debug"),
        "debug"
    );
}

#[test]
fn keys_of_known_forms_are_replaced_by_their_kind() {
    let token = github_token();
    let anthropic = ["sk-ant", "-api03-", &"aB3dE6gH9k".repeat(9), "xyz", "AA"].concat();
    let aws = ["AKIA", "Q3EGRT7Y", "2ZKPLM4N"].concat();
    let slack = [
        "xoxb",
        "-123456789012-1234567890123-",
        "aB3dE6gH9kLmN0pQrS2tUv4w",
    ]
    .concat();
    for (key, kind) in [
        (&token, "github token"),
        (&anthropic, "anthropic api key"),
        (&aws, "aws access token"),
        (&slack, "slack bot token"),
    ] {
        assert_eq!(
            plain(&format!("export KEY={key}\n")),
            format!("export KEY=[redacted: {kind}]\n")
        );
        assert_eq!(
            plain(&format!("{{\"key\": \"{key}\"}}")),
            format!("{{\"key\": \"[redacted: {kind}]\"}}")
        );
    }
}

#[test]
fn a_private_key_is_replaced_whole_also_when_cut_numbered_or_escaped() {
    let key = private_key();
    assert_eq!(
        plain(&format!("before\n{key}\nafter")),
        "before\n[redacted: private key]\nafter"
    );
    let escaped = key.replace('\n', "\\n");
    assert_eq!(
        plain(&format!("{{\"key\": \"{escaped}\"}}")),
        "{\"key\": \"[redacted: private key]\"}"
    );
    let numbered: String = key
        .lines()
        .enumerate()
        .map(|(index, line)| format!("{:>6}→{line}\n", index + 1))
        .collect();
    assert_eq!(plain(&numbered), "     1→[redacted: private key]\n");
    let (cut, _) = key.split_once("\n-----END").unwrap();
    assert_eq!(
        plain(&format!("{cut}\n... (cut)")),
        "[redacted: private key]\n... (cut)"
    );
}

#[test]
fn credentials_in_urls_and_headers_are_scrubbed_and_stand_ins_are_not() {
    assert_eq!(
        plain("postgres://app:hunter2@db.internal:5432/app"),
        "postgres://app:[redacted: password in a url]@db.internal:5432/app"
    );
    assert_eq!(
        plain("https://files.internal/a?id=7&access_token=q8w7e6r5t4&page=2"),
        "https://files.internal/a?id=7&access_token=[redacted: token in a url]&page=2"
    );
    assert_eq!(
        plain("Authorization: Bearer q8w7e6r5t4y3u2i1"),
        "Authorization: Bearer [redacted: authorization header]"
    );
    for text in [
        "https://user:$PASSWORD@db.internal/app",
        "https://user:${PASSWORD}@db.internal/app",
        "https://user:<password>@db.internal/app",
        "http://localhost:8080/a@b",
        "ssh://git@github.com:22/a/b",
        "Authorization: Bearer $TOKEN",
    ] {
        assert_eq!(plain(text), text);
    }
}

#[test]
fn an_address_is_scrubbed_unless_git_publishes_it_or_it_is_nobodys() {
    let scrubber = Scrubber::new(ScrubRules {
        published_emails: ["ada@lovelace.dev".to_string()].into(),
        ..ScrubRules::default()
    });
    assert_eq!(
        scrubbed(&scrubber, "Ada <Ada@lovelace.dev>, Bob <bob@lovelace.dev>."),
        "Ada <Ada@lovelace.dev>, Bob <[redacted: e-mail address]>."
    );
    for text in [
        "git@github.com:a/b.git",
        "noreply@anthropic.com",
        "ann@example.com and ann@mail.example.org",
        "react@18.2.0 icon@2x.png user@1000.service @alice/coder",
    ] {
        assert_eq!(scrubbed(&scrubber, text), text);
    }
}

#[test]
fn the_user_name_is_scrubbed_in_the_path_of_the_home_directory_only() {
    let scrubber = Scrubber::new(ScrubRules {
        home: Some("/Users/ann".into()),
        ..ScrubRules::default()
    });
    assert_eq!(
        scrubbed(
            &scrubber,
            "/Users/ann/code, /Users/ann. ~/.claude/projects/-Users-ann-code"
        ),
        "/Users/[redacted: user name]/code, /Users/[redacted: user name]. \
         ~/.claude/projects/-Users-[redacted: user name]-code"
    );
    for text in ["/Users/anna/code", "/Users/ann-marie", "@ann/coder", "ann"] {
        assert_eq!(scrubbed(&scrubber, text), text);
    }
    let root = Scrubber::new(ScrubRules {
        home: Some("/root".into()),
        ..ScrubRules::default()
    });
    assert_eq!(scrubbed(&root, "/root/code"), "/root/code");
}

#[test]
fn the_config_adds_patterns_and_exceptions() {
    let scrubber = Scrubber::new(ScrubRules {
        patterns: vec![Pattern {
            kind: "customer".to_string(),
            regex: Regex::new("CUST-[0-9]+").unwrap(),
        }],
        exceptions: vec![
            Regex::new(r"\w+@acme\.dev").unwrap(),
            Regex::new("CUST-0+").unwrap(),
        ],
        ..ScrubRules::default()
    });
    assert_eq!(
        scrubbed(
            &scrubber,
            "CUST-0017 CUST-000 ops@acme.dev ops@acme.dev.evil.io"
        ),
        "[redacted: customer] CUST-000 ops@acme.dev [redacted: e-mail address]"
    );
}

#[test]
fn what_overlaps_is_scrubbed_once_and_counted_by_kind() {
    let token = github_token();
    let mut text = format!("https://bot:{token}@github.com/a/b {token} ann@lovelace.dev");
    let counts = knowing("value of GITHUB_TOKEN", &token).scrub(&mut text);
    assert_eq!(
        text,
        "https://bot:[redacted: value of GITHUB_TOKEN]@github.com/a/b \
         [redacted: value of GITHUB_TOKEN] [redacted: e-mail address]"
    );
    assert_eq!(
        counts.iter().collect::<Vec<_>>(),
        [("e-mail address", 1), ("value of GITHUB_TOKEN", 2)]
    );
}

#[test]
fn scrubbed_text_stays_as_it_is_when_scrubbed_again() {
    let scrubber = Scrubber::new(ScrubRules {
        known: vec![KnownValue {
            kind: "value of A_TOKEN".to_string(),
            value: "0123456789".to_string(),
        }],
        home: Some("/home/ann".into()),
        ..ScrubRules::default()
    });
    let text = format!(
        "{} {} postgres://a:0123456789@h/ postgres://a:b-c-d@h/ Authorization: Bearer abcdefgh1 \
         /home/ann/x bob@lovelace.dev ?token=abcdefgh1",
        github_token(),
        private_key()
    );
    let once = scrubbed(&scrubber, &text);
    assert_eq!(once.matches("[redacted: ").count(), 8, "{once}");
    assert_eq!(scrubbed(&scrubber, &once), once);
}

#[test]
fn text_that_goes_on_is_complete_up_to_its_last_line_or_an_open_private_key() {
    assert_eq!(Scrubber::complete_length("no line"), 0);
    assert_eq!(Scrubber::complete_length("a line\nand"), 7);
    let key = private_key();
    let (open, _) = key.split_once("-----END").unwrap();
    assert_eq!(Scrubber::complete_length(&format!("a line\n{open}")), 7);
    let ended = format!("a line\n{key}\n");
    assert_eq!(Scrubber::complete_length(&ended), ended.len());
}

#[test]
fn what_agents_write_about_code_is_left_as_it_is() {
    for text in [
        "commit ea285f8d5b1f3a7c9e2d4b6a8c0e1f3a5b7d9c2e of `crates/wf-core/src/lib.rs:12`",
        "let token = Token::generate(); // 64 lowercase hex digits",
        "session k3f9ab: `WF_SESSION_TOKEN` is set, `password: String` is a field",
        "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
        "toolu_01Q8nYkzJ5m7hWcVx2pR4tLb 550e8400-e29b-41d4-a716-446655440000",
        "[redacted: github token] and -----BEGIN PRIVATE KEY----- in prose",
    ] {
        assert_eq!(plain(text), text);
    }
}
