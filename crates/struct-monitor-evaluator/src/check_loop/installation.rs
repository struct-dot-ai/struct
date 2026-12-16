use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::future::BoxFuture;

use crate::check::{CheckError, CheckOutcome, CheckRequest, CheckRunner};
use crate::clock::Wall;
use crate::config::{EvaluatorConfig, CLAIM_LOCK_TIMEOUT_MS};
use crate::installation::Refresh;
use crate::model::{ClaimRound, ClaimedCheck, PolledHold};
use crate::repository::{ClaimRequest, EvaluatorRepository, RenewRequest, RepoResult};

pub(super) struct CheckFactory {
    repository: Arc<dyn EvaluatorRepository>,
    runner: Arc<dyn CheckRunner>,
}

impl CheckFactory {
    pub(super) fn new(
        repository: Arc<dyn EvaluatorRepository>,
        runner: Arc<dyn CheckRunner>,
    ) -> Self {
        Self { repository, runner }
    }

    pub(super) fn control<'a>(
        &'a self,
        refresh: &'a Refresh,
        config: &'a EvaluatorConfig,
    ) -> CheckControl<'a> {
        CheckControl {
            context_key: &refresh.schema,
            refresh,
            config,
            repository: self.repository.as_ref(),
        }
    }

    pub(super) fn execution(&self, request: CheckRequest) -> CheckExecution<'_> {
        CheckExecution {
            runner: self.runner.as_ref(),
            request,
        }
    }
}

pub(super) struct CheckControl<'a> {
    context_key: &'a str,
    refresh: &'a Refresh,
    config: &'a EvaluatorConfig,
    repository: &'a dyn EvaluatorRepository,
}

impl CheckControl<'_> {
    pub(super) fn context_key(&self) -> &str {
        self.context_key
    }

    pub(super) fn words(&self) -> struct_monitors::words::Words {
        self.config.words
    }

    pub(super) fn listed(&self) -> bool {
        self.refresh.schema == self.context_key
    }

    pub(super) fn claim(
        &self,
        running_here: Vec<String>,
        free_places: impl FnOnce() -> usize,
        hold: f64,
        probe: bool,
        polled: Option<PolledHold>,
    ) -> BoxFuture<'_, RepoResult<ClaimRound>> {
        let request = ClaimRequest {
            context_key: self.context_key.to_string(),
            replica: self.config.replica.clone(),
            free_places: free_places(),
            running_here,
            context_cap: self.config.context_cap,
            lease_seconds: self.config.lease_seconds,
            hold_seconds: hold,
            lock_timeout_ms: CLAIM_LOCK_TIMEOUT_MS,
            probe,
            // Only a context with poll state passes one: every other claim is the statement it was.
            polled,
        };
        self.repository.claim_round(request)
    }

    pub(super) fn renew(
        &self,
        checks: &[(String, uuid::Uuid)],
    ) -> BoxFuture<'_, RepoResult<HashMap<uuid::Uuid, Wall>>> {
        let request = RenewRequest {
            context_key: self.context_key.to_string(),
            replica: self.config.replica.clone(),
            tokens: checks.iter().map(|(_, token)| *token).collect(),
            lease_seconds: self.config.lease_seconds,
        };
        self.repository.renew(request)
    }

    pub(super) fn live_check_leases(
        &self,
        checks: &[(String, uuid::Uuid)],
    ) -> BoxFuture<'_, RepoResult<HashSet<uuid::Uuid>>> {
        let tokens = checks.iter().map(|(_, token)| *token).collect();
        self.repository.live_check_leases(
            self.context_key.to_string(),
            self.config.replica.clone(),
            tokens,
        )
    }

    pub(super) fn release(
        &self,
        monitor_id: &str,
        token: uuid::Uuid,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        self.repository
            .release(self.context_key.to_string(), monitor_id.to_string(), token)
    }
}

pub(super) struct CheckExecution<'a> {
    runner: &'a dyn CheckRunner,
    request: CheckRequest,
}

impl<'a> CheckExecution<'a> {
    pub(super) fn identity(&self) -> (String, ClaimedCheck) {
        (
            self.request.context_key.clone(),
            self.request.claimed.clone(),
        )
    }

    pub(super) fn run(self) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        self.runner.run(self.request)
    }
}
