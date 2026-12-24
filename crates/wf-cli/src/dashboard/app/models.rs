//! The prompt for the model of an agent, searched among those its harness offers, or typed.

use tui_input::Input;
use wf_core::identity::AgentId;
use wf_core::name::HarnessName;

use super::App;
use super::effect::{AgentEdit, Effect};
use super::prompt::Prompt;
use crate::harness::ModelView;

/// How an agent without a model reads.
pub const OWN_CHOICE: &str = "the harness's own choice";

/// What a harness said of the models it offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Models {
    /// It was asked, and has not answered yet.
    Asked,
    Offered(Vec<ModelView>),
    /// It could not be asked, or did not answer, for this reason.
    Failed(String),
}

/// The input for the model of an agent, as one search field.
#[derive(Clone, Debug)]
pub struct ModelInput {
    pub agent: AgentId,
    /// The harness of the agent, whose models are offered.
    pub harness: HarnessName,
    /// The model it has; `None` for the harness's own choice.
    pub current: Option<String>,
    /// What the models found contain, or the name of one.
    pub search: Input,
    /// The selected one of those found.
    pub index: usize,
}

/// A row of the model input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelRow<'a> {
    /// No model, with what the harness runs then, as far as it said.
    OwnChoice {
        now: Option<&'a str>,
    },
    /// The model the agent has, which the harness did not offer, or not yet.
    Current(&'a str),
    Offered(&'a ModelView),
    /// The searched text, which no offered model is called.
    Typed(&'a str),
}

impl ModelRow<'_> {
    /// The model that picking the row gives the agent.
    fn model(self) -> Option<String> {
        match self {
            ModelRow::OwnChoice { .. } => None,
            ModelRow::Current(model) | ModelRow::Typed(model) => Some(model.to_owned()),
            ModelRow::Offered(model) => Some(model.value.clone()),
        }
    }
}

impl ModelInput {
    pub fn new(agent: AgentId, harness: HarnessName, current: Option<String>) -> Self {
        Self {
            agent,
            harness,
            current,
            search: Input::default(),
            index: 0,
        }
    }

    /// The rows the search finds among `models`: with nothing typed every model and the harness's
    /// own choice, else the models that have every word in their value or name, and the text as it
    /// was typed. The model called exactly that comes first.
    pub fn found<'a>(&'a self, models: Option<&'a Models>) -> Vec<ModelRow<'a>> {
        let offered: &[ModelView] = match models {
            Some(Models::Offered(offered)) => offered,
            Some(Models::Asked | Models::Failed(_)) | None => &[],
        };
        let is_offered = |value: &str| offered.iter().any(|model| model.value == value);
        let search = self.search.value().trim();
        if search.is_empty() {
            let default = offered.iter().find(|model| model.is_default);
            let own = ModelRow::OwnChoice {
                now: default.map(|model| model.name.as_str()),
            };
            let current = (self.current.as_deref()).filter(|current| !is_offered(current));
            return std::iter::once(own)
                .chain(current.map(ModelRow::Current))
                .chain(offered.iter().map(ModelRow::Offered))
                .collect();
        }
        let lowered = search.to_lowercase();
        let mut found: Vec<&ModelView> = offered
            .iter()
            .filter(|model| {
                let text = format!("{} {}", model.value, model.name).to_lowercase();
                lowered.split_whitespace().all(|word| text.contains(word))
            })
            .collect();
        found.sort_by_key(|model| model.value != search);
        let typed = (!is_offered(search)).then_some(ModelRow::Typed(search));
        (found.into_iter().map(ModelRow::Offered))
            .chain(typed)
            .collect()
    }

    /// Selects the row that gives `model`, or else the first.
    fn select(&mut self, models: Option<&Models>, model: Option<&str>) {
        let rows = self.found(models);
        let index = (rows.iter()).position(|row| row.model().as_deref() == model);
        self.index = index.unwrap_or_default();
    }

    /// What picking the row `index` asks of the workforce.
    pub(super) fn picked(self, models: Option<&Models>, index: usize) -> Option<Effect> {
        let model = self.found(models).get(index)?.model();
        Some(Effect::ChangeAgent {
            agent: self.agent,
            edit: AgentEdit::Model(model),
        })
    }
}

impl App {
    /// The harness the prompt on screen needs the models of, which was not asked yet.
    pub fn harness_to_ask(&self) -> Option<HarnessName> {
        let Some(Prompt::Model(input)) = &self.prompt else {
            return None;
        };
        (!self.models.contains_key(&input.harness)).then(|| input.harness.clone())
    }

    /// Takes in what `harness` said of its models. The row selected in the prompt stays selected,
    /// wherever it is among them, so that enter picks what it did before.
    pub fn models_told(&mut self, harness: HarnessName, models: Models) {
        let before = self.models.get(&harness);
        if let Some(Prompt::Model(input)) = &mut self.prompt
            && input.harness == harness
        {
            let selected = (input.found(before).get(input.index)).and_then(|row| row.model());
            input.select(Some(&models), selected.as_deref());
        }
        self.models.insert(harness, models);
    }

    /// Has the prompt for a model, if that is what was opened, start on the model the agent has. A
    /// harness that could not be asked before is asked again.
    pub(super) fn start_model_input(&mut self) {
        let Some(Prompt::Model(input)) = &mut self.prompt else {
            return;
        };
        if let Some(Models::Failed(_)) = self.models.get(&input.harness) {
            self.models.remove(&input.harness);
        }
        let current = input.current.clone();
        input.select(self.models.get(&input.harness), current.as_deref());
    }
}
