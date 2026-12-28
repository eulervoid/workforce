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
    "members",
    "mentions",
    "owner",
    "permissions",
    "policy",
    "sandbox",
    "session",
    "stats",
    "target",
    "task",
    "work",
];

/// The key `command` counts under: the program of each command in it, with the subcommand for
/// `cargo` and `wf`, joined by the operators between them, so that `cd crates && RUST_LOG=debug
/// cargo fmt && cargo test -p wf-core 2>&1 | tail` counts as `cargo fmt && cargo test`. A chain is
/// not split, since no line says how long each of its commands ran. Left out are the words of the
/// shell's grammar (`for`, `do`), the variables assigned before a command, the commands a pipeline
/// sends its output to, and a command that repeats the key before it (`cargo test -p a && cargo
/// test -p b` is `cargo test`). A program that runs another, as `env` and `timeout` do, counts as
/// the one it runs. Builtins that only prepare the shell, as `cd` and `export` do, are left out
/// too, unless the command has nothing else. `None` for a command without a program, such as an
/// empty one.
pub fn key(command: &str) -> Option<String> {
    let mut programs: Vec<(Option<Operator>, String)> = Vec::new();
    let mut preparations: Vec<(Option<Operator>, String)> = Vec::new();
    // The operator after the command before, so that the one after a pipeline ends it.
    let mut before: Option<Operator> = None;
    for segment in split(command) {
        let words: Vec<&str> = segment.words.iter().map(String::as_str).collect();
        let ran = match read(&words) {
            // `&& {` and a new line: the operator goes before what the group runs.
            Ran::NothingYet => continue,
            Ran::Nothing => None,
            Ran::Program(words) => Some(words),
        };
        let operator = std::mem::replace(&mut before, segment.then);
        let Some(words) = ran else {
            continue;
        };
        if matches!(operator, Some(Operator::Pipe)) {
            continue;
        }
        let parts = if PREPARATIONS.contains(&words[0]) {
            &mut preparations
        } else {
            &mut programs
        };
        let key = key_of(words);
        if parts.last().is_none_or(|(_, last)| *last != key) {
            parts.push((operator, key));
        }
    }
    let parts = if programs.is_empty() {
        preparations
    } else {
        programs
    };
    let mut parts = parts.into_iter();
    let (_, mut key) = parts.next()?;
    for (operator, part) in parts {
        key.push_str(match operator {
            Some(Operator::And) => " && ",
            Some(Operator::Or) => " || ",
            Some(Operator::Sequence | Operator::Pipe) | None => "; ",
        });
        key.push_str(&part);
    }
    Some(key)
}

/// Builtins that only change the shell for the commands after them.
const PREPARATIONS: &[&str] = &[
    "alias", "cd", "declare", "export", "local", "popd", "pushd", "readonly", "set", "setopt",
    "shift", "shopt", "trap", "typeset", "ulimit", "umask", "unalias", "unset", "unsetopt",
    ARITHMETIC,
];

/// What `split` leaves of `((...))`, which runs no program.
const ARITHMETIC: &str = "((";

/// What the words between two operators run.
enum Ran<'a> {
    /// They are empty, or only open what comes next, as `do` before a new line.
    NothingYet,
    /// They run nothing themselves: the header of a `for`, a `done` or an assignment.
    Nothing,
    /// The program and its arguments, never empty.
    Program(&'a [&'a str]),
}

/// Reads past the grammar, the assignments and the programs that run another at the start of
/// `words`, to the program that does the work.
fn read<'a>(mut words: &'a [&'a str]) -> Ran<'a> {
    // The shell takes a word for its grammar only where a command starts, so not after an
    // assignment or as an argument.
    let mut command_starts = true;
    while let Some((first, rest)) = words.split_first() {
        if command_starts {
            match *first {
                "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "{" | "!" => {
                    words = rest;
                    continue;
                }
                // What follows on the segment is what they loop over, or redirections.
                "for" | "select" | "case" | "done" | "fi" | "esac" | "}" => return Ran::Nothing,
                _ => {}
            }
        }
        if is_assignment(first) {
            command_starts = false;
            words = rest;
        } else if let Some(inner) = run_by(first, rest) {
            // `time` is grammar itself in bash and zsh: `time for ...` times the loop.
            command_starts = command_starts && *first == "time";
            words = inner;
        } else {
            return Ran::Program(words);
        }
    }
    if command_starts {
        Ran::NothingYet
    } else {
        Ran::Nothing
    }
}

/// The command that `program` runs when it is one that runs another, past its own options,
/// arguments and assignments. `None` for any other program, and for one that runs nothing here,
/// such as `env` alone or `command -v cargo`.
fn run_by<'a>(program: &str, arguments: &'a [&'a str]) -> Option<&'a [&'a str]> {
    // The options whose value is the next word, and how many arguments come before the command.
    let (with_value, own_arguments): (&[&str], usize) = match name_of(program) {
        "env" => (&["-u", "--unset", "-C", "--chdir", "-P"], 0),
        "timeout" | "gtimeout" => (&["-k", "--kill-after", "-s", "--signal"], 1),
        "time" => (&["-o", "--output", "-f", "--format"], 0),
        "nice" => (&["-n", "--adjustment"], 0),
        "exec" => (&["-a"], 0),
        "command"
            if arguments
                .first()
                .is_some_and(|word| matches!(*word, "-v" | "-V")) =>
        {
            return None;
        }
        "command" | "builtin" | "nohup" | "setsid" => (&[], 0),
        _ => return None,
    };
    let mut rest = arguments;
    while let Some((option, after)) = rest.split_first()
        // `env $(env | sed 's/^/-u /') cargo test`: the output is taken for options.
        && (option.starts_with('-') || option.ends_with(SUBSTITUTED))
    {
        let values = usize::from(with_value.contains(option));
        rest = after.get(values..)?;
    }
    rest = rest.get(own_arguments..)?;
    while let Some((assignment, after)) = rest.split_first()
        && is_assignment(assignment)
    {
        rest = after;
    }
    // `exec 2> log` redirects the shell itself.
    rest.first()
        .is_some_and(|word| !is_redirection(word))
        .then_some(rest)
}

/// The name of the program at the path `program`.
fn name_of(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// Whether `word` starts a redirection, as `2>&1`, `&>` and `<` do.
fn is_redirection(word: &str) -> bool {
    word.trim_start_matches(|first: char| first.is_ascii_digit() || first == '&')
        .starts_with(['<', '>'])
}

fn key_of(words: &[&str]) -> String {
    let program = name_of(words[0]);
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
/// the programs: quotes, backslashes, the operators between commands, and what is left out: the
/// text of a here document, comments, arithmetic, the patterns of a `case` and the name of a
/// function where it is defined. What `$(...)` runs comes before the command it is in when it
/// gives a variable its value, and is left out as an argument. Other parentheses are dropped, and
/// redirections such as `2>&1` stay words. A command that is not valid shell is cut as far as this
/// goes.
fn split(command: &str) -> Vec<Segment> {
    let mut segments = vec![Segment::default()];
    let mut word: Option<String> = None;
    // The words that end the here documents whose text starts on the next line.
    let mut here_documents: Vec<String> = Vec::new();
    let mut delimiter_next = false;
    // Whether there was a `case`, so that a `)` can end one of its patterns.
    let mut in_case = false;
    // The open parentheses, with the command to go on with after a substitution.
    let mut open: Vec<Option<Substitution>> = Vec::new();
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        let mut closed: Option<Substitution> = None;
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
            '#' if word.is_none() => {
                while characters.next_if(|next| *next != '\n').is_some() {}
                continue;
            }
            '(' if characters.peek() == Some(&'(') => {
                let mut depth = 1;
                for next in characters.by_ref() {
                    match next {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                }
                word.get_or_insert_default().push_str(ARITHMETIC);
                continue;
            }
            // `name() {` defines a function.
            '(' if characters.peek() == Some(&')')
                && word.as_deref().is_some_and(|word| !word.ends_with('=')) =>
            {
                characters.next();
                word = None;
                continue;
            }
            // `$(`, and `<(` and `>(`, which are substitutions too.
            '(' if let Some(word) = word.take_if(|word| word.ends_with(['$', '<', '>'])) => {
                let outer = std::mem::take(segments.last_mut().expect("there is always a segment"));
                open.push(Some(Substitution {
                    runs_for_a_variable: is_assignment(&word) && only_prepares(&outer),
                    first_segment: segments.len() - 1,
                    outer,
                    word,
                }));
                continue;
            }
            '(' => {
                open.push(None);
                None
            }
            ')' if open.is_empty() && in_case => {
                // The end of a pattern, whose alternatives `a | b` look like a pipeline.
                word = None;
                while segments.len() > 1
                    && matches!(segments[segments.len() - 2].then, Some(Operator::Pipe))
                {
                    segments.pop();
                }
                segments
                    .last_mut()
                    .expect("there is always a segment")
                    .words
                    .clear();
                continue;
            }
            ')' => {
                closed = open.pop().flatten();
                None
            }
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
            in_case |= word == "case";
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
        if let Some(substitution) = closed {
            word = Some(substitution.close(&mut segments));
        }
    }
    loop {
        segments
            .last_mut()
            .expect("there is always a segment")
            .words
            .extend(word.take());
        // Not closed, so not valid shell: as if closed at the end.
        let Some(substitution) = open.pop() else {
            return segments;
        };
        word = substitution.map(|substitution| substitution.close(&mut segments));
    }
}

/// An open `$(`, and the command it interrupts.
struct Substitution {
    /// Whether what it runs is all the command does, as in `log=$(cargo test)`.
    runs_for_a_variable: bool,
    /// The index of its first segment.
    first_segment: usize,
    outer: Segment,
    /// The word it is in, up to its `(`.
    word: String,
}

impl Substitution {
    /// Goes on with the command around it, after what it ran in `segments`; returns the word it is
    /// in.
    fn close(self, segments: &mut Vec<Segment>) -> String {
        if !self.runs_for_a_variable {
            segments.truncate(self.first_segment);
        }
        segments.push(self.outer);
        self.word + SUBSTITUTED
    }
}

/// What `split` leaves of the parentheses of a substitution.
const SUBSTITUTED: &str = "(...)";

/// Whether `segment` runs no program so far but one that prepares the shell, as `export`.
fn only_prepares(segment: &Segment) -> bool {
    let words: Vec<&str> = segment.words.iter().map(String::as_str).collect();
    match read(&words) {
        Ran::NothingYet | Ran::Nothing => true,
        Ran::Program(words) => PREPARATIONS.contains(&words[0]),
    }
}

#[cfg(test)]
mod tests {
    use super::key;

    fn assert_keys(cases: &[(&str, &str)]) {
        for (command, expected) in cases {
            assert_eq!(key(command).as_deref(), Some(*expected), "{command}");
        }
    }

    #[test]
    fn the_words_of_the_shells_grammar_are_not_programs_and_what_follows_them_is() {
        assert_keys(&[
            ("for c in a b; do cargo test -p $c; done", "cargo test"),
            ("for c in a b\ndo\n  cargo test -p $c\ndone", "cargo test"),
            (
                "for ((i = 0; i < 3; i++)); do cargo test; done",
                "cargo test",
            ),
            ("until grep -q ready log; do sleep 1; done", "grep; sleep"),
            ("while ! grep -q ready log; do sleep 1; done", "grep; sleep"),
            (
                "if cargo build; then cargo test; fi",
                "cargo build; cargo test",
            ),
            (
                "if [ -f a ]; then ls; elif git status; then wc a; else cat a; fi",
                "[; ls; git; wc; cat",
            ),
            ("{ git status; }", "git"),
            (
                "cargo build && {\n  cargo test\n}",
                "cargo build && cargo test",
            ),
            (
                "{ cargo test; } > log 2>&1 && git status",
                "cargo test && git",
            ),
            (
                "for c in a b; do cargo test; done | tail -5; ls",
                "cargo test; ls",
            ),
            ("ls | while read f; do wc $f; done", "ls; wc"),
            (
                "case $1 in a | b) cargo test;; *) git status;; esac",
                "cargo test; git",
            ),
            (
                "case $1 in\n  a)\n    cargo test\n    ;;\nesac",
                "cargo test",
            ),
            ("check() { cargo test; }; check", "cargo test; check"),
        ]);
    }

    #[test]
    fn a_word_of_the_grammar_is_a_plain_word_where_no_command_starts() {
        assert_keys(&[
            ("echo done", "echo"),
            ("grep for file", "grep"),
            ("git commit -m if then", "git"),
            ("echo { } ! case; ls", "echo; ls"),
            ("env time for", "for"),
        ]);
    }

    #[test]
    fn builtins_that_prepare_the_shell_count_only_when_nothing_else_ran() {
        assert_keys(&[
            ("export A=1; unset B; cargo test", "cargo test"),
            ("set -euo pipefail\ncargo test", "cargo test"),
            ("export A=1", "export"),
            ("cd x && export A=1", "cd && export"),
            ("for a in 1 2; do export A=$a; done", "export"),
        ]);
    }

    #[test]
    fn a_program_that_runs_another_counts_as_the_one_it_runs() {
        assert_keys(&[
            ("env -u WF_SESSION A=1 cargo test", "cargo test"),
            ("/usr/bin/env -i --unset=B -C dir cargo test", "cargo test"),
            (
                "env $(env | sed 's/^/-u /') cargo test | tail",
                "cargo test",
            ),
            ("timeout 60 cargo test", "cargo test"),
            ("timeout -k 5 --signal=KILL 60 cargo test", "cargo test"),
            ("time cargo test", "cargo test"),
            ("time for c in a b; do cargo test; done", "cargo test"),
            ("A=1 nice -n 10 env B=2 timeout 60 cargo test", "cargo test"),
            ("builtin cd x && command git status", "git"),
            ("env", "env"),
            ("env A=1 | grep A", "env"),
            ("env > file", "env"),
            ("timeout 60", "timeout"),
            ("command -v cargo", "command"),
            ("exec 2> log; cargo test", "exec; cargo test"),
        ]);
    }

    #[test]
    fn a_substitution_counts_when_it_gives_a_variable_its_value_and_not_as_an_argument() {
        assert_keys(&[
            (
                "log=$(cargo test 2>&1 | tail); echo $log",
                "cargo test; echo",
            ),
            ("export DIR=$(mktemp -d) && ls", "mktemp && ls"),
            ("git show $(git log | head -1; pwd) --stat; ls", "git; ls"),
            ("for f in $(ls; pwd); do wc $f; done", "wc"),
            ("next=$((last + 1)); cargo test", "cargo test"),
        ]);
    }

    #[test]
    fn comments_are_left_out() {
        assert_keys(&[(
            "# it doesn't build\ncargo build # yet; or\nls a#b",
            "cargo build; ls",
        )]);
    }

    #[test]
    fn a_command_that_is_not_valid_shell_counts_under_the_programs_found() {
        assert_keys(&[
            ("for c in a b; do cargo test", "cargo test"),
            ("done; fi; cargo test )", "cargo test"),
            ("cargo test 'unclosed; ls", "cargo test"),
            ("git show $(git log; ls", "git"),
            ("log=$(cargo test", "cargo test"),
        ]);
        for nothing in ["for", "do", "{ }", "((", "$((", ")", "| |", "case x in a)"] {
            // Whatever it is, naming it ends.
            let _ = key(nothing);
        }
    }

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
            ("wf stats agents --json", "wf stats agents"),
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
