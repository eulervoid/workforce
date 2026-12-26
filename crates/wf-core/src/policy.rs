//! The workforce policy: task defaults, review, recovery and merge. Stored verbatim as TOML in the log.

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::sync::LazyLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::name::{
    AgentName, CommandName, RecoveryLevelName, Requirement, ReviewLevelName, ReviewStepName,
};

mod unknown_keys;

pub use unknown_keys::UnknownKey;

pub const DEFAULT_POLICY_TOML: &str = include_str!("default_policy.toml");

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("invalid policy: {0}")]
    Parse(String),
    #[error(
        "`[types]` is gone: tasks have no types, and `[tasks]` sets their `review` and `recovery`"
    )]
    Types,
    #[error(
        "lanes are gone, so `{0}` is no key of a policy: which kinds of session an agent takes is \
         in its roles (`wf agent edit <agent> --role <role>`), and which tasks, in what they \
         require"
    )]
    Lanes(&'static str),
    #[error("{}", unknown_keys::message(.0))]
    UnknownKeys(Vec<UnknownKey>),
    #[error("review level `{0}` is defined twice")]
    DuplicateReviewLevel(ReviewLevelName),
    #[error("`default` is not a review level: it resets a task to the level of `[tasks]`")]
    ReservedReviewLevel,
    #[error("`[tasks]` names the unknown review level `{0}`")]
    UnknownReviewLevel(ReviewLevelName),
    #[error("recovery level `{0}` is defined twice")]
    DuplicateRecoveryLevel(RecoveryLevelName),
    #[error("`default` is not a recovery level name: it resets a task to the level of `[tasks]`")]
    ReservedRecoveryLevel,
    #[error("`[tasks]` names the unknown recovery level `{0}`")]
    UnknownRecoveryLevel(RecoveryLevelName),
    #[error("review level `{0}` has an entry without steps")]
    EmptyReviewEntry(ReviewLevelName),
    #[error(
        "review level `{level}` has two steps {} in one entry that differ; steps of one entry with \
         the same name, or both without, are the same step",
        .name.as_ref().map_or("without a name".to_string(), |name| format!("named `{name}`"))
    )]
    ConflictingReviewSteps {
        level: ReviewLevelName,
        name: Option<ReviewStepName>,
    },
    #[error("the check `{0}` is defined twice")]
    DuplicateCheck(CommandName),
    #[error("the check `{0}` runs nothing: `run` names the program and its arguments")]
    EmptyCheck(CommandName),
    #[error(
        "`[claims] lease` is {}, shorter than {}: devices announce themselves every minute, and \
         two lost announcements must not give their claims away",
        humantime_serde::re::humantime::format_duration(*.0),
        humantime_serde::re::humantime::format_duration(ClaimsConfig::MIN_LEASE)
    )]
    LeaseTooShort(Duration),
}

/// What every task has unless it names its own: `[tasks]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskConfig {
    pub review: ReviewLevelName,
    pub recovery: RecoveryLevelName,
}

impl Default for TaskConfig {
    fn default() -> Self {
        let name = "a built-in name is valid";
        TaskConfig {
            review: ReviewLevelName::new("manual").expect(name),
            recovery: RecoveryLevelName::new("standard").expect(name),
        }
    }
}

/// Whose commits the history shows: `[commits]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommitsConfig {
    pub attribution: AttributionConfig,
}

/// The name on the commits of agents and of the daemon: `[commits] attribution`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionConfig {
    /// Agents commit as `@principal/agent`.
    #[default]
    Agent,
    /// Every commit has the name and email of the git config, and no commit message names an
    /// agent.
    Principal,
}

/// What the target gets of approved work: `[merge] landing`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandingConfig {
    /// A merge commit, with the agent's commits behind it.
    #[default]
    Merge,
    /// The agent's commits, on the target's own line.
    Commits,
    /// One commit, with a message the agent gives as it submits.
    Squash,
}

/// Whether the history names the task of a change: `[merge] task_reference`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskReferenceConfig {
    /// In the subject of a merge commit and the trailer of a squashed one. Commits that land as
    /// they are name no task.
    #[default]
    Included,
    /// Not at all.
    Omitted,
    /// In a trailer, whatever lands, and never in a subject.
    Trailer,
}

/// How reviewed work gets into the target branch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeMode {
    /// A device of the workforce merges in `<wf>/git`, after the checks pass on the merge.
    #[default]
    Local,
    /// A device of the workforce opens a pull request on the origin, which decides the merge.
    Origin {
        repository: RemoteUrl,
        /// Whether wf turns on the origin's auto-merge for the pull requests it opens.
        auto_merge: bool,
    },
}

/// A repository as git reaches it: a URL (`https://github.com/owner/repo.git`) or the scp-like
/// form (`git@github.com:owner/repo.git`). The latter is not a URL, so `url::Url` would refuse what
/// GitHub offers first for SSH. It is checked as far as git would misread it: not empty, no
/// whitespace, and no leading `-`, which `git push` and `gh` would take for an option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RemoteUrl(String);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RemoteUrlError {
    #[error("the repository of the origin must not be empty")]
    Empty,
    #[error("the repository of the origin `{0}` has whitespace in it")]
    Whitespace(String),
    #[error(
        "the repository of the origin `{0}` starts with `-`, which git would take for an option"
    )]
    LeadingDash(String),
}

impl RemoteUrl {
    pub fn new(url: impl Into<String>) -> Result<Self, RemoteUrlError> {
        let url = url.into();
        if url.is_empty() {
            return Err(RemoteUrlError::Empty);
        }
        if url.chars().any(char::is_whitespace) {
            return Err(RemoteUrlError::Whitespace(url));
        }
        if url.starts_with('-') {
            return Err(RemoteUrlError::LeadingDash(url));
        }
        Ok(Self(url))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RemoteUrl {
    type Error = RemoteUrlError;

    fn try_from(url: String) -> Result<Self, RemoteUrlError> {
        Self::new(url)
    }
}

impl From<RemoteUrl> for String {
    fn from(url: RemoteUrl) -> String {
        url.0
    }
}

impl std::fmt::Display for RemoteUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A local branch as git names it, such as `main` or `release/2.0`: what `git check-ref-format
/// --branch` accepts. The target is given to `git` and `gh` as an argument, so a name such as
/// `--force` would be read as an option, and one git refuses would fail every merge.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BranchName(String);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BranchNameError {
    #[error("a branch name must not be empty")]
    Empty,
    #[error("`{0}` is no branch name: it starts with `-`, which git would take for an option")]
    LeadingDash(String),
    #[error("`{name}` is no branch name: {reason}")]
    Invalid { name: String, reason: String },
}

impl BranchName {
    pub fn new(name: impl Into<String>) -> Result<Self, BranchNameError> {
        let name = name.into();
        if name.is_empty() {
            return Err(BranchNameError::Empty);
        }
        if name.starts_with('-') {
            return Err(BranchNameError::LeadingDash(name));
        }
        let full = format!("refs/heads/{name}");
        if let Err(error) = gix_validate::reference::branch_name(full.as_str().into()) {
            let reason = error.to_string().replacen("Reference name", "it", 1);
            return Err(BranchNameError::Invalid { name, reason });
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for BranchName {
    type Error = BranchNameError;

    fn try_from(name: String) -> Result<Self, BranchNameError> {
        Self::new(name)
    }
}

impl From<BranchName> for String {
    fn from(name: BranchName) -> String {
        name.0
    }
}

impl std::fmt::Display for BranchName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// `[merge]`. A policy writes the mode as `mode = "local"` or `mode = "origin"`, with what only
/// `origin` has (`repository`, `auto_merge`) beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeConfig {
    pub mode: MergeMode,
    /// The branch approved work is merged into.
    pub target: BranchName,
    /// What the target gets of approved work.
    pub landing: LandingConfig,
    /// Whether the history names the task.
    pub task_reference: TaskReferenceConfig,
    /// What has to pass on the merge result: at submission in both modes, and before the target
    /// moves in `local`. In this order.
    pub checks: Vec<CheckConfig>,
    /// What the hardware of a device must offer for it to make merges, as its checks run there
    /// in `local`, or as it holds the credentials for the origin in `origin`.
    pub requires: Vec<Requirement>,
}

impl MergeConfig {
    fn default_target() -> BranchName {
        BranchName::new("main").expect("`main` is a branch name")
    }
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            mode: MergeMode::default(),
            target: Self::default_target(),
            landing: LandingConfig::default(),
            task_reference: TaskReferenceConfig::default(),
            checks: Vec::new(),
            requires: Vec::new(),
        }
    }
}

/// How a policy writes `[merge]`: the mode as a word, with the keys of `origin` beside it, which
/// only that mode may have; postcard, which carries the policy between the daemon and the CLI,
/// has the plain form.
mod merge_config {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{
        BranchName, CheckConfig, LandingConfig, MergeConfig, MergeMode, RemoteUrl,
        TaskReferenceConfig,
    };
    use crate::name::Requirement;

    #[derive(Serialize, Deserialize)]
    struct Binary {
        mode: MergeMode,
        target: BranchName,
        landing: LandingConfig,
        task_reference: TaskReferenceConfig,
        checks: Vec<CheckConfig>,
        requires: Vec<Requirement>,
    }

    #[derive(Clone, Copy, Default, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum ModeWord {
        #[default]
        Local,
        Origin,
    }

    #[derive(Serialize, Deserialize)]
    struct Written {
        #[serde(default)]
        mode: ModeWord,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository: Option<RemoteUrl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_merge: Option<bool>,
        #[serde(default = "MergeConfig::default_target")]
        target: BranchName,
        #[serde(default)]
        landing: LandingConfig,
        #[serde(default)]
        task_reference: TaskReferenceConfig,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requires: Vec<Requirement>,
        #[serde(rename = "check", default, skip_serializing_if = "Vec::is_empty")]
        checks: Vec<CheckConfig>,
    }

    impl Serialize for MergeConfig {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let MergeConfig {
                mode,
                target,
                landing,
                task_reference,
                checks,
                requires,
            } = self.clone();
            if !serializer.is_human_readable() {
                return Binary {
                    mode,
                    target,
                    landing,
                    task_reference,
                    checks,
                    requires,
                }
                .serialize(serializer);
            }
            let (mode, repository, auto_merge) = match mode {
                MergeMode::Local => (ModeWord::Local, None, None),
                MergeMode::Origin {
                    repository,
                    auto_merge,
                } => (ModeWord::Origin, Some(repository), Some(auto_merge)),
            };
            Written {
                mode,
                repository,
                auto_merge,
                target,
                landing,
                task_reference,
                requires,
                checks,
            }
            .serialize(serializer)
        }
    }

    impl<'de> Deserialize<'de> for MergeConfig {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            use serde::de::Error;

            if !deserializer.is_human_readable() {
                let Binary {
                    mode,
                    target,
                    landing,
                    task_reference,
                    checks,
                    requires,
                } = Binary::deserialize(deserializer)?;
                return Ok(MergeConfig {
                    mode,
                    target,
                    landing,
                    task_reference,
                    checks,
                    requires,
                });
            }
            let Written {
                mode,
                repository,
                auto_merge,
                target,
                landing,
                task_reference,
                requires,
                checks,
            } = Written::deserialize(deserializer)?;
            let mode = match (mode, repository) {
                (ModeWord::Local, None) if auto_merge.is_none() => MergeMode::Local,
                (ModeWord::Local, _) => {
                    return Err(D::Error::custom(
                        "`repository` and `auto_merge` are for `mode = \"origin\"`",
                    ));
                }
                (ModeWord::Origin, Some(repository)) => MergeMode::Origin {
                    repository,
                    auto_merge: auto_merge.unwrap_or(false),
                },
                (ModeWord::Origin, None) => {
                    return Err(D::Error::custom(
                        "`mode = \"origin\"` needs the `repository` of the origin, such as \
                         `git@github.com:owner/repo.git`",
                    ));
                }
            };
            Ok(MergeConfig {
                mode,
                target,
                landing,
                task_reference,
                checks,
                requires,
            })
        }
    }
}

/// How claims outlive the devices that hold them: `[claims]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimsConfig {
    /// A device not heard from for this long, such as `"3m"`, is gone, and what its sessions claim
    /// can be taken over.
    #[serde(default = "ClaimsConfig::default_lease", with = "humantime_serde")]
    pub lease: Duration,
}

impl ClaimsConfig {
    /// Three announcements a minute apart, so that two lost ones do not give a claim away.
    pub const MIN_LEASE: Duration = Duration::from_secs(3 * 60);

    fn default_lease() -> Duration {
        Self::MIN_LEASE
    }
}

impl Default for ClaimsConfig {
    fn default() -> Self {
        Self {
            lease: Self::default_lease(),
        }
    }
}

/// A command that must pass on the merge result before work lands: `[[merge.check]]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckConfig {
    /// What the check is called where its result is shown, such as `clippy`. Unique.
    pub name: CommandName,
    /// The program and its arguments, run without a shell.
    pub run: Vec<String>,
    /// How long it may run before it is stopped, such as `"20m"`. A machine may allow less.
    #[serde(default = "CheckConfig::default_timeout", with = "humantime_serde")]
    pub timeout: Duration,
}

impl CheckConfig {
    fn default_timeout() -> Duration {
        Duration::from_secs(30 * 60)
    }
}

/// One step of a review level: an agent chosen by capabilities, or the principal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewStep {
    Agent {
        /// Tells the step from the others that run at once. Verdicts count for the step of their
        /// review session's name.
        name: Option<ReviewStepName>,
        requires: BTreeSet<Requirement>,
        /// What this reviewer looks at, beside the instructions of the agent itself. They live in
        /// the signed policy: a file of the repository could be changed by the reviewed work.
        instructions: Option<String>,
    },
    Principal,
}

/// A named sequence of review entries, each a list of steps that run at once and must all
/// approve before the next entry. Levels are listed from least to most strict. A level without
/// entries needs no review. In policy text an entry of one step may be written as the step alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewLevelConfig {
    pub name: ReviewLevelName,
    #[serde(deserialize_with = "review_steps::deserialize")]
    pub steps: Vec<Vec<ReviewStep>>,
    /// How many rounds of changes requested by agent reviews send an item back to work before
    /// the principal decides; without it, every round does.
    #[serde(default)]
    pub max_rounds: Option<NonZeroU32>,
}

/// How a policy writes review steps: an agent step as a table, the principal as `"principal"`;
/// postcard, which carries the policy between the daemon and the CLI, has the plain form of the
/// enum.
mod review_steps {
    use std::collections::BTreeSet;

    use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
    use serde::de::{self, MapAccess, SeqAccess, Visitor};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::ReviewStep;
    use crate::name::{Requirement, ReviewStepName};

    #[derive(Serialize, Deserialize)]
    enum Binary {
        Agent {
            name: Option<ReviewStepName>,
            requires: BTreeSet<Requirement>,
            instructions: Option<String>,
        },
        Principal,
    }

    #[derive(Serialize, Deserialize)]
    struct AgentStep {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<ReviewStepName>,
        requires: BTreeSet<Requirement>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    }

    /// The keys of an agent step, for naming the one an unknown key may have meant.
    pub(super) fn agent_step_keys() -> &'static [&'static str] {
        super::unknown_keys::fields_of::<AgentStep>()
    }

    /// A step as a policy writes it: `"principal"`, or an agent step as a table. A visitor rather
    /// than an untagged enum, so that keys the step does not know are seen as such, by the
    /// caller of [`Policy::parse`], instead of every form failing to match.
    struct WrittenStep;

    impl<'de> Visitor<'de> for WrittenStep {
        type Value = ReviewStep;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter
                .write_str("`\"principal\"` or an agent step such as `{ requires = [\"review\"] }`")
        }

        fn visit_str<E: de::Error>(self, word: &str) -> Result<ReviewStep, E> {
            match word {
                "principal" => Ok(ReviewStep::Principal),
                other => Err(E::invalid_value(de::Unexpected::Str(other), &self)),
            }
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<ReviewStep, A::Error> {
            let AgentStep {
                name,
                requires,
                instructions,
            } = AgentStep::deserialize(MapAccessDeserializer::new(map))?;
            Ok(ReviewStep::Agent {
                name,
                requires,
                instructions,
            })
        }
    }

    /// An entry as a policy writes it: a list of steps that run at once, or one step alone.
    struct WrittenEntry;

    impl<'de> Visitor<'de> for WrittenEntry {
        type Value = Vec<ReviewStep>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a review step, or a list of steps that run at once")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, steps: A) -> Result<Vec<ReviewStep>, A::Error> {
            Vec::deserialize(SeqAccessDeserializer::new(steps))
        }

        fn visit_str<E: de::Error>(self, word: &str) -> Result<Vec<ReviewStep>, E> {
            WrittenStep.visit_str(word).map(|step| vec![step])
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Vec<ReviewStep>, A::Error> {
            WrittenStep.visit_map(map).map(|step| vec![step])
        }
    }

    struct Entry(Vec<ReviewStep>);

    impl<'de> Deserialize<'de> for Entry {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(WrittenEntry).map(Entry)
        }
    }

    impl Serialize for ReviewStep {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            if !serializer.is_human_readable() {
                return match self.clone() {
                    ReviewStep::Agent {
                        name,
                        requires,
                        instructions,
                    } => Binary::Agent {
                        name,
                        requires,
                        instructions,
                    },
                    ReviewStep::Principal => Binary::Principal,
                }
                .serialize(serializer);
            }
            match self {
                ReviewStep::Agent {
                    name,
                    requires,
                    instructions,
                } => AgentStep {
                    name: name.clone(),
                    requires: requires.clone(),
                    instructions: instructions.clone(),
                }
                .serialize(serializer),
                ReviewStep::Principal => serializer.serialize_str("principal"),
            }
        }
    }

    impl<'de> Deserialize<'de> for ReviewStep {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            if !deserializer.is_human_readable() {
                return Ok(match Binary::deserialize(deserializer)? {
                    Binary::Agent {
                        name,
                        requires,
                        instructions,
                    } => ReviewStep::Agent {
                        name,
                        requires,
                        instructions,
                    },
                    Binary::Principal => ReviewStep::Principal,
                });
            }
            deserializer.deserialize_any(WrittenStep)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Vec<ReviewStep>>, D::Error> {
        if !deserializer.is_human_readable() {
            return Vec::deserialize(deserializer);
        }
        let entries = Vec::<Entry>::deserialize(deserializer)?;
        Ok(entries.into_iter().map(|Entry(steps)| steps).collect())
    }
}

/// One step of a recovery level, taken when a session ends without finishing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStep {
    /// The item may be started again, by any agent that can take it.
    Retry,
    /// An agent with these capabilities says what went wrong, in a diagnose session, before the
    /// next step. Only work is diagnosed: for reviews and supervision this step retries.
    Agent { requires: BTreeSet<Requirement> },
    /// The item waits for the principal.
    Principal,
}

/// A named sequence of recovery steps: the first is taken after the first unsuccessful attempt,
/// the second after the next, and so on. After the last step the principal decides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryLevelConfig {
    pub name: RecoveryLevelName,
    pub steps: Vec<RecoveryStep>,
}

/// Keys this version does not know are kept in the stored text but not read: see
/// [`Policy::parse`] and [`Policy::parse_to_set`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// The agent `wf session start` uses when none is given.
    #[serde(default)]
    pub default_agent: Option<AgentName>,
    #[serde(default)]
    pub tasks: TaskConfig,
    #[serde(default)]
    pub commits: CommitsConfig,
    #[serde(default)]
    pub merge: MergeConfig,
    #[serde(default)]
    pub claims: ClaimsConfig,
    /// Ordered from least to most strict: the position is what lowering and raising mean.
    #[serde(default)]
    pub review: Vec<ReviewLevelConfig>,
    #[serde(default)]
    pub recovery: Vec<RecoveryLevelConfig>,
}

static DEFAULT_POLICY: LazyLock<Policy> = LazyLock::new(|| {
    toml::from_str(DEFAULT_POLICY_TOML).expect("the bundled default policy is valid TOML")
});

impl Policy {
    pub fn default_policy() -> &'static Policy {
        &DEFAULT_POLICY
    }

    /// Parses and validates policy text as the log holds it. Keys this version does not know are
    /// left alone, as a newer version may set them: [`Policy::unknown_keys`] names them.
    pub fn parse(source: &str) -> Result<Policy, PolicyError> {
        Self::parse_with_unknown_keys(source).map(|(policy, _)| policy)
    }

    /// Parses and validates policy text that is about to be set. A key this version does not
    /// know is refused, as it is likelier a typo than a key of a newer version.
    pub fn parse_to_set(source: &str) -> Result<Policy, PolicyError> {
        let (policy, unknown) = Self::parse_with_unknown_keys(source)?;
        if !unknown.is_empty() {
            return Err(PolicyError::UnknownKeys(unknown));
        }
        Ok(policy)
    }

    /// The keys of valid policy text that this version does not read.
    pub fn unknown_keys(source: &str) -> Result<Vec<UnknownKey>, PolicyError> {
        Self::parse_with_unknown_keys(source).map(|(_, unknown)| unknown)
    }

    fn parse_with_unknown_keys(source: &str) -> Result<(Policy, Vec<UnknownKey>), PolicyError> {
        let (policy, unknown): (Policy, _) = unknown_keys::deserialize(source)
            .map_err(|error| PolicyError::Parse(error.to_string()))?;
        if unknown.iter().any(|key| key.path() == "types") {
            return Err(PolicyError::Types);
        }
        for key in ["lanes", "tasks.lane"] {
            if unknown.iter().any(|unknown| unknown.path() == key) {
                return Err(PolicyError::Lanes(key));
            }
        }
        policy.validate()?;
        Ok((policy, unknown))
    }

    pub fn review_level(&self, name: &ReviewLevelName) -> Option<&ReviewLevelConfig> {
        self.review.iter().find(|level| &level.name == name)
    }

    pub fn recovery_level(&self, name: &RecoveryLevelName) -> Option<&RecoveryLevelConfig> {
        self.recovery.iter().find(|level| &level.name == name)
    }

    /// How strict a level is: its position in the list.
    pub fn review_rank(&self, name: &ReviewLevelName) -> Option<usize> {
        self.review.iter().position(|level| &level.name == name)
    }

    fn validate(&self) -> Result<(), PolicyError> {
        let mut levels = BTreeSet::new();
        for level in &self.review {
            if !levels.insert(&level.name) {
                return Err(PolicyError::DuplicateReviewLevel(level.name.clone()));
            }
            if level.name.as_str() == "default" {
                return Err(PolicyError::ReservedReviewLevel);
            }
            for entry in &level.steps {
                if entry.is_empty() {
                    return Err(PolicyError::EmptyReviewEntry(level.name.clone()));
                }
                // So that it never matters which of them a verdict counts for.
                for (index, step) in entry.iter().enumerate() {
                    let ReviewStep::Agent { name, .. } = step else {
                        continue;
                    };
                    let conflicts = entry[..index].iter().any(|earlier| {
                        matches!(earlier, ReviewStep::Agent { name: other, .. } if other == name)
                            && earlier != step
                    });
                    if conflicts {
                        return Err(PolicyError::ConflictingReviewSteps {
                            level: level.name.clone(),
                            name: name.clone(),
                        });
                    }
                }
            }
        }
        let mut recovery_levels = BTreeSet::new();
        for level in &self.recovery {
            if !recovery_levels.insert(&level.name) {
                return Err(PolicyError::DuplicateRecoveryLevel(level.name.clone()));
            }
            if level.name.as_str() == "default" {
                return Err(PolicyError::ReservedRecoveryLevel);
            }
        }
        let mut checks = BTreeSet::new();
        for check in &self.merge.checks {
            if !checks.insert(&check.name) {
                return Err(PolicyError::DuplicateCheck(check.name.clone()));
            }
            if check.run.is_empty() {
                return Err(PolicyError::EmptyCheck(check.name.clone()));
            }
        }
        if self.claims.lease < ClaimsConfig::MIN_LEASE {
            return Err(PolicyError::LeaseTooShort(self.claims.lease));
        }
        if self.review_level(&self.tasks.review).is_none() {
            return Err(PolicyError::UnknownReviewLevel(self.tasks.review.clone()));
        }
        if self.recovery_level(&self.tasks.recovery).is_none() {
            return Err(PolicyError::UnknownRecoveryLevel(
                self.tasks.recovery.clone(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `example` written over `policy`, as the guides mean their parts of a policy: its tables
    /// go into the tables of the same name, and an entry of `[[review]]` or `[[recovery]]` takes
    /// the place of the level of its name.
    fn overlay(policy: &mut toml::Table, example: toml::Table) {
        for (key, value) in example {
            match (policy.get_mut(&key), value) {
                (Some(toml::Value::Table(table)), toml::Value::Table(part)) => overlay(table, part),
                (Some(toml::Value::Array(levels)), toml::Value::Array(parts)) => {
                    for part in parts {
                        let name = part.get("name").cloned();
                        match levels
                            .iter_mut()
                            .find(|level| name.is_some() && level.get("name") == name.as_ref())
                        {
                            Some(level) => *level = part,
                            None => levels.push(part),
                        }
                    }
                }
                (_, value) => {
                    policy.insert(key, value);
                }
            }
        }
    }

    #[test]
    fn every_example_of_the_guides_is_part_of_a_policy() {
        let guides = [
            ("policy.md", include_str!("../../../docs/guide/policy.md")),
            ("origin.md", include_str!("../../../docs/guide/origin.md")),
            (
                "without-a-trace.md",
                include_str!("../../../docs/guide/without-a-trace.md"),
            ),
        ];
        let mut parsed = 0;
        for (name, guide) in guides {
            for (line, text) in crate::testing::toml_examples(guide) {
                let example: toml::Table = toml::from_str(&text)
                    .unwrap_or_else(|error| panic!("{name}:{line} is not TOML: {error}"));
                let mut policy: toml::Table = toml::from_str(DEFAULT_POLICY_TOML).unwrap();
                overlay(&mut policy, example);
                if let Err(error) = Policy::parse(&toml::to_string(&policy).unwrap()) {
                    panic!("the example at {name}:{line} is refused: {error}");
                }
                parsed += 1;
            }
        }
        assert!(parsed >= 8, "the examples are found: {parsed}");
    }

    #[test]
    fn default_policy_is_valid() {
        let policy = Policy::parse(DEFAULT_POLICY_TOML).unwrap();
        assert_eq!(&policy, Policy::default_policy());
        assert_eq!(policy.tasks, TaskConfig::default());
    }

    #[test]
    fn what_the_history_shows_is_as_ever_unless_the_policy_says_otherwise() {
        let policy = Policy::default_policy();
        assert_eq!(policy.commits.attribution, AttributionConfig::Agent);
        assert_eq!(policy.merge.landing, LandingConfig::Merge);
        assert_eq!(policy.merge.task_reference, TaskReferenceConfig::Included);
    }

    #[test]
    fn every_combination_of_what_the_history_shows_is_read_and_carried_between_devices() {
        for (attribution, attributed) in [
            ("agent", AttributionConfig::Agent),
            ("principal", AttributionConfig::Principal),
        ] {
            for (landing, landed) in [
                ("merge", LandingConfig::Merge),
                ("commits", LandingConfig::Commits),
                ("squash", LandingConfig::Squash),
            ] {
                for (reference, referenced) in [
                    ("included", TaskReferenceConfig::Included),
                    ("omitted", TaskReferenceConfig::Omitted),
                    ("trailer", TaskReferenceConfig::Trailer),
                ] {
                    let source = DEFAULT_POLICY_TOML.replace(
                        "[merge]\n",
                        &format!(
                            "[commits]\nattribution = \"{attribution}\"\n\n[merge]\n\
                             landing = \"{landing}\"\ntask_reference = \"{reference}\"\n"
                        ),
                    );
                    let policy = Policy::parse_to_set(&source).unwrap();
                    assert_eq!(policy.commits.attribution, attributed);
                    assert_eq!(policy.merge.landing, landed);
                    assert_eq!(policy.merge.task_reference, referenced);
                    let carried = postcard::to_stdvec(&policy).unwrap();
                    assert_eq!(postcard::from_bytes::<Policy>(&carried).unwrap(), policy);
                    let written = toml::to_string(&policy).unwrap();
                    assert_eq!(Policy::parse_to_set(&written).unwrap(), policy);
                }
            }
        }
    }

    #[test]
    fn a_word_that_is_no_way_to_land_work_is_refused() {
        let source = DEFAULT_POLICY_TOML.replace("[merge]\n", "[merge]\nlanding = \"rebase\"\n");
        let error = Policy::parse_to_set(&source).unwrap_err().to_string();
        assert!(
            error.contains("rebase") && error.contains("squash"),
            "{error}"
        );
    }

    #[test]
    fn tasks_take_the_defaults_without_a_tasks_table() {
        let source = DEFAULT_POLICY_TOML.replace(
            "[tasks]\nreview = \"manual\"\nrecovery = \"standard\"\n",
            "",
        );
        assert_ne!(source, DEFAULT_POLICY_TOML);
        assert_eq!(&Policy::parse(&source).unwrap(), Policy::default_policy());
    }

    /// The key each policy misspells, and the one it is reported with.
    fn misspelled() -> Vec<(String, &'static str, Option<&'static str>)> {
        let replace = |from: &str, to: &str| {
            let source = DEFAULT_POLICY_TOML.replacen(from, to, 1);
            assert_ne!(source, DEFAULT_POLICY_TOML, "{from}");
            source
        };
        vec![
            (
                with_custom("[claim]\nlease = \"5m\"\n"),
                "claim",
                Some("claims"),
            ),
            (
                with_custom("[[reviews]]\nname = \"x\"\nsteps = []\n"),
                "reviews",
                Some("review"),
            ),
            (
                with_custom("[merg]\nmode = \"local\"\n"),
                "merg",
                Some("merge"),
            ),
            (
                replace("target = \"main\"", "target = \"main\"\ntarget_ = \"x\""),
                "merge.target_",
                Some("target"),
            ),
            (
                replace("name = \"light\"\n", "name = \"light\"\nmax_round = 2\n"),
                "review[1].max_round",
                Some("max_rounds"),
            ),
            (
                replace(
                    "[{ requires = [\"review\"] }]",
                    "[{ requires = [\"review\"], nme = \"a\" }]",
                ),
                "review[1].steps[0].nme",
                Some("name"),
            ),
            (
                replace(
                    "steps = [{ requires = [\"review\", \"strong-model\"] }, \"principal\"]",
                    "steps = [[{ requires = [\"review\"], instruction = \"\" }], \"principal\"]",
                ),
                "review[3].steps[0][0].instruction",
                Some("instructions"),
            ),
            (
                replace("name = \"diagnose\"\n", "name = \"diagnose\"\nstep = []\n"),
                "recovery[2].step",
                Some("steps"),
            ),
            (
                with_custom(CHECKS).replace("timeout = \"20m\"", "timout = \"20m\""),
                "merge.check[1].timout",
                Some("timeout"),
            ),
        ]
    }

    #[test]
    fn setting_a_policy_refuses_an_unknown_key_naming_the_closest_known_one() {
        for (source, path, closest) in misspelled() {
            let Err(PolicyError::UnknownKeys(keys)) = Policy::parse_to_set(&source) else {
                panic!("{path} is not refused");
            };
            let found: Vec<(&str, Option<&str>)> =
                keys.iter().map(|key| (key.path(), key.closest())).collect();
            assert_eq!(found, [(path, closest)]);
        }
    }

    #[test]
    fn a_policy_of_the_log_is_read_with_its_unknown_keys() {
        for (source, path, _) in misspelled() {
            assert!(Policy::parse(&source).is_ok(), "{path}");
            let unknown = Policy::unknown_keys(&source).unwrap();
            assert_eq!(unknown.len(), 1, "{path}");
        }
    }

    #[test]
    fn an_unknown_key_is_reported_with_where_it_is_and_what_was_meant() {
        let message = |source: &str| Policy::parse_to_set(source).unwrap_err().to_string();
        assert_eq!(
            message(&with_custom("[claim]\nlease = \"5m\"\n")),
            "this version of wf does not know `claim`; did you mean `claims`?"
        );
        assert!(
            message(&with_custom("[assignment]\nmode = \"dispatch\"\n"))
                .contains("`assignment`; known there are `default_agent`, `tasks`"),
        );
    }

    #[test]
    fn types_are_refused() {
        let source = with_custom("[types.task]\ninitial = \"open\"\nstates = [\"open\"]\n");
        assert_eq!(Policy::parse(&source), Err(PolicyError::Types));
    }

    #[test]
    fn lanes_are_refused_with_what_replaces_them() {
        for (source, key) in [
            (with_custom("[lanes.default]\n"), "`lanes`"),
            (
                DEFAULT_POLICY_TOML.replace("[tasks]\n", "[tasks]\nlane = \"default\"\n"),
                "`tasks.lane`",
            ),
        ] {
            for refused in [Policy::parse(&source), Policy::parse_to_set(&source)] {
                let message = refused.unwrap_err().to_string();
                assert!(message.contains(key), "{message}");
                assert!(message.contains("wf agent edit <agent> --role <role>"));
            }
        }
    }

    #[test]
    fn stored_policies_with_assignment_still_parse() {
        let source = with_custom("[assignment]\nmode = \"dispatch\"\nlease = \"30m\"\n");
        assert_eq!(&Policy::parse(&source).unwrap(), Policy::default_policy());
        let unknown: Vec<String> = Policy::unknown_keys(&source)
            .unwrap()
            .iter()
            .map(|key| key.path().to_string())
            .collect();
        assert_eq!(unknown, ["assignment"]);
        assert!(matches!(
            Policy::parse_to_set(&source),
            Err(PolicyError::UnknownKeys(_))
        ));
    }

    #[test]
    fn rejects_garbage() {
        assert!(matches!(
            Policy::parse("review = 3"),
            Err(PolicyError::Parse(_))
        ));
    }

    fn with_custom(custom: &str) -> String {
        format!("{DEFAULT_POLICY_TOML}\n{custom}")
    }

    #[test]
    fn after_merge_commands_are_not_config_yet() {
        // `[[merge.after]]` and `[merge] after_device` are planned (SPEC section 10): until they
        // run, setting a policy that names them is refused rather than read as if they did.
        let after_device =
            DEFAULT_POLICY_TOML.replace("[merge]\n", "[merge]\nafter_device = \"server\"\n");
        assert_ne!(after_device, DEFAULT_POLICY_TOML);
        let after =
            with_custom("[[merge.after]]\nname = \"deploy\"\nrun = [\"make\", \"deploy\"]\n");
        for source in [after_device, after] {
            assert!(
                matches!(
                    Policy::parse_to_set(&source),
                    Err(PolicyError::UnknownKeys(_))
                ),
                "{source}"
            );
        }
    }

    fn with_merge(keys: &str) -> String {
        DEFAULT_POLICY_TOML.replace("[merge]\nmode = \"local\"\n", &format!("[merge]\n{keys}\n"))
    }

    #[test]
    fn origin_mode_names_the_repository_and_whether_to_turn_on_auto_merge() {
        let source = with_merge(
            "mode = \"origin\"\nrepository = \"git@github.com:owner/repo.git\"\n\
             auto_merge = true\nrequires = [\"github\"]",
        );
        assert_ne!(source, DEFAULT_POLICY_TOML);
        let policy = Policy::parse(&format!("{source}\n{CHECKS}")).unwrap();
        assert_eq!(
            policy.merge.mode,
            MergeMode::Origin {
                repository: RemoteUrl::new("git@github.com:owner/repo.git").unwrap(),
                auto_merge: true
            }
        );
        assert_eq!(policy.merge.target.as_str(), "main");
        assert_eq!(policy.merge.checks.len(), 2);
        assert_eq!(policy.merge.requires.len(), 1);
        let bytes = postcard::to_stdvec(&policy).unwrap();
        assert_eq!(postcard::from_bytes::<Policy>(&bytes).unwrap(), policy);

        let unsaid = Policy::parse(&with_merge(
            "mode = \"origin\"\nrepository = \"https://github.com/owner/repo.git\"",
        ))
        .unwrap();
        assert!(matches!(
            unsaid.merge.mode,
            MergeMode::Origin {
                auto_merge: false,
                ..
            }
        ));
    }

    #[test]
    fn a_merge_mode_with_the_keys_of_the_other_is_refused() {
        for (keys, says) in [
            ("mode = \"origin\"", "needs the `repository`"),
            (
                "mode = \"origin\"\nauto_merge = true",
                "needs the `repository`",
            ),
            (
                "mode = \"local\"\nrepository = \"git@github.com:owner/repo.git\"",
                "are for `mode = \"origin\"`",
            ),
            ("auto_merge = false", "are for `mode = \"origin\"`"),
            ("mode = \"origin\"\nrepository = \"\"", "must not be empty"),
            (
                "mode = \"origin\"\nrepository = \"--upload-pack=evil\"",
                "starts with `-`",
            ),
            (
                "mode = \"origin\"\nrepository = \"git@github.com: owner/repo\"",
                "has whitespace",
            ),
            ("mode = \"github\"", "unknown variant"),
        ] {
            let source = with_merge(keys);
            assert_ne!(source, DEFAULT_POLICY_TOML);
            let error = Policy::parse(&source).unwrap_err();
            assert!(
                matches!(&error, PolicyError::Parse(message) if message.contains(says)),
                "{keys}: {error}"
            );
        }
    }

    #[test]
    fn the_target_is_a_branch_name() {
        let target = |name: &str| {
            Policy::parse(
                &DEFAULT_POLICY_TOML.replace("target = \"main\"", &format!("target = {name:?}")),
            )
            .map(|policy| policy.merge.target.to_string())
        };
        assert_eq!(target("release/2.0"), Ok("release/2.0".to_string()));
        for refused in [
            "--force",
            "",
            "a..b",
            "with space",
            "ends.lock",
            "HEAD",
            "a/",
            "@{u}",
        ] {
            let Err(PolicyError::Parse(error)) = target(refused) else {
                panic!("`{refused}` is taken for a branch name");
            };
            assert!(error.contains("branch name"), "{refused}: {error}");
        }
    }

    #[test]
    fn merge_config_is_written_back_as_a_policy_writes_it() {
        let origin = Policy::parse(&with_merge(
            "mode = \"origin\"\nrepository = \"git@github.com:owner/repo.git\"",
        ))
        .unwrap();
        for merge in [MergeConfig::default(), origin.merge] {
            let text = toml::to_string(&merge).unwrap();
            assert_eq!(
                toml::from_str::<MergeConfig>(&text).unwrap(),
                merge,
                "{text}"
            );
        }
    }

    #[test]
    fn default_policy_has_ordered_review_levels() {
        let policy = Policy::default_policy();
        let names: Vec<_> = policy
            .review
            .iter()
            .map(|level| level.name.as_str())
            .collect();
        assert_eq!(names, ["none", "light", "standard", "critical", "manual"]);
        let critical = policy
            .review_level(&ReviewLevelName::new("critical").unwrap())
            .unwrap();
        let requires: BTreeSet<_> = ["review", "strong-model"]
            .into_iter()
            .map(|name| Requirement::new(name).unwrap())
            .collect();
        assert_eq!(
            critical.steps,
            [
                vec![ReviewStep::Agent {
                    name: None,
                    requires,
                    instructions: None
                }],
                vec![ReviewStep::Principal]
            ]
        );
        assert_eq!(policy.merge, MergeConfig::default());
        assert_eq!(policy.tasks.review, ReviewLevelName::new("manual").unwrap());
        assert_eq!(
            policy.review_rank(&ReviewLevelName::new("standard").unwrap()),
            Some(2)
        );
    }

    #[test]
    fn the_tasks_table_names_the_default_review_level() {
        let source = DEFAULT_POLICY_TOML.replace(
            "[tasks]\nreview = \"manual\"\n",
            "[tasks]\nreview = \"standard\"\n",
        );
        let policy = Policy::parse(&source).unwrap();
        assert_eq!(
            policy.tasks.review,
            ReviewLevelName::new("standard").unwrap()
        );
    }

    #[test]
    fn review_steps_written_the_old_way_are_refused() {
        for old in [
            DEFAULT_POLICY_TOML.replace(
                "name = \"manual\"\nsteps = [\"principal\"]",
                "name = \"manual\"\nsteps = [\"human\"]",
            ),
            DEFAULT_POLICY_TOML.replace(
                "steps = [{ requires = [\"review\"] }]",
                "steps = [{ agent = { requires = [\"review\"] } }]",
            ),
        ] {
            assert_ne!(old, DEFAULT_POLICY_TOML);
            assert!(matches!(Policy::parse(&old), Err(PolicyError::Parse(_))));
        }
    }

    #[test]
    fn a_review_entry_may_list_steps_that_run_at_once() {
        let source = with_custom(
            "[[review]]\nname = \"wide\"\nsteps = [[\n\
             { name = \"style\", requires = [\"review\"], instructions = \"Naming.\" },\n\
             { requires = [\"review\"] },\n], \"principal\"]\n",
        );
        let policy = Policy::parse(&source).unwrap();
        let wide = policy
            .review_level(&ReviewLevelName::new("wide").unwrap())
            .unwrap();
        assert_eq!(wide.steps.len(), 2);
        assert_eq!(wide.steps[0].len(), 2);
        assert!(matches!(
            &wide.steps[0][0],
            ReviewStep::Agent { name: Some(name), instructions: Some(text), .. }
                if name.as_str() == "style" && text == "Naming."
        ));
        let bytes = postcard::to_stdvec(wide).unwrap();
        assert_eq!(
            &postcard::from_bytes::<ReviewLevelConfig>(&bytes).unwrap(),
            wide
        );
    }

    #[test]
    fn a_review_level_may_limit_its_rounds_to_a_positive_number() {
        let limited = with_custom(
            "[[review]]\nname = \"bounded\"\nsteps = [{ requires = [\"review\"] }]\nmax_rounds = 3\n",
        );
        let policy = Policy::parse(&limited).unwrap();
        let bounded = policy
            .review_level(&ReviewLevelName::new("bounded").unwrap())
            .unwrap();
        assert_eq!(bounded.max_rounds, NonZeroU32::new(3));
        let bytes = postcard::to_stdvec(bounded).unwrap();
        assert_eq!(
            &postcard::from_bytes::<ReviewLevelConfig>(&bytes).unwrap(),
            bounded
        );
        let standard = policy
            .review_level(&ReviewLevelName::new("standard").unwrap())
            .unwrap();
        assert_eq!(standard.max_rounds, None);
        for rounds in ["0", "-1"] {
            let source = with_custom(&format!(
                "[[review]]\nname = \"bounded\"\nsteps = []\nmax_rounds = {rounds}\n"
            ));
            assert!(
                matches!(Policy::parse(&source), Err(PolicyError::Parse(_))),
                "max_rounds = {rounds}"
            );
        }
    }

    #[test]
    fn rejects_review_entries_that_do_not_hold_together() {
        let empty = with_custom("[[review]]\nname = \"empty\"\nsteps = [[]]\n");
        assert!(matches!(
            Policy::parse(&empty),
            Err(PolicyError::EmptyReviewEntry(_))
        ));
        let differing = with_custom(
            "[[review]]\nname = \"differing\"\nsteps = [[\n\
             { name = \"style\", requires = [\"review\"] },\n\
             { name = \"style\", requires = [\"gpu\"] },\n]]\n",
        );
        assert!(matches!(
            Policy::parse(&differing),
            Err(PolicyError::ConflictingReviewSteps { .. })
        ));
        let twins = with_custom(
            "[[review]]\nname = \"twins\"\nsteps = [[\n\
             { requires = [\"review\"] },\n{ requires = [\"review\"] },\n]]\n",
        );
        assert!(Policy::parse(&twins).is_ok());
    }

    #[test]
    fn default_policy_retries_tasks_twice_before_the_principal_decides() {
        let policy = Policy::default_policy();
        let standard = policy
            .recovery_level(&RecoveryLevelName::new("standard").unwrap())
            .unwrap();
        assert_eq!(
            standard.steps,
            [
                RecoveryStep::Retry,
                RecoveryStep::Retry,
                RecoveryStep::Principal
            ]
        );
        assert_eq!(
            policy.tasks.recovery,
            RecoveryLevelName::new("standard").unwrap()
        );
    }

    #[test]
    fn rejects_recovery_levels_that_do_not_hold_together() {
        let duplicate = with_custom("[[recovery]]\nname = \"none\"\nsteps = [\"retry\"]\n");
        assert_eq!(
            Policy::parse(&duplicate),
            Err(PolicyError::DuplicateRecoveryLevel(
                RecoveryLevelName::new("none").unwrap()
            ))
        );
        let reserved = with_custom("[[recovery]]\nname = \"default\"\nsteps = []\n");
        assert_eq!(
            Policy::parse(&reserved),
            Err(PolicyError::ReservedRecoveryLevel)
        );
        let unknown = DEFAULT_POLICY_TOML.replace(
            "review = \"manual\"\nrecovery = \"standard\"",
            "review = \"manual\"\nrecovery = \"ghost\"",
        );
        assert_eq!(
            Policy::parse(&unknown),
            Err(PolicyError::UnknownRecoveryLevel(
                RecoveryLevelName::new("ghost").unwrap()
            ))
        );
    }

    #[test]
    fn rejects_review_levels_that_do_not_hold_together() {
        let duplicate = with_custom("[[review]]\nname = \"light\"\nsteps = [\"principal\"]\n");
        assert_eq!(
            Policy::parse(&duplicate),
            Err(PolicyError::DuplicateReviewLevel(
                ReviewLevelName::new("light").unwrap()
            ))
        );
        let reserved = with_custom("[[review]]\nname = \"default\"\nsteps = []\n");
        assert_eq!(
            Policy::parse(&reserved),
            Err(PolicyError::ReservedReviewLevel)
        );
        let unknown = DEFAULT_POLICY_TOML.replace("review = \"manual\"\n", "review = \"ghost\"\n");
        assert_eq!(
            Policy::parse(&unknown),
            Err(PolicyError::UnknownReviewLevel(
                ReviewLevelName::new("ghost").unwrap()
            ))
        );
    }

    #[test]
    fn the_old_review_table_is_gone() {
        let old = with_custom("[review]\napprovals = 2\n");
        assert!(matches!(Policy::parse(&old), Err(PolicyError::Parse(_))));
    }

    #[test]
    fn postcard_round_trip() {
        let policy = Policy::default_policy();
        let bytes = postcard::to_stdvec(policy).unwrap();
        assert_eq!(&postcard::from_bytes::<Policy>(&bytes).unwrap(), policy);
    }

    const CHECKS: &str = "\
[[merge.check]]
name = \"fmt\"
run = [\"cargo\", \"fmt\", \"--check\"]

[[merge.check]]
name = \"test\"
run = [\"cargo\", \"test\"]
timeout = \"20m\"
";

    #[test]
    fn checks_are_listed_in_order_with_a_timeout_of_30_minutes_unless_given() {
        let policy = Policy::parse(&with_custom(CHECKS)).unwrap();
        let checks: Vec<_> = policy
            .merge
            .checks
            .iter()
            .map(|check| (check.name.as_str(), check.run.len(), check.timeout))
            .collect();
        assert_eq!(
            checks,
            [
                ("fmt", 3, Duration::from_secs(30 * 60)),
                ("test", 2, Duration::from_secs(20 * 60))
            ]
        );
        assert_eq!(policy.merge.target.as_str(), "main");
        let bytes = postcard::to_stdvec(&policy).unwrap();
        assert_eq!(postcard::from_bytes::<Policy>(&bytes).unwrap(), policy);
    }

    #[test]
    fn a_policy_that_repeats_the_name_of_a_check_is_refused() {
        let repeated = with_custom(&format!(
            "{CHECKS}\n[[merge.check]]\nname = \"fmt\"\nrun = [\"true\"]\n"
        ));
        assert_eq!(
            Policy::parse(&repeated),
            Err(PolicyError::DuplicateCheck(
                CommandName::new("fmt").unwrap()
            ))
        );
    }

    #[test]
    fn a_check_that_runs_nothing_is_refused() {
        let empty = with_custom("[[merge.check]]\nname = \"nothing\"\nrun = []\n");
        assert_eq!(
            Policy::parse(&empty),
            Err(PolicyError::EmptyCheck(
                CommandName::new("nothing").unwrap()
            ))
        );
    }

    fn with_lease(lease: &str) -> String {
        with_custom(&format!("[claims]\n{lease}\n"))
    }

    #[test]
    fn a_claim_lasts_three_minutes_after_its_device_went_silent_unless_the_policy_says_longer() {
        let three_minutes = Duration::from_secs(3 * 60);
        assert_eq!(Policy::default_policy().claims.lease, three_minutes);
        let unsaid = Policy::parse(&with_lease("")).unwrap();
        assert_eq!(unsaid.claims.lease, three_minutes);
        let longer = Policy::parse(&with_lease("lease = \"10m\"")).unwrap();
        assert_eq!(longer.claims.lease, Duration::from_secs(10 * 60));
        let bytes = postcard::to_stdvec(&longer).unwrap();
        assert_eq!(postcard::from_bytes::<Policy>(&bytes).unwrap(), longer);
    }

    #[test]
    fn a_lease_two_lost_announcements_would_end_is_refused() {
        let error = Policy::parse(&with_lease("lease = \"2m 59s\"")).unwrap_err();
        assert_eq!(
            error,
            PolicyError::LeaseTooShort(Duration::from_secs(2 * 60 + 59))
        );
        assert!(
            error.to_string().contains("is 2m 59s, shorter than 3m"),
            "{error}"
        );
        assert!(matches!(
            Policy::parse(&with_lease("lease = \"soon\"")),
            Err(PolicyError::Parse(_))
        ));
        assert!(matches!(
            Policy::parse_to_set(&with_lease("lease = \"3m\"\nrenew = \"1m\"")),
            Err(PolicyError::UnknownKeys(_))
        ));
    }
}
