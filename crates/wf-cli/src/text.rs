//! Measuring, cutting and timing text the same way in the CLI, the transcript and the dashboard.

use wf_core::id::{HashId, ItemId};
use wf_core::inbox::Unread;

/// Columns `text` takes on a terminal.
pub fn display_width(text: &str) -> usize {
    textwrap::core::display_width(text)
}

/// The longest start of `text` that takes at most `room` columns.
pub fn prefix_within(text: &str, room: usize) -> &str {
    let mut used = 0;
    for (index, character) in text.char_indices() {
        used += display_width(character.encode_utf8(&mut [0; 4]));
        if used > room {
            return &text[..index];
        }
    }
    text
}

/// `text` cut to `room` columns, ending in `…` when anything was cut.
pub fn cut(text: &str, room: usize) -> String {
    if display_width(text) <= room {
        return text.to_owned();
    }
    format!(
        "{}…",
        prefix_within(text, room.saturating_sub(1)).trim_end()
    )
}

/// What marking `unread` on `item` read did, as the CLI and the dashboard say it.
pub fn marked_read(item: ItemId, unread: Unread) -> String {
    let item = item.short();
    match unread {
        Unread::Mentions { .. } => format!("marked the mentions on #{item} read"),
        Unread::Draft => format!("marked the draft #{item} read"),
        Unread::DraftAndMentions { .. } => {
            format!("marked the draft #{item} and its mentions read")
        }
    }
}

/// `0.4s`, `14m`, `3h05m`, `2d`.
pub fn duration(millis: u64) -> String {
    let minutes = millis / 60_000;
    match minutes {
        0 => format!("{}.{}s", millis / 1000, millis % 1000 / 100),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h{:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d", minutes / 1440),
    }
}

/// A count of tokens, short: `850`, `69k`, `1M`, `1.5M`.
pub fn tokens(count: u64) -> String {
    let thousands = (count + 500) / 1000;
    if count < 1000 {
        count.to_string()
    } else if thousands < 1000 {
        format!("{thousands}k")
    } else {
        let millions = format!("{:.1}", count as f64 / 1_000_000.0);
        format!("{}M", millions.trim_end_matches(".0"))
    }
}

/// `$0.42`, `0.42 EUR`: an amount in a currency, an ISO 4217 code, to the cent.
pub fn cost(amount: f64, currency: &str) -> String {
    match currency {
        "USD" => format!("${amount:.2}"),
        currency => format!("{amount:.2} {currency}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_text_ends_in_an_ellipsis_within_its_room() {
        assert_eq!(cut("short", 5), "short");
        assert_eq!(cut("a longer text", 8), "a longe…");
        assert_eq!(cut("日本語のテキスト", 7), "日本語…");
        assert_eq!(display_width(&cut("日本語のテキスト", 8)), 7);
    }

    #[test]
    fn durations_grow_from_tenths_of_seconds_to_days() {
        assert_eq!(duration(400), "0.4s");
        assert_eq!(duration(14 * 60_000), "14m");
        assert_eq!(duration(185 * 60_000), "3h05m");
        assert_eq!(duration(2 * 86_400_000), "2d");
    }
}
