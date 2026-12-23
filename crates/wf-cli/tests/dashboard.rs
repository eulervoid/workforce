//! Runs the dashboard of the real `wf` binary in a terminal of its own.

use std::num::NonZeroU16;

mod common;

use common::{BackgroundDaemon, Sandbox, short};

const ROWS: NonZeroU16 = NonZeroU16::new(40).unwrap();
const COLUMNS: NonZeroU16 = NonZeroU16::new(200).unwrap();

/// A `wf` that runs in a terminal of its own, as the session leader of it, so that it sees what
/// it would see in a terminal window; killed also when the test fails.
struct AtTerminal {
    child: std::process::Child,
    terminal: std::fs::File,
    output: std::sync::mpsc::Receiver<Vec<u8>>,
    /// What the terminal shows of the output taken in so far.
    screen: vt100::Parser,
}

impl AtTerminal {
    fn spawn(mut command: std::process::Command) -> Self {
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;

        let (mut leader, mut follower) = (0, 0);
        let mut size = libc::winsize {
            ws_row: ROWS.get(),
            ws_col: COLUMNS.get(),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty writes the two descriptors it opens, which are owned from here on.
        let opened = unsafe {
            libc::openpty(
                &mut leader,
                &mut follower,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                // A raw pointer, as `openpty` takes a `*mut` on macOS and a `*const` on Linux, where
                // clippy refuses a `&mut`.
                &raw mut size,
            )
        };
        assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
        let (terminal, follower) = unsafe {
            (
                std::fs::File::from_raw_fd(leader),
                std::fs::File::from_raw_fd(follower),
            )
        };
        command
            .stdin(follower.try_clone().unwrap())
            .stdout(follower.try_clone().unwrap())
            .stderr(follower);
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        // The terminal ends for the reader once nothing holds the follower side any more.
        drop(command);
        let (sender, output) = std::sync::mpsc::channel();
        let mut reader = terminal.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = std::io::Read::read(&mut reader, &mut buffer) {
                if sender.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            terminal,
            output,
            screen: vt100::Parser::new(ROWS, COLUMNS, 0),
        }
    }

    /// The screen once it shows `wanted`.
    fn wait_for(&mut self, wanted: &str) -> String {
        self.wait_until(wanted, |screen| screen.contents().contains(wanted))
    }

    /// The screen once `reached` holds for it; `what` says what that is when it never does.
    fn wait_until(&mut self, what: &str, reached: impl Fn(&vt100::Screen) -> bool) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !reached(self.screen.screen()) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.output.recv_timeout(left) {
                Ok(chunk) => self.screen.process(&chunk),
                Err(_) => panic!(
                    "{what:?} never came; the terminal shows:\n{}",
                    self.screen.screen().contents()
                ),
            }
        }
        self.screen.screen().contents()
    }

    fn press(&mut self, keys: &str) {
        std::io::Write::write_all(&mut self.terminal, keys.as_bytes()).unwrap();
    }

    /// Makes the window `columns` wide.
    fn resize(&mut self, columns: NonZeroU16) {
        use std::os::fd::AsRawFd;

        let (rows, _) = self.screen.screen().size();
        self.screen.screen_mut().set_size(rows, columns);
        let size = libc::winsize {
            ws_row: rows.get(),
            ws_col: columns.get(),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the ioctl reads the size it is given, which outlives the call.
        let resized =
            unsafe { libc::ioctl(self.terminal.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
        assert_eq!(resized, 0, "{}", std::io::Error::last_os_error());
    }

    /// Whether the terminal hands on each key as it is pressed, without showing it.
    fn is_raw(&self) -> bool {
        use std::os::fd::AsRawFd;

        let mut modes = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr fills in the modes when it succeeds.
        let modes = unsafe {
            let read = libc::tcgetattr(self.terminal.as_raw_fd(), modes.as_mut_ptr());
            assert_eq!(read, 0, "{}", std::io::Error::last_os_error());
            modes.assume_init()
        };
        modes.c_lflag & (libc::ICANON | libc::ECHO) == 0
    }

    /// Waits until the process ends by itself, failing the test if that takes over half a minute.
    fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(std::time::Instant::now() < deadline, "wf did not end");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

impl Drop for AtTerminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_dashboard_starts_the_daemon_when_none_runs_and_says_so() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    assert_eq!(sandbox.json(&["daemon", "status"])["running"], false);

    let _daemon = BackgroundDaemon(&sandbox);
    let mut dashboard = AtTerminal::spawn(sandbox.command(&[]));
    let screen = dashboard.wait_for("started the daemon (pid ");
    let status = sandbox.json(&["daemon", "status"]);
    let said = format!(
        "started the daemon (pid {}); it logs to {}",
        status["pid"],
        status["log"].as_str().unwrap()
    );
    // What is wider than the terminal is cut.
    let line = screen
        .lines()
        .find(|line| line.contains("started the daemon"))
        .unwrap();
    let line = line.trim().trim_start_matches("✓ ");
    assert!(
        said.starts_with(line) || line.starts_with(&said),
        "{screen}"
    );
    let pid = &status["pid"];
    dashboard.press("q");
    assert!(dashboard.wait().success());

    // It runs on after the dashboard, as one started by hand does.
    let status = sandbox.json(&["daemon", "status"]);
    assert_eq!(status["running"], true, "{status}");
    assert_eq!(&status["pid"], pid);
    assert_eq!(sandbox.json(&["daemon", "stop"])["running"], false);
}

/// A workforce with its dashboard open, whose daemon the dashboard started.
fn open_dashboard(sandbox: &Sandbox, environment: &[(&str, &str)]) -> AtTerminal {
    let mut command = sandbox.command(&[]);
    command.envs(environment.iter().copied());
    let mut dashboard = AtTerminal::spawn(command);
    dashboard.wait_for("started the daemon");
    dashboard
}

#[test]
fn the_dashboard_stays_open_while_the_daemon_is_away_and_goes_on_once_it_is_back() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let mut dashboard = open_dashboard(&sandbox, &[]);
    sandbox.json(&["daemon", "stop"]);
    // Keys, one of which asks the workforce for something, and a resize.
    dashboard.press("2");
    dashboard.wait_for("the daemon is restarting");
    dashboard.press("34");
    dashboard.resize(NonZeroU16::new(100).unwrap());
    dashboard.press("2");
    dashboard.wait_until("the narrower window", |screen| {
        screen
            .contents()
            .lines()
            .any(|line| line.chars().count() == 100 && line.chars().all(|cell| cell == '─'))
    });

    sandbox.json(&["daemon", "start", "--no-network"]);
    sandbox.add(&["--title", "Written while it was open"]);
    let screen = dashboard.wait_for("Written while it was open");
    assert!(!screen.contains("restarting"), "{screen}");
    dashboard.press("q");
    assert!(dashboard.wait().success());
}

#[test]
fn a_terminated_dashboard_restores_the_terminal() {
    use std::os::unix::process::ExitStatusExt;

    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let mut dashboard = open_dashboard(&sandbox, &[]);
    assert!(dashboard.is_raw());
    let pid = i32::try_from(dashboard.child.id()).unwrap();
    // SAFETY: kill touches no memory; the child was not waited for, so its id is still its own.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    dashboard.wait_until("the terminal as it was", |screen| {
        !screen.alternate_screen()
            && !screen.hide_cursor()
            && !screen.bracketed_paste()
            && screen.mouse_protocol_mode() == vt100::MouseProtocolMode::None
    });
    assert_eq!(dashboard.wait().signal(), Some(libc::SIGTERM));
    assert!(!dashboard.is_raw());
}

#[test]
fn ctrl_c_in_the_editor_leaves_the_dashboard_open() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    // An editor that shows the file, lives on after ctrl+c, and ends with enter. `cat` waits for
    // ctrl+c, not the shell: a shell runs its trap only once `read` returns when the signal
    // comes just before it, while `cat` ends by the signal whenever it comes.
    let editor = sandbox.root.path().join("editor");
    std::fs::write(
        &editor,
        "trap : INT\n/bin/cat \"$1\" -\necho interrupted\nuntil read line; do :; done\n",
    )
    .unwrap();
    let editor = format!("/bin/sh '{}'", editor.display());
    let mut dashboard = open_dashboard(&sandbox, &[("VISUAL", &editor)]);
    dashboard.press("n");
    dashboard.wait_for("title = \"\"");
    dashboard.press("\x03");
    dashboard.wait_for("interrupted");
    dashboard.press("\n");
    dashboard.wait_for("nothing created: the title is empty");
    dashboard.press("q");
    assert!(dashboard.wait().success());
}

#[test]
fn a_text_that_could_not_be_sent_is_kept_until_it_is() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    // An editor that shows the file, and with a line typed makes that the title.
    let editor = sandbox.root.path().join("editor");
    std::fs::write(
        &editor,
        "echo editing\n\
         /bin/cat \"$1\"\n\
         read line\n\
         [ -z \"$line\" ] || printf '+++\\ntitle = \"%s\"\\npriority = \"P2\"\\n+++\\n' \"$line\" > \"$1\"\n",
    )
    .unwrap();
    let editor = format!("/bin/sh '{}'", editor.display());
    let item = sandbox.add(&["--title", "Parse lazily"]);
    let mut dashboard = open_dashboard(&sandbox, &[("VISUAL", &editor)]);

    dashboard.press("2");
    dashboard.wait_for("Parse lazily");
    dashboard.press("cHalf a day of thought");
    dashboard.wait_for("Half a day of thought");
    sandbox.json(&["daemon", "stop"]);
    dashboard.press("\r");
    dashboard.wait_for("your text is kept: c, then ↑");
    sandbox.json(&["daemon", "start", "--no-network"]);
    dashboard.wait_until("the daemon to be back", |screen| {
        !screen.contents().contains("error: ")
    });
    dashboard.press("c\x1b[A\r");
    dashboard.wait_for("commented on #");
    let shown = sandbox.run(&["task", "show", &item]);
    assert_eq!(shown.matches("Half a day of thought").count(), 1, "{shown}");

    dashboard.press("n");
    dashboard.wait_for("editing");
    sandbox.json(&["daemon", "stop"]);
    dashboard.press("Written once\n");
    dashboard.wait_for("your text is kept: n");
    sandbox.json(&["daemon", "start", "--no-network"]);
    dashboard.wait_until("the daemon to be back", |screen| {
        !screen.contents().contains("error: ")
    });
    dashboard.press("n");
    dashboard.wait_for("title = \"Written once\"");
    dashboard.press("\n");
    dashboard.wait_for("created #");
    let listed = sandbox.run(&["task", "list"]);
    assert_eq!(listed.matches("Written once").count(), 1, "{listed}");
}

#[test]
fn answering_a_blocker_that_was_resolved_meanwhile_says_so_and_keeps_the_answer() {
    let sandbox = Sandbox::new();
    // With a commit, so that the blocker alone waits, and not also a target that is missing.
    wf_vcs::testing::init_repository(&sandbox.repository);
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let item = sandbox.add(&["--title", "Parse lazily"]);
    let mut dashboard = open_dashboard(&sandbox, &[]);
    let blocker = sandbox.json(&["comment", &item, "Which crate?", "--block"]);
    let blocker = short(blocker["event"].as_str().unwrap());
    dashboard.wait_for("Which crate?");
    dashboard.press("rThe first one");
    dashboard.wait_for("The first one");
    sandbox.run(&["comment", &item, "The second one", "--resolve", blocker]);
    dashboard.press("\r");
    let screen = dashboard.wait_for("your text is kept: c, then ↑");
    assert!(
        screen.contains("@ada resolved the blocker on #"),
        "{screen}"
    );
    assert!(!screen.contains("refused"), "{screen}");
}
