//! The markdown drafts that `wf task edit` and `wf bundle edit` open in `$EDITOR`, and how they
//! turn into events.
//!
//! A draft is TOML front matter between `+++` fences followed by the body as plain markdown.

use anyhow::{Context, bail};

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use wf_core::crdt::SetChange;
use wf_core::event::{BundleChange, Change};
use wf_core::id::HashId;
use wf_core::item::{Bundle, BundleState, Priority, Task, TaskState};
use wf_core::name::{Label, RecoveryLevelName, Requirement, ReviewLevelName};
use wf_core::policy::BranchName;
use wf_core::remedy::Remedy;

use crate::report::advised;

pub(crate) const FENCE: &str = "+++";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub title: String,
    pub body: String,
    pub priority: Option<Priority>,
    pub labels: BTreeSet<Label>,
    pub requires: BTreeSet<Requirement>,
    /// The item's own review level, not the one it gets from the policy's `[tasks]`.
    pub review: Option<ReviewLevelName>,
    /// The item's own recovery level, not the one it gets from the policy's `[tasks]`.
    pub recovery: Option<RecoveryLevelName>,
    /// The bundle it is in, as written: the start of its id. The command resolves it, as only the
    /// state knows the bundles.
    pub bundle: Option<String>,
    /// The item's own target, not the one it gets from its bundle or the policy.
    pub target: Option<BranchName>,
}

/// Everything in a draft except the body, which is the markdown after the front matter.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontMatter {
    title: String,
    /// Only for a new item; an existing one is moved with `wf task open`, `draft`, `done` and
    /// `cancel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<TaskState>,
    #[serde(default)]
    priority: Option<Priority>,
    #[serde(default)]
    labels: BTreeSet<Label>,
    #[serde(default)]
    requires: BTreeSet<Requirement>,
    #[serde(default)]
    review: Option<ReviewLevelName>,
    #[serde(default)]
    recovery: Option<RecoveryLevelName>,
    #[serde(default)]
    bundle: Option<String>,
    #[serde(default)]
    target: Option<BranchName>,
    /// Only for a new item; those of an existing one change with `wf task link`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    depends_on: Option<BTreeSet<String>>,
}

/// What the front matter and the body of a draft say, before it is known to be of a new item or
/// of an existing one.
struct Parsed {
    /// The state it names, which only a new item has.
    state: Option<TaskState>,
    /// The dependencies it names, which only a new item has.
    depends_on: Option<BTreeSet<String>>,
    draft: Draft,
}

impl Draft {
    pub fn of(item: &Task) -> Self {
        Self {
            title: item.title().to_string(),
            body: item.body().render(),
            priority: item.priority(),
            labels: item.labels().values().cloned().collect(),
            requires: item.requires().values().cloned().collect(),
            review: item.review_level().cloned(),
            recovery: item.recovery_level().cloned(),
            bundle: item.bundle().map(|bundle| bundle.short()),
            target: item.own_target().cloned(),
        }
    }

    pub fn to_markdown(&self) -> anyhow::Result<String> {
        self.render(None)
    }

    pub fn from_markdown(text: &str) -> anyhow::Result<Self> {
        let Parsed {
            state,
            depends_on,
            draft,
        } = Self::parse(text)?;
        if state.is_some() {
            return Err(advised(
                "the state of an existing task is not edited",
                Remedy::new(
                    "move it with `wf task open`, `wf task draft`, `wf task done` or `wf task cancel`",
                ),
            ));
        }
        if depends_on.is_some() {
            return Err(advised(
                "the dependencies of an existing task are not edited",
                Remedy::run("change them", "wf task link"),
            ));
        }
        Ok(draft)
    }

    /// TOML has no null, so unset fields appear as commented-out hints.
    fn render(&self, new: Option<&NewTaskDraft>) -> anyhow::Result<String> {
        let mut front_matter = toml::to_string(&FrontMatter {
            state: new
                .map(|new| new.state)
                .filter(|state| *state != NewTaskDraft::DEFAULT_STATE),
            title: self.title.clone(),
            priority: self.priority,
            labels: self.labels.clone(),
            requires: self.requires.clone(),
            review: self.review.clone(),
            recovery: self.recovery.clone(),
            bundle: self.bundle.clone(),
            target: self.target.clone(),
            depends_on: new
                .map(|new| new.depends_on.clone())
                .filter(|depends_on| !depends_on.is_empty()),
        })?;
        if self.priority.is_none() {
            front_matter.push_str("# priority = \"P2\"  # P0, P1, P2 or P3\n");
        }
        if self.review.is_none() {
            front_matter.push_str("# review = \"standard\"\n");
        }
        if self.recovery.is_none() {
            front_matter.push_str("# recovery = \"standard\"\n");
        }
        if self.bundle.is_none() {
            front_matter.push_str("# bundle = \"k3f7a2\"  # the start of a bundle's id\n");
        }
        if self.target.is_none() {
            front_matter.push_str("# target = \"release\"  # the branch its work goes into, if not its bundle's or the policy's\n");
        }
        if new.is_some_and(|new| new.depends_on.is_empty()) {
            front_matter.push_str(
                "# depends_on = [\"a8c2d4\"]  # the starts of the ids of tasks to be done first\n",
            );
        }
        if new.is_some_and(|new| new.state == NewTaskDraft::DEFAULT_STATE) {
            front_matter.push_str(
                "# state = \"open\"  # released at once; without it a draft, until `wf task open`\n",
            );
        }
        Ok(format!(
            "{FENCE}\n{front_matter}{FENCE}\n\n{}\n",
            self.body.trim_end()
        ))
    }

    fn parse(text: &str) -> anyhow::Result<Parsed> {
        let (front_matter, body) = split(text)?;
        let front_matter: FrontMatter =
            toml::from_str(&front_matter).context("invalid front matter")?;
        let draft = Self {
            title: front_matter.title,
            body: body.trim().to_string(),
            priority: front_matter.priority,
            labels: front_matter.labels,
            requires: front_matter.requires,
            review: front_matter.review,
            recovery: front_matter.recovery,
            bundle: front_matter.bundle,
            target: front_matter.target,
        };
        Ok(Parsed {
            state: front_matter.state,
            depends_on: front_matter.depends_on,
            draft,
        })
    }

    /// The edits that make to `item` what this draft changed of `opened`, the draft as it was
    /// before it was written in, but for its bundle, which the command resolves. What `item` has
    /// already is left out, and removals name the adds it currently has.
    pub fn changes(&self, opened: &Draft, item: &Task) -> Vec<Change> {
        let current = Draft::of(item);
        let mut changes = Vec::new();
        if edited(&self.title, &opened.title, &current.title) {
            changes.push(Change::Title(self.title.clone()));
        }
        if edited(
            self.body.trim_end(),
            opened.body.trim_end(),
            current.body.trim_end(),
        ) {
            changes.push(Change::Body(self.body.clone()));
        }
        if edited(&self.priority, &opened.priority, &current.priority) {
            changes.push(Change::Priority(self.priority));
        }
        if edited(&self.review, &opened.review, &current.review) {
            changes.push(Change::ReviewLevel(self.review.clone()));
        }
        if edited(&self.recovery, &opened.recovery, &current.recovery) {
            changes.push(Change::RecoveryLevel(self.recovery.clone()));
        }
        if edited(&self.target, &opened.target, &current.target) {
            changes.push(Change::Target(self.target.clone()));
        }
        for label in &(&self.labels - &opened.labels) - &current.labels {
            changes.push(Change::Labels(SetChange::Add(label)));
        }
        for label in &(&opened.labels - &self.labels) & &current.labels {
            changes.push(Change::Labels(item.labels().removal(&label)));
        }
        for requirement in &(&self.requires - &opened.requires) - &current.requires {
            changes.push(Change::Requires(SetChange::Add(requirement)));
        }
        for requirement in &(&opened.requires - &self.requires) & &current.requires {
            changes.push(Change::Requires(item.requires().removal(&requirement)));
        }
        changes
    }
}

/// Whether `written` is an edit to make: it differs from what the draft was `opened` with, and the
/// field does not say so already.
fn edited<T: PartialEq + ?Sized>(written: &T, opened: &T, current: &T) -> bool {
    written != opened && written != current
}

/// The front matter of a draft, and its body after the closing fence.
pub(crate) fn split(text: &str) -> anyhow::Result<(String, String)> {
    let mut lines = text.split_inclusive('\n');
    if lines.next().map(str::trim_end) != Some(FENCE) {
        bail!("the draft must start with a `{FENCE}` line before the TOML front matter");
    }
    let mut front_matter = String::new();
    let mut closed = false;
    let mut body = String::new();
    for line in lines {
        if closed {
            body.push_str(line);
        } else if line.trim_end() == FENCE {
            closed = true;
        } else {
            front_matter.push_str(line);
        }
    }
    if !closed {
        bail!("the front matter is not closed by a `{FENCE}` line");
    }
    Ok((front_matter, body))
}

/// The draft of a bundle: its title, priority, target and body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleDraft {
    pub title: String,
    pub body: String,
    pub priority: Option<Priority>,
    /// The target of its tasks that name none of their own.
    pub target: Option<BranchName>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleFrontMatter {
    title: String,
    /// Only for a new bundle; an existing one is moved with `wf bundle open`, `draft`, `done`
    /// and `cancel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<BundleState>,
    #[serde(default)]
    priority: Option<Priority>,
    #[serde(default)]
    target: Option<BranchName>,
}

impl BundleDraft {
    pub fn of(bundle: &Bundle) -> Self {
        Self {
            title: bundle.title().to_string(),
            body: bundle.item().written_body().render(),
            priority: bundle.priority(),
            target: bundle.target().cloned(),
        }
    }

    pub fn to_markdown(&self) -> anyhow::Result<String> {
        self.render(None)
    }

    pub fn from_markdown(text: &str) -> anyhow::Result<Self> {
        let (state, draft) = Self::parse(text)?;
        if state.is_some() {
            return Err(advised(
                "the state of an existing bundle is not edited",
                Remedy::new(
                    "move it with `wf bundle open`, `wf bundle draft`, `wf bundle done` or `wf bundle cancel`",
                ),
            ));
        }
        Ok(draft)
    }

    fn render(&self, state: Option<BundleState>) -> anyhow::Result<String> {
        let mut front_matter = toml::to_string(&BundleFrontMatter {
            title: self.title.clone(),
            state: state.filter(|state| *state != BundleState::Open),
            priority: self.priority,
            target: self.target.clone(),
        })?;
        if self.priority.is_none() {
            front_matter.push_str("# priority = \"P2\"  # P0, P1, P2 or P3\n");
        }
        if self.target.is_none() {
            front_matter.push_str(
                "# target = \"release\"  # the branch its tasks go into, if not the policy's\n",
            );
        }
        if state == Some(BundleState::Open) {
            front_matter.push_str(
                "# state = \"draft\"  # nothing starts its tasks until `wf bundle open`\n",
            );
        }
        Ok(format!(
            "{FENCE}\n{front_matter}{FENCE}\n\n{}\n",
            self.body.trim_end()
        ))
    }

    fn parse(text: &str) -> anyhow::Result<(Option<BundleState>, Self)> {
        let (front_matter, body) = split(text)?;
        let front_matter: BundleFrontMatter =
            toml::from_str(&front_matter).context("invalid front matter")?;
        let draft = Self {
            title: front_matter.title,
            body: body.trim().to_string(),
            priority: front_matter.priority,
            target: front_matter.target,
        };
        Ok((front_matter.state, draft))
    }

    /// The edits that make to `bundle` what this draft changed of `opened`, the draft as it was
    /// before it was written in. What `bundle` has already is left out.
    pub fn changes(&self, opened: &BundleDraft, bundle: &Bundle) -> Vec<BundleChange> {
        let current = BundleDraft::of(bundle);
        let mut changes = Vec::new();
        if edited(&self.title, &opened.title, &current.title) {
            changes.push(BundleChange::Title(self.title.clone()));
        }
        if edited(
            self.body.trim_end(),
            opened.body.trim_end(),
            current.body.trim_end(),
        ) {
            changes.push(BundleChange::Body(self.body.clone()));
        }
        if edited(&self.priority, &opened.priority, &current.priority) {
            changes.push(BundleChange::Priority(self.priority));
        }
        if edited(&self.target, &opened.target, &current.target) {
            changes.push(BundleChange::Target(self.target.clone()));
        }
        changes
    }
}

/// A draft of a bundle that does not exist yet: `open`, or `draft` to plan it first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBundleDraft {
    pub state: BundleState,
    pub draft: BundleDraft,
}

impl NewBundleDraft {
    pub fn to_markdown(&self) -> anyhow::Result<String> {
        self.draft.render(Some(self.state))
    }

    pub fn from_markdown(text: &str) -> anyhow::Result<Self> {
        let (state, draft) = BundleDraft::parse(text)?;
        match state.unwrap_or(BundleState::Open) {
            state @ (BundleState::Draft | BundleState::Open) => Ok(Self { state, draft }),
            state @ (BundleState::Done | BundleState::Cancelled) => {
                bail!("a bundle is created `open` or `draft`, not `{state}`")
            }
        }
    }
}

/// A draft of an item that does not exist yet, so it also says in what state to create it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskDraft {
    /// `draft`, or `open` to release it at once.
    pub state: TaskState,
    /// The tasks it waits for, as written: the starts of their ids, resolved as
    /// [`Draft::bundle`] is.
    pub depends_on: BTreeSet<String>,
    pub draft: Draft,
}

impl NewTaskDraft {
    /// The state of a new task that names none: nothing starts it until its principal releases it.
    pub const DEFAULT_STATE: TaskState = TaskState::Draft;

    pub fn to_markdown(&self) -> anyhow::Result<String> {
        self.draft.render(Some(self))
    }

    pub fn from_markdown(text: &str) -> anyhow::Result<Self> {
        let Parsed {
            state,
            depends_on,
            draft,
        } = Draft::parse(text)?;
        Ok(Self {
            state: state.unwrap_or(Self::DEFAULT_STATE),
            depends_on: depends_on.unwrap_or_default(),
            draft,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wf_core::event::{BundleEdited, EventBody, TaskEdited};
    use wf_core::item::TaskEntry;
    use wf_core::testing::*;

    #[test]
    fn unchanged_drafts_make_no_changes_and_edits_become_changes() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let created = fixture.apply(&mut state, 0, 2_000, create_with_body("Old", "text"));
        let id = created.id().into();
        let TaskEntry::Live(item) = state.task(id).unwrap() else {
            panic!()
        };
        let draft = Draft::of(item);
        assert!(draft.changes(&draft, item).is_empty());

        let text = draft.to_markdown().unwrap();
        assert!(text.starts_with("+++\ntitle = \"Old\"\n"));
        assert!(text.contains("\npriority = \"P2\"\n") && text.contains("# review = "));
        let unset = Draft {
            priority: None,
            ..draft.clone()
        };
        assert!(unset.to_markdown().unwrap().contains("# priority = "));
        assert!(text.ends_with("+++\n\ntext\n"));
        let mut edited = Draft::from_markdown(&text).unwrap();
        assert_eq!(edited, draft);
        edited.title = "New".into();
        edited.priority = Some(Priority::P1);
        edited.labels.insert(Label::new("urgent").unwrap());
        let changes = edited.changes(&draft, item);
        assert_eq!(changes.len(), 3);
        assert!(matches!(&changes[0], Change::Title(title) if title == "New"));
        let set = edited.to_markdown().unwrap();
        assert!(set.contains("priority = \"P1\"") && !set.contains("# priority"));
        assert_eq!(Draft::from_markdown(&set).unwrap(), edited);
    }

    #[test]
    fn the_body_is_taken_verbatim_after_the_front_matter() {
        let draft = Draft::from_markdown(
            "+++\ntitle = \"x\"\n+++\n\n# Heading\n\n+++\nnot a fence\n\n- item\n",
        )
        .unwrap();
        assert_eq!(draft.body, "# Heading\n\n+++\nnot a fence\n\n- item");
        assert_eq!(
            Draft::from_markdown(&draft.to_markdown().unwrap()).unwrap(),
            draft
        );
    }

    #[test]
    fn invalid_drafts_are_rejected() {
        let draft = |front_matter: &str| format!("+++\n{front_matter}+++\n\nbody\n");
        assert!(Draft::from_markdown(&draft("title = \"x\"\npriority = \"P9\"\n")).is_err());
        assert!(Draft::from_markdown(&draft("title = \"x\"\nlabels = [\"Bad Label\"]\n")).is_err());
        assert!(Draft::from_markdown(&draft("title = \"x\"\nsurprise = 1\n")).is_err());
        assert!(Draft::from_markdown(&draft("")).is_err());
        assert!(Draft::from_markdown("title = \"x\"\n").is_err());
        assert!(Draft::from_markdown("+++\ntitle = \"x\"\n").is_err());
    }

    #[test]
    fn new_item_drafts_have_no_type() {
        let new = NewTaskDraft {
            state: TaskState::Draft,
            depends_on: BTreeSet::new(),
            draft: Draft::default(),
        };
        let text = new.to_markdown().unwrap();
        assert!(
            !text.contains("\nstate ="),
            "a draft names no state: {text}"
        );
        assert_eq!(NewTaskDraft::from_markdown(&text).unwrap(), new);
        let open = NewTaskDraft {
            state: TaskState::Open,
            ..new
        };
        let text = open.to_markdown().unwrap();
        assert!(text.contains("\nstate = \"open\"\n"), "{text}");
        assert_eq!(NewTaskDraft::from_markdown(&text).unwrap(), open);
        assert!(NewTaskDraft::from_markdown("+++\ntitle = \"x\"\ntype = \"task\"\n+++\n").is_err());
    }

    #[test]
    fn the_dependencies_are_in_the_draft_of_a_new_item_only() {
        let new = NewTaskDraft {
            state: NewTaskDraft::DEFAULT_STATE,
            depends_on: BTreeSet::from(["a8c2".to_string(), "k3f7".to_string()]),
            draft: Draft::default(),
        };
        let text = new.to_markdown().unwrap();
        assert!(
            text.contains("\ndepends_on = [\"a8c2\", \"k3f7\"]\n"),
            "{text}"
        );
        assert_eq!(NewTaskDraft::from_markdown(&text).unwrap(), new);
        let refused = Draft::from_markdown(&text).unwrap_err();
        let refused = crate::report::Report::of(&refused).line();
        assert!(refused.contains("wf task link"), "{refused}");
        let existing = Draft::default().to_markdown().unwrap();
        assert!(!existing.contains("depends_on"), "{existing}");
    }

    #[test]
    fn the_target_is_in_the_draft_of_a_task_and_of_a_bundle() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let id = fixture
            .apply(&mut state, 0, 2_000, create("Task"))
            .id()
            .into();
        let TaskEntry::Live(item) = state.task(id).unwrap() else {
            panic!()
        };
        let text = Draft::of(item).to_markdown().unwrap();
        assert!(text.contains("\n# target = \"release\""), "{text}");
        let named = Draft::from_markdown(&text.replace("# target", "target")).unwrap();
        assert_eq!(
            named.changes(&Draft::of(item), item),
            [Change::Target(Some(branch("release")))]
        );
        let text = named.to_markdown().unwrap();
        assert!(text.contains("\ntarget = \"release\"\n"), "{text}");
        assert!(
            Draft::from_markdown("+++\ntitle = \"x\"\ntarget = \"--force\"\n+++\n").is_err(),
            "no branch name"
        );

        let id = fixture
            .apply(
                &mut state,
                0,
                2_001,
                into_target(create_bundle("Bundle", BundleState::Open), "release"),
            )
            .id()
            .into();
        let bundle = state.bundle(id).unwrap();
        let text = BundleDraft::of(bundle).to_markdown().unwrap();
        assert!(text.contains("\ntarget = \"release\"\n"), "{text}");
        let unnamed =
            BundleDraft::from_markdown(&text.replace("target = \"release\"\n", "")).unwrap();
        assert_eq!(
            unnamed.changes(&BundleDraft::of(bundle), bundle),
            [BundleChange::Target(None)]
        );
        let text = unnamed.to_markdown().unwrap();
        assert!(text.contains("\n# target = \"release\""), "{text}");
    }

    #[test]
    fn what_was_changed_elsewhere_since_a_draft_was_opened_stays() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let id = fixture
            .apply(&mut state, 0, 2_000, create("Task"))
            .id()
            .into();
        let label = |name: &str| Label::new(name).unwrap();
        let edit = |changes| EventBody::TaskEdited(TaskEdited { task: id, changes });
        let add = |name: &str| Change::Labels(SetChange::Add(label(name)));
        fixture.apply(&mut state, 0, 2_001, edit(vec![add("old"), add("gone")]));
        let TaskEntry::Live(item) = state.task(id).unwrap() else {
            panic!()
        };
        let opened = Draft::of(item);
        let gone = item.labels().removal(&label("gone"));
        let elsewhere = vec![
            Change::Priority(Some(Priority::P0)),
            Change::Body("Written elsewhere".to_owned()),
            Change::Target(Some(branch("release"))),
            add("elsewhere"),
            add("both"),
            Change::Labels(gone),
        ];
        fixture.apply(&mut state, 0, 2_002, edit(elsewhere));
        let TaskEntry::Live(item) = state.task(id).unwrap() else {
            panic!()
        };
        let mut written = opened.clone();
        written.title = "Renamed".to_owned();
        written.target = Some(branch("release"));
        written.labels = BTreeSet::from([label("new"), label("both")]);
        assert_eq!(
            written.changes(&opened, item),
            [
                Change::Title("Renamed".to_owned()),
                add("new"),
                Change::Labels(item.labels().removal(&label("old"))),
            ]
        );
    }

    #[test]
    fn what_was_changed_elsewhere_since_the_draft_of_a_bundle_was_opened_stays() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let id = fixture
            .apply(
                &mut state,
                0,
                2_000,
                create_bundle("Bundle", BundleState::Open),
            )
            .id()
            .into();
        let opened = BundleDraft::of(state.bundle(id).unwrap());
        let elsewhere = EventBody::BundleEdited(BundleEdited {
            bundle: id,
            changes: vec![
                BundleChange::Priority(Some(Priority::P0)),
                BundleChange::Target(Some(branch("release"))),
            ],
        });
        fixture.apply(&mut state, 0, 2_001, elsewhere);
        let written = BundleDraft {
            title: "Renamed".to_owned(),
            ..opened.clone()
        };
        assert_eq!(
            written.changes(&opened, state.bundle(id).unwrap()),
            [BundleChange::Title("Renamed".to_owned())]
        );
    }

    #[test]
    fn a_new_task_is_a_draft_unless_its_front_matter_opens_it() {
        let new = NewTaskDraft {
            state: TaskState::Draft,
            depends_on: BTreeSet::new(),
            draft: Draft::from_markdown("+++\ntitle = \"x\"\n+++\n").unwrap(),
        };
        let text = new.to_markdown().unwrap();
        assert!(text.contains("\n# state = \"open\""));
        assert_eq!(
            NewTaskDraft::from_markdown(&text).unwrap().state,
            TaskState::Draft
        );
        let released = text.replace("# state = \"open\"", "state = \"open\"");
        let parsed = NewTaskDraft::from_markdown(&released).unwrap();
        assert_eq!(parsed.state, TaskState::Open);
        assert!(
            parsed
                .to_markdown()
                .unwrap()
                .contains("\nstate = \"open\"\n")
        );
        assert!(Draft::from_markdown("+++\ntitle = \"x\"\nstate = \"done\"\n+++\n").is_err());
        assert!(
            NewTaskDraft::from_markdown("+++\ntitle = \"x\"\nstate = \"backlog\"\n+++\n").is_err()
        );
    }
}
