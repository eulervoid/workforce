//! The markdown drafts of agents that `wf agent add` and `wf agent edit` and the dashboard open in
//! `$EDITOR`: TOML front matter, as in [`crate::draft`], then the instructions of the agent.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, anyhow};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use wf_core::autonomy::{Autonomy, PermissionMode, StartMode};
use wf_core::event::AgentDefined;
use wf_core::name::{AgentName, HarnessName, Requirement};
use wf_core::remedy::Remedy;
use wf_core::session::{AgentRole, AgentRoles};
use wf_core::state::AgentDefinition;
use wf_harness::KnownHarness;

use crate::draft::{FENCE, split};
use crate::report::advised;

/// The fields of an agent as written, not yet checked: [`AgentDraft::edits`] checks those that
/// were changed, [`NewAgentDraft::defined`] all of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentDraft {
    /// Empty in the draft of a new agent until one is named.
    pub harness: String,
    pub model: Option<String>,
    pub capabilities: Vec<Requirement>,
    pub roles: AgentRoles,
    pub autonomy: Autonomy,
    pub instructions: Option<String>,
}

/// The draft of an agent that does not exist yet, so it also names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgentDraft {
    pub name: AgentName,
    pub draft: AgentDraft,
}

/// What a draft changed of an agent, field by field; `None` for a field left as it was.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AgentEdits {
    harness: Option<HarnessName>,
    model: Option<Option<String>>,
    capabilities: Option<Vec<Requirement>>,
    roles: Option<AgentRoles>,
    start: Option<StartMode>,
    permissions: Option<PermissionMode>,
    nudges: Option<u32>,
    park_timeout: Option<Duration>,
    background_limit: Option<Duration>,
    max_duration: Option<Option<Duration>>,
    instructions: Option<Option<String>>,
}

/// Everything in a draft except the instructions, which are the text after the front matter.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontMatter {
    /// Only for a new agent; that of an existing one cannot change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<AgentName>,
    harness: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    capabilities: Vec<Requirement>,
    roles: BTreeSet<AsText<AgentRole>>,
    start: AsText<StartMode>,
    permissions: AsText<PermissionMode>,
    nudges: u32,
    #[serde(with = "humantime_serde")]
    park_timeout: Duration,
    #[serde(with = "humantime_serde")]
    background_limit: Duration,
    #[serde(default, with = "humantime_serde")]
    max_duration: Option<Duration>,
}

/// A value written as the flags take it (`auto`), not as the events hold it (`Auto`).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct AsText<T>(T);

impl<T: Display> Serialize for AsText<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de, T: FromStr<Err: Display>> Deserialize<'de> for AsText<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map(AsText)
            .map_err(serde::de::Error::custom)
    }
}

impl AgentDraft {
    pub fn of(agent: &AgentDefinition) -> Self {
        Self {
            harness: agent.harness.to_string(),
            model: agent.model.clone(),
            capabilities: agent.capabilities.clone(),
            roles: agent.roles.clone(),
            autonomy: agent.autonomy.clone(),
            instructions: agent.instructions.clone(),
        }
    }

    pub fn to_markdown(&self) -> anyhow::Result<String> {
        self.render(None)
    }

    pub fn from_markdown(text: &str) -> anyhow::Result<Self> {
        let (name, draft) = Self::parse(text)?;
        if name.is_some() {
            return Err(advised(
                "the name of an agent cannot change",
                Remedy::new("take `name` out of the draft"),
            ));
        }
        Ok(draft)
    }

    /// What this draft changed of `opened`, the draft as it was before it was written in. Only
    /// what was changed has to be valid: a harness this machine cannot start stays as it is.
    pub fn edits(&self, opened: &AgentDraft) -> anyhow::Result<AgentEdits> {
        fn changed<T: PartialEq + Clone>(now: &T, opened: &T) -> Option<T> {
            (now != opened).then(|| now.clone())
        }
        let (now, before) = (&self.autonomy, &opened.autonomy);
        Ok(AgentEdits {
            harness: changed(&self.harness, &opened.harness)
                .map(|harness| startable(&harness))
                .transpose()?,
            model: changed(&self.model, &opened.model)
                .map(|model| model.map(named_model).transpose())
                .transpose()?,
            capabilities: changed(&self.capabilities, &opened.capabilities),
            roles: changed(&self.roles, &opened.roles),
            start: changed(&now.start, &before.start),
            permissions: changed(&now.permissions, &before.permissions),
            nudges: changed(&now.nudges, &before.nudges),
            park_timeout: changed(&now.park_timeout, &before.park_timeout),
            background_limit: changed(&now.background_limit, &before.background_limit),
            max_duration: changed(&now.max_duration, &before.max_duration)
                .map(|limit| limit.map(some_time).transpose())
                .transpose()?,
            instructions: changed(&self.instructions, &opened.instructions),
        })
    }

    /// TOML has no null, so unset fields appear as commented-out hints.
    fn render(&self, name: Option<&AgentName>) -> anyhow::Result<String> {
        let mut front_matter = toml::to_string(&FrontMatter {
            name: name.cloned(),
            harness: self.harness.clone(),
            model: self.model.clone(),
            capabilities: self.capabilities.clone(),
            roles: self.roles.iter().map(AsText).collect(),
            start: AsText(self.autonomy.start),
            permissions: AsText(self.autonomy.permissions),
            nudges: self.autonomy.nudges,
            park_timeout: self.autonomy.park_timeout,
            background_limit: self.autonomy.background_limit,
            max_duration: self.autonomy.max_duration,
        })?;
        if self.model.is_none() {
            front_matter.push_str(
                "# model = \"opus\"  # as `wf harness models` lists them, if not the harness's choice\n",
            );
        }
        if self.autonomy.max_duration.is_none() {
            front_matter.push_str("# max_duration = \"1h\"  # how long a session may run\n");
        }
        let harnesses = KnownHarness::ALL.map(KnownHarness::name).join(", ");
        front_matter.push_str(&format!(
            "# harness: {harnesses}\n\
             # roles: work, review, supervise, diagnose\n\
             # start: manual, auto; permissions: allow, ask, deny\n\
             # below the front matter: the instructions, which every brief starts with\n"
        ));
        Ok(format!(
            "{FENCE}\n{front_matter}{FENCE}\n\n{}\n",
            self.instructions.as_deref().unwrap_or_default().trim_end()
        ))
    }

    fn parse(text: &str) -> anyhow::Result<(Option<AgentName>, Self)> {
        let (front_matter, instructions) = split(text)?;
        let front_matter: FrontMatter =
            toml::from_str(&front_matter).context("invalid front matter")?;
        let roles: BTreeSet<AgentRole> =
            (front_matter.roles.into_iter().map(|role| role.0)).collect();
        let draft = Self {
            harness: front_matter.harness,
            model: front_matter.model,
            capabilities: front_matter.capabilities,
            roles: roles.try_into()?,
            autonomy: Autonomy {
                start: front_matter.start.0,
                nudges: front_matter.nudges,
                park_timeout: front_matter.park_timeout,
                background_limit: front_matter.background_limit,
                max_duration: front_matter.max_duration,
                permissions: front_matter.permissions.0,
            },
            instructions: written_instructions(&instructions),
        };
        Ok((front_matter.name, draft))
    }
}

impl NewAgentDraft {
    pub fn to_markdown(&self) -> anyhow::Result<String> {
        self.draft.render(Some(&self.name))
    }

    pub fn from_markdown(text: &str) -> anyhow::Result<Self> {
        let (name, draft) = AgentDraft::parse(text)?;
        let name = name.ok_or_else(|| {
            advised(
                "the new agent has no name",
                Remedy::new("give it one, such as `name = \"grace\"`"),
            )
        })?;
        Ok(Self { name, draft })
    }

    /// The agent the draft describes, once every field is valid.
    pub fn defined(self) -> anyhow::Result<AgentDefined> {
        let Self { name, draft } = self;
        Ok(AgentDefined {
            name,
            harness: startable(&draft.harness)?,
            model: draft.model.map(named_model).transpose()?,
            capabilities: draft.capabilities,
            roles: draft.roles,
            autonomy: Autonomy {
                max_duration: draft.autonomy.max_duration.map(some_time).transpose()?,
                ..draft.autonomy
            },
            instructions: draft.instructions,
        })
    }
}

impl AgentEdits {
    /// `agent` with the fields that were changed; it may have changed since the draft was opened.
    pub fn applied_to(self, agent: AgentDefinition) -> AgentDefinition {
        AgentDefinition {
            harness: self.harness.unwrap_or(agent.harness),
            model: self.model.unwrap_or(agent.model),
            capabilities: self.capabilities.unwrap_or(agent.capabilities),
            roles: self.roles.unwrap_or(agent.roles),
            autonomy: Autonomy {
                start: self.start.unwrap_or(agent.autonomy.start),
                nudges: self.nudges.unwrap_or(agent.autonomy.nudges),
                park_timeout: self.park_timeout.unwrap_or(agent.autonomy.park_timeout),
                background_limit: self
                    .background_limit
                    .unwrap_or(agent.autonomy.background_limit),
                max_duration: self.max_duration.unwrap_or(agent.autonomy.max_duration),
                permissions: self.permissions.unwrap_or(agent.autonomy.permissions),
            },
            instructions: self.instructions.unwrap_or(agent.instructions),
        }
    }
}

/// The instructions of an agent as written, or none for an empty text.
pub fn written_instructions(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn startable(harness: &str) -> anyhow::Result<HarnessName> {
    let harness = HarnessName::new(harness)?;
    crate::harness::check_startable(&harness, false)?;
    Ok(harness)
}

fn named_model(model: String) -> anyhow::Result<String> {
    crate::cli::model_parser(&model).map_err(|why| anyhow!(why))
}

fn some_time(limit: Duration) -> anyhow::Result<Duration> {
    crate::cli::time_to_run(limit).map_err(|why| anyhow!("max_duration: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coder() -> AgentDefinition {
        AgentDefinition {
            harness: HarnessName::new("opencode").unwrap(),
            model: Some("deep".to_owned()),
            capabilities: vec![Requirement::new("rust").unwrap()],
            roles: AgentRoles::default(),
            autonomy: Autonomy::default(),
            instructions: Some("Be brief.\n\n- and kind".to_owned()),
        }
    }

    /// The agent once its draft, with each of `replaced` in it replaced, was saved.
    fn saved(
        agent: &AgentDefinition,
        replaced: &[(&str, &str)],
    ) -> anyhow::Result<AgentDefinition> {
        let markdown = AgentDraft::of(agent).to_markdown()?;
        let opened = AgentDraft::from_markdown(&markdown)?;
        let text = replaced.iter().fold(markdown, |text, (from, to)| {
            assert!(text.contains(from), "{from:?} is not in\n{text}");
            text.replace(from, to)
        });
        let edits = AgentDraft::from_markdown(&text)?.edits(&opened)?;
        Ok(edits.applied_to(agent.clone()))
    }

    #[test]
    fn the_draft_has_every_field_as_the_flags_take_it() {
        insta::assert_snapshot!(AgentDraft::of(&coder()).to_markdown().unwrap(), @r#"
        +++
        harness = "opencode"
        model = "deep"
        capabilities = ["rust"]
        roles = ["work", "review", "diagnose"]
        start = "manual"
        permissions = "allow"
        nudges = 3
        park_timeout = "2h"
        background_limit = "30m"
        # max_duration = "1h"  # how long a session may run
        # harness: claude-code, opencode, codex, gemini-cli
        # roles: work, review, supervise, diagnose
        # start: manual, auto; permissions: allow, ask, deny
        # below the front matter: the instructions, which every brief starts with
        +++

        Be brief.

        - and kind
        "#);
    }

    #[test]
    fn every_field_can_be_edited_and_an_unchanged_draft_edits_none() {
        let coder = coder();
        assert_eq!(saved(&coder, &[]).unwrap(), coder);
        let edited = saved(
            &coder,
            &[
                ("harness = \"opencode\"", "harness = \"codex\""),
                ("model = \"deep\"\n", ""),
                ("[\"rust\"]", "[\"review\", \"gpu\"]"),
                (
                    "roles = [\"work\", \"review\", \"diagnose\"]",
                    "roles = [\"supervise\"]",
                ),
                ("start = \"manual\"", "start = \"auto\""),
                ("permissions = \"allow\"", "permissions = \"ask\""),
                ("nudges = 3", "nudges = 5"),
                ("park_timeout = \"2h\"", "park_timeout = \"1h 30m\""),
                ("background_limit = \"30m\"", "background_limit = \"10m\""),
                ("# max_duration", "max_duration"),
                ("Be brief.\n\n- and kind", ""),
            ],
        )
        .unwrap();
        assert_eq!(
            edited,
            AgentDefinition {
                harness: HarnessName::new("codex").unwrap(),
                model: None,
                capabilities: ["review", "gpu"]
                    .map(|name| Requirement::new(name).unwrap())
                    .into(),
                roles: [AgentRole::Supervise].into(),
                autonomy: Autonomy {
                    start: StartMode::Auto,
                    nudges: 5,
                    park_timeout: Duration::from_secs(90 * 60),
                    background_limit: Duration::from_secs(10 * 60),
                    max_duration: Some(Duration::from_secs(60 * 60)),
                    permissions: PermissionMode::Ask,
                },
                instructions: None,
            }
        );
    }

    #[test]
    fn a_draft_is_checked_as_the_flags_are() {
        for (from, to, why) in [
            ("\"opencode\"", "\"opncode\"", "did you mean `opencode`?"),
            ("\"opencode\"", "\"\"", "must not be empty"),
            ("\"deep\"", "\" \"", "a model needs a name"),
            (
                "# max_duration = \"1h\"",
                "max_duration = \"0s\"",
                "needs some time to run",
            ),
            (
                "[\"work\", \"review\", \"diagnose\"]",
                "[]",
                "at least one role",
            ),
            ("\"manual\"", "\"sometimes\"", "manual, auto"),
            (
                "harness = ",
                "name = \"other\"\nharness = ",
                "cannot change",
            ),
            ("nudges = 3", "nudge = 3", "nudge"),
        ] {
            let error = saved(&coder(), &[(from, to)]).unwrap_err();
            let error = crate::report::Report::of(&error).line();
            assert!(error.contains(why), "{to}: {error}");
        }
    }

    #[test]
    fn an_agent_with_a_harness_unknown_here_is_edited_in_its_other_fields() {
        let agent = AgentDefinition {
            harness: HarnessName::new("elsewhere").unwrap(),
            ..coder()
        };
        let edited = saved(&agent, &[("\"deep\"", "\"fast\"")]).unwrap();
        assert_eq!(edited.model.as_deref(), Some("fast"));
        assert_eq!(edited.harness, agent.harness);
        assert!(saved(&agent, &[("\"elsewhere\"", "\"somewhere\"")]).is_err());
    }

    #[test]
    fn an_edit_made_elsewhere_to_another_field_stays() {
        let opened = AgentDraft::of(&coder());
        let mut written = opened.clone();
        written.autonomy.nudges = 5;
        let elsewhere = AgentDefinition {
            model: Some("fast".to_owned()),
            ..coder()
        };
        let edited = written.edits(&opened).unwrap().applied_to(elsewhere);
        assert_eq!(edited.model.as_deref(), Some("fast"));
        assert_eq!(edited.autonomy.nudges, 5);
    }

    #[test]
    fn the_draft_of_a_new_agent_names_it_and_needs_a_harness() {
        let new = NewAgentDraft {
            name: AgentName::new("grace").unwrap(),
            draft: AgentDraft::default(),
        };
        let text = new.to_markdown().unwrap();
        assert!(
            text.starts_with("+++\nname = \"grace\"\nharness = \"\"\n"),
            "{text}"
        );
        assert_eq!(NewAgentDraft::from_markdown(&text).unwrap(), new);
        assert!(new.defined().is_err());
        let text = text.replace("harness = \"\"", "harness = \"codex\"");
        let defined = NewAgentDraft::from_markdown(&text)
            .unwrap()
            .defined()
            .unwrap();
        assert_eq!(defined.name.as_str(), "grace");
        assert_eq!(defined.harness.as_str(), "codex");
        assert_eq!(defined.autonomy, Autonomy::default());
        let unnamed = text.replace("name = \"grace\"\n", "");
        assert!(NewAgentDraft::from_markdown(&unnamed).is_err());
    }
}
