//! What a shell command an agent ran counts under: its programs, and the subcommand for those
//! whose subcommands take very different times (`cargo test` and `cargo fmt`).

/// The `wf` commands that have subcommands, so that `wf work submit` counts apart from `wf work
/// brief`. A test of `wf-cli` checks it against its commands.
pub const WF_COMMAND_GROUPS: &[&str] = &[
    "agent",
    "bundle",
    "daemon",
    "device",
    "fork",
    "harness",
    "inbox",
    "invite",
    "mentions",
    "permissions",
    "policy",
    "session",
    "target",
    "task",
    "work",
];

/// The key `command` counts under: the program of each command in it, with the subcommand for
/// `cargo` and `wf`, joined by the operators between them, so that `cd crates && RUST_LOG=debug
/// cargo fmt && cargo test -p wf-core 2>&1 | tail` counts as `cargo fmt && cargo test`. A chain is
/// not split, since no line says how long each of its commands ran. Left out are `cd`, the
/// variables assigned before a command, the commands a pipeline sends its output to, and a command
/// that repeats the key before it (`cargo test -p a && cargo test -p b` is `cargo test`). `None`
/// for a command without a program, such as an empty one.
pub fn key(command: &str) -> Option<String> {
    let mut parts: Vec<(Option<Operator>, String)> = Vec::new();
    let mut changes_directory = false;
    // The operator after the command before, so that the one after a pipeline ends it.
    let mut before: Option<Operator> = None;
    for segment in split(command) {
        let words: Vec<&str> = segment
            .words
            .iter()
            .map(String::as_str)
            .skip_while(|word| is_assignment(word))
            .collect();
        if words.is_empty() {
            continue;
        }
        let in_pipeline = matches!(before, Some(Operator::Pipe));
        let operator = std::mem::replace(&mut before, segment.then);
        if in_pipeline {
            continue;
        }
        if words[0] == "cd" {
            changes_directory = true;
            continue;
        }
        let key = key_of(&words);
        if parts.last().is_some_and(|(_, last)| *last == key) {
            continue;
        }
        parts.push((operator, key));
    }
    if parts.is_empty() {
        return changes_directory.then(|| "cd".to_owned());
    }
    let mut key = String::new();
    for (index, (operator, part)) in parts.into_iter().enumerate() {
        if index > 0 {
            key.push_str(match operator {
                Some(Operator::And) => " && ",
                Some(Operator::Or) => " || ",
                Some(Operator::Sequence | Operator::Pipe) | None => "; ",
            });
        }
        key.push_str(&part);
    }
    Some(key)
}

fn key_of(words: &[&str]) -> String {
    let program = words[0].rsplit('/').next().unwrap_or(words[0]);
    let mut arguments = words[1..].iter().copied();
    match program {
        "cargo" => {
            // `cargo +nightly test`: the toolchain goes before the subcommand.
            match arguments.find(|word| !word.starts_with('+')) {
                Some(subcommand) if is_subcommand(subcommand) => format!("cargo {subcommand}"),
                Some(_) | None => program.to_owned(),
            }
        }
        "wf" => match arguments.next() {
            Some(group) if WF_COMMAND_GROUPS.contains(&group) => match arguments.next() {
                Some(subcommand) if is_subcommand(subcommand) => {
                    format!("wf {group} {subcommand}")
                }
                Some(_) | None => format!("wf {group}"),
            },
            Some(command) if is_subcommand(command) => format!("wf {command}"),
            Some(_) | None => program.to_owned(),
        },
        _ => program.to_owned(),
    }
}

/// Whether `word` looks like a subcommand rather than an option or an argument such as a path or
/// `@ada`.
fn is_subcommand(word: &str) -> bool {
    word.starts_with(|first: char| first.is_ascii_lowercase())
        && word
            .chars()
            .all(|character| character.is_ascii_lowercase() || character == '-')
}

/// Whether `word` assigns a variable for the command after it, as `RUST_LOG=debug`.
fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// A simple command and the operator after it.
#[derive(Debug, Default)]
struct Segment {
    words: Vec<String>,
    then: Option<Operator>,
}

#[derive(Clone, Copy, Debug)]
enum Operator {
    /// `&&`
    And,
    /// `||`
    Or,
    /// `|` and `|&`
    Pipe,
    /// `;`, `&` and a new line
    Sequence,
}

/// `command` cut into its simple commands, words unquoted. Enough of the shell's grammar to find
/// the programs: quotes, backslashes, the operators between commands and the text of a here
/// document, which is left out; parentheses are dropped, and redirections such as `2>&1` stay
/// words.
fn split(command: &str) -> Vec<Segment> {
    let mut segments = vec![Segment::default()];
    let mut word: Option<String> = None;
    // The words that end the here documents whose text starts on the next line.
    let mut here_documents: Vec<String> = Vec::new();
    let mut delimiter_next = false;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        let operator = match character {
            '\'' => {
                let word = word.get_or_insert_default();
                word.extend(characters.by_ref().take_while(|next| *next != '\''));
                continue;
            }
            '"' => {
                let word = word.get_or_insert_default();
                while let Some(next) = characters.next() {
                    match next {
                        '"' => break,
                        '\\' => word.extend(characters.next()),
                        _ => word.push(next),
                    }
                }
                continue;
            }
            '\\' => {
                // A backslash before a new line joins the lines.
                match characters.next() {
                    Some('\n') | None => {}
                    Some(next) => word.get_or_insert_default().push(next),
                }
                continue;
            }
            '&' if characters.peek() == Some(&'&') => {
                characters.next();
                Some(Operator::And)
            }
            // `2>&1`, `&>`: a redirection, part of the word.
            '&' if word
                .as_deref()
                .is_some_and(|word| word.ends_with(['>', '<']))
                || characters.peek() == Some(&'>') =>
            {
                word.get_or_insert_default().push(character);
                continue;
            }
            '&' | ';' | '\n' => Some(Operator::Sequence),
            '|' if characters.peek() == Some(&'|') => {
                characters.next();
                Some(Operator::Or)
            }
            '|' => {
                if characters.peek() == Some(&'&') {
                    characters.next();
                }
                Some(Operator::Pipe)
            }
            '(' | ')' => None,
            _ if character.is_whitespace() => None,
            _ => {
                word.get_or_insert_default().push(character);
                continue;
            }
        };
        let segment = segments.last_mut().expect("there is always a segment");
        if let Some(word) = word.take() {
            if std::mem::take(&mut delimiter_next) {
                here_documents.push(word.clone());
            } else if let Some(delimiter) = word.strip_prefix("<<")
                && !delimiter.starts_with('<')
            {
                // `<<EOF`, `<<-EOF` (tabs before the end allowed), or `<< EOF`.
                match delimiter.trim_start_matches('-') {
                    "" => delimiter_next = true,
                    delimiter => here_documents.push(delimiter.to_owned()),
                }
            }
            segment.words.push(word);
        }
        if character == '\n' {
            for delimiter in here_documents.drain(..) {
                while characters.peek().is_some() {
                    let line: String = characters
                        .by_ref()
                        .take_while(|next| *next != '\n')
                        .collect();
                    if line.trim_start_matches('\t') == delimiter {
                        break;
                    }
                }
            }
        }
        if let Some(operator) = operator {
            segment.then = Some(operator);
            segments.push(Segment::default());
        }
    }
    segments
        .last_mut()
        .expect("there is always a segment")
        .words
        .extend(word);
    segments
}

#[cfg(test)]
mod tests {
    use super::key;

    #[test]
    fn a_command_counts_under_its_program_and_the_subcommands_that_matter() {
        for (command, expected) in [
            ("cargo test -p wf-core", "cargo test"),
            ("cargo +nightly fmt --all", "cargo fmt"),
            ("cargo --version", "cargo"),
            ("git log --oneline -8", "git"),
            ("/usr/bin/git status", "git"),
            ("wf work submit --note 'done'", "wf work submit"),
            ("./target/debug/wf task check n4yf3g 1", "wf task check"),
            ("wf comment n4yf3g 'text' --step 1", "wf comment"),
            ("wf mentions @ada", "wf mentions"),
            ("wf stats --json", "wf stats"),
            ("ls", "ls"),
        ] {
            assert_eq!(key(command).as_deref(), Some(expected), "{command}");
        }
    }

    #[test]
    fn cd_and_assignments_are_left_out_a_chain_keeps_its_commands_and_a_pipeline_its_first() {
        for (command, expected) in [
            (
                "cd crates/wf-core && cargo test 2>&1 | tail -20",
                "cargo test",
            ),
            ("cd \"a dir\"; cd b && git diff", "git"),
            (
                "RUST_LOG=debug CARGO_TARGET_DIR=/tmp/t cargo build",
                "cargo build",
            ),
            (
                "cd x && FOO='a b' cargo clippy && cargo test",
                "cargo clippy && cargo test",
            ),
            ("(cd x && cargo check)", "cargo check"),
            ("grep -n 'a && b' file | head", "grep"),
            ("cd x", "cd"),
            (
                "cargo build && cd x && cargo build -p y; git status",
                "cargo build; git",
            ),
            ("cargo test | tee log || git stash", "cargo test || git"),
            ("cargo test -p a && cargo test -p b", "cargo test"),
            ("cargo test \\\n  -p wf-core", "cargo test"),
            ("cargo build &> log.txt", "cargo build"),
            (
                "python3 - <<'EOF'\nimport os\ncargo = 1\nEOF\ncargo test",
                "python3; cargo test",
            ),
            ("cat << EOF > x\nls\nEOF", "cat"),
            (
                "git commit -F- <<-END && git log\n\tnot a command\n\tEND",
                "git",
            ),
        ] {
            assert_eq!(key(command).as_deref(), Some(expected), "{command}");
        }
        assert_eq!(key("  "), None);
        assert_eq!(key("cd x && "), Some("cd".to_owned()));
    }
}
