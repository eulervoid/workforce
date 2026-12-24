//! Asks harnesses for the models they offer, while the dashboard goes on.

use std::sync::mpsc::{Receiver, Sender, channel};

use tokio::runtime::Runtime;
use wf_core::name::HarnessName;

use super::app::Models;
use crate::harness::offered_models;
use crate::report::Report;

/// The harnesses that were asked, and what they answer. A harness is started to be asked: dropping
/// this kills those that still run.
pub(super) struct AskedHarnesses {
    /// Runs the asking, once a harness is asked.
    runtime: Option<Runtime>,
    answer: Sender<(HarnessName, Models)>,
    answers: Receiver<(HarnessName, Models)>,
}

impl AskedHarnesses {
    pub(super) fn new() -> Self {
        let (answer, answers) = channel();
        Self {
            runtime: None,
            answer,
            answers,
        }
    }

    /// Starts to ask `harness`; what it answers comes with [`Self::answers`].
    pub(super) fn ask(&mut self, harness: HarnessName) -> std::io::Result<()> {
        let runtime = match &self.runtime {
            Some(runtime) => runtime,
            None => self.runtime.insert(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()?,
            ),
        };
        let answer = self.answer.clone();
        runtime.spawn(async move {
            let models = match offered_models(&harness).await {
                Ok(models) => Models::Offered(models),
                Err(error) => Models::Failed(Report::of(&error).line()),
            };
            // Nothing receives it once the dashboard ends.
            let _ = answer.send((harness, models));
        });
        Ok(())
    }

    /// What came in since the last time.
    pub(super) fn answers(&self) -> impl Iterator<Item = (HarnessName, Models)> + '_ {
        self.answers.try_iter()
    }
}
