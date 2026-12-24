//! The terminal the dashboard draws on: taken over while it shows, and given back to an editor or
//! a pager while one runs, and when the dashboard ends, also by a signal.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::layout::Size;
use ratatui::{DefaultTerminal, Frame};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

/// A signal that ends the dashboard, once the terminal is restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    /// `ctrl+c` is a key while the dashboard shows: this one was sent by another process.
    Interrupted,
    Terminated,
    /// The terminal is gone. Caught so that what the dashboard started ends with it.
    HungUp,
}

impl Ending {
    /// Ends this process as the signal does when nothing catches it, so that who sent it sees that
    /// it did.
    pub(super) fn end(self) -> std::io::Result<()> {
        signal_hook::low_level::emulate_default_handler(match self {
            Ending::Interrupted => SIGINT,
            Ending::Terminated => SIGTERM,
            Ending::HungUp => SIGHUP,
        })
    }
}

pub(super) struct Terminal {
    screen: DefaultTerminal,
    /// Set by the signals, which only the loop acts on.
    interrupted: Arc<AtomicBool>,
    terminated: Arc<AtomicBool>,
    hung_up: Arc<AtomicBool>,
    /// Why the terminal could not be taken over again.
    lost: Option<std::io::Error>,
}

impl Terminal {
    /// Takes over the terminal. From here on the signals that end the process are caught, until
    /// [`Ending::end`].
    pub(super) fn take_over() -> std::io::Result<Self> {
        let interrupted = Arc::new(AtomicBool::new(false));
        let terminated = Arc::new(AtomicBool::new(false));
        let hung_up = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(SIGINT, Arc::clone(&interrupted))?;
        signal_hook::flag::register(SIGTERM, Arc::clone(&terminated))?;
        signal_hook::flag::register(SIGHUP, Arc::clone(&hung_up))?;
        let screen = ratatui::init();
        // A panic restores the terminal through ratatui's hook, which leaves the mouse and the
        // focus reported.
        let restore = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = stop_reports();
            restore(info);
        }));
        start_reports().inspect_err(|_| restore_terminal())?;
        Ok(Self {
            screen,
            interrupted,
            terminated,
            hung_up,
            lost: None,
        })
    }

    /// Gives the terminal back as it was.
    pub(super) fn give_back(self) {
        restore_terminal();
    }

    /// The signal that came in to end the dashboard, if one did.
    pub(super) fn ending(&self) -> Option<Ending> {
        if self.terminated.load(Ordering::Relaxed) {
            Some(Ending::Terminated)
        } else if self.hung_up.load(Ordering::Relaxed) {
            Some(Ending::HungUp)
        } else if self.interrupted.load(Ordering::Relaxed) {
            Some(Ending::Interrupted)
        } else {
            None
        }
    }

    pub(super) fn size(&self) -> std::io::Result<Size> {
        self.screen.size()
    }

    pub(super) fn draw(&mut self, draw: impl FnOnce(&mut Frame)) -> std::io::Result<()> {
        match self.lost.take() {
            Some(error) => Err(error),
            None => self.screen.draw(draw).map(drop),
        }
    }

    /// Runs `run`, an editor or a pager, on the plain terminal, and shows the dashboard again
    /// afterwards. `ctrl+c` there reaches this process too, and is meant for what runs: it is
    /// forgotten. It is caught rather than ignored, as a program inherits what is ignored.
    ///
    /// What `run` came to is returned even when the terminal cannot be taken over again, as it may
    /// be what was written; the next [`Terminal::draw`] fails then.
    pub(super) fn suspended<T>(&mut self, run: impl FnOnce() -> T) -> T {
        restore_terminal();
        let result = run();
        self.interrupted.store(false, Ordering::Relaxed);
        self.lost = self.resume().err();
        result
    }

    fn resume(&mut self) -> std::io::Result<()> {
        enable_raw_mode()?;
        execute!(std::io::stdout(), EnterAlternateScreen)?;
        start_reports()?;
        // The alternate screen starts blank, as a new terminal takes it to be: the next frame is
        // drawn whole. `clear` would ask the terminal where its cursor is, and fail without an
        // answer.
        self.screen = ratatui::Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
        Ok(())
    }
}

fn restore_terminal() {
    let _ = stop_reports();
    ratatui::restore();
}

/// Asks the terminal to report presses of the mouse and its wheel, so a click picks, a drag
/// selects text and the wheel scrolls what is under the pointer, rather than the wheel sending
/// arrow keys; and every move of the pointer, so a link under it stands out. A move costs a frame
/// only when it goes onto or off a link or button. And whether the terminal pane is focused, so
/// the accent dims while it is not; tmux passes that on only with `set -g focus-events on`. And
/// pasted text as one event, so its line breaks are not taken for the Enter key.
fn start_reports() -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    // Presses, releases and moves (1003), in the SGR encoding (1006).
    stdout.write_all(b"\x1b[?1003h\x1b[?1006h")?;
    execute!(stdout, EnableFocusChange, EnableBracketedPaste)
}

/// Stops the reports [`start_reports`] asked for.
fn stop_reports() -> std::io::Result<()> {
    execute!(
        std::io::stdout(),
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste
    )
}
