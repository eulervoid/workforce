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

/// `0.4s`, `14m`, `3h05m`, `4d 13h`, or `2d` without hours to name.
pub fn duration(millis: u64) -> String {
    let minutes = millis / 60_000;
    match minutes {
        0 => format!("{}.{}s", millis / 1000, millis % 1000 / 100),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h{:02}m", minutes / 60, minutes % 60),
        _ => {
            let hours = minutes / 60;
            match hours % 24 {
                0 => format!("{}d", hours / 24),
                rest => format!("{}d {rest}h", hours / 24),
            }
        }
    }
}

/// A count of tokens, short: `850`, `69k`, `1M`, `1.5M`, `2.2B`.
pub fn tokens(count: u64) -> String {
    let thousands = count.saturating_add(500) / 1000;
    let tenths_of_millions = count.saturating_add(50_000) / 100_000;
    if count < 1000 {
        count.to_string()
    } else if thousands < 1000 {
        format!("{thousands}k")
    } else if tenths_of_millions < 10_000 {
        format!("{}M", tenths(tenths_of_millions))
    } else {
        let tenths_of_billions = count.saturating_add(50_000_000) / 100_000_000;
        format!("{}B", tenths(tenths_of_billions))
    }
}

/// `15` tenths as `1.5`, `10` as `1`.
fn tenths(tenths: u64) -> String {
    match tenths % 10 {
        0 => self::count(tenths / 10),
        rest => format!("{}.{rest}", self::count(tenths / 10)),
    }
}

/// A count with its thousands separated: `504`, `22,431`.
pub fn count(count: u64) -> String {
    separate_thousands(&count.to_string())
}

fn separate_thousands(digits: &str) -> String {
    let mut separated = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            separated.push(',');
        }
        separated.push(digit);
    }
    separated
}

/// `$1,068.28`, `0.42 EUR`: an amount in a currency, an ISO 4217 code, to the cent.
pub fn cost(amount: f64, currency: &str) -> String {
    let amount = format!("{amount:.2}");
    let amount = match amount.split_once('.') {
        Some((units, cents)) if units.bytes().all(|byte| byte.is_ascii_digit()) => {
            format!("{}.{cents}", separate_thousands(units))
        }
        // Negative or not a number: no harness should report it, so it is shown as it is.
        Some(_) | None => amount,
    };
    match currency {
        "USD" => format!("${amount}"),
        currency => format!("{amount} {currency}"),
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
        assert_eq!(duration(2 * 86_400_000 + 59 * 60_000), "2d");
        assert_eq!(duration(109 * 3_600_000), "4d 13h");
    }

    #[test]
    fn tokens_are_rounded_into_the_unit_they_are_named_in() {
        assert_eq!(tokens(850), "850");
        assert_eq!(tokens(69_400), "69k");
        assert_eq!(tokens(999_500), "1M");
        assert_eq!(tokens(1_500_000), "1.5M");
        assert_eq!(tokens(999_940_000), "999.9M");
        assert_eq!(tokens(999_950_000), "1B");
        assert_eq!(tokens(2_183_200_000), "2.2B");
    }

    #[test]
    fn thousands_are_separated_in_counts_and_costs() {
        assert_eq!(count(504), "504");
        assert_eq!(count(22_431), "22,431");
        assert_eq!(count(1_000_000), "1,000,000");
        assert_eq!(cost(0.42, "USD"), "$0.42");
        assert_eq!(cost(999.999, "USD"), "$1,000.00");
        assert_eq!(cost(1068.28, "EUR"), "1,068.28 EUR");
    }
}
