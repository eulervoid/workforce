//! Where nono and the files of the principal are on this machine, and what a path in a profile of
//! theirs stands for.

use std::ffi::OsString;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::NonoError;

/// The directories of the principal, and where programs are looked for. Tests give one of their
/// own, so that they neither read the principal's profiles nor write among their logins.
#[derive(Clone, Debug)]
pub struct Machine {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub data_home: PathBuf,
    pub state_home: PathBuf,
    pub cache_home: PathBuf,
    /// Where agents keep their temporary files: in a short path, as those of sockets are limited.
    /// They connect to the sockets below it, such as those of the tests they run, but not to those
    /// of the principal's programs in their `$TMPDIR` and `/tmp`.
    pub temporary: PathBuf,
    /// As in `PATH`.
    pub search_path: OsString,
}

impl Machine {
    /// As the environment of this process says; none without `HOME`.
    pub fn from_env() -> Option<Self> {
        let directory = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let home = directory("HOME")?;
        Some(Self {
            config_home: directory("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            data_home: directory("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share")),
            state_home: directory("XDG_STATE_HOME").unwrap_or_else(|| home.join(".local/state")),
            cache_home: directory("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache")),
            temporary: PathBuf::from(format!("/tmp/wf-agents-{}", nix::unistd::getuid())),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
            home,
        })
    }

    /// Everything directly below `home`, with the programs of `search_path`.
    pub fn below(home: &Path, search_path: OsString) -> Self {
        Self {
            home: home.to_path_buf(),
            config_home: home.join(".config"),
            data_home: home.join(".local/share"),
            state_home: home.join(".local/state"),
            cache_home: home.join(".cache"),
            temporary: home.join("agents-tmp"),
            search_path,
        }
    }

    /// Where nono keeps its config, the principal's profiles among it.
    pub(crate) fn nono_config(&self) -> PathBuf {
        self.config_home.join("nono")
    }

    /// Makes the directory of temporary files, and has it be the principal's alone.
    pub(crate) fn make_temporary(&self) -> Result<(), NonoError> {
        make_private(&self.temporary)?;
        let metadata =
            std::fs::symlink_metadata(&self.temporary).map_err(NonoError::io(&self.temporary))?;
        if !metadata.is_dir() || metadata.uid() != nix::unistd::getuid().as_raw() {
            return Err(NonoError::NotYours(self.temporary.clone()));
        }
        Ok(())
    }

    /// The program `name` in a directory of the search path.
    pub(crate) fn find_program(&self, name: &str) -> Option<PathBuf> {
        std::env::split_paths(&self.search_path)
            .map(|directory| directory.join(name))
            .find(|path| {
                path.is_absolute()
                    && std::fs::metadata(path).is_ok_and(|metadata| {
                        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                    })
            })
    }

    /// The path `text` of a profile stands for, with the variables nono knows expanded, for a
    /// process that works in `directory`. nono is given what this returns, so that what is compared
    /// with what wf denies is what nono allows.
    pub(crate) fn expand(&self, text: &str, directory: &Path) -> Result<PathBuf, String> {
        let shown = |path: &Path| path.to_string_lossy().into_owned();
        let mut expanded = match text.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{rest}", shown(&self.home))
            }
            Some(_) | None => text.to_string(),
        };
        for (variable, value) in [
            ("$WORKDIR", shown(directory)),
            ("$TMPDIR", shown(&self.temporary)),
            ("$UID", nix::unistd::getuid().to_string()),
            ("$HOME", shown(&self.home)),
            ("$XDG_CONFIG_HOME", shown(&self.config_home)),
            ("$XDG_STATE_HOME", shown(&self.state_home)),
            ("$XDG_CACHE_HOME", shown(&self.cache_home)),
            ("$XDG_DATA_HOME", shown(&self.data_home)),
            ("$NONO_CONFIG", shown(&self.nono_config())),
        ] {
            expanded = expanded.replace(variable, &value);
        }
        let path = Path::new(&expanded);
        let is_plain = path.is_absolute()
            && !expanded.contains('$')
            && !path
                .components()
                .any(|component| matches!(component, Component::ParentDir));
        if !is_plain {
            return Err(format!(
                "`{text}` cannot be compared with what wf denies: write it as an absolute path \
                 without `..`"
            ));
        }
        // Without `.` and doubled slashes, which would hide what it is in.
        Ok(path.components().collect())
    }
}

pub(crate) fn make_private(directory: &Path) -> Result<(), NonoError> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(NonoError::io(directory))
}

/// `path` with the symlinks resolved of as much of it as exists.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|ancestor| {
            let real = ancestor.canonicalize().ok()?;
            let rest = path.strip_prefix(ancestor).ok()?;
            // Joining nothing would end the path in a `/`.
            Some(real.components().chain(rest.components()).collect())
        })
        .unwrap_or_else(|| path.to_path_buf())
}

/// `paths` as they are, and where they lead: what is denied has to hold for a link, which could be
/// replaced, and for what it names.
pub(crate) fn as_written_and_resolved(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut both = Vec::new();
    for path in paths {
        let real = resolved(&path);
        for path in [path, real] {
            if !both.contains(&path) {
                both.push(path);
            }
        }
    }
    both
}

/// Whether what `opened` names and `kept`, which wf keeps from agents, may be in each other. In `kept`
/// `*` stands for any one name, or a part of it; what a `*` in `opened` stands for is nono's to say,
/// so it may be anything.
pub(crate) fn touch(opened: &Path, kept: &Path) -> bool {
    for (opened, kept) in opened.components().zip(kept.components()) {
        let [opened, kept] = [opened, kept].map(|name| {
            let name = name.as_os_str().to_string_lossy();
            // Two names for one file, on the file system macOS comes with.
            match cfg!(target_os = "macos") {
                true => name.to_lowercase(),
                false => name.into_owned(),
            }
        });
        if let Some((start, _)) = opened.split_once('*') {
            return kept.contains('*') || kept.starts_with(start);
        }
        let same = match (kept.split_once('*'), kept.rsplit_once('*')) {
            (Some((start, _)), Some((_, end))) => {
                opened.starts_with(start) && opened.ends_with(end)
            }
            _ => opened == kept,
        };
        if !same {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_of_a_profile_is_expanded_as_nono_does_or_refused() {
        let machine = Machine::below(Path::new("/home/ada"), OsString::new());
        let expand = |text: &str| machine.expand(text, Path::new("/work"));
        for (text, path) in [
            ("~", "/home/ada"),
            ("~/notes", "/home/ada/notes"),
            ("$HOME/.zshrc", "/home/ada/.zshrc"),
            ("$XDG_CONFIG_HOME/x", "/home/ada/.config/x"),
            ("$NONO_CONFIG/profiles", "/home/ada/.config/nono/profiles"),
            ("$WORKDIR/target", "/work/target"),
            ("/a/./b//c/", "/a/b/c"),
        ] {
            assert_eq!(expand(text).unwrap(), Path::new(path), "{text}");
        }
        for text in ["notes", "~ada/x", "$HOME/../x", "$OTHER/x", "${HOME}/x", ""] {
            assert!(expand(text).unwrap_err().contains(text), "{text}");
        }
    }

    #[test]
    fn paths_touch_where_one_may_be_in_the_other() {
        let touch = |one: &str, other: &str| touch(Path::new(one), Path::new(other));
        assert!(touch("/a/b", "/a/b"));
        assert!(touch("/a", "/a/b"));
        assert!(touch("/a/b/c", "/a/b"));
        assert!(!touch("/a/bc", "/a/b"));
        assert!(touch("/", "/a"));
        assert!(touch("/a/b*", "/a/bc/d"));
        assert!(touch("/a/*/key", "/a/w1/key"));
        assert!(touch("/a/w1", "/a/*/key"));
        assert!(!touch("/b", "/a/*/key"));
        assert!(!touch("/a/w1/work", "/a/*/key"));
        assert!(!touch("/a/b*", "/a/c"));
        assert_eq!(touch("/a/B", "/a/b"), cfg!(target_os = "macos"));
    }
}
