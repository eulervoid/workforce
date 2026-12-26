//! The styles of the CLI and the dashboard, by what they mean: the one place that says how
//! workforce looks. The dashboard converts them to ratatui styles.
//!
//! The theme is set once at startup with [`set`]; until then, and in tests, it is the built-in
//! one.

use wf_daemon::machine_config::MachineConfig;

use std::sync::OnceLock;

use anstyle::{AnsiColor, Color, RgbColor, Style};
use wf_core::graph::Readiness;
use wf_core::item::{BundleState, Priority};
use wf_core::shown::ShownState;

use crate::view::ActorKind;

mod config;
pub use config::{
    Background, PriorityThemeConfig, ReadinessThemeConfig, StateThemeConfig, ThemeConfig,
};

/// Every style wf draws with.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    background: Background,
    text: Style,
    text_dimmed: Style,
    text_bold: Style,
    divider: Style,
    link: Style,
    accent: Color,
    accent_dimmed: Color,
    on_accent: Style,
    tab_active: Style,
    tab_active_dimmed: Style,
    key: Style,
    id: Style,
    id_bundled: Style,
    principal: Style,
    agent: Style,
    daemon: Style,
    success: Style,
    error: Style,
    warning: Style,
    attention: Style,
    live: Style,
    share: Style,
    model_time: Style,
    tool_time: Style,
    code: Style,
    diff_added: Style,
    diff_removed: Style,
    state_draft: Style,
    state_open: Style,
    state_active: Style,
    state_review: Style,
    state_merging: Style,
    state_done: Style,
    state_cancelled: Style,
    readiness_blocked: Style,
    readiness_unstaffed: Style,
    readiness_stranded: Style,
    priority_p0: Style,
    priority_p1: Style,
    priority_p2: Style,
    priority_p3: Style,
}

const fn fg(color: AnsiColor) -> Style {
    Style::new().fg_color(Some(Color::Ansi(color)))
}

impl Default for Theme {
    fn default() -> Self {
        let warning = fg(AnsiColor::Red).bold();
        Self {
            background: Background::Terminal,
            text: Style::new(),
            text_dimmed: Style::new().dimmed(),
            text_bold: Style::new().bold(),
            divider: Style::new().dimmed(),
            link: Style::new().underline(),
            accent: Color::Rgb(RgbColor(30, 80, 160)),
            accent_dimmed: Color::Rgb(RgbColor(30, 45, 75)),
            on_accent: fg(AnsiColor::BrightWhite),
            tab_active: fg(AnsiColor::BrightWhite)
                .bg_color(Some(Color::Rgb(RgbColor(85, 90, 105))))
                .bold(),
            tab_active_dimmed: fg(AnsiColor::BrightWhite)
                .bg_color(Some(Color::Rgb(RgbColor(50, 54, 63))))
                .bold(),
            key: fg(AnsiColor::Yellow),
            id: fg(AnsiColor::Cyan),
            id_bundled: fg(AnsiColor::BrightCyan),
            principal: fg(AnsiColor::Magenta),
            agent: fg(AnsiColor::BrightBlue),
            daemon: fg(AnsiColor::Green),
            success: fg(AnsiColor::Green),
            error: fg(AnsiColor::Red),
            warning,
            attention: fg(AnsiColor::Yellow),
            live: fg(AnsiColor::Blue),
            share: fg(AnsiColor::Green),
            model_time: fg(AnsiColor::Blue),
            tool_time: fg(AnsiColor::Cyan),
            code: fg(AnsiColor::Blue),
            diff_added: fg(AnsiColor::Green),
            diff_removed: fg(AnsiColor::Red),
            state_draft: Style::new().dimmed(),
            state_open: fg(AnsiColor::Green),
            state_active: fg(AnsiColor::Blue),
            state_review: fg(AnsiColor::Yellow),
            state_merging: fg(AnsiColor::Cyan),
            state_done: fg(AnsiColor::Magenta),
            state_cancelled: fg(AnsiColor::BrightBlack),
            readiness_blocked: fg(AnsiColor::Red),
            readiness_unstaffed: warning,
            readiness_stranded: warning,
            priority_p0: warning,
            priority_p1: fg(AnsiColor::Yellow),
            priority_p2: Style::new(),
            priority_p3: Style::new().dimmed(),
        }
    }
}

impl Theme {
    /// The built-in theme, with what `config` sets in place of its styles.
    pub fn new(config: &ThemeConfig) -> Self {
        let default = Self::default();
        Self {
            background: config.background,
            text: config.text.unwrap_or(default.text),
            text_dimmed: config.text_dimmed.unwrap_or(default.text_dimmed),
            text_bold: config.text_bold.unwrap_or(default.text_bold),
            divider: config.divider.unwrap_or(default.divider),
            link: config.link.unwrap_or(default.link),
            accent: config.accent.unwrap_or(default.accent),
            accent_dimmed: config.accent_dimmed.unwrap_or(default.accent_dimmed),
            on_accent: config.on_accent.unwrap_or(default.on_accent),
            tab_active: config.tab_active.unwrap_or(default.tab_active),
            tab_active_dimmed: config
                .tab_active_dimmed
                .unwrap_or(default.tab_active_dimmed),
            key: config.key.unwrap_or(default.key),
            id: config.id.unwrap_or(default.id),
            id_bundled: config.id_bundled.unwrap_or(default.id_bundled),
            principal: config.principal.unwrap_or(default.principal),
            agent: config.agent.unwrap_or(default.agent),
            daemon: config.daemon.unwrap_or(default.daemon),
            success: config.success.unwrap_or(default.success),
            error: config.error.unwrap_or(default.error),
            warning: config.warning.unwrap_or(default.warning),
            attention: config.attention.unwrap_or(default.attention),
            live: config.live.unwrap_or(default.live),
            share: config.share.unwrap_or(default.share),
            model_time: config.model_time.unwrap_or(default.model_time),
            tool_time: config.tool_time.unwrap_or(default.tool_time),
            code: config.code.unwrap_or(default.code),
            diff_added: config.diff_added.unwrap_or(default.diff_added),
            diff_removed: config.diff_removed.unwrap_or(default.diff_removed),
            state_draft: config.state.draft.unwrap_or(default.state_draft),
            state_open: config.state.open.unwrap_or(default.state_open),
            state_active: config.state.active.unwrap_or(default.state_active),
            state_review: config.state.review.unwrap_or(default.state_review),
            state_merging: config.state.merging.unwrap_or(default.state_merging),
            state_done: config.state.done.unwrap_or(default.state_done),
            state_cancelled: config.state.cancelled.unwrap_or(default.state_cancelled),
            readiness_blocked: config
                .readiness
                .blocked
                .unwrap_or(default.readiness_blocked),
            readiness_unstaffed: config
                .readiness
                .unstaffed
                .unwrap_or(default.readiness_unstaffed),
            readiness_stranded: config
                .readiness
                .stranded
                .unwrap_or(default.readiness_stranded),
            priority_p0: config.priority.p0.unwrap_or(default.priority_p0),
            priority_p1: config.priority.p1.unwrap_or(default.priority_p1),
            priority_p2: config.priority.p2.unwrap_or(default.priority_p2),
            priority_p3: config.priority.p3.unwrap_or(default.priority_p3),
        }
    }
}

static THEME: OnceLock<Theme> = OnceLock::new();

/// Sets the theme from `[theme]` of the machine config. A broken one must not keep wf from
/// running: it warns and leaves the built-in theme.
pub fn load() {
    let Some(path) = MachineConfig::path_from_env() else {
        return;
    };
    match ThemeConfig::load(&path) {
        Ok(config) => set(Theme::new(&config)),
        Err(error) => eprintln!(
            "warning: {}\nwarning: using the built-in theme",
            crate::report::Report::of(&error).line()
        ),
    }
}

/// Sets the theme for the rest of the run; only the first call counts.
pub fn set(theme: Theme) {
    let _ = THEME.set(theme);
}

fn get() -> &'static Theme {
    THEME.get_or_init(Theme::default)
}

/// Behind every cell of the dashboard.
pub fn background() -> Background {
    get().background
}

/// Text with no other style, in the dashboard.
pub fn text() -> Style {
    get().text
}

/// Secondary text: types, counts, hints, timestamps.
pub fn text_dimmed() -> Style {
    get().text_dimmed
}

/// Names, titles and headings.
pub fn text_bold() -> Style {
    get().text_bold
}

/// Rules and pane separators, and the frames of popups.
pub fn divider() -> Style {
    get().divider
}

/// What the pointer is over, in the dashboard.
pub fn link() -> Style {
    get().link
}

/// Marks the one place that has the keys.
pub fn accent() -> Color {
    get().accent
}

/// The accent, dimmed: marks a place that had the keys but has not now, or every place while the
/// terminal pane is not focused.
pub fn accent_dimmed() -> Color {
    get().accent_dimmed
}

/// Text on the full accent.
pub fn on_accent() -> Style {
    get().on_accent
}

/// The label of the tab on screen.
pub fn tab_active() -> Style {
    get().tab_active
}

/// The label of the tab on screen while the terminal pane is not focused: the same text on a
/// dimmer background.
pub fn tab_active_dimmed() -> Style {
    get().tab_active_dimmed
}

/// A key to press.
pub fn key() -> Style {
    get().key
}

pub fn id() -> Style {
    get().id
}

/// The id of a task in a bundle, in the Tasks tab.
pub fn id_bundled() -> Style {
    get().id_bundled
}

pub fn principal() -> Style {
    get().principal
}

pub fn agent() -> Style {
    get().agent
}

pub fn daemon() -> Style {
    get().daemon
}

/// An action that went through.
pub fn success() -> Style {
    get().success
}

/// An action or a refresh that failed.
pub fn error() -> Style {
    get().error
}

/// Something has gone wrong and needs the principal.
pub fn warning() -> Style {
    get().warning
}

/// Something that waits on the principal, or soon will.
pub fn attention() -> Style {
    get().attention
}

/// A live session, and the load of an agent while it has some.
pub fn live() -> Style {
    get().live
}

/// The bar that compares an agent with the others.
pub fn share() -> Style {
    get().share
}

/// The part of a bar for the time the model took.
pub fn model_time() -> Style {
    get().model_time
}

/// The part of a bar for the time tools ran.
pub fn tool_time() -> Style {
    get().tool_time
}

/// Inline code: blue by default, as Claude Code shows it, so it looks familiar.
pub fn code() -> Style {
    get().code
}

/// Lines a diff adds, in transcripts and the diff of the dashboard.
pub fn diff_added() -> Style {
    get().diff_added
}

/// Lines a diff removes, in transcripts and the diff of the dashboard.
pub fn diff_removed() -> Style {
    get().diff_removed
}

pub fn actor(kind: ActorKind) -> Style {
    match kind {
        ActorKind::Principal => principal(),
        ActorKind::Agent => agent(),
        ActorKind::Daemon => daemon(),
    }
}

/// A bundle in the color of the task state of the same name.
pub fn bundle_state(state: BundleState) -> Style {
    match state {
        BundleState::Draft => self::state(ShownState::Draft),
        BundleState::Open => self::state(ShownState::Open),
        BundleState::Done => self::state(ShownState::Done),
        BundleState::Cancelled => self::state(ShownState::Cancelled),
    }
}

pub fn state(state: ShownState) -> Style {
    let theme = get();
    match state {
        ShownState::Draft => theme.state_draft,
        ShownState::Open => theme.state_open,
        ShownState::Active => theme.state_active,
        ShownState::Review => theme.state_review,
        ShownState::Merging => theme.state_merging,
        ShownState::Done => theme.state_done,
        ShownState::Cancelled => theme.state_cancelled,
    }
}

/// How an item stands among the others: ready and claimed look like the states they lead to,
/// and held like a draft, which is held back too.
pub fn readiness(readiness: Readiness) -> Style {
    match readiness {
        Readiness::Ready => state(ShownState::Open),
        Readiness::Claimed => state(ShownState::Active),
        Readiness::Held(_) => state(ShownState::Draft),
        Readiness::Blocked => get().readiness_blocked,
        Readiness::Unstaffed => get().readiness_unstaffed,
        Readiness::Stranded => get().readiness_stranded,
    }
}

pub fn priority(priority: Priority) -> Style {
    let theme = get();
    match priority {
        Priority::P0 => theme.priority_p0,
        Priority::P1 => theme.priority_p1,
        Priority::P2 => theme.priority_p2,
        Priority::P3 => theme.priority_p3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_config_sets_replaces_the_built_in_style_and_the_rest_stays() {
        let background = Color::Rgb(RgbColor(0x1b, 0x1d, 0x23));
        let accent = Color::Rgb(RgbColor(0x1e, 0x50, 0xa0));
        let config = ThemeConfig {
            background: Background::Color(background),
            text_dimmed: Some(fg(AnsiColor::BrightBlack)),
            accent: Some(accent),
            state: StateThemeConfig {
                review: Some(fg(AnsiColor::Yellow).bold()),
                merging: Some(fg(AnsiColor::BrightCyan)),
                ..StateThemeConfig::default()
            },
            readiness: ReadinessThemeConfig {
                blocked: Some(fg(AnsiColor::Magenta)),
                ..ReadinessThemeConfig::default()
            },
            priority: PriorityThemeConfig {
                p1: Some(fg(AnsiColor::Yellow).bold()),
                ..PriorityThemeConfig::default()
            },
            ..ThemeConfig::default()
        };
        let theme = Theme::new(&config);
        let default = Theme::default();
        assert_eq!(theme.background, Background::Color(background));
        assert_eq!(theme.text_dimmed, fg(AnsiColor::BrightBlack));
        assert_eq!(theme.accent, accent);
        assert_eq!(theme.state_review, fg(AnsiColor::Yellow).bold());
        assert_eq!(theme.state_merging, fg(AnsiColor::BrightCyan));
        assert_eq!(theme.readiness_blocked, fg(AnsiColor::Magenta));
        assert_eq!(theme.priority_p1, fg(AnsiColor::Yellow).bold());
        // Everything else keeps the built-in style, the neighbours of each key set included.
        assert_eq!(
            Theme {
                background: default.background,
                text_dimmed: default.text_dimmed,
                accent: default.accent,
                state_review: default.state_review,
                state_merging: default.state_merging,
                readiness_blocked: default.readiness_blocked,
                priority_p1: default.priority_p1,
                ..theme
            },
            default
        );
    }

    #[test]
    fn an_empty_config_is_the_built_in_theme() {
        assert_eq!(Theme::new(&ThemeConfig::default()), Theme::default());
    }
}
