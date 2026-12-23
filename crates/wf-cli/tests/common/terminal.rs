//! Runs `wf` in a terminal of its own.

use std::num::NonZeroU16;

const ROWS: NonZeroU16 = NonZeroU16::new(40).unwrap();
const COLUMNS: NonZeroU16 = NonZeroU16::new(200).unwrap();

/// Whether a test that needs a terminal is skipped, as nono gives none on Linux: the principal's own
/// are in the same `/dev/pts`.
pub fn skip_without_terminal() -> bool {
    cfg!(target_os = "linux") && wf_core::testing::skip_in_sandbox("a terminal cannot be opened")
}

/// A `wf` that runs in a terminal of its own, as the session leader of it, so that it sees what
/// it would see in a terminal window; killed also when the test fails.
pub struct AtTerminal {
    pub child: std::process::Child,
    terminal: std::fs::File,
    output: std::sync::mpsc::Receiver<Vec<u8>>,
    /// What the terminal shows of the output taken in so far.
    screen: vt100::Parser,
}

impl AtTerminal {
    pub fn spawn(mut command: std::process::Command) -> Self {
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
    pub fn wait_for(&mut self, wanted: &str) -> String {
        self.wait_until(wanted, |screen| screen.contents().contains(wanted))
    }

    /// The screen once `reached` holds for it; `what` says what that is when it never does.
    pub fn wait_until(&mut self, what: &str, reached: impl Fn(&vt100::Screen) -> bool) -> String {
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

    pub fn press(&mut self, keys: &str) {
        std::io::Write::write_all(&mut self.terminal, keys.as_bytes()).unwrap();
    }

    /// Makes the window `columns` wide.
    pub fn resize(&mut self, columns: NonZeroU16) {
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
    pub fn is_raw(&self) -> bool {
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
    pub fn wait(&mut self) -> std::process::ExitStatus {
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
