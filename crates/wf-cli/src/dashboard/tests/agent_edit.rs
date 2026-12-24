//! Dashboard tests: the edit menu of an agent, from the keys to the change made to it.

use super::support::*;
use crate::dashboard::act;
use crate::dashboard::app::{AgentEdit, AgentField, App, Choice, Effect, Models, Prompt, Status};
use crate::harness::ModelView;
use ratatui::crossterm::event::KeyCode;
use wf_core::event::{DeviceProfile, EventBody};
use wf_core::name::{AgentName, HarnessName, Requirement};
use wf_core::state::{AgentDefinition, State};
use wf_core::testing::{Fixture, create, define_agent_with, edit};

/// A workforce with the agent `coder`, which has `rust`, and the agent `reviewer`, which has `gpu`;
/// a task requires `db`. This device runs 4 sessions of `coder`, and 2 in all. The dashboard is on the Agents tab with `coder` selected.
struct Workforce {
    fixture: Fixture,
    state: State,
    app: App,
}

impl Workforce {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut apply = |body| fixture.apply(&mut state, 0, 1_000, body);
        let EventBody::AgentDefined(mut coder) = define_agent_with("coder", &["rust"]) else {
            unreachable!("`define_agent_with` makes an `AgentDefined`")
        };
        coder.model = Some("deep".to_owned());
        apply(EventBody::AgentDefined(coder));
        apply(define_agent_with("reviewer", &["gpu"]));
        let task = apply(create("Schema")).id().into();
        let db = Requirement::new("db").unwrap();
        apply(edit(
            task,
            wf_core::event::Change::Requires(wf_core::crdt::SetChange::Add(db)),
        ));
        apply(EventBody::DeviceProfile(DeviceProfile {
            name: "namioka".to_owned(),
            hardware: String::new(),
            agents: [("coder", 4), ("reviewer", 1)]
                .map(|(agent, sessions)| (AgentName::new(agent).unwrap(), sessions))
                .into(),
            max_sessions: 2,
        }));
        let mut app = app();
        press(&mut app, KeyCode::Char('3'));
        app.refresh(with_agents());
        Self {
            fixture,
            state,
            app,
        }
    }

    /// Presses `code`, and opens what it asks for as the loop does; the change it asks for is
    /// returned instead.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "what does not open a prompt is returned as it is"
    )]
    fn press(&mut self, code: KeyCode) -> Option<Effect> {
        let own = self.fixture.founder.key();
        let device = self.fixture.devices[0].key();
        match press(&mut self.app, code)? {
            Effect::ChooseAgentField { agent } => {
                let menu = act::agent_fields(&self.state, device, own, &agent).unwrap();
                self.app.ask(Prompt::Choose(menu));
                None
            }
            Effect::EditAgentField { agent, field } => {
                let asked = act::agent_asked(&self.state, device, own, &agent, field).unwrap();
                self.app.ask(asked.expect("a field asked for in place"));
                None
            }
            change => Some(change),
        }
    }

    /// Opens the menu and picks `field` in it by its number.
    fn open(&mut self, field: AgentField) {
        assert_eq!(self.press(KeyCode::Char('E')), None);
        let Some(Prompt::Choose(Choice::AgentField { fields, .. })) = &self.app.prompt else {
            panic!("no edit menu: {:?}", self.app.prompt);
        };
        let place = fields.iter().position(|(listed, _)| *listed == field);
        let number = char::from_digit(place.unwrap() as u32 + 1, 10).unwrap();
        assert_eq!(self.press(KeyCode::Char(number)), None);
    }

    fn type_in(&mut self, text: &str) {
        for character in text.chars() {
            assert_eq!(self.press(KeyCode::Char(character)), None);
        }
    }

    fn coder(&self) -> &AgentDefinition {
        let coder = coder_agent();
        self.state.agent(&coder.name, coder.principal).unwrap()
    }

    /// The coder with the change `effect` asks for, and what is said of it.
    fn changed(&self, effect: Option<Effect>) -> (AgentDefinition, String) {
        let Some(Effect::ChangeAgent { agent, edit }) = effect else {
            panic!("no change of an agent: {effect:?}");
        };
        act::agent_edited(&agent.name, self.coder(), &edit).unwrap()
    }
}

#[test]
fn the_menu_shows_what_the_agent_is_now() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    insta::assert_snapshot!("agent_edit_menu", screen(&mut workforce.app, 60, 16));
    press(&mut workforce.app, KeyCode::Esc);
    assert!(workforce.app.prompt.is_none());
    // In the detail of the agent too.
    let mut app = app_with_agent(80, &coder_detail(true));
    assert_eq!(
        press(&mut app, KeyCode::Char('E')),
        Some(Effect::ChooseAgentField {
            agent: coder_agent()
        })
    );
}

#[test]
fn a_new_harness_takes_the_model_with_it_and_the_same_one_changes_nothing() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::Harness);
    // It starts on the harness the agent has.
    let picked = workforce.press(KeyCode::Enter);
    assert_eq!(workforce.changed(picked).0, *workforce.coder());

    workforce.open(AgentField::Harness);
    workforce.press(KeyCode::Char('j'));
    let picked = workforce.press(KeyCode::Enter);
    let (edited, what) = workforce.changed(picked);
    assert_eq!(edited.harness.as_str(), "codex");
    assert_eq!(edited.model, None);
    let unchanged = AgentDefinition {
        harness: workforce.coder().harness.clone(),
        model: workforce.coder().model.clone(),
        ..edited
    };
    assert_eq!(unchanged, *workforce.coder());
    assert_eq!(
        what,
        "set the harness of coder to codex, and its model from deep to the harness's own choice"
    );
}

#[test]
fn start_and_permissions_change_only_themselves() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::Start);
    workforce.press(KeyCode::Char('j'));
    let picked = workforce.press(KeyCode::Enter);
    let (edited, what) = workforce.changed(picked);
    let mut expected = workforce.coder().clone();
    expected.autonomy.start = wf_core::autonomy::StartMode::Auto;
    assert_eq!(edited, expected);
    assert_eq!(what, "set the start of coder to auto");

    workforce.open(AgentField::Permissions);
    workforce.press(KeyCode::Char('j'));
    let picked = workforce.press(KeyCode::Enter);
    let mut expected = workforce.coder().clone();
    expected.autonomy.permissions = wf_core::autonomy::PermissionMode::Ask;
    assert_eq!(workforce.changed(picked).0, expected);
}

fn opencode() -> HarnessName {
    HarnessName::new("opencode").unwrap()
}

fn offered(models: &[(&str, &str)]) -> Models {
    let models = models.iter().enumerate();
    let view = |(index, (value, name)): (usize, &(&str, &str))| ModelView {
        value: (*value).to_owned(),
        name: (*name).to_owned(),
        is_default: index == 0,
    };
    Models::Offered(models.map(view).collect())
}

fn set_model(model: Option<&str>) -> Option<Effect> {
    Some(Effect::ChangeAgent {
        agent: coder_agent(),
        edit: AgentEdit::Model(model.map(str::to_owned)),
    })
}

#[test]
fn a_model_is_searched_among_those_the_harness_offers() {
    let mut workforce = Workforce::new();
    assert_eq!(workforce.app.harness_to_ask(), None);
    workforce.open(AgentField::Model);
    assert_eq!(workforce.app.harness_to_ask(), Some(opencode()));
    workforce.app.models_told(opencode(), Models::Asked);
    assert_eq!(workforce.app.harness_to_ask(), None);
    insta::assert_snapshot!("agent_model_asked", screen(&mut workforce.app, 70, 14));
    let models = offered(&[
        ("fast", "Haiku"),
        ("deep", "Opus"),
        ("deep-long", "Opus long"),
    ]);
    workforce.app.models_told(opencode(), models);
    // It is still on the model the agent has.
    insta::assert_snapshot!("agent_model_offered", screen(&mut workforce.app, 70, 14));
    assert_eq!(workforce.press(KeyCode::Enter), set_model(Some("deep")));

    // What was offered is kept, and found by the name too.
    workforce.open(AgentField::Model);
    assert_eq!(workforce.app.harness_to_ask(), None);
    workforce.type_in("LONG opus");
    assert_eq!(
        workforce.press(KeyCode::Enter),
        set_model(Some("deep-long"))
    );
    // A click picks as enter does.
    workforce.open(AgentField::Model);
    let (column, row) = find(&mut workforce.app, 70, 14, "own choice");
    assert_eq!(workforce.app.click(column, row), set_model(None));
    let (edited, what) = workforce.changed(set_model(None));
    assert_eq!(edited.model, None);
    assert_eq!(what, "set the model of coder to the harness's own choice");
}

#[test]
fn a_name_typed_while_the_harness_is_asked_stays_selected_when_it_answers() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::Model);
    workforce.app.models_told(opencode(), Models::Asked);
    workforce.type_in("dee");
    workforce
        .app
        .models_told(opencode(), offered(&[("fast", "Haiku"), ("deep", "Opus")]));
    assert_eq!(workforce.press(KeyCode::Enter), set_model(Some("dee")));
}

#[test]
fn a_harness_that_does_not_tell_its_models_is_asked_again_next_time() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::Model);
    let why = "asking opencode for its models: not installed".to_owned();
    workforce.app.models_told(opencode(), Models::Failed(why));
    insta::assert_snapshot!("agent_model_failed", screen(&mut workforce.app, 70, 14));
    workforce.type_in("mine");
    assert_eq!(workforce.press(KeyCode::Enter), set_model(Some("mine")));
    workforce.open(AgentField::Model);
    assert_eq!(workforce.app.harness_to_ask(), Some(opencode()));
}

#[test]
fn a_list_of_models_longer_than_the_window_scrolls_to_the_selected_one() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::Model);
    let names: Vec<String> = (10..40).map(|number| format!("model-{number}")).collect();
    let models: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "M")).collect();
    workforce.app.models_told(opencode(), offered(&models));
    for _ in 0..40 {
        workforce.press(KeyCode::Down);
    }
    let shown = screen(&mut workforce.app, 70, 14);
    assert!(shown.contains("model-39"), "{shown}");
    let (column, row) = find(&mut workforce.app, 70, 14, "model-37");
    assert_eq!(
        workforce.app.click(column, row),
        set_model(Some("model-37"))
    );
}

#[test]
fn an_agent_keeps_at_least_one_role() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::Roles);
    for role in ["work", "review", "diagnose"] {
        workforce.type_in(role);
        workforce.press(KeyCode::Enter);
    }
    assert_eq!(workforce.press(KeyCode::Enter), None);
    let Some(Status::ActionFailed { error, .. }) = &workforce.app.status else {
        panic!("nothing refused: {:?}", workforce.app.status);
    };
    assert_eq!(error, "an agent has at least one role");
    // The marks are there still, to mark another one.
    workforce.type_in("supervise");
    workforce.press(KeyCode::Enter);
    let applied = workforce.press(KeyCode::Enter);
    let (edited, _) = workforce.changed(applied);
    let roles: Vec<&str> = edited.roles.iter().map(|role| role.name()).collect();
    assert_eq!(roles, ["supervise"]);

    // There are no roles to create.
    workforce.open(AgentField::Roles);
    workforce.type_in("cook");
    let shown = screen(&mut workforce.app, 60, 16);
    assert!(shown.contains("there is no such role"), "{shown}");
}

#[test]
fn capabilities_are_marked_among_those_known_or_typed_in() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::Capabilities);
    let shown = screen(&mut workforce.app, 60, 16);
    for row in ["[ ] db", "[ ] gpu", "[x] rust"] {
        assert!(shown.contains(row), "{row} is not in\n{shown}");
    }
    for capability in ["rust", "db", "wasm"] {
        workforce.type_in(capability);
        workforce.press(KeyCode::Enter);
    }
    let applied = workforce.press(KeyCode::Enter);
    let (edited, what) = workforce.changed(applied);
    let capabilities: Vec<&str> = (edited.capabilities.iter())
        .map(|capability| capability.as_str())
        .collect();
    assert_eq!(capabilities, ["db", "wasm"]);
    assert_eq!(what, "changed the capabilities of coder");

    // With no mark changed there is nothing to ask.
    workforce.open(AgentField::Capabilities);
    assert_eq!(workforce.press(KeyCode::Enter), None);
    assert!(workforce.app.prompt.is_none());
}

#[test]
fn sessions_here_starts_on_how_many_the_device_runs_and_offers_none() {
    let mut workforce = Workforce::new();
    workforce.open(AgentField::SessionsHere);
    insta::assert_snapshot!("agent_sessions_here", screen(&mut workforce.app, 70, 18));
    workforce.press(KeyCode::Char('k'));
    let sessions = |sessions| {
        Some(Effect::SetSessionsHere {
            agent: coder_agent(),
            sessions: std::num::NonZeroU32::new(sessions),
        })
    };
    assert_eq!(workforce.press(KeyCode::Enter), sessions(3));
    workforce.open(AgentField::SessionsHere);
    for _ in 0..4 {
        workforce.press(KeyCode::Char('k'));
    }
    assert_eq!(workforce.press(KeyCode::Enter), sessions(0));
}

#[test]
fn the_instructions_open_the_draft() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    for _ in AgentField::ALL {
        workforce.press(KeyCode::Char('j'));
    }
    assert_eq!(
        workforce.press(KeyCode::Enter),
        Some(Effect::EditAgent {
            agent: coder_agent(),
            kept_from: None
        })
    );
}

#[test]
fn only_the_principal_of_an_agent_gets_its_menu() {
    let workforce = Workforce::new();
    let other = wf_core::identity::PrincipalSigner::from_bytes(&[30; 32]).unwrap();
    let error = act::agent_fields(
        &workforce.state,
        workforce.fixture.devices[0].key(),
        other.key(),
        &coder_agent(),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "only @ada can edit @ada/coder, as its principal"
    );
}
