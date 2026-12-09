//! Model server trouble: probing it, the banner, and holding runs while it is down.

use super::*;

impl Orchestrator {
    // ---------------- model server trouble ----------------

    /// Refuse to start a run while the model server is down.
    pub(super) fn ensure_model_up(&self) -> Result<()> {
        match &self.model_down {
            Some(d) => anyhow::bail!("not started, the model server is down: {}", d.message),
            None => Ok(()),
        }
    }

    /// First run: is any model set up? If not, hold runs (like a model server
    /// that is down) until the human picks one; picking sends `ReloadConfig`,
    /// which asks again. Anything else wrong with the config shows up when a
    /// run starts, as before.
    pub(super) fn check_model_configured(&mut self) {
        let err = (self.cfg.providers)(&ModelPick::Tier("local".into())).err();
        let missing = err.as_ref().and_then(ModelError::kind_of) == Some(ModelErrorKind::NotConfigured);
        if missing && self.model_down.is_none() {
            let down = ModelDown {
                model: String::new(),
                base_url: String::new(),
                kind: ModelErrorKind::NotConfigured,
                message: crate::config::NOT_CONFIGURED.into(),
                since: Utc::now(),
            };
            self.set_model_down(down, None);
        } else if !missing && self.model_down.as_ref().is_some_and(|d| d.kind == ModelErrorKind::NotConfigured) {
            self.model_down = None;
            self.emit(Event::ModelServer(None));
            self.run_queued();
        }
    }

    /// A run gave up on the model server: hold all new runs until it's back.
    pub(super) fn set_model_down(&mut self, mut down: ModelDown, server: Option<ModelServer>) {
        if let Some(old) = &self.model_down {
            down.since = old.since; // the same outage
        }
        if self.model_down.is_none() {
            self.next_model_check = Instant::now() + MODEL_RECHECK;
        }
        self.model_server = server;
        if self.model_down.as_ref() != Some(&down) {
            self.model_down = Some(down.clone());
            self.emit(Event::ModelServer(Some(down)));
        }
    }

    /// Time for the periodic recheck of a model server that is down?
    pub(super) fn model_tick(&mut self) {
        if self.model_down.is_some() && Instant::now() >= self.next_model_check {
            self.check_model(false);
        }
    }

    /// Probe the model server on a helper thread (it may take seconds); the
    /// answer comes back as `Input::ModelChecked`.
    pub(super) fn check_model(&mut self, manual: bool) {
        let Some(down) = self.model_down.clone() else { return };
        self.next_model_check = Instant::now() + MODEL_RECHECK;
        if down.kind == ModelErrorKind::NotConfigured {
            return; // there is no server to probe; `ReloadConfig` rechecks
        }
        let Some(server) = self.model_server.clone() else {
            // Nothing to probe: just try again.
            self.model_checked(Ok(()), manual);
            return;
        };
        if self.probing {
            return;
        }
        self.probing = true;
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("dibber-model-check".into()).spawn(move || {
            let listed = crate::llm::openai::list_models(&server.base_url, server.api_key.as_deref());
            let _ =
                tx.send(Input::ModelChecked { result: model_probe_result(down.kind, &server.model, listed), manual });
        });
        if spawned.is_err() {
            self.probing = false;
        }
    }

    pub(super) fn model_checked(&mut self, result: Result<(), String>, manual: bool) {
        self.probing = false;
        match result {
            Ok(()) => {
                if self.model_down.take().is_some() {
                    self.model_server = None;
                    self.emit(Event::ModelServer(None));
                    self.emit(Event::Info("The model server is back; agents resume.".into()));
                    self.run_queued();
                }
            }
            Err(why) if manual => self.emit(Event::Info(format!("The model server still isn't usable: {why}"))),
            Err(_) => {}
        }
    }
}
