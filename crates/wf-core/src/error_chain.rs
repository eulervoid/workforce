//! Showing an error together with its causes.
//!
//! An error's own message does not repeat its source (`thiserror` variants wrap with `#[from]`),
//! so wherever an error becomes text without passing through `anyhow`, the chain is joined here.

use std::error::Error;

/// The message of the error and of each of its causes, outermost first. One that the message
/// before it already ends with is left out: errors of other crates may repeat their source, and
/// one that only adds data to its source shows the message of the source as its own.
pub fn error_messages(error: &(dyn Error + 'static)) -> Vec<String> {
    let mut messages: Vec<String> = Vec::new();
    for message in
        std::iter::successors(Some(error), |&error| error.source()).map(|error| error.to_string())
    {
        if !messages
            .last()
            .is_some_and(|before| before.ends_with(&message))
        {
            messages.push(message);
        }
    }
    messages
}

/// `outer: inner: innermost`
pub fn error_chain(error: &(dyn Error + 'static)) -> String {
    error_messages(error).join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("outer")]
    struct Outer(#[from] Inner);

    #[derive(Debug, thiserror::Error)]
    #[error("inner")]
    struct Inner;

    #[derive(Debug, thiserror::Error)]
    #[error("file: {0}")]
    struct Repeating(#[from] Inner);

    #[test]
    fn causes_follow_the_error() {
        assert_eq!(error_chain(&Outer(Inner)), "outer: inner");
        assert_eq!(error_chain(&Inner), "inner");
    }

    #[test]
    fn a_cause_the_message_names_is_said_once() {
        assert_eq!(error_chain(&Repeating(Inner)), "file: inner");
    }
}
