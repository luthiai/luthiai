//! Review requests, authorization, model validation, and round decision transitions.

use crate::config::{
    AgentId, ModelId, PromptHash, PromptSelection, ResolvedReviewModel, ReviewImageIdentity,
};
use crate::image::VerifiedImage;
use crate::model::{
    Authorization, AuthorizationScope, HeadSha, InputRevision, ObservedDiscussion, PrKey,
    StateError,
};
use crate::preparation::{CiState, Preparation, Readiness};
use crate::publication::{AttemptOutcome, PublicationHash, PublicationReceipt, SealedBody};
use crate::review::{FailureKind, Freshness, RoundId, RoundRecord, RoundStateError, RoundStatus};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;
use thiserror::Error;

const SCHEMA_VERSION: u32 = 8;

#[derive(Debug, Error)]
pub enum ModelValidationError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error("preparation no longer matches the inspected inputs or authorization")]
    StalePreparation,
    #[error("model validation is blocked: {0}")]
    Blocked(Readiness),
    #[error("selected model {0} was not resolved in this preparation")]
    ModelNotPrepared(ModelId),
    #[error("the selected model's image inputs were not verified")]
    ArchiveNotVerified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    New,
    Unchanged,
    HeadChangedAuthorizationReset,
    HeadChangedAuthorizationPreserved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    Unchanged,
    Updated {
        head_changed: bool,
        discussion_changed: bool,
        authorization_cleared: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectOutcome {
    Rejected,
    AlreadyRejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    key: PrKey,
    head_sha: HeadSha,
    authorization: Authorization,
    revision: InputRevision,
    #[serde(deserialize_with = "deserialize_discussion")]
    discussion: Option<ObservedDiscussion>,
    #[serde(deserialize_with = "deserialize_model_validation")]
    model_validation: Option<ModelValidation>,
    #[serde(default)]
    display_context: Option<RequestDisplayContext>,
}

/// GitHub-derived context retained only for display, never for authorization decisions.
/// Its input binding is validated so corrupted persisted observations are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestDisplayContext {
    title: String,
    author: String,
    state: PullDisplayState,
    draft: bool,
    head_sha: HeadSha,
    revision: InputRevision,
    checked_at: Option<u64>,
    checks: Option<CiState>,
    head_changed: bool,
    discussion_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullDisplay {
    title: String,
    author: String,
    state: PullDisplayState,
    draft: bool,
}

/// Whether persisted display context was saved, already current, or discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayContextOutcome {
    Saved,
    AlreadyCurrent,
    Discarded,
}

impl PullDisplay {
    #[must_use]
    pub fn new(
        title: impl Into<String>,
        author: impl Into<String>,
        state: PullDisplayState,
        draft: bool,
    ) -> Self {
        Self {
            title: title.into(),
            author: author.into(),
            state,
            draft,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullDisplayState {
    Open,
    Closed,
}

impl RequestDisplayContext {
    #[must_use]
    pub fn new(
        pull: PullDisplay,
        head_sha: HeadSha,
        revision: InputRevision,
        checked_at: Option<u64>,
        checks: Option<CiState>,
        changes: RefreshOutcome,
    ) -> Self {
        let (head_changed, discussion_changed) = match changes {
            RefreshOutcome::Unchanged => (false, false),
            RefreshOutcome::Updated {
                head_changed,
                discussion_changed,
                ..
            } => (head_changed, discussion_changed),
        };
        let PullDisplay {
            title,
            author,
            state,
            draft,
        } = pull;
        Self {
            title,
            author,
            state,
            draft,
            head_sha,
            revision,
            checked_at,
            checks,
            head_changed,
            discussion_changed,
        }
    }

    pub fn head_sha(&self) -> &HeadSha {
        &self.head_sha
    }

    pub fn revision(&self) -> InputRevision {
        self.revision
    }
}

// Require the field in current state while allowing null to mean not yet observed.
fn deserialize_discussion<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ObservedDiscussion>, D::Error> {
    Option::<ObservedDiscussion>::deserialize(deserializer)
}

fn deserialize_model_validation<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ModelValidation>, D::Error> {
    Option::<ModelValidation>::deserialize(deserializer)
}

/// The lead's selected model and resolved agent, bound to inspected inputs and configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelValidation {
    model: ModelId,
    #[serde(default)]
    prompt: PromptSelection,
    agent: AgentId,
    head_sha: HeadSha,
    revision: InputRevision,
    prompt_sha256: PromptHash,
    // Historical name: compiled system/agent guidance, task templates, and output schema.
    format_sha256: PromptHash,
    execution_sha256: PromptHash,
    runner_sha256: PromptHash,
    #[serde(flatten)]
    image: ReviewImageIdentity,
}

impl ModelValidation {
    pub fn prompt_selection(&self) -> &PromptSelection {
        &self.prompt
    }

    pub fn model(&self) -> &ModelId {
        &self.model
    }

    pub fn agent(&self) -> &AgentId {
        &self.agent
    }

    pub fn head_sha(&self) -> &HeadSha {
        &self.head_sha
    }

    pub fn revision(&self) -> InputRevision {
        self.revision
    }

    pub fn matches(&self, choice: &ResolvedReviewModel<'_>) -> bool {
        self.model == *choice.model().id()
            && self.prompt == *choice.prompt_selection()
            && self.agent == *choice.agent().id()
            && self.prompt_sha256 == *choice.prompt().hash()
            && self.format_sha256
                == crate::prompt_builder::rules_hash(choice.agent().runner().kind())
            && self.execution_sha256 == *choice.execution().hash()
            && self.runner_sha256 == *choice.agent().runner().hash()
            && self.image.matches(choice.image())
    }

    fn matches_round(&self, round: &RoundRecord) -> bool {
        self.model == *round.model()
            && self.prompt == *round.prompt_selection()
            && self.agent == *round.agent()
            && self.head_sha == *round.head_sha()
            && self.revision == round.revision()
            && self.prompt_sha256 == *round.prompt_hash()
            && self.format_sha256 == *round.format_hash()
            && self.execution_sha256 == *round.execution_hash()
            && self.runner_sha256 == *round.runner_hash()
            && self.image.checksum() == round.image_hash()
            && self.image.config_checksum() == round.image_config_hash()
    }
}

impl ReviewRequest {
    pub fn key(&self) -> &PrKey {
        &self.key
    }

    pub fn head_sha(&self) -> &HeadSha {
        &self.head_sha
    }

    pub fn authorization(&self) -> Authorization {
        self.authorization
    }

    pub fn revision(&self) -> InputRevision {
        self.revision
    }

    pub fn discussion(&self) -> Option<&ObservedDiscussion> {
        self.discussion.as_ref()
    }

    pub fn model_validation(&self) -> Option<&ModelValidation> {
        self.model_validation.as_ref()
    }

    pub fn display_context(&self) -> Option<&RequestDisplayContext> {
        self.display_context.as_ref()
    }

    pub fn ensure_inspected(
        &self,
        inspected_head: &HeadSha,
        inspected_revision: InputRevision,
    ) -> Result<(), StateError> {
        if &self.head_sha != inspected_head {
            return Err(StateError::HeadMismatch {
                inspected: inspected_head.clone(),
                recorded: self.head_sha.clone(),
            });
        }
        if self.revision != inspected_revision {
            return Err(StateError::RevisionMismatch {
                inspected: inspected_revision,
                recorded: self.revision,
            });
        }
        if self.discussion.is_none() {
            return Err(StateError::DiscussionNotObserved(self.key.clone()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    schema_version: u32,
    requests: Vec<ReviewRequest>,
    #[serde(default)]
    request_revision_floor: u64,
    rounds: Vec<RoundRecord>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            requests: Vec::new(),
            request_revision_floor: 0,
            rounds: Vec::new(),
        }
    }
}

impl State {
    /// Retain existing requests and drafts when upgrading supported local state.
    pub fn migrate_legacy(&mut self) -> Result<bool, StateError> {
        if matches!(self.schema_version, 5..=7) {
            self.schema_version = SCHEMA_VERSION;
            self.validate()?;
            return Ok(true);
        }
        self.validate()?;
        Ok(false)
    }

    pub fn validate(&self) -> Result<(), StateError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(StateError::UnsupportedSchema(self.schema_version));
        }
        let mut seen = HashSet::new();
        for request in &self.requests {
            if !seen.insert(&request.key) {
                return Err(StateError::DuplicateRequest(request.key.clone()));
            }
            if request.authorization == Authorization::OneRound && request.discussion.is_none() {
                return Err(StateError::DiscussionNotObserved(request.key.clone()));
            }
            if let Some(validation) = &request.model_validation {
                if request.head_sha != validation.head_sha {
                    return Err(StateError::HeadMismatch {
                        inspected: validation.head_sha.clone(),
                        recorded: request.head_sha.clone(),
                    });
                }
                if request.revision != validation.revision {
                    return Err(StateError::RevisionMismatch {
                        inspected: validation.revision,
                        recorded: request.revision,
                    });
                }
                if request.discussion.is_none() {
                    return Err(StateError::DiscussionNotObserved(request.key.clone()));
                }
                if request.authorization == Authorization::AwaitingLead {
                    return Err(StateError::AwaitingAuthorization(request.key.clone()));
                }
            }
            if let Some(context) = &request.display_context {
                if request.head_sha != context.head_sha {
                    return Err(StateError::HeadMismatch {
                        inspected: context.head_sha.clone(),
                        recorded: request.head_sha.clone(),
                    });
                }
                if request.revision != context.revision {
                    return Err(StateError::RevisionMismatch {
                        inspected: context.revision,
                        recorded: request.revision,
                    });
                }
            }
        }
        let mut round_ids = HashSet::new();
        let mut blocking_keys = HashSet::new();
        let mut published_review_ids = HashSet::new();
        for round in &self.rounds {
            round
                .validate()
                .map_err(|_| StateError::InvalidRound(round.id().to_string()))?;
            if !round_ids.insert(round.id()) {
                return Err(StateError::InvalidRound(round.id().to_string()));
            }
            if !seen.contains(round.key()) {
                return Err(StateError::InvalidRound(round.id().to_string()));
            }
            if !self.task_matches_history(round) {
                return Err(StateError::InvalidRound(round.id().to_string()));
            }
            if round.blocks_new_round() && !blocking_keys.insert(round.key()) {
                return Err(StateError::InvalidRound(round.id().to_string()));
            }
            if let Some(receipt) = round.receipt() {
                if !published_review_ids.insert(receipt.review_id()) {
                    return Err(StateError::InvalidRound(round.id().to_string()));
                }
            }
        }
        Ok(())
    }

    fn task_matches_history(&self, round: &RoundRecord) -> bool {
        match round.task().map(|task| task.scope()) {
            Some(crate::prompt_builder::ReviewScope::Incremental { since, review_id }) => self
                .rounds
                .iter()
                .take_while(|previous| previous.id() != round.id())
                .any(|previous| {
                    previous.key() == round.key()
                        && previous.receipt().is_some_and(|receipt| {
                            receipt.review_id() == review_id.get() && receipt.commit_id() == since
                        })
                }),
            Some(crate::prompt_builder::ReviewScope::Full) | None => true,
        }
    }

    /// Resolve the default scope from this PR's confirmed publications only.
    /// The caller must verify ancestry before retaining an incremental candidate.
    pub fn review_scope(
        &self,
        key: &PrKey,
        mode: crate::prompt_builder::ReviewMode,
    ) -> crate::prompt_builder::ReviewScope {
        let previous = self
            .rounds
            .iter()
            .rev()
            .filter(|round| round.key() == key)
            .find_map(|round| round.receipt());
        crate::prompt_builder::scope(mode, previous)
    }

    /// Requests currently managed by the operator.
    pub fn requests(&self) -> &[ReviewRequest] {
        &self.requests
    }

    pub fn rounds(&self) -> &[RoundRecord] {
        &self.rounds
    }

    pub fn round(&self, id: &RoundId) -> Option<&RoundRecord> {
        self.rounds.iter().find(|round| round.id() == id)
    }

    pub fn latest_round(&self, key: &PrKey) -> Option<&RoundRecord> {
        self.rounds.iter().rev().find(|round| round.key() == key)
    }

    pub fn begin_round(
        &mut self,
        round: RoundRecord,
        choice: &ResolvedReviewModel<'_>,
    ) -> Result<(), RoundStateError> {
        if self.round(round.id()).is_some() {
            return Err(RoundStateError::DuplicateId(round.id().clone()));
        }
        if let Some(blocking) = self
            .rounds
            .iter()
            .find(|existing| existing.key() == round.key() && existing.blocks_new_round())
        {
            return Err(RoundStateError::BlocksNewRound(blocking.id().clone()));
        }
        if let Some(published) = self.rounds.iter().find(|existing| {
            existing.key() == round.key()
                && existing.status() == RoundStatus::Published
                && existing.revision() == round.revision()
        }) {
            return Err(RoundStateError::InputsAlreadyReviewed(
                published.id().clone(),
            ));
        }
        let request = self
            .get(round.key())
            .ok_or_else(|| StateError::RequestNotFound(round.key().clone()))?;
        request.ensure_inspected(round.head_sha(), round.revision())?;
        if request.authorization() == Authorization::AwaitingLead {
            return Err(StateError::AwaitingAuthorization(round.key().clone()).into());
        }
        let image = choice.image().identity();
        if request.discussion() != Some(round.discussion())
            || !self.task_matches_history(&round)
            || !request
                .model_validation()
                .is_some_and(|validation| validation.matches(choice))
            || round.model() != choice.model().id()
            || round.prompt_selection() != choice.prompt_selection()
            || round.agent() != choice.agent().id()
            || round.prompt_hash() != choice.prompt().hash()
            || round.format_hash()
                != &crate::prompt_builder::rules_hash(choice.agent().runner().kind())
            || round.execution_hash() != choice.execution().hash()
            || round.runner_hash() != choice.agent().runner().hash()
            || round.image_hash() != image.checksum()
            || round.image_config_hash() != image.config_checksum()
        {
            return Err(RoundStateError::ModelNotValidated);
        }
        self.rounds.push(round);
        Ok(())
    }

    pub fn dispatch_round(&mut self, id: &RoundId, at: u64) -> Result<(), RoundStateError> {
        let index = self
            .rounds
            .iter()
            .position(|round| round.id() == id)
            .ok_or_else(|| RoundStateError::NotFound(id.clone()))?;
        let round = &self.rounds[index];
        if round.status() != RoundStatus::Starting {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        let request = self
            .get(round.key())
            .ok_or_else(|| StateError::RequestNotFound(round.key().clone()))?;
        request.ensure_inspected(round.head_sha(), round.revision())?;
        if request.discussion() != Some(round.discussion())
            || request.authorization() == Authorization::AwaitingLead
            || !request
                .model_validation()
                .is_some_and(|validation| validation.matches_round(round))
        {
            return Err(RoundStateError::ModelNotValidated);
        }
        let key = round.key().clone();
        let request = self.request_mut(&key)?;
        match request.authorization {
            Authorization::OneRound => {
                request.authorization = Authorization::AwaitingLead;
                request.model_validation = None;
            }
            Authorization::PrCycle => {}
            Authorization::AwaitingLead => {
                return Err(StateError::AwaitingAuthorization(key).into());
            }
        }
        self.rounds[index].mark_running(at);
        Ok(())
    }

    pub fn complete_round(
        &mut self,
        id: &RoundId,
        at: u64,
        freshness: Freshness,
    ) -> Result<(), RoundStateError> {
        let round = self.round_mut(id)?;
        if round.status() != RoundStatus::Running {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        round.mark_draft(at, freshness);
        Ok(())
    }

    pub fn mark_round_cleaned(&mut self, id: &RoundId) -> Result<(), RoundStateError> {
        let round = self.round_mut(id)?;
        round.mark_cleaned();
        Ok(())
    }

    pub fn reject_round(
        &mut self,
        key: &PrKey,
        id: &RoundId,
        body_hash: &PublicationHash,
        operator: String,
        at: u64,
    ) -> Result<RejectOutcome, RoundStateError> {
        let index = self
            .rounds
            .iter()
            .position(|round| round.id() == id)
            .ok_or_else(|| RoundStateError::NotFound(id.clone()))?;
        let round = &self.rounds[index];
        if round.key() != key {
            return Err(RoundStateError::WrongRequest {
                round: id.clone(),
                request: key.clone(),
            });
        }
        match round.status() {
            RoundStatus::Rejected => {
                ensure_body_hash(round, body_hash)?;
                return Ok(RejectOutcome::AlreadyRejected);
            }
            RoundStatus::AwaitingDecision => {}
            RoundStatus::Publishing | RoundStatus::PublicationUnknown | RoundStatus::Published => {
                return Err(RoundStateError::WrongStatus(id.clone()));
            }
            RoundStatus::Starting
            | RoundStatus::Running
            | RoundStatus::Failed
            | RoundStatus::Interrupted => return Err(RoundStateError::WrongStatus(id.clone())),
        }
        if round.cleanup_pending() {
            return Err(RoundStateError::CleanupPending(id.clone()));
        }
        ensure_body_hash(round, body_hash)?;
        let clear_validation = self
            .get(key)
            .and_then(ReviewRequest::model_validation)
            .is_some_and(|validation| validation.matches_round(round));
        let request = self.request_mut(key)?;
        if clear_validation {
            request.model_validation = None;
        }
        self.rounds[index].mark_rejected(operator, at);
        Ok(RejectOutcome::Rejected)
    }

    pub fn seal_round(&mut self, id: &RoundId, seal: SealedBody) -> Result<bool, RoundStateError> {
        let round = self.round_mut(id)?;
        if !round.status().has_saved_draft() {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        Ok(round.seal(seal)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reserve_publication(
        &mut self,
        key: &PrKey,
        id: &RoundId,
        body_hash: &PublicationHash,
        operator: String,
        expected_publisher_login: String,
        publisher_id: std::num::NonZeroU64,
        preexisting_review_ids: Vec<std::num::NonZeroU64>,
        at: u64,
    ) -> Result<u64, RoundStateError> {
        let recorded = self
            .get(key)
            .ok_or_else(|| StateError::RequestNotFound(key.clone()))?;
        let current_round = self
            .round(id)
            .ok_or_else(|| RoundStateError::NotFound(id.clone()))?;
        recorded.ensure_inspected(current_round.head_sha(), current_round.revision())?;
        if recorded.discussion() != Some(current_round.discussion()) {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        let round = self.round_mut_for(key, id)?;
        if round.status() != RoundStatus::AwaitingDecision {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        if round.cleanup_pending() {
            return Err(RoundStateError::CleanupPending(id.clone()));
        }
        ensure_body_hash(round, body_hash)?;
        Ok(round.reserve_publication(
            operator,
            expected_publisher_login,
            publisher_id,
            preexisting_review_ids,
            at,
        )?)
    }

    pub fn mark_publication_dispatched(
        &mut self,
        id: &RoundId,
        attempt_id: u64,
        at: u64,
    ) -> Result<(), RoundStateError> {
        let round = self.current_publication_round(id, attempt_id)?;
        if round
            .current_attempt()
            .is_none_or(|attempt| attempt.outcome() != AttemptOutcome::Reserved)
        {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        round.mark_publication_dispatched(at);
        Ok(())
    }

    pub fn finish_publication_attempt(
        &mut self,
        id: &RoundId,
        attempt_id: u64,
        outcome: AttemptOutcome,
        at: u64,
    ) -> Result<(), RoundStateError> {
        let round = self.current_publication_round(id, attempt_id)?;
        if !matches!(
            outcome,
            AttemptOutcome::DefinitiveFailure | AttemptOutcome::Unknown
        ) {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        if outcome == AttemptOutcome::Unknown
            && round
                .current_attempt()
                .is_none_or(|attempt| attempt.outcome() != AttemptOutcome::Dispatched)
        {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        if outcome == AttemptOutcome::DefinitiveFailure && round.status() != RoundStatus::Publishing
        {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        round.finish_publication_attempt(outcome, at);
        Ok(())
    }

    pub fn record_publication(
        &mut self,
        id: &RoundId,
        attempt_id: u64,
        receipt: PublicationReceipt,
        at: u64,
    ) -> Result<(), RoundStateError> {
        let round = self.current_publication_round(id, attempt_id)?;
        let attempt = round
            .current_attempt()
            .ok_or_else(|| RoundStateError::WrongStatus(id.clone()))?;
        if !matches!(
            attempt.outcome(),
            AttemptOutcome::Dispatched | AttemptOutcome::Unknown
        ) {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        if attempt.is_preexisting(receipt.review_id()) {
            return Err(crate::publication::PublicationStateError::PreexistingReview.into());
        }
        if receipt.commit_id() != round.head_sha()
            || receipt.publisher_id() != attempt.publisher_id()
        {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        round.set_receipt(receipt, at);
        Ok(())
    }

    pub fn record_recovered_publication(
        &mut self,
        id: &RoundId,
        attempt_id: u64,
        receipt: PublicationReceipt,
        operator: String,
        at: u64,
    ) -> Result<(), RoundStateError> {
        self.record_publication(id, attempt_id, receipt, at)?;
        self.round_mut(id)?.confirm_recovery(operator, at);
        Ok(())
    }

    pub fn confirm_not_posted(
        &mut self,
        id: &RoundId,
        attempt_id: u64,
        operator: String,
        at: u64,
    ) -> Result<(), RoundStateError> {
        let round = self.current_publication_round(id, attempt_id)?;
        if round.current_attempt().is_none_or(|attempt| {
            !matches!(
                attempt.outcome(),
                AttemptOutcome::Dispatched | AttemptOutcome::Unknown
            )
        }) {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        round.confirm_not_posted(operator, at);
        Ok(())
    }

    pub fn confirmed_review_ids(&self, key: &PrKey) -> Vec<u64> {
        self.rounds
            .iter()
            .filter(|round| round.key() == key)
            .filter_map(|round| round.receipt().map(|receipt| receipt.review_id()))
            .collect()
    }

    pub fn has_unresolved_publication(&self, key: &PrKey) -> bool {
        self.rounds.iter().any(|round| {
            round.key() == key
                && matches!(
                    round.status(),
                    RoundStatus::Publishing | RoundStatus::PublicationUnknown
                )
        })
    }

    fn round_mut_for(
        &mut self,
        key: &PrKey,
        id: &RoundId,
    ) -> Result<&mut RoundRecord, RoundStateError> {
        let round = self.round_mut(id)?;
        if round.key() != key {
            return Err(RoundStateError::WrongRequest {
                round: id.clone(),
                request: key.clone(),
            });
        }
        Ok(round)
    }

    fn current_publication_round(
        &mut self,
        id: &RoundId,
        attempt_id: u64,
    ) -> Result<&mut RoundRecord, RoundStateError> {
        let round = self.round_mut(id)?;
        if !matches!(
            round.status(),
            RoundStatus::Publishing | RoundStatus::PublicationUnknown
        ) || round
            .current_attempt()
            .is_none_or(|attempt| attempt.id() != attempt_id)
        {
            return Err(
                crate::publication::PublicationStateError::AttemptNotCurrent(attempt_id).into(),
            );
        }
        Ok(round)
    }

    pub fn fail_round(
        &mut self,
        id: &RoundId,
        at: u64,
        failure: FailureKind,
        interrupted: bool,
        incomplete_log: bool,
    ) -> Result<(), RoundStateError> {
        let round = self.round_mut(id)?;
        if !matches!(round.status(), RoundStatus::Starting | RoundStatus::Running) {
            return Err(RoundStateError::WrongStatus(id.clone()));
        }
        round.mark_failed(at, failure, interrupted, incomplete_log);
        Ok(())
    }

    fn round_mut(&mut self, id: &RoundId) -> Result<&mut RoundRecord, RoundStateError> {
        self.rounds
            .iter_mut()
            .find(|round| round.id() == id)
            .ok_or_else(|| RoundStateError::NotFound(id.clone()))
    }

    /// Look up a managed request, so removed PRs cannot authorize further work.
    pub fn get(&self, key: &PrKey) -> Option<&ReviewRequest> {
        self.requests.iter().find(|request| request.key == *key)
    }

    pub fn record_request(
        &mut self,
        key: PrKey,
        head_sha: HeadSha,
    ) -> Result<RecordOutcome, StateError> {
        if self.has_unresolved_publication(&key) {
            return Err(StateError::PublicationUnresolved(key));
        }
        if let Some(request) = self.requests.iter_mut().find(|request| request.key == key) {
            if request.head_sha == head_sha {
                return Ok(RecordOutcome::Unchanged);
            }
            let next_revision = request.revision.next()?;
            request.head_sha = head_sha;
            request.revision = next_revision;
            request.discussion = None;
            request.model_validation = None;
            request.display_context = None;
            return Ok(match request.authorization {
                Authorization::OneRound => {
                    request.authorization = Authorization::AwaitingLead;
                    RecordOutcome::HeadChangedAuthorizationReset
                }
                Authorization::AwaitingLead | Authorization::PrCycle => {
                    RecordOutcome::HeadChangedAuthorizationPreserved
                }
            });
        }
        self.requests.push(ReviewRequest {
            key,
            head_sha,
            authorization: Authorization::AwaitingLead,
            revision: InputRevision::new(
                self.request_revision_floor
                    .checked_add(1)
                    .ok_or(StateError::RevisionOverflow)?,
            )?,
            discussion: None,
            model_validation: None,
            display_context: None,
        });
        Ok(RecordOutcome::New)
    }

    pub fn refresh(
        &mut self,
        key: &PrKey,
        head_sha: &HeadSha,
        discussion: &ObservedDiscussion,
    ) -> Result<RefreshOutcome, StateError> {
        if self.has_unresolved_publication(key) {
            return Err(StateError::PublicationUnresolved(key.clone()));
        }
        let request = self.request_mut(key)?;
        let head_changed = &request.head_sha != head_sha;
        let discussion_changed = request.discussion.as_ref() != Some(discussion);
        if !head_changed && !discussion_changed {
            return Ok(RefreshOutcome::Unchanged);
        }
        let next_revision = request.revision.next()?;
        let authorization_cleared = request.authorization == Authorization::OneRound;
        request.head_sha = head_sha.clone();
        request.discussion = Some(discussion.clone());
        request.revision = next_revision;
        request.model_validation = None;
        request.display_context = None;
        if authorization_cleared {
            request.authorization = Authorization::AwaitingLead;
        }
        Ok(RefreshOutcome::Updated {
            head_changed,
            discussion_changed,
            authorization_cleared,
        })
    }

    pub fn authorize(
        &mut self,
        key: &PrKey,
        inspected_head: &HeadSha,
        inspected_revision: InputRevision,
        scope: AuthorizationScope,
    ) -> Result<bool, StateError> {
        let request = self.request_mut(key)?;
        request.ensure_inspected(inspected_head, inspected_revision)?;
        let authorization = Authorization::from(scope);
        let changed = request.authorization != authorization;
        request.authorization = authorization;
        if changed {
            request.model_validation = None;
        }
        Ok(changed)
    }

    pub fn record_display_context(
        &mut self,
        key: &PrKey,
        context: RequestDisplayContext,
    ) -> DisplayContextOutcome {
        let Some(request) = self.requests.iter_mut().find(|request| request.key == *key) else {
            return DisplayContextOutcome::Discarded;
        };
        if request.head_sha != context.head_sha || request.revision != context.revision {
            return DisplayContextOutcome::Discarded;
        }
        let changed = request.display_context.as_ref() != Some(&context);
        request.display_context = Some(context);
        if changed {
            DisplayContextOutcome::Saved
        } else {
            DisplayContextOutcome::AlreadyCurrent
        }
    }

    pub fn validate_model(
        &mut self,
        preparation: &Preparation,
        inspected_head: &HeadSha,
        inspected_revision: InputRevision,
        choice: &ResolvedReviewModel<'_>,
        image: &VerifiedImage<'_>,
    ) -> Result<bool, ModelValidationError> {
        let request = self.request_mut(preparation.key())?;
        request.ensure_inspected(inspected_head, inspected_revision)?;
        if preparation.head_sha() != inspected_head
            || preparation.revision() != inspected_revision
            || preparation.authorization() != request.authorization
        {
            return Err(ModelValidationError::StalePreparation);
        }
        if !preparation.readiness().permits_validation() {
            return Err(ModelValidationError::Blocked(preparation.readiness()));
        }
        if !preparation.allows_choice(choice) {
            return Err(ModelValidationError::ModelNotPrepared(
                choice.model().id().clone(),
            ));
        }
        if !image.matches(choice.image()) {
            return Err(ModelValidationError::ArchiveNotVerified);
        }
        let validation = ModelValidation {
            model: choice.model().id().clone(),
            prompt: choice.prompt_selection().clone(),
            agent: choice.agent().id().clone(),
            head_sha: inspected_head.clone(),
            revision: inspected_revision,
            prompt_sha256: choice.prompt().hash().clone(),
            format_sha256: crate::prompt_builder::rules_hash(choice.agent().runner().kind()),
            execution_sha256: choice.execution().hash().clone(),
            runner_sha256: choice.agent().runner().hash().clone(),
            image: choice.image().identity(),
        };
        let changed = request.model_validation.as_ref() != Some(&validation);
        request.model_validation = Some(validation);
        Ok(changed)
    }

    pub fn revoke(&mut self, key: &PrKey) -> Result<bool, StateError> {
        let request = self.request_mut(key)?;
        let changed = request.authorization != Authorization::AwaitingLead;
        request.authorization = Authorization::AwaitingLead;
        let validation_cleared = request.model_validation.take().is_some();
        Ok(changed || validation_cleared)
    }

    /// Forget a PR and its rounds, returning the round IDs whose files must be deleted.
    pub fn unmanage(&mut self, key: &PrKey) -> Result<Vec<RoundId>, StateError> {
        let index = self
            .requests
            .iter()
            .position(|request| request.key == *key)
            .ok_or_else(|| StateError::RequestNotFound(key.clone()))?;
        if let Some(round) = self
            .rounds
            .iter()
            .find(|round| round.key() == key && round_prevents_unmanagement(round))
        {
            return Err(StateError::UnmanagementBlocked(round.id().clone()));
        }
        let request = self.requests.remove(index);
        // A global floor prevents old inspected inputs from matching a re-added PR
        // without retaining a tombstone containing its identity or review history.
        self.request_revision_floor = self.request_revision_floor.max(request.revision.get());
        let mut removed = Vec::new();
        self.rounds.retain(|round| {
            if round.key() != key {
                return true;
            }
            self.request_revision_floor = self.request_revision_floor.max(round.revision().get());
            removed.push(round.id().clone());
            false
        });
        Ok(removed)
    }

    fn request_mut(&mut self, key: &PrKey) -> Result<&mut ReviewRequest, StateError> {
        self.requests
            .iter_mut()
            .find(|request| request.key == *key)
            .ok_or_else(|| StateError::RequestNotFound(key.clone()))
    }
}

fn round_prevents_unmanagement(round: &RoundRecord) -> bool {
    round.cleanup_pending()
        || match round.status() {
            RoundStatus::Starting
            | RoundStatus::Running
            | RoundStatus::Publishing
            | RoundStatus::PublicationUnknown => true,
            RoundStatus::AwaitingDecision
            | RoundStatus::Published
            | RoundStatus::Rejected
            | RoundStatus::Failed
            | RoundStatus::Interrupted => false,
        }
}

fn ensure_body_hash(
    round: &RoundRecord,
    body_hash: &PublicationHash,
) -> Result<(), RoundStateError> {
    if round.sealed_body().map(|seal| seal.hash()) != Some(body_hash) {
        return Err(crate::publication::PublicationStateError::BodyHashMismatch.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ReviewConfig;
    use crate::preparation::{CiObservation, CiState, PullAvailability, PullObservation, prepare};
    use crate::{CommentFingerprint, CommentHash, CommentSource};
    use std::num::NonZeroU64;

    const HEAD_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HEAD_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn key() -> PrKey {
        PrKey::new("owner/repo", 42).unwrap()
    }

    fn head(value: impl Into<String>) -> HeadSha {
        HeadSha::new(value).unwrap()
    }

    fn revision(value: u64) -> InputRevision {
        InputRevision::new(value).unwrap()
    }

    fn test_seal(id: &RoundId) -> SealedBody {
        SealedBody::new("Finding", id.as_str(), PublicationHash::of(b"saved draft"))
    }

    fn test_hash(id: &RoundId) -> PublicationHash {
        test_seal(id).hash().clone()
    }

    fn discussion(comments: &[(CommentSource, u64, u8)]) -> ObservedDiscussion {
        let comments = comments
            .iter()
            .map(|(source, id, digest)| {
                CommentFingerprint::new(
                    *source,
                    NonZeroU64::new(*id).unwrap(),
                    CommentHash::from_digest([*digest; 32]),
                )
            })
            .collect();
        ObservedDiscussion::new(NonZeroU64::new(7).unwrap(), comments).unwrap()
    }

    fn display_context(head_sha: HeadSha, revision: InputRevision) -> RequestDisplayContext {
        RequestDisplayContext::new(
            PullDisplay::new("Fix login redirect", "alice", PullDisplayState::Open, false),
            head_sha,
            revision,
            Some(123),
            Some(CiState::Green),
            RefreshOutcome::Updated {
                head_changed: false,
                discussion_changed: true,
                authorization_cleared: false,
            },
        )
    }

    #[test]
    fn display_context_persists_and_is_discarded_when_inputs_change() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        let revision = state.get(&key()).unwrap().revision();
        let context = display_context(head(HEAD_A), revision);

        assert_eq!(
            state.record_display_context(&key(), context.clone()),
            DisplayContextOutcome::Saved
        );
        state.validate().unwrap();
        let persisted = serde_json::to_value(&state).unwrap();
        let mut state: State = serde_json::from_value(persisted).unwrap();
        assert_eq!(state.get(&key()).unwrap().display_context(), Some(&context));

        assert_eq!(
            state.record_display_context(&key(), display_context(head(HEAD_B), revision)),
            DisplayContextOutcome::Discarded
        );
        state
            .refresh(
                &key(),
                &head(HEAD_A),
                &discussion(&[(CommentSource::IssueComment, 1, 1)]),
            )
            .unwrap();
        assert_eq!(state.get(&key()).unwrap().display_context(), None);

        let revision = state.get(&key()).unwrap().revision();
        assert_eq!(
            state.record_display_context(&key(), display_context(head(HEAD_A), revision)),
            DisplayContextOutcome::Saved
        );
        state.record_request(key(), head(HEAD_B)).unwrap();
        assert_eq!(state.get(&key()).unwrap().display_context(), None);
    }

    #[test]
    fn display_context_rejects_unknown_fields_and_input_mismatches() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        let revision = state.get(&key()).unwrap().revision();
        let context = display_context(head(HEAD_A), revision);
        assert_eq!(
            state.record_display_context(&key(), context),
            DisplayContextOutcome::Saved
        );

        let mut unknown_field = serde_json::to_value(&state).unwrap();
        unknown_field["requests"][0]["display_context"]["unexpected"] = "value".into();
        let error = serde_json::from_value::<State>(unknown_field).unwrap_err();
        assert!(
            error.to_string().contains("unknown field `unexpected`"),
            "{error}"
        );

        let mut mismatched = serde_json::to_value(&state).unwrap();
        mismatched["requests"][0]["display_context"]["head_sha"] = HEAD_B.into();
        let mismatched: State = serde_json::from_value(mismatched).unwrap();
        assert_eq!(
            mismatched.validate(),
            Err(StateError::HeadMismatch {
                inspected: head(HEAD_B),
                recorded: head(HEAD_A),
            })
        );
    }

    #[test]
    fn recording_display_context_for_a_removed_request_is_not_an_error() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        let revision = state.get(&key()).unwrap().revision();
        state.unmanage(&key()).unwrap();

        assert_eq!(
            state.record_display_context(&key(), display_context(head(HEAD_A), revision)),
            DisplayContextOutcome::Discarded
        );
    }

    #[test]
    fn one_round_authorization_expires_when_head_changes() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        state
            .authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::OneRound,
            )
            .unwrap();

        assert_eq!(
            state.record_request(key(), head(HEAD_B)).unwrap(),
            RecordOutcome::HeadChangedAuthorizationReset
        );
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::AwaitingLead
        );
    }

    #[test]
    fn authorization_rejects_a_head_changed_since_the_lead_checked_status() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        let seen_head = state.get(&key()).unwrap().head_sha().clone();
        state.record_request(key(), head(HEAD_B)).unwrap();

        assert_eq!(
            state.authorize(
                &key(),
                &seen_head,
                revision(2),
                AuthorizationScope::OneRound
            ),
            Err(StateError::HeadMismatch {
                inspected: head(HEAD_A),
                recorded: head(HEAD_B),
            })
        );
        let request = state.get(&key()).unwrap();
        assert_eq!(request.head_sha(), &head(HEAD_B));
        assert_eq!(request.authorization(), Authorization::AwaitingLead);

        state
            .refresh(&key(), &head(HEAD_B), &discussion(&[]))
            .unwrap();
        assert!(
            state
                .authorize(
                    &key(),
                    &head(HEAD_B),
                    revision(4),
                    AuthorizationScope::OneRound
                )
                .unwrap()
        );
    }

    #[test]
    fn cycle_authorization_survives_head_change_and_can_be_revoked() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        state
            .authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::PrCycle,
            )
            .unwrap();

        assert_eq!(
            state.record_request(key(), head(HEAD_B)).unwrap(),
            RecordOutcome::HeadChangedAuthorizationPreserved
        );
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::PrCycle
        );
        state.revoke(&key()).unwrap();
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::AwaitingLead
        );
    }

    #[test]
    fn invalid_identifiers_fail_at_construction_and_deserialization() {
        assert_eq!(HeadSha::new("not-a-sha"), Err(StateError::InvalidHeadSha));
        assert_eq!(
            HeadSha::new("g".repeat(40)),
            Err(StateError::InvalidHeadSha)
        );
        assert_eq!(
            HeadSha::new("A".repeat(64)).unwrap().as_str(),
            "a".repeat(64)
        );
        assert!(PrKey::new("owner/repo/extra", 42).is_err());
        assert_eq!(
            PrKey::new("owner/repo", 0),
            Err(StateError::InvalidPrNumber)
        );

        for (raw_key, expected_error) in [
            (
                serde_json::json!({"repository": "owner/repo", "number": 0}),
                "PR number must be greater than zero",
            ),
            (
                serde_json::json!({"repository": "owner/repo/extra", "number": 42}),
                "repository must be a valid GitHub owner/name",
            ),
        ] {
            let invalid_state = serde_json::json!({
                "schema_version": 8,
                "rounds": [],
                "requests": [{"key": raw_key, "head_sha": HEAD_A, "authorization": "awaiting_lead", "revision": 1, "discussion": null, "model_validation": null}]
            });
            let error = serde_json::from_value::<State>(invalid_state).unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
        }
        let invalid_head = serde_json::json!({
            "schema_version": 8,
            "rounds": [],
            "requests": [
                {"key": {"repository": "owner/repo", "number": 42}, "head_sha": "not-a-sha", "authorization": "awaiting_lead", "revision": 1, "discussion": null, "model_validation": null}
            ]
        });
        let error = serde_json::from_value::<State>(invalid_head).unwrap_err();
        assert!(
            error.to_string().contains("head SHA must contain 40 or 64"),
            "{error}"
        );
    }

    #[test]
    fn repository_and_sha_case_cannot_create_a_second_request() {
        let mut state = State::default();
        let mixed_case_key = PrKey::new("Owner/Repo", 42).unwrap();
        let uppercase_head = head(HEAD_A.to_ascii_uppercase());
        state
            .record_request(mixed_case_key, uppercase_head.clone())
            .unwrap();
        state
            .refresh(&key(), &uppercase_head, &discussion(&[]))
            .unwrap();
        state
            .authorize(
                &key(),
                &uppercase_head,
                revision(2),
                AuthorizationScope::OneRound,
            )
            .unwrap();

        assert_eq!(
            state.record_request(key(), head(HEAD_A)).unwrap(),
            RecordOutcome::Unchanged
        );
        assert_eq!(state.requests().len(), 1);
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::OneRound
        );
    }

    #[test]
    fn state_json_keeps_its_shape_and_normalizes_identifiers() {
        let raw = serde_json::json!({
            "schema_version": 8,
            "rounds": [],
            "requests": [
                {
                    "key": {"repository": "Owner/Repo", "number": 42},
                    "head_sha": HEAD_A.to_ascii_uppercase(),
                    "authorization": "awaiting_lead",
                    "revision": 1,
                    "discussion": null,
                    "model_validation": null
                }
            ]
        });
        let state: State = serde_json::from_value(raw).unwrap();
        state.validate().unwrap();
        assert_eq!(state.get(&key()).unwrap().head_sha(), &head(HEAD_A));

        let serialized = serde_json::to_value(&state).unwrap();
        assert_eq!(serialized["requests"][0]["key"]["repository"], "owner/repo");
        assert_eq!(serialized["requests"][0]["key"]["number"], 42);
        assert_eq!(serialized["requests"][0]["head_sha"], HEAD_A);
        assert_eq!(serialized["requests"][0]["authorization"], "awaiting_lead");
        assert_eq!(serialized["schema_version"], 8);
        assert_eq!(serialized["rounds"], serde_json::json!([]));
        assert_eq!(serialized["requests"][0]["revision"], 1);
        assert!(serialized["requests"][0]["discussion"].is_null());
        assert!(serialized["requests"][0]["model_validation"].is_null());
    }

    #[test]
    fn corrupt_or_future_state_is_rejected() {
        let duplicate = serde_json::json!({
            "schema_version": 8,
            "rounds": [],
            "requests": [
                {"key": {"repository": "owner/repo", "number": 42}, "head_sha": HEAD_A, "authorization": "one_round", "revision": 1, "discussion": {"author_id": 7, "comments": []}, "model_validation": null},
                {"key": {"repository": "Owner/Repo", "number": 42}, "head_sha": HEAD_B, "authorization": "pr_cycle", "revision": 1, "discussion": null, "model_validation": null}
            ]
        });
        let state: State = serde_json::from_value(duplicate).unwrap();
        assert_eq!(state.validate(), Err(StateError::DuplicateRequest(key())));

        let future: State =
            serde_json::from_str(r#"{"schema_version":9,"requests":[],"rounds":[]}"#).unwrap();
        assert_eq!(future.validate(), Err(StateError::UnsupportedSchema(9)));
    }

    #[test]
    fn refresh_detects_head_and_author_discussion_changes_under_every_authorization() {
        let initial = discussion(&[
            (CommentSource::IssueComment, 1, 1),
            (CommentSource::ReviewComment, 2, 2),
        ]);
        let changes = [
            (head(HEAD_B), initial.clone(), true, false),
            (
                head(HEAD_A),
                discussion(&[
                    (CommentSource::IssueComment, 1, 1),
                    (CommentSource::ReviewComment, 2, 2),
                    (CommentSource::Review, 3, 3),
                ]),
                false,
                true,
            ),
            (
                head(HEAD_A),
                discussion(&[
                    (CommentSource::IssueComment, 1, 9),
                    (CommentSource::ReviewComment, 2, 2),
                ]),
                false,
                true,
            ),
            (
                head(HEAD_A),
                discussion(&[(CommentSource::IssueComment, 1, 1)]),
                false,
                true,
            ),
        ];
        for authorization in [
            Authorization::AwaitingLead,
            Authorization::OneRound,
            Authorization::PrCycle,
        ] {
            for (next_head, next_discussion, head_changed, discussion_changed) in &changes {
                let mut state = State::default();
                state.record_request(key(), head(HEAD_A)).unwrap();
                state.refresh(&key(), &head(HEAD_A), &initial).unwrap();
                match authorization {
                    Authorization::AwaitingLead => {}
                    Authorization::OneRound => {
                        state
                            .authorize(
                                &key(),
                                &head(HEAD_A),
                                revision(2),
                                AuthorizationScope::OneRound,
                            )
                            .unwrap();
                    }
                    Authorization::PrCycle => {
                        state
                            .authorize(
                                &key(),
                                &head(HEAD_A),
                                revision(2),
                                AuthorizationScope::PrCycle,
                            )
                            .unwrap();
                    }
                }
                assert_eq!(
                    state.refresh(&key(), next_head, next_discussion).unwrap(),
                    RefreshOutcome::Updated {
                        head_changed: *head_changed,
                        discussion_changed: *discussion_changed,
                        authorization_cleared: authorization == Authorization::OneRound,
                    }
                );
                let request = state.get(&key()).unwrap();
                assert_eq!(request.revision(), revision(3));
                assert_eq!(request.head_sha(), next_head);
                assert_eq!(request.discussion(), Some(next_discussion));
                assert_eq!(
                    request.authorization(),
                    if authorization == Authorization::OneRound {
                        Authorization::AwaitingLead
                    } else {
                        authorization
                    }
                );
                assert_eq!(
                    state.refresh(&key(), next_head, next_discussion).unwrap(),
                    RefreshOutcome::Unchanged
                );
                assert_eq!(state.get(&key()).unwrap().revision(), revision(3));
            }
        }
    }

    #[test]
    fn current_state_rejects_one_round_authorization_without_observed_discussion() {
        let state: State = serde_json::from_value(serde_json::json!({
            "schema_version": 8,
            "rounds": [],
            "requests": [{
                "key": {"repository": "owner/repo", "number": 42},
                "head_sha": HEAD_A,
                "authorization": "one_round",
                "revision": 1,
                "discussion": null,
                "model_validation": null
            }]
        }))
        .unwrap();
        assert_eq!(
            state.validate(),
            Err(StateError::DiscussionNotObserved(key()))
        );
    }

    #[test]
    fn new_authorization_requires_observed_discussion_after_request_or_manual_head_change() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        let before = serde_json::to_value(&state).unwrap();
        for scope in [AuthorizationScope::OneRound, AuthorizationScope::PrCycle] {
            assert_eq!(
                state.authorize(&key(), &head(HEAD_A), revision(1), scope),
                Err(StateError::DiscussionNotObserved(key()))
            );
            assert_eq!(serde_json::to_value(&state).unwrap(), before);
        }

        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        state
            .authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::PrCycle,
            )
            .unwrap();
        state.record_request(key(), head(HEAD_B)).unwrap();
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::PrCycle
        );
        assert_eq!(
            state.authorize(
                &key(),
                &head(HEAD_B),
                revision(3),
                AuthorizationScope::OneRound
            ),
            Err(StateError::DiscussionNotObserved(key()))
        );
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::PrCycle
        );
        state
            .refresh(&key(), &head(HEAD_B), &discussion(&[]))
            .unwrap();
        assert!(
            state
                .authorize(
                    &key(),
                    &head(HEAD_B),
                    revision(4),
                    AuthorizationScope::OneRound
                )
                .unwrap()
        );
    }

    #[test]
    fn changed_author_identity_advances_revision_and_failed_scope_switch_keeps_authorization() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        let original = discussion(&[]);
        state.refresh(&key(), &head(HEAD_A), &original).unwrap();
        state
            .authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::PrCycle,
            )
            .unwrap();
        let different_author =
            ObservedDiscussion::new(NonZeroU64::new(8).unwrap(), vec![]).unwrap();
        assert_eq!(
            state
                .refresh(&key(), &head(HEAD_A), &different_author)
                .unwrap(),
            RefreshOutcome::Updated {
                head_changed: false,
                discussion_changed: true,
                authorization_cleared: false,
            }
        );
        assert_eq!(
            state.authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::OneRound
            ),
            Err(StateError::RevisionMismatch {
                inspected: revision(2),
                recorded: revision(3),
            })
        );
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::PrCycle
        );
    }

    #[test]
    fn manual_head_change_advances_revision_and_discards_discussion() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        assert_eq!(
            state.record_request(key(), head(HEAD_A)).unwrap(),
            RecordOutcome::Unchanged
        );
        assert_eq!(state.get(&key()).unwrap().revision(), revision(2));
        state.record_request(key(), head(HEAD_B)).unwrap();
        let request = state.get(&key()).unwrap();
        assert_eq!(request.revision(), revision(3));
        assert!(request.discussion().is_none());
    }

    #[test]
    fn malformed_observations_and_revision_overflow_are_rejected() {
        let base = serde_json::json!({
            "schema_version": 8,
            "rounds": [],
            "requests": [{
                "key": {"repository": "owner/repo", "number": 42},
                "head_sha": HEAD_A,
                "authorization": "one_round",
                "revision": 1,
                "discussion": {"author_id": 7, "comments": []},
                "model_validation": null
            }]
        });
        for (field, replacement) in [
            ("revision", serde_json::json!(0)),
            (
                "discussion",
                serde_json::json!({"author_id": 0, "comments": []}),
            ),
            (
                "discussion",
                serde_json::json!({"author_id": 7, "comments": [{"source": "issue_comment", "id": 1, "sha256": "bad"}]}),
            ),
            (
                "discussion",
                serde_json::json!({"author_id": 7, "comments": [
                    {"source": "issue_comment", "id": 1, "sha256": "a".repeat(64)},
                    {"source": "issue_comment", "id": 1, "sha256": "b".repeat(64)}
                ]}),
            ),
        ] {
            let mut value = base.clone();
            value["requests"][0][field] = replacement;
            assert!(serde_json::from_value::<State>(value).is_err());
        }
        let mut missing_discussion = base.clone();
        missing_discussion["requests"][0]
            .as_object_mut()
            .unwrap()
            .remove("discussion");
        assert!(serde_json::from_value::<State>(missing_discussion).is_err());
        let mut value = base;
        value["requests"][0]["revision"] = serde_json::json!(u64::MAX);
        let mut state: State = serde_json::from_value(value).unwrap();
        assert_eq!(
            state.record_request(key(), head(HEAD_B)),
            Err(StateError::RevisionOverflow)
        );
        assert_eq!(
            state.refresh(&key(), &head(HEAD_B), &discussion(&[])),
            Err(StateError::RevisionOverflow)
        );
        assert_eq!(state.get(&key()).unwrap().head_sha(), &head(HEAD_A));
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::OneRound
        );
    }

    #[test]
    fn kubernetes_validation_persists_image_identity_and_rejects_retargeting() {
        let mut raw = serde_json::json!({
            "schema_version":8,
            "execution":crate::config::test_execution_json(),
            "models":[{"id":"model-alpha","coauthors":[]}],
            "agents":[{"id":"claude","models":["model-alpha"],"runner":crate::config::test_runner_json()}],
            "repositories":[{"name":"owner/repo","prompt_file":crate::config::test_prompt_file("review.md"),"review_models":["model-alpha"],"runners":[{
                "agent":"claude","oci_image":{
                    "reference":format!("registry.example.com/reviewer@sha256:{}","a".repeat(64)),
                    "config_path":std::env::temp_dir().join("image.config.json"),
                    "config_sha256":"c".repeat(64),
                }
            }]}]
        });
        raw["execution"]["driver"] = "kubernetes".into();
        let load = |raw: &serde_json::Value| {
            ReviewConfig::from_json(
                &serde_json::to_vec(raw).unwrap(),
                std::path::Path::new("config.json"),
            )
            .unwrap()
        };
        let config = load(&raw);
        let choices = config.review_models_for(&key()).unwrap();
        let choice = &choices[0];
        let head = head(HEAD_A);
        let discussion = discussion(&[]);
        let mut state = State::default();
        state.record_request(key(), head.clone()).unwrap();
        state.refresh(&key(), &head, &discussion).unwrap();
        state
            .authorize(&key(), &head, revision(2), AuthorizationScope::OneRound)
            .unwrap();
        let prepared = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&head, PullAvailability::Open),
            CiObservation::new(&head, CiState::Green),
            &choices,
            &HashSet::new(),
        )
        .unwrap();
        state
            .validate_model(
                &prepared,
                &head,
                revision(2),
                choice,
                &VerifiedImage::for_test(choice.image()),
            )
            .unwrap();
        let stored = serde_json::to_value(&state).unwrap();
        assert!(
            stored["requests"][0]["model_validation"]
                .get("vm_archive")
                .is_none()
        );
        assert_eq!(
            stored["requests"][0]["model_validation"]["oci_image"]["reference"],
            raw["repositories"][0]["runners"][0]["oci_image"]["reference"]
        );
        let mut restored: State = serde_json::from_value(stored.clone()).unwrap();
        assert!(
            restored
                .get(&key())
                .unwrap()
                .model_validation()
                .unwrap()
                .matches(choice)
        );
        for field in ["reference", "config_sha256", "config_path"] {
            let mut changed = raw.clone();
            changed["repositories"][0]["runners"][0]["oci_image"][field] = match field {
                "reference" => {
                    format!("registry.example.com/reviewer@sha256:{}", "b".repeat(64)).into()
                }
                "config_sha256" => "d".repeat(64).into(),
                _ => serde_json::json!(std::env::temp_dir().join("other.config.json")),
            };
            let changed_config = load(&changed);
            let changed_choices = changed_config.review_models_for(&key()).unwrap();
            assert!(
                !restored
                    .get(&key())
                    .unwrap()
                    .model_validation()
                    .unwrap()
                    .matches(&changed_choices[0])
            );
        }
        let mut malformed = stored.clone();
        malformed["requests"][0]["model_validation"]["unexpected"] = true.into();
        assert!(serde_json::from_value::<State>(malformed).is_err());
        let mut malformed = stored;
        malformed["requests"][0]["model_validation"]["oci_image"]["reference"] =
            "registry.example.com/reviewer:latest".into();
        assert!(serde_json::from_value::<State>(malformed).is_err());
        let round = RoundRecord::new(
            RoundId::new("r-kube").unwrap(),
            key(),
            head,
            revision(2),
            discussion,
            choice,
            1,
        );
        assert_eq!(round.driver(), "kubernetes");
        assert_eq!(round.image_hash(), choice.image().identity().checksum());
        restored.begin_round(round.clone(), choice).unwrap();
        restored.dispatch_round(round.id(), 2).unwrap();
        assert_eq!(
            restored.get(&key()).unwrap().authorization(),
            Authorization::AwaitingLead
        );
    }

    #[test]
    fn model_validation_tracks_exact_inputs_and_is_cleared_by_changes() {
        let raw = serde_json::json!({
            "schema_version":8,
            "execution": crate::config::test_execution_json(),
            "models":[{"id":"model-alpha", "coauthors":[]}],
            "agents":[
                {"id":"claude", "models":["model-alpha"], "runner":crate::config::test_runner_json()},
                {"id":"another-agent", "models":["model-alpha"], "runner":crate::config::test_runner_json()}
            ],
            "repositories":[{"name":"owner/repo", "prompt_file": crate::config::test_prompt_file("review.md"), "review_models":["model-alpha"], "runners":[{
                "agent":"claude",
                "vm_archive":{
                    "path":std::env::temp_dir().join("reviewer.tar").to_str().unwrap(),
                    "sha256":"a".repeat(64),
                    "environment":{"CLAUDE_CODE_EXECUTABLE":"/usr/local/bin/claude"}
                }
            }]}]
        });
        let config = ReviewConfig::from_json(
            &serde_json::to_vec(&raw).unwrap(),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        let review_models = config.review_models_for(&key()).unwrap();
        let current_head = head(HEAD_A);
        let verified = VerifiedImage::for_test(review_models[0].image());
        let mut state = State::default();
        state.record_request(key(), current_head.clone()).unwrap();
        state
            .refresh(&key(), &current_head, &discussion(&[]))
            .unwrap();
        let awaiting = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&current_head, PullAvailability::Open),
            CiObservation::new(&current_head, CiState::Green),
            &review_models,
            &HashSet::new(),
        )
        .unwrap();
        assert!(matches!(
            state.validate_model(
                &awaiting,
                &current_head,
                revision(2),
                &review_models[0],
                &verified,
            ),
            Err(ModelValidationError::Blocked(
                Readiness::AwaitingAuthorization
            ))
        ));
        state
            .authorize(
                &key(),
                &current_head,
                revision(2),
                AuthorizationScope::PrCycle,
            )
            .unwrap();
        assert!(matches!(
            state.validate_model(
                &awaiting,
                &current_head,
                revision(2),
                &review_models[0],
                &verified,
            ),
            Err(ModelValidationError::StalePreparation)
        ));
        let prepared = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&current_head, PullAvailability::Open),
            CiObservation::new(&current_head, CiState::Green),
            &review_models,
            &HashSet::new(),
        )
        .unwrap();
        let pending = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&current_head, PullAvailability::Open),
            CiObservation::new(&current_head, CiState::Pending),
            &review_models,
            &HashSet::new(),
        )
        .unwrap();
        assert!(matches!(
            state.validate_model(
                &pending,
                &current_head,
                revision(2),
                &review_models[0],
                &verified,
            ),
            Err(ModelValidationError::Blocked(Readiness::ChecksPending))
        ));
        let other_archive = crate::config::ReviewImage::VmArchive(
            crate::config::VmArchive::new(
                std::env::temp_dir().join("different.tar"),
                crate::config::ArchiveHash::new("a".repeat(64)).unwrap(),
                Default::default(),
            )
            .unwrap(),
        );
        let wrong_verification = VerifiedImage::for_test(&other_archive);
        assert!(matches!(
            state.validate_model(
                &prepared,
                &current_head,
                revision(2),
                &review_models[0],
                &wrong_verification,
            ),
            Err(ModelValidationError::ArchiveNotVerified)
        ));
        let mut changed_config = raw.clone();
        changed_config["repositories"][0]["prompt_file"] =
            serde_json::json!(crate::config::test_prompt_file("changed.md"));
        let changed_config = ReviewConfig::from_json(
            &serde_json::to_vec(&changed_config).unwrap(),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        let changed_models = changed_config.review_models_for(&key()).unwrap();
        let changed_verification = VerifiedImage::for_test(changed_models[0].image());
        assert!(matches!(
            state.validate_model(
                &prepared,
                &current_head,
                revision(2),
                &changed_models[0],
                &changed_verification,
            ),
            Err(ModelValidationError::ModelNotPrepared(_))
        ));
        assert!(state.get(&key()).unwrap().model_validation().is_none());
        assert!(
            state
                .validate_model(
                    &prepared,
                    &current_head,
                    revision(2),
                    &review_models[0],
                    &verified,
                )
                .unwrap()
        );
        assert!(
            !state
                .validate_model(
                    &prepared,
                    &current_head,
                    revision(2),
                    &review_models[0],
                    &verified,
                )
                .unwrap()
        );
        let mut unmanaged = state.clone();
        unmanaged.unmanage(&key()).unwrap();
        unmanaged.validate().unwrap();
        assert!(unmanaged.requests().is_empty());
        unmanaged
            .record_request(key(), current_head.clone())
            .unwrap();
        assert!(unmanaged.get(&key()).unwrap().model_validation().is_none());
        let mut changed_runner = raw.clone();
        let mut outdated_rules = state.clone();
        outdated_rules.requests[0]
            .model_validation
            .as_mut()
            .unwrap()
            .format_sha256 = crate::prompt_builder::rules_hash(crate::config::AgentKind::Codex);
        assert!(
            !outdated_rules
                .get(&key())
                .unwrap()
                .model_validation()
                .unwrap()
                .matches(&review_models[0])
        );
        let persisted = serde_json::to_vec(&outdated_rules).unwrap();
        let mut outdated_rules: State = serde_json::from_slice(&persisted).unwrap();
        assert!(
            outdated_rules
                .validate_model(
                    &prepared,
                    &current_head,
                    revision(2),
                    &review_models[0],
                    &verified
                )
                .unwrap()
        );
        assert!(
            outdated_rules
                .get(&key())
                .unwrap()
                .model_validation()
                .unwrap()
                .matches(&review_models[0])
        );
        changed_runner["agents"][0]["runner"]["max_turns"] = 17.into();
        let changed_runner = ReviewConfig::from_json(
            &serde_json::to_vec(&changed_runner).unwrap(),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        assert!(
            !state
                .get(&key())
                .unwrap()
                .model_validation()
                .unwrap()
                .matches(&changed_runner.review_models_for(&key()).unwrap()[0])
        );
        let mut changed_other_agent = raw.clone();
        changed_other_agent["agents"][1]["runner"]["max_turns"] = 17.into();
        let changed_other_agent = ReviewConfig::from_json(
            &serde_json::to_vec(&changed_other_agent).unwrap(),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        assert!(
            state
                .get(&key())
                .unwrap()
                .model_validation()
                .unwrap()
                .matches(&changed_other_agent.review_models_for(&key()).unwrap()[0])
        );
        let mut changed_environment = raw.clone();
        changed_environment["repositories"][0]["runners"][0]["vm_archive"]["environment"]["PATH"] =
            "/usr/local/bin:/usr/bin".into();
        let changed_environment = ReviewConfig::from_json(
            &serde_json::to_vec(&changed_environment).unwrap(),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        assert!(
            !state
                .get(&key())
                .unwrap()
                .model_validation()
                .unwrap()
                .matches(&changed_environment.review_models_for(&key()).unwrap()[0])
        );
        let mut old_archive = serde_json::to_value(&state).unwrap();
        assert!(
            old_archive["requests"][0]["model_validation"]["vm_archive"]
                .get("environment")
                .is_none()
        );
        old_archive["requests"][0]["model_validation"]["vm_archive"]["config_sha256"] =
            "c".repeat(64).into();
        let old_archive: State = serde_json::from_value(old_archive).unwrap();
        old_archive.validate().unwrap();
        assert!(
            !old_archive
                .get(&key())
                .unwrap()
                .model_validation()
                .unwrap()
                .matches(&review_models[0])
        );
        let mut old_format = serde_json::to_value(&state).unwrap();
        old_format["requests"][0]["model_validation"]["format_sha256"] = "b".repeat(64).into();
        let old_format: State = serde_json::from_value(old_format).unwrap();
        assert_eq!(
            prepare(
                old_format.get(&key()).unwrap(),
                PullObservation::new(&current_head, PullAvailability::Open),
                CiObservation::new(&current_head, CiState::Green),
                &review_models,
                &HashSet::new(),
            )
            .unwrap()
            .readiness(),
            Readiness::ModelValidationRequired
        );
        assert!(matches!(
            state.validate_model(
                &prepared,
                &current_head,
                revision(1),
                &review_models[0],
                &verified,
            ),
            Err(ModelValidationError::State(
                StateError::RevisionMismatch { .. }
            ))
        ));
        let mut malformed = serde_json::to_value(&state).unwrap();
        malformed["requests"][0]["model_validation"]["head_sha"] = HEAD_B.into();
        let malformed: State = serde_json::from_value(malformed).unwrap();
        assert!(matches!(
            malformed.validate(),
            Err(StateError::HeadMismatch { .. })
        ));
        let validated = serde_json::to_value(&state).unwrap();
        for (field, value) in [
            ("model", serde_json::json!("INVALID MODEL")),
            ("agent", serde_json::json!("Invalid Agent")),
            ("prompt_sha256", serde_json::json!("bad")),
        ] {
            let mut malformed = validated.clone();
            malformed["requests"][0]["model_validation"][field] = value;
            assert!(serde_json::from_value::<State>(malformed).is_err());
        }
        let mut malformed = validated;
        malformed["requests"][0]["model_validation"]["vm_archive"]["path"] = "relative.tar".into();
        assert!(serde_json::from_value::<State>(malformed).is_err());

        state
            .refresh(
                &key(),
                &head(HEAD_A),
                &discussion(&[(CommentSource::IssueComment, 1, 1)]),
            )
            .unwrap();
        assert!(state.get(&key()).unwrap().model_validation().is_none());
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::PrCycle
        );
        let prepared = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&current_head, PullAvailability::Open),
            CiObservation::new(&current_head, CiState::Green),
            &review_models,
            &HashSet::new(),
        )
        .unwrap();
        state
            .validate_model(
                &prepared,
                &current_head,
                revision(3),
                &review_models[0],
                &verified,
            )
            .unwrap();
        state.revoke(&key()).unwrap();
        assert!(state.get(&key()).unwrap().model_validation().is_none());
    }

    #[test]
    fn rejection_preserves_authorization_and_only_clears_matching_model_validation() {
        let raw = serde_json::json!({
            "schema_version":8,
            "execution": crate::config::test_execution_json(),
            "models":[{"id":"model-alpha", "coauthors":[]}],
            "agents":[{"id":"claude", "models":["model-alpha"], "runner":crate::config::test_runner_json()}],
            "repositories":[{"name":"owner/repo", "prompt_file": crate::config::test_prompt_file("review.md"), "review_models":["model-alpha"], "runners":[{
                "agent":"claude", "vm_archive":{"path":std::env::temp_dir().join("reviewer.tar"), "sha256":"a".repeat(64), "environment":{"CLAUDE_CODE_EXECUTABLE":"/usr/local/bin/claude"}}
            }]}]
        });
        let config = ReviewConfig::from_json(
            &serde_json::to_vec(&raw).unwrap(),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        let choices = config.review_models_for(&key()).unwrap();
        let choice = &choices[0];
        let head = head(HEAD_A);
        let discussion = discussion(&[]);
        let mut state = State::default();
        state.record_request(key(), head.clone()).unwrap();
        state.refresh(&key(), &head, &discussion).unwrap();
        state
            .authorize(&key(), &head, revision(2), AuthorizationScope::OneRound)
            .unwrap();
        let prepared = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&head, PullAvailability::Open),
            CiObservation::new(&head, CiState::Green),
            &choices,
            &HashSet::new(),
        )
        .unwrap();
        state
            .validate_model(
                &prepared,
                &head,
                revision(2),
                choice,
                &VerifiedImage::for_test(choice.image()),
            )
            .unwrap();
        let first = RoundRecord::new(
            RoundId::new("r-first").unwrap(),
            key(),
            head.clone(),
            revision(2),
            discussion.clone(),
            choice,
            1,
        );
        state.begin_round(first.clone(), choice).unwrap();
        assert_eq!(
            state.reject_round(
                &key(),
                first.id(),
                &test_hash(first.id()),
                "uid:1".into(),
                4
            ),
            Err(RoundStateError::WrongStatus(first.id().clone()))
        );
        let other_key = PrKey::new("other/repo", 42).unwrap();
        assert_eq!(
            state.reject_round(
                &other_key,
                first.id(),
                &test_hash(first.id()),
                "uid:1".into(),
                4
            ),
            Err(RoundStateError::WrongRequest {
                round: first.id().clone(),
                request: other_key,
            })
        );
        assert!(matches!(
            state.begin_round(
                RoundRecord::new(
                    RoundId::new("r-second").unwrap(),
                    key(),
                    head.clone(),
                    revision(2),
                    discussion.clone(),
                    choice,
                    2
                ),
                choice
            ),
            Err(RoundStateError::BlocksNewRound(_))
        ));
        state.dispatch_round(first.id(), 3).unwrap();
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::AwaitingLead
        );
        assert!(state.get(&key()).unwrap().model_validation().is_none());
        state
            .complete_round(first.id(), 4, Freshness::Stale)
            .unwrap();
        state.seal_round(first.id(), test_seal(first.id())).unwrap();
        let round = state.round(first.id()).unwrap();
        assert_eq!(
            round.publication_freshness(&head, &discussion, &head, PullAvailability::Open),
            Freshness::Fresh
        );
        assert_eq!(
            round.publication_freshness(&head, &discussion, &head, PullAvailability::Closed),
            Freshness::Stale
        );
        assert_eq!(
            round.publication_freshness(
                &self::head(HEAD_B),
                &discussion,
                &head,
                PullAvailability::Open
            ),
            Freshness::Stale
        );
        assert_eq!(
            round.publication_freshness(
                &head,
                &self::discussion(&[(CommentSource::IssueComment, 99, 9)]),
                &head,
                PullAvailability::Open,
            ),
            Freshness::Stale
        );
        let persisted: State =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        persisted.validate().unwrap();
        let saved = persisted.round(first.id()).unwrap();
        assert_eq!(saved.status(), RoundStatus::AwaitingDecision);
        assert!(saved.cleanup_pending());
        assert!(saved.status().has_saved_draft());
        assert_eq!(
            state.reject_round(
                &key(),
                first.id(),
                &test_hash(first.id()),
                "uid:1".into(),
                4
            ),
            Err(RoundStateError::CleanupPending(first.id().clone()))
        );
        state.mark_round_cleaned(first.id()).unwrap();
        assert!(state.round(first.id()).unwrap().status().has_saved_draft());
        assert!(state.validate().is_ok());

        let mut later_state = state.clone();
        let later_head = HeadSha::new(HEAD_B).unwrap();
        later_state
            .refresh(&key(), &later_head, &discussion)
            .unwrap();
        later_state
            .authorize(
                &key(),
                &later_head,
                revision(3),
                AuthorizationScope::PrCycle,
            )
            .unwrap();
        let later_prepared = prepare(
            later_state.get(&key()).unwrap(),
            PullObservation::new(&later_head, PullAvailability::Open),
            CiObservation::new(&later_head, CiState::Green),
            &choices,
            &HashSet::new(),
        )
        .unwrap();
        later_state
            .validate_model(
                &later_prepared,
                &later_head,
                revision(3),
                choice,
                &VerifiedImage::for_test(choice.image()),
            )
            .unwrap();
        later_state
            .reject_round(
                &key(),
                first.id(),
                &test_hash(first.id()),
                "uid:1".into(),
                5,
            )
            .unwrap();
        assert_eq!(
            later_state.get(&key()).unwrap().authorization(),
            Authorization::PrCycle
        );
        assert!(
            later_state
                .get(&key())
                .unwrap()
                .model_validation()
                .is_some()
        );

        state
            .authorize(&key(), &head, revision(2), AuthorizationScope::OneRound)
            .unwrap();
        let prepared = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&head, PullAvailability::Open),
            CiObservation::new(&head, CiState::Green),
            &choices,
            &HashSet::new(),
        )
        .unwrap();
        state
            .validate_model(
                &prepared,
                &head,
                revision(2),
                choice,
                &VerifiedImage::for_test(choice.image()),
            )
            .unwrap();
        let third = RoundRecord::new(
            RoundId::new("r-third").unwrap(),
            key(),
            head.clone(),
            revision(2),
            discussion,
            choice,
            5,
        );
        assert!(matches!(
            state.begin_round(third.clone(), choice),
            Err(RoundStateError::BlocksNewRound(_))
        ));
        assert_eq!(
            state
                .reject_round(
                    &key(),
                    first.id(),
                    &test_hash(first.id()),
                    "uid:1".into(),
                    6
                )
                .unwrap(),
            RejectOutcome::Rejected
        );
        let rejected = state.round(first.id()).unwrap();
        assert_eq!(rejected.status(), RoundStatus::Rejected);
        assert!(!rejected.blocks_new_round());
        assert!(rejected.status().has_saved_draft());
        assert_eq!(rejected.head_sha(), &head);
        assert_eq!(rejected.revision(), revision(2));
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::OneRound
        );
        assert!(state.get(&key()).unwrap().model_validation().is_none());
        assert!(matches!(
            state.begin_round(third.clone(), choice),
            Err(RoundStateError::ModelNotValidated)
        ));
        let serialized = serde_json::to_vec(&state).unwrap();
        let reloaded: State = serde_json::from_slice(&serialized).unwrap();
        reloaded.validate().unwrap();
        assert_eq!(
            reloaded.round(first.id()).unwrap().status(),
            RoundStatus::Rejected
        );
        state
            .validate_model(
                &prepared,
                &head,
                revision(2),
                choice,
                &VerifiedImage::for_test(choice.image()),
            )
            .unwrap();
        assert_eq!(
            state
                .reject_round(
                    &key(),
                    first.id(),
                    &test_hash(first.id()),
                    "uid:1".into(),
                    7
                )
                .unwrap(),
            RejectOutcome::AlreadyRejected
        );
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::OneRound
        );
        assert!(state.get(&key()).unwrap().model_validation().is_some());
        state.begin_round(third, choice).unwrap();
    }

    fn state_with_saved_draft() -> State {
        let state: State = serde_json::from_value(serde_json::json!({
            "schema_version": 8,
            "requests": [{
                "key": {"repository":"owner/repo","number":42},
                "head_sha": HEAD_A,
                "authorization": "pr_cycle",
                "revision": 2,
                "discussion": {"author_id":7,"comments":[]},
                "model_validation": null
            }],
            "rounds": [{
                "id": "r-publish",
                "key": {"repository":"owner/repo","number":42},
                "status": "awaiting_decision",
                "sandbox": "luthiai-ob2we3djonua",
                "head_sha": HEAD_A,
                "revision": 2,
                "discussion": {"author_id":7,"comments":[]},
                "model": "model-alpha",
                "agent": "claude",
                "gateway": "gateway",
                "workspace": "default",
                "driver": "vm",
                "model_provider": "model-provider",
                "github_provider": "github-provider",
                "prompt_sha256": "a".repeat(64),
                "format_sha256": "b".repeat(64),
                "archive_sha256": "c".repeat(64),
                "archive_config_sha256": "d".repeat(64),
                "execution_sha256": "e".repeat(64),
                "runner_sha256": "f".repeat(64),
                "created_at": 1,
                "dispatched_at": 2,
                "finished_at": 3,
                "freshness": "fresh",
                "failure": null,
                "incomplete_log": false,
                "cleanup_pending": false
            }]
        }))
        .unwrap();
        state.validate().unwrap();
        state
    }

    #[test]
    fn persisted_round_rejects_legacy_and_mismatched_sandbox_names() {
        let saved = serde_json::to_value(state_with_saved_draft()).unwrap();
        for sandbox in [
            "rp-722d7075626c697368",
            "rp-r-publish",
            "luthiai-r-publish",
            "luthiai-722d7075626c697368",
            "luthiai-722d6f74686572",
            "luthiai-n52gqzls",
        ] {
            let mut raw = saved.clone();
            raw["rounds"][0]["sandbox"] = sandbox.into();
            let state: State = serde_json::from_value(raw).unwrap();
            assert_eq!(
                state.validate(),
                Err(StateError::InvalidRound("r-publish".into()))
            );
        }
    }

    fn state_with_confirmed_publication() -> State {
        let mut state = state_with_saved_draft();
        let id = RoundId::new("r-publish").unwrap();
        let seal = test_seal(&id);
        let hash = seal.hash().clone();
        state.seal_round(&id, seal).unwrap();
        let attempt = state
            .reserve_publication(
                &key(),
                &id,
                &hash,
                "uid:1".into(),
                "publisher".into(),
                NonZeroU64::new(7).unwrap(),
                vec![],
                4,
            )
            .unwrap();
        state.mark_publication_dispatched(&id, attempt, 5).unwrap();
        let receipt = PublicationReceipt::new(
            NonZeroU64::new(10).unwrap(),
            "https://github.com/owner/repo/pull/42#pullrequestreview-10".into(),
            "publisher".into(),
            NonZeroU64::new(7).unwrap(),
            head(HEAD_A),
            "2026-10-30T10:00:00Z".into(),
        );
        state.record_publication(&id, attempt, receipt, 6).unwrap();
        state
    }

    #[test]
    fn review_scope_uses_only_this_prs_latest_confirmed_publication() {
        use crate::prompt_builder::{ReviewMode, ReviewScope, ReviewTask};
        let mut unposted = state_with_saved_draft();
        assert_eq!(
            unposted.review_scope(&key(), ReviewMode::Auto),
            ReviewScope::Full
        );
        let id = RoundId::new("r-publish").unwrap();
        let seal = test_seal(&id);
        let hash = seal.hash().clone();
        unposted.seal_round(&id, seal).unwrap();
        unposted
            .reject_round(&key(), &id, &hash, "uid:1".into(), 4)
            .unwrap();
        assert_eq!(
            unposted.review_scope(&key(), ReviewMode::Auto),
            ReviewScope::Full
        );

        let mut state = state_with_confirmed_publication();
        let incremental = ReviewScope::Incremental {
            since: head(HEAD_A),
            review_id: NonZeroU64::new(10).unwrap(),
        };
        assert_eq!(state.review_scope(&key(), ReviewMode::Auto), incremental);
        assert_eq!(
            state.review_scope(&key(), ReviewMode::Full),
            ReviewScope::Full
        );
        let other_key = PrKey::new("owner/other", 42).unwrap();
        assert_eq!(
            state.review_scope(&other_key, ReviewMode::Auto),
            ReviewScope::Full
        );

        // A more recent private draft is neither the default baseline nor evidence of publication.
        let mut later = serde_json::to_value(&state_with_saved_draft().rounds[0]).unwrap();
        later["id"] = "r-later".into();
        later["sandbox"] = "luthiai-nrqxizls".into();
        let mut later: RoundRecord = serde_json::from_value(later).unwrap();
        later = later.with_task(ReviewTask::new(head(HEAD_B), incremental.clone()));
        state.rounds.push(later);
        state.validate().unwrap();
        assert_eq!(state.review_scope(&key(), ReviewMode::Auto), incremental);
        let saved = serde_json::to_value(&state).unwrap();
        for (field, value) in [
            ("review_id", serde_json::json!(11)),
            ("since", serde_json::json!(HEAD_B)),
        ] {
            let mut corrupt = saved.clone();
            corrupt["rounds"][1]["task"]["scope"][field] = value;
            let corrupt: State = serde_json::from_value(corrupt).unwrap();
            assert!(matches!(
                corrupt.validate(),
                Err(StateError::InvalidRound(_))
            ));
        }
        state
            .record_request(other_key.clone(), head(HEAD_A))
            .unwrap();
        let mut wrong_pr = serde_json::to_value(&state).unwrap();
        wrong_pr["rounds"][1]["key"] = serde_json::to_value(other_key).unwrap();
        let wrong_pr: State = serde_json::from_value(wrong_pr).unwrap();
        assert!(matches!(
            wrong_pr.validate(),
            Err(StateError::InvalidRound(_))
        ));
    }

    #[test]
    fn unmanagement_revokes_access_and_readding_requires_fresh_inputs() {
        let mut state = State::default();
        let other = PrKey::new("owner/repo", 43).unwrap();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state.record_request(other.clone(), head(HEAD_B)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        state
            .authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::PrCycle,
            )
            .unwrap();
        let other_before = state.get(&other).unwrap().clone();

        state.unmanage(&key()).unwrap();
        let saved = serde_json::to_vec(&state).unwrap();
        assert_eq!(
            state.unmanage(&key()),
            Err(StateError::RequestNotFound(key()))
        );
        assert_eq!(serde_json::to_vec(&state).unwrap(), saved);
        assert!(state.get(&key()).is_none());
        assert_eq!(state.requests().len(), 1);
        assert_eq!(state.get(&other), Some(&other_before));
        assert_eq!(
            state.revoke(&key()),
            Err(StateError::RequestNotFound(key()))
        );
        assert_eq!(
            state.refresh(&key(), &head(HEAD_A), &discussion(&[])),
            Err(StateError::RequestNotFound(key()))
        );
        assert_eq!(
            state.authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::PrCycle
            ),
            Err(StateError::RequestNotFound(key()))
        );
        let missing = PrKey::new("owner/repo", 44).unwrap();
        assert_eq!(
            state.unmanage(&missing),
            Err(StateError::RequestNotFound(missing))
        );

        let mut reloaded: State = serde_json::from_slice(&saved).unwrap();
        reloaded.validate().unwrap();
        assert_eq!(
            reloaded.record_request(key(), head(HEAD_A)).unwrap(),
            RecordOutcome::New
        );
        let request = reloaded.get(&key()).unwrap();
        assert_eq!(request.authorization(), Authorization::AwaitingLead);
        assert!(request.model_validation().is_none());
        assert!(request.discussion().is_none());
        assert_eq!(request.revision(), revision(3));
        reloaded
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        assert!(matches!(
            reloaded.authorize(
                &key(),
                &head(HEAD_A),
                revision(2),
                AuthorizationScope::PrCycle
            ),
            Err(StateError::RevisionMismatch { .. })
        ));
        reloaded.validate().unwrap();
    }

    #[test]
    fn unmanagement_deletes_rounds_and_blocks_active_work_or_cleanup() {
        let id = RoundId::new("r-publish").unwrap();
        let mut state = state_with_saved_draft();
        state.seal_round(&id, test_seal(&id)).unwrap();
        assert_eq!(state.unmanage(&key()).unwrap(), vec![id.clone()]);
        state.validate().unwrap();
        assert!(state.requests().is_empty());
        assert!(state.rounds().is_empty());
        let saved = serde_json::to_vec(&state).unwrap();
        assert!(
            !String::from_utf8(saved.clone())
                .unwrap()
                .contains("owner/repo")
        );
        let mut reloaded: State = serde_json::from_slice(&saved).unwrap();
        reloaded.validate().unwrap();
        reloaded.record_request(key(), head(HEAD_B)).unwrap();
        assert!(reloaded.round(&id).is_none());
        assert_eq!(reloaded.get(&key()).unwrap().revision(), revision(3));

        for (status, cleanup) in [
            ("starting", false),
            ("running", false),
            ("awaiting_decision", true),
            ("failed", true),
            ("interrupted", true),
        ] {
            let mut raw = serde_json::to_value(state_with_saved_draft()).unwrap();
            let round = &mut raw["rounds"][0];
            round["status"] = status.into();
            round["cleanup_pending"] = cleanup.into();
            if matches!(status, "starting" | "running") {
                round["finished_at"] = serde_json::Value::Null;
                round["freshness"] = serde_json::Value::Null;
            }
            if status == "starting" {
                round["dispatched_at"] = serde_json::Value::Null;
            }
            if matches!(status, "failed" | "interrupted") {
                round["failure"] = "recovery".into();
            }
            let mut state: State = serde_json::from_value(raw).unwrap();
            state.validate().unwrap();
            let before = serde_json::to_vec(&state).unwrap();
            assert_eq!(
                state.unmanage(&key()),
                Err(StateError::UnmanagementBlocked(id.clone())),
                "{status}"
            );
            assert_eq!(serde_json::to_vec(&state).unwrap(), before);
        }
    }

    #[test]
    fn revision_floor_survives_removal_without_pr_records_and_overflow_is_rejected() {
        let mut state = State::default();
        state.record_request(key(), head(HEAD_A)).unwrap();
        state
            .refresh(&key(), &head(HEAD_A), &discussion(&[]))
            .unwrap();
        state.unmanage(&key()).unwrap();
        let other = PrKey::new("other/repo", 12).unwrap();
        state.record_request(other.clone(), head(HEAD_B)).unwrap();
        state
            .refresh(&other, &head(HEAD_B), &discussion(&[]))
            .unwrap();
        state.unmanage(&other).unwrap();
        let saved = serde_json::to_value(&state).unwrap();
        assert_eq!(saved["requests"], serde_json::json!([]));
        assert_eq!(saved["rounds"], serde_json::json!([]));
        assert!(saved.get("unmanaged_requests").is_none());
        let mut reloaded: State = serde_json::from_value(saved).unwrap();
        reloaded.record_request(key(), head(HEAD_A)).unwrap();
        assert_eq!(reloaded.get(&key()).unwrap().revision(), revision(5));
        let mut overflow: State = serde_json::from_value(serde_json::json!({
            "schema_version":8, "requests":[], "rounds":[], "request_revision_floor":u64::MAX,
        }))
        .unwrap();
        let before = serde_json::to_vec(&overflow).unwrap();
        assert_eq!(
            overflow.record_request(key(), head(HEAD_A)),
            Err(StateError::RevisionOverflow)
        );
        assert_eq!(serde_json::to_vec(&overflow).unwrap(), before);
    }

    #[test]
    fn publication_attempts_require_explicit_recovery_and_exclude_only_confirmed_review_ids() {
        let id = RoundId::new("r-publish").unwrap();
        let mut state = state_with_saved_draft();
        state.validate().unwrap();
        let seal = test_seal(&id);
        let hash = seal.hash().clone();
        state.seal_round(&id, seal).unwrap();
        let attempt = state
            .reserve_publication(
                &key(),
                &id,
                &hash,
                "uid:1".into(),
                "publisher".into(),
                NonZeroU64::new(7).unwrap(),
                vec![NonZeroU64::new(9).unwrap()],
                4,
            )
            .unwrap();
        assert_eq!(attempt, 1);
        assert_eq!(state.round(&id).unwrap().status(), RoundStatus::Publishing);
        assert_eq!(
            state.unmanage(&key()),
            Err(StateError::UnmanagementBlocked(id.clone()))
        );
        assert!(matches!(
            state.reject_round(&key(), &id, &hash, "uid:1".into(), 5),
            Err(RoundStateError::WrongStatus(_))
        ));
        state.mark_publication_dispatched(&id, attempt, 5).unwrap();
        let preexisting = PublicationReceipt::new(
            NonZeroU64::new(9).unwrap(),
            "https://github.com/owner/repo/pull/42#pullrequestreview-9".into(),
            "publisher".into(),
            NonZeroU64::new(7).unwrap(),
            head(HEAD_A),
            "2026-10-30T10:00:00Z".into(),
        );
        assert!(matches!(
            state.record_publication(&id, attempt, preexisting, 6),
            Err(RoundStateError::Publication(
                crate::publication::PublicationStateError::PreexistingReview
            ))
        ));
        state
            .finish_publication_attempt(&id, attempt, AttemptOutcome::Unknown, 6)
            .unwrap();
        assert!(matches!(
            state.finish_publication_attempt(&id, attempt, AttemptOutcome::ConfirmedNotPosted, 7),
            Err(RoundStateError::WrongStatus(_))
        ));
        assert_eq!(
            state.round(&id).unwrap().status(),
            RoundStatus::PublicationUnknown
        );
        assert_eq!(
            state.unmanage(&key()),
            Err(StateError::UnmanagementBlocked(id.clone()))
        );
        assert_eq!(
            state.refresh(&key(), &head(HEAD_A), &discussion(&[])),
            Err(StateError::PublicationUnresolved(key()))
        );
        assert!(matches!(
            state.reserve_publication(
                &key(),
                &id,
                &hash,
                "uid:1".into(),
                "publisher".into(),
                NonZeroU64::new(7).unwrap(),
                vec![],
                7
            ),
            Err(RoundStateError::WrongStatus(_))
        ));
        state
            .confirm_not_posted(&id, attempt, "uid:2".into(), 7)
            .unwrap();
        assert_eq!(
            state.round(&id).unwrap().status(),
            RoundStatus::AwaitingDecision
        );
        let second = state
            .reserve_publication(
                &key(),
                &id,
                &hash,
                "uid:1".into(),
                "publisher".into(),
                NonZeroU64::new(7).unwrap(),
                vec![],
                8,
            )
            .unwrap();
        assert_eq!(second, 2);
        state.mark_publication_dispatched(&id, second, 9).unwrap();
        let receipt = PublicationReceipt::new(
            NonZeroU64::new(10).unwrap(),
            "https://github.com/owner/repo/pull/42#pullrequestreview-10".into(),
            "publisher".into(),
            NonZeroU64::new(7).unwrap(),
            head(HEAD_A),
            "2026-10-30T10:00:00Z".into(),
        );
        state.record_publication(&id, second, receipt, 10).unwrap();
        assert_eq!(state.confirmed_review_ids(&key()), vec![10]);
        assert_eq!(
            state.get(&key()).unwrap().authorization(),
            Authorization::PrCycle
        );
        assert!(matches!(
            state.reject_round(&key(), &id, &hash, "uid:1".into(), 11),
            Err(RoundStateError::WrongStatus(_))
        ));
        state.validate().unwrap();
        let reloaded: State = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        reloaded.validate().unwrap();
        state.unmanage(&key()).unwrap();
        state.validate().unwrap();
        assert!(state.confirmed_review_ids(&key()).is_empty());
        assert!(state.round(&id).is_none());
        state.record_request(key(), head(HEAD_A)).unwrap();
        assert!(state.confirmed_review_ids(&key()).is_empty());
    }

    #[test]
    fn revocation_between_creation_and_dispatch_prevents_consumption() {
        let raw = serde_json::json!({
            "schema_version":8,
            "execution": crate::config::test_execution_json(),
            "models":[{"id":"model-alpha", "coauthors":[]}],
            "agents":[{"id":"claude", "models":["model-alpha"], "runner":crate::config::test_runner_json()}],
            "repositories":[{"name":"owner/repo", "prompt_file": crate::config::test_prompt_file("review.md"), "review_models":["model-alpha"], "runners":[{
                "agent":"claude", "vm_archive":{"path":std::env::temp_dir().join("reviewer.tar"), "sha256":"a".repeat(64), "environment":{"CLAUDE_CODE_EXECUTABLE":"/usr/local/bin/claude"}}
            }]}]
        });
        let config = ReviewConfig::from_json(
            &serde_json::to_vec(&raw).unwrap(),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        let choices = config.review_models_for(&key()).unwrap();
        let choice = &choices[0];
        let head = head(HEAD_A);
        let discussion = discussion(&[]);
        let mut state = State::default();
        state.record_request(key(), head.clone()).unwrap();
        state.refresh(&key(), &head, &discussion).unwrap();
        state
            .authorize(&key(), &head, revision(2), AuthorizationScope::OneRound)
            .unwrap();
        let prepared = prepare(
            state.get(&key()).unwrap(),
            PullObservation::new(&head, PullAvailability::Open),
            CiObservation::new(&head, CiState::Green),
            &choices,
            &HashSet::new(),
        )
        .unwrap();
        state
            .validate_model(
                &prepared,
                &head,
                revision(2),
                choice,
                &VerifiedImage::for_test(choice.image()),
            )
            .unwrap();
        let round = RoundRecord::new(
            RoundId::new("r-revoked").unwrap(),
            key(),
            head,
            revision(2),
            discussion,
            choice,
            1,
        );
        state.begin_round(round.clone(), choice).unwrap();
        state.revoke(&key()).unwrap();
        assert!(matches!(
            state.dispatch_round(round.id(), 2),
            Err(RoundStateError::ModelNotValidated)
        ));
        assert_eq!(
            state.round(round.id()).unwrap().status(),
            RoundStatus::Starting
        );
        state
            .fail_round(round.id(), 3, FailureKind::Dispatch, false, false)
            .unwrap();
        state.mark_round_cleaned(round.id()).unwrap();
        assert!(state.validate().is_ok());
    }
}
