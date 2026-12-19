mod attachments;
mod compaction;
mod context;
mod history;
mod skills;
mod timeline;
pub use attachments::*;
pub use compaction::*;
pub use context::*;
pub use history::*;
pub use skills::*;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, RwLock, Weak},
};

use agent_core::{
    AgentCheckpoint, JournalEntry, ModelHistoryEntry, NewJournalEntry, RunAccepted, RunRecord,
    RunResolveContext, RunResult, SkillSnapshot, SubmitRun, ToolContext, WorkspaceResolver,
};
use agent_runtime::{
    recovery::{resume_turn_with_spec, RecoveryManager, ResumeHandler, ResumeSpec},
    ChatProvider, EventSink, RunConfig, RunError, ToolHandler, ToolRegistry, TurnContext, TurnLog,
    TurnRunner,
};
use agent_store::{now_millis, SqliteRunStore, StoreError};
use agent_tool_registry::{ToolCatalog, ToolCatalogError, ToolDescriptor};
use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Tool(#[from] ToolCatalogError),
    #[error("invalid run: {0}")]
    InvalidRun(String),
    #[error("model provider error: {0}")]
    Provider(String),
    #[error("a run is already active for session {0}")]
    SessionRunning(String),
    #[error("session checkpoint changed during compaction: {0}")]
    CheckpointConflict(String),
}

pub struct ProviderPreparation {
    pub provider: Arc<dyn ChatProvider>,
    pub profile: llm_types::ModelProfile,
    pub generation: llm_types::GenerationOptions,
    pub snapshot: Option<Value>,
}

#[async_trait]
pub trait RunProviderFactory: Send + Sync {
    async fn provider_for(
        &self,
        run: &SubmitRun,
        snapshot: Option<&Value>,
    ) -> Result<ProviderPreparation, AgentError>;
}

pub trait ApprovalFactory: Send + Sync {
    fn for_run(
        &self,
        context: &RunResolveContext,
        run_id: &str,
    ) -> Arc<dyn agent_runtime::ApprovalHandler>;
}

pub trait SteerFactory: Send + Sync {
    fn for_run(&self, context: &RunResolveContext) -> Arc<dyn agent_runtime::SteerSource>;
}

#[derive(Clone)]
pub struct EmbeddedAgent {
    inner: Arc<Inner>,
}
#[derive(Clone)]
pub struct WeakEmbeddedAgent {
    inner: Weak<Inner>,
}
impl WeakEmbeddedAgent {
    pub fn upgrade(&self) -> Result<EmbeddedAgent, AgentError> {
        self.inner
            .upgrade()
            .map(|inner| EmbeddedAgent { inner })
            .ok_or_else(|| AgentError::Provider("embedded agent is no longer available".into()))
    }
    pub async fn submit(&self, request: SubmitRun) -> Result<RunAccepted, AgentError> {
        self.upgrade()?.submit(request).await
    }
    pub async fn wait_result(&self, run_id: &str) -> Result<RunResult, AgentError> {
        self.upgrade()?.wait_result(run_id).await
    }
    pub fn cancel(&self, run_id: &str) -> Result<bool, AgentError> {
        self.upgrade()?.cancel(run_id)
    }
    pub fn record_permission_decision(
        &self,
        run_id: &str,
        approval_id: &str,
        approved: bool,
        scope: &str,
    ) -> Result<(), AgentError> {
        self.upgrade()?
            .record_permission_decision(run_id, approval_id, approved, scope)
    }
    pub fn record_delegate_started(&self, run_id: &str, payload: Value) -> Result<(), AgentError> {
        self.upgrade()?.record_delegate_started(run_id, payload)
    }
    pub fn record_delegate_completed(
        &self,
        run_id: &str,
        payload: Value,
    ) -> Result<(), AgentError> {
        self.upgrade()?.record_delegate_completed(run_id, payload)
    }
}
struct ExecutionPreparation {
    reservation: Option<SessionReservation>,
    registry: ToolRegistry,
    snapshot: SkillSnapshot,
    skill_tools_active: bool,
    tool_context: ToolContext,
}
struct SessionReservation {
    inner: Arc<Inner>,
    session_id: String,
}
impl Drop for SessionReservation {
    fn drop(&mut self) {
        self.inner.active_sessions.remove(&self.session_id);
    }
}

struct Inner {
    store: Arc<SqliteRunStore>,
    providers: Arc<dyn RunProviderFactory>,
    skills: RwLock<Option<Arc<dyn SkillProvider>>>,
    approval: RwLock<Option<Arc<dyn ApprovalFactory>>>,
    steers: RwLock<Option<Arc<dyn SteerFactory>>>,
    workspace_resolver: RwLock<Option<Arc<dyn WorkspaceResolver>>>,
    tools: Arc<ToolCatalog>,
    tool_observer: RwLock<Option<Arc<dyn agent_runtime::ToolResultObserver>>>,
    config: RwLock<RunConfig>,
    active: DashMap<String, CancellationToken>,
    active_sessions: dashmap::DashSet<String>,
    executing: dashmap::DashSet<String>,
    notifications: tokio::sync::watch::Sender<u64>,
    owner_id: String,
}

impl EmbeddedAgent {
    pub fn new(
        store: Arc<SqliteRunStore>,
        providers: Arc<dyn RunProviderFactory>,
        tools: Arc<ToolCatalog>,
    ) -> Self {
        Self::with_config(store, providers, tools, RunConfig::default())
    }
    pub fn with_config(
        store: Arc<SqliteRunStore>,
        providers: Arc<dyn RunProviderFactory>,
        tools: Arc<ToolCatalog>,
        config: RunConfig,
    ) -> Self {
        let (notifications, _) = tokio::sync::watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                store,
                providers,
                skills: RwLock::new(None),
                approval: RwLock::new(None),
                steers: RwLock::new(None),
                workspace_resolver: RwLock::new(None),
                tools,
                tool_observer: RwLock::new(None),
                config: RwLock::new(config),
                active: DashMap::new(),
                active_sessions: dashmap::DashSet::new(),
                executing: dashmap::DashSet::new(),
                notifications,
                owner_id: uuid::Uuid::new_v4().to_string(),
            }),
        }
    }

    fn reserve_session(
        &self,
        request: &SubmitRun,
    ) -> Result<Option<SessionReservation>, AgentError> {
        if request.agent_mode == "subagent" {
            return Ok(None);
        }
        let session_id = request.external_session_id.clone();
        if !self.inner.active_sessions.insert(session_id.clone()) {
            return Err(AgentError::SessionRunning(session_id));
        }
        Ok(Some(SessionReservation {
            inner: self.inner.clone(),
            session_id,
        }))
    }

    pub fn run_config(&self) -> RunConfig {
        self.inner.config.read().expect("run config lock").clone()
    }

    pub fn set_tool_result_observer(&self, observer: Arc<dyn agent_runtime::ToolResultObserver>) {
        *self
            .inner
            .tool_observer
            .write()
            .expect("tool observer lock") = Some(observer);
    }

    pub fn set_run_config(&self, mut config: RunConfig) {
        let mut current = self.inner.config.write().expect("run config lock");
        // Runtime settings can change between turns. Replacing thresholds and
        // permission mode must not silently revoke explicit session grants.
        config.session_grants = current.session_grants.clone();
        *current = config;
    }

    pub fn downgrade(&self) -> WeakEmbeddedAgent {
        WeakEmbeddedAgent {
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn with_skill_provider(self, provider: Arc<dyn SkillProvider>) -> Self {
        self.set_skill_provider(provider);
        self
    }
    pub fn set_skill_provider(&self, provider: Arc<dyn SkillProvider>) {
        *self.inner.skills.write().expect("skill provider lock") = Some(provider);
    }

    pub fn with_approval_factory(self, factory: Arc<dyn ApprovalFactory>) -> Self {
        self.set_approval_factory(factory);
        self
    }
    pub fn set_approval_factory(&self, factory: Arc<dyn ApprovalFactory>) {
        *self.inner.approval.write().expect("approval factory lock") = Some(factory);
    }

    pub fn with_steer_factory(self, factory: Arc<dyn SteerFactory>) -> Self {
        self.set_steer_factory(factory);
        self
    }
    pub fn set_steer_factory(&self, factory: Arc<dyn SteerFactory>) {
        *self.inner.steers.write().expect("steer factory lock") = Some(factory);
    }

    pub fn with_workspace_resolver(self, resolver: Arc<dyn WorkspaceResolver>) -> Self {
        self.set_workspace_resolver(resolver);
        self
    }
    pub fn set_workspace_resolver(&self, resolver: Arc<dyn WorkspaceResolver>) {
        *self
            .inner
            .workspace_resolver
            .write()
            .expect("workspace resolver lock") = Some(resolver);
    }

    pub fn register_tool(
        &self,
        descriptor: ToolDescriptor,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<ToolDescriptor, AgentError> {
        Ok(self.inner.tools.register_handler(descriptor, handler)?)
    }

    pub fn unregister_tool(&self, id: &str) -> Result<bool, AgentError> {
        Ok(self.inner.tools.unregister(id)?)
    }

    /// Shared tool catalog for host-managed dynamic tool sources such as MCP.
    pub fn tool_catalog(&self) -> Arc<ToolCatalog> {
        self.inner.tools.clone()
    }

    pub async fn submit(&self, request: SubmitRun) -> Result<RunAccepted, AgentError> {
        validate_run(&request)?;
        let request = SubmitRun {
            attachments: normalize_attachments(&request.attachments)?,
            ..request
        };
        if let Some(existing) = self.inner.store.get_by_command(&request.command_id)? {
            if existing.request != request {
                return Err(StoreError::CommandConflict(request.command_id).into());
            }
            return Ok(accepted(existing));
        }
        let reservation = self.reserve_session(&request)?;
        let mut execution = self.execution_for(&request).await?;
        execution.reservation = reservation;
        let preparation = self.inner.providers.provider_for(&request, None).await?;
        let generation = preparation.generation.with_overrides(&request.generation);
        let now = now_millis();
        let run_id = uuid::Uuid::new_v4().to_string();
        let record = RunRecord {
            id: run_id.clone(),
            command_id: request.command_id.clone(),
            request,
            provider_snapshot: preparation.snapshot,
            model_profile: preparation.profile.clone(),
            status: "accepted".into(),
            result: None,
            created_at: now,
            updated_at: now,
        };
        let mut user_entry = serde_json::json!({"content":record.request.goal});
        if !record.request.attachments.is_empty() {
            user_entry["attachments"] =
                serde_json::to_value(&record.request.attachments).unwrap_or(Value::Null);
        }
        user_entry["presentation"] =
            user_message_payload(&record.request.goal, &record.request.attachments);
        let initial = vec![
            NewJournalEntry::timeline(
                "turn.started",
                serde_json::json!({"turnId":record.request.external_turn_id,"agentId":record.request.agent_id,"goal":record.request.goal}),
            ),
            NewJournalEntry::model("user", user_entry, true),
        ];
        let record = self.inner.store.accept_run(&record, initial)?;
        notify(&self.inner.notifications);
        if record.id != run_id || record.status != "accepted" {
            return Ok(accepted(record));
        }
        let cancellation = CancellationToken::new();
        self.inner
            .active
            .insert(record.id.clone(), cancellation.clone());
        self.inner.executing.insert(record.id.clone());
        self.claim(&record.id)?;
        let agent = self.clone();
        let task_record = record.clone();
        self.spawn_supervised(record.id.clone(), async move {
            agent
                .execute(
                    task_record,
                    preparation.provider,
                    preparation.profile,
                    generation,
                    execution,
                    cancellation,
                )
                .await;
        });
        Ok(accepted(record))
    }

    pub async fn generate_title(
        &self,
        provider_id: &str,
        model_id: &str,
        content: &str,
        settings_scope: &str,
    ) -> Result<String, AgentError> {
        let request = SubmitRun {
            model: agent_core::ModelSelection {
                provider_config_id: provider_id.into(),
                model_id: model_id.into(),
                scope: settings_scope.into(),
            },
            ..Default::default()
        };
        let preparation = self.inner.providers.provider_for(&request, None).await?;
        let chat_request = llm_types::ChatRequest {
            messages: vec![
                llm_types::Message::new(
                    llm_types::Role::System,
                    vec![llm_types::ContentPart::text(
                        "You are a session title generator. Generate a concise title (max 8 words) for the given session description. Reply with ONLY the title, no extra text.",
                    )],
                ),
                llm_types::Message::user(content),
            ],
            ..Default::default()
        };
        let cancellation = CancellationToken::new();
        let response = tokio::select! {
            response = preparation.provider.chat(chat_request, cancellation.clone()) => {
                response.map_err(|error| AgentError::Provider(error.to_string()))?
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {
                cancellation.cancel();
                return Err(AgentError::Provider("title generation timed out".into()));
            }
        };
        Ok(response.content.trim().into())
    }

    pub async fn submit_and_wait(&self, request: SubmitRun) -> Result<RunResult, AgentError> {
        let accepted = self.submit(request).await?;
        self.wait_result(&accepted.run_id).await
    }

    pub fn get(&self, run_id: &str) -> Result<RunRecord, AgentError> {
        Ok(self.inner.store.get(run_id)?)
    }
    pub fn result(&self, run_id: &str) -> Result<Option<RunResult>, AgentError> {
        Ok(self.inner.store.get(run_id)?.result)
    }
    pub async fn wait_result(&self, run_id: &str) -> Result<RunResult, AgentError> {
        let mut notifications = self.inner.notifications.subscribe();
        loop {
            if let Some(result) = self.result(run_id)? {
                return Ok(result);
            }
            notifications
                .changed()
                .await
                .map_err(|_| AgentError::Provider("agent event channel closed".into()))?;
        }
    }
    fn record_host_fact(&self, run_id: &str, kind: &str, payload: Value) -> Result<(), AgentError> {
        self.get(run_id)?;
        self.inner
            .store
            .append_journal(run_id, kind, payload, false, true)?;
        notify(&self.inner.notifications);
        Ok(())
    }
    pub fn record_permission_decision(
        &self,
        run_id: &str,
        approval_id: &str,
        approved: bool,
        scope: &str,
    ) -> Result<(), AgentError> {
        self.record_host_fact(
            run_id,
            "permission.decided",
            serde_json::json!({"approvalId":approval_id,"approved":approved,"scope":scope}),
        )
    }
    pub fn record_delegate_started(&self, run_id: &str, payload: Value) -> Result<(), AgentError> {
        self.record_host_fact(run_id, "delegate.started", payload)
    }
    pub fn record_delegate_completed(
        &self,
        run_id: &str,
        payload: Value,
    ) -> Result<(), AgentError> {
        self.record_host_fact(run_id, "delegate.completed", payload)
    }
    /// Whether the run is blocked on an approval decision or an ask_user answer.
    pub fn waiting_for(&self, run_id: &str) -> Result<Option<agent_store::RunWaiting>, AgentError> {
        Ok(self.inner.store.waiting_for(run_id)?)
    }
    pub fn journal(&self, run_id: &str, after: u64) -> Result<Vec<JournalEntry>, AgentError> {
        self.get(run_id)?;
        Ok(self.inner.store.journal(run_id, after)?)
    }
    pub fn subscribe_journal(
        &self,
        run_id: &str,
        after: u64,
    ) -> Result<impl futures_core::Stream<Item = Result<JournalEntry, AgentError>>, AgentError>
    {
        self.get(run_id)?;
        let inner = self.inner.clone();
        let run_id = run_id.to_owned();
        let mut notifications = inner.notifications.subscribe();
        Ok(async_stream::stream! {
            let mut cursor = after;
            loop {
                match inner.store.journal(&run_id, cursor) {
                    Ok(events) if !events.is_empty() => {
                        for event in events {
                            cursor = event.run_seq;
                            yield Ok(event);
                        }
                        // Re-drain before checking terminal state so events
                        // appended while the consumer handled a yielded event
                        // are never dropped.
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        yield Err(error.into());
                        break;
                    }
                }
                match inner.store.get(&run_id) {
                    Ok(record) if record.result.is_some() => break,
                    Ok(_) => {}
                    Err(error) => {
                        yield Err(error.into());
                        break;
                    }
                }
                if notifications.changed().await.is_err() {
                    break;
                }
            }
        })
    }
    pub fn save_checkpoint(
        &self,
        run_id: &str,
        mut checkpoint: AgentCheckpoint,
    ) -> Result<(), AgentError> {
        let record = self.get(run_id)?;
        if checkpoint.session_id.is_empty() {
            checkpoint.session_id = record.request.external_session_id.clone();
        }
        if checkpoint.turn_id.is_empty() {
            checkpoint.turn_id = record.request.external_turn_id.clone();
        }
        if checkpoint.session_id != record.request.external_session_id
            || checkpoint.turn_id != record.request.external_turn_id
        {
            return Err(AgentError::InvalidRun(
                "checkpoint session/turn does not match the run".into(),
            ));
        }
        self.inner.store.save_checkpoint(run_id, &checkpoint)?;
        Ok(())
    }
    pub fn checkpoint(&self, run_id: &str) -> Result<Option<AgentCheckpoint>, AgentError> {
        let record = self.get(run_id)?;
        Ok(self
            .inner
            .store
            .checkpoint(&record.request.external_session_id)?)
    }
    pub fn checkpoint_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<AgentCheckpoint>, AgentError> {
        Ok(self.inner.store.checkpoint(session_id)?)
    }
    pub fn acknowledge_event(&self, run_id: &str, event_seq: u64) -> Result<bool, AgentError> {
        Ok(self.inner.store.acknowledge_outbox(run_id, event_seq)?)
    }
    pub fn pending_outbox(&self, limit: usize) -> Result<Vec<JournalEntry>, AgentError> {
        Ok(self.inner.store.outbox_entries(limit)?)
    }
    pub fn model_history(&self, run_id: &str) -> Result<Vec<ModelHistoryEntry>, AgentError> {
        Ok(self.inner.store.model_history(run_id)?)
    }
    pub fn recall_tool_result(
        &self,
        session_id: &str,
        turn_id: &str,
        call_id: &str,
    ) -> Result<Option<agent_core::AgentToolResultRecall>, AgentError> {
        if turn_id.is_empty() || call_id.is_empty() {
            return Ok(None);
        }
        let runs = self.inner.store.runs_in_session(session_id)?;
        let Some(run) = runs
            .iter()
            .find(|run| run.request.external_turn_id == turn_id || run.id == turn_id)
        else {
            return Ok(None);
        };
        Ok(recall_from_entries(
            &self.inner.store.model_history(&run.id)?,
            turn_id,
            call_id,
        ))
    }
    pub fn recall_tool_result_in_session(
        &self,
        session_id: &str,
        call_id: &str,
    ) -> Result<Option<agent_core::AgentToolResultRecall>, AgentError> {
        if session_id.is_empty() || call_id.is_empty() {
            return Ok(None);
        }
        let runs = self.inner.store.session_runs(session_id)?;
        for run in runs.iter().rev() {
            if let Some(recalled) = recall_from_entries(
                &self.inner.store.model_history(&run.id)?,
                &run.request.external_turn_id,
                call_id,
            ) {
                return Ok(Some(recalled));
            }
        }
        Ok(None)
    }
    pub fn journal_by_kind(&self, kind: &str) -> Result<Vec<agent_core::JournalEntry>, AgentError> {
        Ok(self.inner.store.journal_by_kind(kind)?)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<(), AgentError> {
        self.inner.store.delete_session(session_id)?;
        notify(&self.inner.notifications);
        Ok(())
    }

    pub fn running(&self) -> Result<Vec<RunRecord>, AgentError> {
        Ok(self.inner.store.running()?)
    }

    pub fn cancel(&self, run_id: &str) -> Result<bool, AgentError> {
        let record = self.get(run_id)?;
        if record.result.is_some() {
            return Ok(false);
        }
        let mut cancelled = false;
        if let Some(token) = self.inner.active.get(run_id) {
            token.cancel();
            cancelled = true;
        }
        let session_id = record.request.external_session_id.clone();
        let runs = self.inner.store.list_runs()?;
        for run in runs {
            if run.request.external_session_id != session_id {
                continue;
            }
            if !matches!(run.status.as_str(), "accepted" | "running") {
                continue;
            }
            if let Some(token) = self.inner.active.get(&run.id) {
                token.cancel();
            }
            if self.inner.executing.contains(&run.id) {
                // The executing task observes the token and writes the result;
                // the eager status keeps a late completion from resurrecting it.
                self.inner.store.set_status(&run.id, "cancelled")?;
            } else {
                self.inner.store.cancel_idle_run(
                    &run.id,
                    &RunResult {
                        run_id: run.id.clone(),
                        status: "cancelled".into(),
                        summary: "cancelled".into(),
                        confidence: 0.0,
                        steps_used: 0,
                        max_prompt_tokens: 0,
                    },
                    NewJournalEntry::timeline(
                        "turn.failed",
                        serde_json::json!({
                            "turnId":run.request.external_turn_id,
                            "status":"cancelled",
                            "summary":"cancelled"
                        }),
                    ),
                )?;
            }
            cancelled = true;
        }
        if cancelled {
            notify(&self.inner.notifications);
        }
        Ok(cancelled)
    }

    pub async fn resume(&self, run_id: &str) -> Result<RunAccepted, AgentError> {
        let mut record = self.get(run_id)?;
        if record.request.agent_mode == "subagent" {
            return Err(AgentError::InvalidRun(
                "nested runs cannot be resumed independently".into(),
            ));
        }
        if self.inner.active.contains_key(run_id) {
            return Ok(accepted(record));
        }
        if record.result.is_some() && !matches!(record.status.as_str(), "cancelled" | "failed") {
            return Ok(accepted(record));
        }
        if self.inner.store.model_history(run_id)?.is_empty() {
            return Err(AgentError::InvalidRun(
                "cannot resume a run without persisted turn log entries".into(),
            ));
        }
        let reservation = self.reserve_session(&record.request)?;
        let mut execution = self.execution_for(&record.request).await?;
        execution.reservation = reservation;
        let preparation = self
            .inner
            .providers
            .provider_for(&record.request, record.provider_snapshot.as_ref())
            .await?;
        let generation = preparation
            .generation
            .with_overrides(&record.request.generation);
        if record.result.is_some() {
            self.inner.store.reopen_run(run_id)?;
            record = self.get(run_id)?;
        }
        let cancellation = CancellationToken::new();
        self.inner
            .active
            .insert(run_id.into(), cancellation.clone());
        self.inner.executing.insert(run_id.into());
        self.claim(run_id)?;
        let agent = self.clone();
        let task_record = record.clone();
        self.spawn_supervised(run_id.to_string(), async move {
            agent
                .execute_resume(
                    task_record,
                    preparation.provider,
                    preparation.profile,
                    generation,
                    execution,
                    cancellation,
                )
                .await;
        });
        Ok(accepted(record))
    }

    /// Takes over runs whose executor is gone. Runs this instance is driving,
    /// and runs another process still holds a live lease on, are left alone.
    pub async fn recover_running(&self) -> Result<usize, AgentError> {
        let now = now_millis();
        let mut owned_elsewhere = BTreeSet::new();
        let mut candidates = Vec::new();
        for run in self.inner.store.running()? {
            let lease = self.inner.store.lease(&run.id)?;
            let live_elsewhere = lease.is_live(now) && lease.owner_id != self.inner.owner_id;
            if self.inner.active.contains_key(&run.id) || live_elsewhere {
                owned_elsewhere.insert(run.id.clone());
            } else {
                candidates.push(run);
            }
        }
        let errors = Arc::new(Mutex::new(vec![]));
        let stream = Arc::new(StoreEventSink {
            store: self.inner.store.clone(),
            notifications: self.inner.notifications.clone(),
            errors: errors.clone(),
        });
        let manager = RecoveryManager {
            store: Arc::new(LeaseAwareRecoveryStore {
                inner: self.inner.store.clone(),
                owned_elsewhere,
            }),
            stream,
            resume: Some(Arc::new(EmbeddedResumeHandler {
                agent: self.clone(),
            })),
        };
        manager
            .recover_running()
            .await
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        for candidate in &candidates {
            let record = self.inner.store.get(&candidate.id)?;
            if record.result.is_none() && record.status == "failed" {
                self.inner.store.finish(&RunResult {
                    run_id: record.id.clone(),
                    status: "failed".into(),
                    summary: "expired (process restarted)".into(),
                    confidence: 0.0,
                    steps_used: 0,
                    max_prompt_tokens: 0,
                })?;
            }
        }
        for candidate in &candidates {
            let record = self.inner.store.get(&candidate.id)?;
            self.complete_abandoned_delegation(&record)?;
        }
        let persistence_errors = errors.lock().expect("run persistence errors").clone();
        if !persistence_errors.is_empty() {
            return Err(AgentError::Provider(format!(
                "event persistence failed: {}",
                persistence_errors.join("; ")
            )));
        }
        notify(&self.inner.notifications);
        Ok(candidates.len())
    }

    fn complete_abandoned_delegation(&self, record: &RunRecord) -> Result<(), AgentError> {
        if record.request.agent_mode != "subagent" {
            return Ok(());
        }
        let Some(parent_frame) = record.request.turn_path.iter().rev().nth(1) else {
            return Ok(());
        };
        let Some(parent) = self.inner.store.list_runs()?.into_iter().find(|run| {
            run.request.external_session_id == record.request.external_session_id
                && run.request.external_turn_id == parent_frame.turn_id
        }) else {
            return Ok(());
        };
        let events = self.inner.store.journal(&parent.id, 0)?;
        let Some(started) = events.iter().find(|event| {
            event.kind == "delegate.started"
                && event.payload["childTurnId"] == record.request.external_turn_id
        }) else {
            return Ok(());
        };
        let call_id = started.payload["callId"].as_str().unwrap_or_default();
        if events.iter().any(|event| {
            event.kind == "delegate.completed"
                && event.payload["callId"] == call_id
                && event.payload["childTurnId"] == record.request.external_turn_id
        }) {
            return Ok(());
        }
        self.inner.store.append_ui_event(
            &parent.id,
            "delegate.completed",
            &serde_json::json!({
                "agentId":record.request.agent_id,
                "status":"failed",
                "summary":"expired (process restarted)",
                "childTurnId":record.request.external_turn_id,
                "callId":call_id,
            }),
        )?;
        notify(&self.inner.notifications);
        Ok(())
    }

    async fn execution_for(&self, request: &SubmitRun) -> Result<ExecutionPreparation, AgentError> {
        let provider = self
            .inner
            .skills
            .read()
            .expect("skill provider lock")
            .clone();
        let context = resolve_context(request);
        let mut tool_context = ToolContext::from_resolve(&context);
        tool_context.workspace = self
            .inner
            .workspace_resolver
            .read()
            .expect("workspace resolver lock")
            .as_ref()
            .and_then(|resolver| resolver.resolve(&context));
        let snapshot = match &provider {
            Some(provider) => provider.resolve(&context).await?,
            None => SkillSnapshot::default(),
        };
        let mut registry = self.registry_for(&request.tool_grants)?;
        if let Some(provider) = provider {
            registry.register(Arc::new(ReadSkillHandler::new(provider, context)));
        }
        let bindings: BTreeMap<String, agent_core::SkillToolBinding> = snapshot
            .tool_bindings
            .iter()
            .map(|binding| (binding.tool_id.clone(), binding.clone()))
            .collect();
        let tool_ids: BTreeSet<String> = snapshot
            .skills
            .iter()
            .flat_map(|skill| skill.tool_ids.iter().cloned())
            .collect();
        let mut active_skill_tools = BTreeSet::new();
        for tool_id in tool_ids {
            let Some(binding) = bindings.get(&tool_id) else {
                continue;
            };
            if let Ok(handler) = self.inner.tools.handler(&tool_id) {
                registry.register(Arc::new(SkillToolHandler::new(binding.clone(), handler)));
                active_skill_tools.insert(tool_id.clone());
            }
        }
        if request.plan_mode {
            registry.retain_plan_mode();
            active_skill_tools.retain(|tool_id| registry.contains(tool_id));
        }
        Ok(ExecutionPreparation {
            reservation: None,
            registry,
            snapshot,
            skill_tools_active: !active_skill_tools.is_empty(),
            tool_context,
        })
    }

    fn registry_for(&self, grants: &[String]) -> Result<ToolRegistry, AgentError> {
        let mut registry = ToolRegistry::default();
        for descriptor in self.inner.tools.list() {
            if !grants.contains(&descriptor.id) {
                continue;
            }
            registry.register(Arc::new(DescriptorToolHandler::new(
                self.inner.tools.handler(&descriptor.id)?,
                descriptor.classification(),
            )));
        }
        Ok(registry)
    }

    async fn execute(
        self,
        record: RunRecord,
        provider: Arc<dyn ChatProvider>,
        profile: llm_types::ModelProfile,
        generation: llm_types::GenerationOptions,
        mut execution: ExecutionPreparation,
        cancellation: CancellationToken,
    ) {
        let _reservation = execution.reservation.take();
        execution.tool_context.model_profile = profile.clone();
        let run_id = record.id.clone();
        if let Err(error) = self.inner.store.mark_running(&run_id) {
            tracing::error!(%error, %run_id, "failed to mark run running");
        }
        let errors = Arc::new(Mutex::new(vec![]));
        let stream = Arc::new(StoreEventSink {
            store: self.inner.store.clone(),
            notifications: self.inner.notifications.clone(),
            errors: errors.clone(),
        });
        let log = Arc::new(StoreTurnLog {
            store: self.inner.store.clone(),
            run_id: run_id.clone(),
            notifications: self.inner.notifications.clone(),
        });
        let runner = TurnRunner {
            provider,
            stream: stream.clone(),
            log: log.clone(),
            registry: execution.registry,
            approval: self
                .inner
                .approval
                .read()
                .expect("approval factory lock")
                .as_ref()
                .map(|factory| factory.for_run(&resolve_context(&record.request), &record.id)),
            observer: self
                .inner
                .tool_observer
                .read()
                .expect("tool observer lock")
                .clone(),
        };
        let checkpoint = self
            .inner
            .store
            .checkpoint(&record.request.external_session_id)
            .unwrap_or(None);
        let (checkpoint_text, active_todos, file_changes) = match &checkpoint {
            Some(checkpoint) => (
                checkpoint.summary.clone(),
                format_active_todos(&checkpoint.todos),
                format_file_changes(&checkpoint.file_changes),
            ),
            None => (
                record.request.checkpoint.clone(),
                format_active_todos(&record.request.checkpoint_todos),
                format_file_changes(&record.request.checkpoint_file_changes),
            ),
        };
        let system = agent_runtime::prompt::build_system_prompt_with_checkpoint_env(
            &record.request.system_prompt,
            &execution.snapshot.skills,
            &checkpoint_text,
            &active_todos,
            &file_changes,
            Some(&record.request.runtime_environment),
        );
        let mut messages = vec![llm_types::Message::new(
            llm_types::Role::System,
            vec![llm_types::ContentPart::text(system)],
        )];
        let (history, history_includes_current) =
            match retained_resume_history(&self.inner.store, &record, checkpoint.as_ref()) {
                Ok(history) => history,
                Err(error) => {
                    self.finish_execution(run_id, Err(RunError::Tool(error.to_string())), errors);
                    return;
                }
            };
        messages.extend(history);
        if !history_includes_current {
            messages.push(agent_runtime::user_message_with_attachments(
                &record.request.goal,
                &record.request.attachments,
            ));
        }
        let context = TurnContext {
            session_id: record.request.external_session_id.clone(),
            turn_id: run_id.clone(),
            agent_id: record.request.agent_id.clone(),
            model: record.request.model.model_ref(),
            profile,
            generation,
            max_steps: record.request.max_steps,
            messages,
            tools: vec![],
            turn_context: record.request.context.clone(),
            steers: self
                .inner
                .steers
                .read()
                .expect("steer factory lock")
                .as_ref()
                .map(|factory| factory.for_run(&resolve_context(&record.request))),
            active_skills: execution.snapshot.skills,
            skill_tools_active: execution.skill_tools_active,
            plan_mode: record.request.plan_mode,
            tool_context: execution.tool_context,
        };
        let outcome = runner.run(context, self.run_config(), cancellation).await;
        match &outcome {
            Ok(report) => {
                if record.request.agent_mode != "subagent" {
                    stream.publish(
                        &record.request.external_session_id,
                        &run_id,
                        "session.completed",
                        serde_json::json!({"summary": report.summary, "status": report.status}),
                    );
                }
            }
            Err(error) => {
                let already_failed = self
                    .inner
                    .store
                    .journal(&run_id, 0)
                    .unwrap_or_default()
                    .iter()
                    .any(|event| event.kind == "turn.failed");
                if !already_failed {
                    let (status, summary) = match error {
                        RunError::Cancelled => ("cancelled", "cancelled".to_string()),
                        other => ("failed", other.to_string()),
                    };
                    stream.publish(
                        &record.request.external_session_id,
                        &run_id,
                        "turn.failed",
                        serde_json::json!({
                            "turnId": record.request.external_turn_id,
                            "status": status,
                            "summary": summary,
                        }),
                    );
                }
            }
        }
        self.finish_execution(run_id, outcome, errors);
    }

    async fn execute_resume(
        self,
        record: RunRecord,
        provider: Arc<dyn ChatProvider>,
        profile: llm_types::ModelProfile,
        generation: llm_types::GenerationOptions,
        mut execution: ExecutionPreparation,
        cancellation: CancellationToken,
    ) {
        let _reservation = execution.reservation.take();
        execution.tool_context.model_profile = profile.clone();
        let run_id = record.id.clone();
        let errors = Arc::new(Mutex::new(vec![]));
        let stream = Arc::new(StoreEventSink {
            store: self.inner.store.clone(),
            notifications: self.inner.notifications.clone(),
            errors: errors.clone(),
        });
        let log = Arc::new(StoreTurnLog {
            store: self.inner.store.clone(),
            run_id: run_id.clone(),
            notifications: self.inner.notifications.clone(),
        });
        let tools = execution.registry.schemas();
        let runner = TurnRunner {
            provider,
            stream: stream.clone(),
            log,
            registry: execution.registry,
            approval: self
                .inner
                .approval
                .read()
                .expect("approval factory lock")
                .as_ref()
                .map(|factory| factory.for_run(&resolve_context(&record.request), &record.id)),
            observer: self
                .inner
                .tool_observer
                .read()
                .expect("tool observer lock")
                .clone(),
        };
        let steers = self
            .inner
            .steers
            .read()
            .expect("steer factory lock")
            .as_ref()
            .map(|factory| factory.for_run(&resolve_context(&record.request)));
        let checkpoint = self
            .inner
            .store
            .checkpoint(&record.request.external_session_id)
            .unwrap_or(None);
        let (checkpoint_text, active_todos, file_changes) = match &checkpoint {
            Some(checkpoint) => (
                checkpoint.summary.clone(),
                format_active_todos(&checkpoint.todos),
                format_file_changes(&checkpoint.file_changes),
            ),
            None => (
                record.request.checkpoint.clone(),
                format_active_todos(&record.request.checkpoint_todos),
                format_file_changes(&record.request.checkpoint_file_changes),
            ),
        };
        let (history, history_includes_current) =
            match retained_resume_history(&self.inner.store, &record, checkpoint.as_ref()) {
                Ok(history) => history,
                Err(error) => {
                    self.finish_execution(run_id, Err(RunError::Tool(error.to_string())), errors);
                    return;
                }
            };
        let outcome = resume_turn_with_spec(
            self.inner.store.clone(),
            stream,
            &runner,
            &record.request.external_session_id,
            &run_id,
            ResumeSpec {
                model: record.request.model.model_ref(),
                profile,
                generation,
                max_steps: self.remaining_step_budget(&record),
                tools,
                turn_context: record.request.context,
                history,
                history_includes_current,
                attachments: record.request.attachments.clone(),
                persona: record.request.system_prompt,
                checkpoint: checkpoint_text,
                active_todos,
                file_changes,
                active_skills: execution.snapshot.skills,
                skill_tools_active: execution.skill_tools_active,
                plan_mode: record.request.plan_mode,
                steers,
                tool_context: execution.tool_context,
            },
            self.run_config(),
            cancellation,
        )
        .await;
        self.finish_execution(run_id, outcome, errors);
    }

    /// Steps already started before a crash count against the run's budget, so
    /// a run that keeps getting resumed cannot loop forever. At least one step
    /// is left for the final summary.
    fn remaining_step_budget(&self, record: &RunRecord) -> usize {
        let budget = if record.request.max_steps == 0 {
            self.run_config().max_steps
        } else {
            record.request.max_steps
        };
        let used = self
            .inner
            .store
            .journal(&record.id, 0)
            .map(|events| {
                events
                    .iter()
                    .filter(|event| event.kind == "step.started")
                    .count()
            })
            .unwrap_or(0);
        budget.saturating_sub(used).max(1)
    }

    /// A panic inside the loop must still end the run; otherwise the result
    /// never lands and waiters hang until the next process restart.
    fn spawn_supervised(
        &self,
        run_id: String,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let supervisor = self.clone();
        let mut handle = tokio::spawn(task);
        tokio::spawn(async move {
            let ttl = supervisor.run_config().run_lease_ttl;
            let renew_every = (ttl / 3).max(std::time::Duration::from_millis(10));
            let joined = loop {
                tokio::select! {
                    joined = &mut handle => break joined,
                    _ = tokio::time::sleep(renew_every) => supervisor.renew(&run_id),
                }
            };
            let Err(error) = joined else {
                return;
            };
            let message = if error.is_panic() {
                let panic = error.into_panic();
                let detail = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|value| value.to_string()))
                    .unwrap_or_else(|| "unknown panic".into());
                format!("agent loop panicked: {detail}")
            } else {
                "agent loop task was aborted".to_string()
            };
            tracing::error!(%run_id, %message, "run task ended abnormally");
            supervisor.fail_abandoned_run(run_id, message);
        });
    }

    fn lease_deadline(&self) -> u64 {
        now_millis() + self.run_config().run_lease_ttl.as_millis() as u64
    }

    fn claim(&self, run_id: &str) -> Result<agent_store::RunLease, AgentError> {
        let claimed =
            self.inner
                .store
                .claim_run(run_id, &self.inner.owner_id, self.lease_deadline());
        if claimed.is_err() {
            self.inner.active.remove(run_id);
            self.inner.executing.remove(run_id);
        }
        Ok(claimed?)
    }

    fn renew(&self, run_id: &str) {
        if let Err(error) =
            self.inner
                .store
                .renew_lease(run_id, &self.inner.owner_id, self.lease_deadline())
        {
            tracing::warn!(%error, %run_id, "failed to renew run lease");
        }
    }

    fn fail_abandoned_run(&self, run_id: String, message: String) {
        let already_failed = self
            .inner
            .store
            .journal(&run_id, 0)
            .unwrap_or_default()
            .iter()
            .any(|event| event.kind == "turn.failed");
        if !already_failed {
            if let Ok(record) = self.inner.store.get(&run_id) {
                if let Err(error) = self.inner.store.append_ui_event(
                    &run_id,
                    "turn.failed",
                    &serde_json::json!({
                        "turnId": record.request.external_turn_id,
                        "status": "failed",
                        "summary": message,
                    }),
                ) {
                    tracing::error!(%error, %run_id, "failed to record abandoned run");
                }
            }
        }
        self.finish_execution(
            run_id,
            Err(RunError::Tool(message)),
            Arc::new(Mutex::new(vec![])),
        );
    }

    fn finish_execution(
        &self,
        run_id: String,
        outcome: Result<agent_runtime::RunReport, RunError>,
        errors: Arc<Mutex<Vec<String>>>,
    ) {
        let persistence_errors = errors.lock().expect("run persistence errors").clone();
        let outcome = match self.inner.store.get(&run_id) {
            Ok(record) if record.status == "cancelled" => Err(RunError::Cancelled),
            _ => outcome,
        };
        let mut result = match outcome {
            Ok(report) => RunResult {
                run_id: run_id.clone(),
                status: if report.status == "done" {
                    "completed".into()
                } else {
                    "failed".into()
                },
                summary: report.summary,
                confidence: report.confidence,
                steps_used: report.steps_used,
                max_prompt_tokens: report.max_prompt_tokens,
            },
            Err(RunError::Cancelled) => RunResult {
                run_id: run_id.clone(),
                status: "cancelled".into(),
                summary: "cancelled".into(),
                confidence: 0.0,
                steps_used: 0,
                max_prompt_tokens: 0,
            },
            Err(error) => RunResult {
                run_id: run_id.clone(),
                status: "failed".into(),
                summary: error.to_string(),
                confidence: 0.0,
                steps_used: 0,
                max_prompt_tokens: 0,
            },
        };
        if !persistence_errors.is_empty() {
            result.status = "failed".into();
            result.summary = format!(
                "event persistence failed: {}",
                persistence_errors.join("; ")
            );
        }
        if let Err(error) = self.inner.store.finish(&result) {
            tracing::error!(%error, %run_id, "failed to persist run result");
        }
        self.inner.active.remove(&run_id);
        self.inner.executing.remove(&run_id);
        notify(&self.inner.notifications);
    }
}

fn retained_resume_history(
    store: &SqliteRunStore,
    record: &RunRecord,
    checkpoint: Option<&AgentCheckpoint>,
) -> Result<(Vec<llm_types::Message>, bool), AgentError> {
    let runs = store.session_runs(&record.request.external_session_id)?;
    let retain_from = checkpoint
        .map(|value| value.retain_from_turn_id.as_str())
        .unwrap_or_default();
    let skip = checkpoint
        .map(|value| value.retain_skip_messages)
        .unwrap_or(0);
    let mut messages = Vec::new();
    for run in runs {
        let turn_id = run.request.external_turn_id;
        if !retain_from.is_empty() && turn_id.as_str() < retain_from {
            continue;
        }
        let entries = store.model_history(&run.id)?;
        let mut retained = model_history_to_messages(&entries);
        if turn_id == retain_from && skip > 0 {
            if skip >= retained.len() {
                continue;
            }
            retained = retained.into_iter().skip(skip).collect();
        }
        if run.id != record.id {
            retained.retain(|message| !history::is_synthetic_turn_prompt(message));
        }
        messages.extend(keep_complete_turn_pairs(retained));
    }
    Ok((history_to_messages(&messages), true))
}

fn recall_from_entries(
    entries: &[ModelHistoryEntry],
    turn_id: &str,
    call_id: &str,
) -> Option<agent_core::AgentToolResultRecall> {
    let mut last = None;
    for entry in entries {
        if entry.kind != "tool_result" {
            continue;
        }
        if entry.data["call_id"].as_str().unwrap_or_default() != call_id {
            continue;
        }
        let output = entry.data["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let ingest_truncated =
            output.contains("\n...[truncated, ") && output.contains(" total chars]");
        last = Some(agent_core::AgentToolResultRecall {
            turn_id: turn_id.to_string(),
            call_id: call_id.to_string(),
            tool_name: entry.data["name"].as_str().unwrap_or_default().to_string(),
            output,
            ingest_truncated,
        });
    }
    last
}

fn resolve_context(request: &SubmitRun) -> RunResolveContext {
    RunResolveContext {
        external_session_id: request.external_session_id.clone(),
        external_turn_id: request.external_turn_id.clone(),
        agent_id: request.agent_id.clone(),
        agent_mode: request.agent_mode.clone(),
        project_id: request.project_id.clone(),
        settings_scope: request.model.scope.clone(),
        provider_id: request.model.provider_config_id.clone(),
        model_id: request.model.model_id.clone(),
        context: request.context.clone(),
        plan_mode: request.plan_mode,
        turn_path: request.turn_path.clone(),
        skill_grants: request.skill_grants.clone(),
    }
}

fn validate_run(request: &SubmitRun) -> Result<(), AgentError> {
    if request.command_id.is_empty() {
        return Err(AgentError::InvalidRun("command_id is required".into()));
    }
    if request.goal.is_empty() {
        return Err(AgentError::InvalidRun("goal is required".into()));
    }
    if request.model.provider_config_id.is_empty() || request.model.model_id.is_empty() {
        return Err(AgentError::InvalidRun(
            "model.providerConfigId and model.modelId are required".into(),
        ));
    }
    Ok(())
}
fn accepted(record: RunRecord) -> RunAccepted {
    RunAccepted {
        run_id: record.id,
        command_id: record.command_id,
        status: record.status,
    }
}
fn user_message_payload(
    goal: &str,
    attachments: &[agent_core::AgentAttachment],
) -> serde_json::Value {
    let mut payload = serde_json::json!({"content": goal});
    let mut items = vec![];
    for attachment in attachments {
        if attachment.data.is_empty() {
            continue;
        }
        let mut item = serde_json::Map::new();
        let kind = if attachment.kind.is_empty() {
            "image"
        } else {
            attachment.kind.as_str()
        };
        item.insert("type".into(), serde_json::json!(kind));
        if !attachment.name.is_empty() {
            item.insert("name".into(), serde_json::json!(attachment.name));
        }
        let mime = if attachment.mime_type.is_empty() {
            "image/png"
        } else {
            attachment.mime_type.as_str()
        };
        if !attachment.mime_type.is_empty() {
            item.insert("mimeType".into(), serde_json::json!(attachment.mime_type));
        }
        item.insert(
            "dataUrl".into(),
            serde_json::json!(format!("data:{mime};base64,{}", attachment.data)),
        );
        items.push(serde_json::Value::Object(item));
    }
    if !items.is_empty() {
        payload["attachments"] = serde_json::json!(items);
    }
    payload
}

fn notify(sender: &tokio::sync::watch::Sender<u64>) {
    let next = sender.borrow().wrapping_add(1);
    sender.send_replace(next);
}

struct StoreEventSink {
    store: Arc<SqliteRunStore>,
    notifications: tokio::sync::watch::Sender<u64>,
    errors: Arc<Mutex<Vec<String>>>,
}
impl EventSink for StoreEventSink {
    fn publish(&self, session_id: &str, turn_id: &str, kind: &str, payload: Value) {
        let _ = self.publish_checked(session_id, turn_id, kind, payload);
    }
    fn publish_checked(
        &self,
        _session_id: &str,
        turn_id: &str,
        kind: &str,
        mut payload: Value,
    ) -> Result<(), RunError> {
        if let Ok(run) = self.store.get(turn_id) {
            if payload["turnId"].as_str() == Some(turn_id) {
                payload["turnId"] = Value::String(run.request.external_turn_id.clone());
            }
            if kind == "llm.usage" && !run.request.model.model_id.is_empty() {
                let model = run.request.model.model_ref();
                payload["model"] = Value::String(model);
                for key in ["cacheReadTokens", "cacheCreationTokens"] {
                    if payload[key].as_u64() == Some(0) {
                        payload.as_object_mut().expect("usage object").remove(key);
                    }
                }
            }
        }
        // These events are projections of a visible model fact. StoreTurnLog
        // commits that fact and its outbox record atomically instead.
        if matches!(
            kind,
            "user.message" | "agent.thinking" | "agent.message" | "tool.completed" | "tool.error"
        ) {
            return Ok(());
        }
        match self.store.append_ui_event(turn_id, kind, &payload) {
            Ok(_) => {
                notify(&self.notifications);
                Ok(())
            }
            Err(error) => {
                self.errors
                    .lock()
                    .expect("run persistence errors")
                    .push(error.to_string());
                Err(RunError::Tool(error.to_string()))
            }
        }
    }
    fn resume_user(&self, _session_id: &str, turn_id: &str, payload: Value) {
        match self.store.append_ui_event(turn_id, "user", &payload) {
            Ok(_) => notify(&self.notifications),
            Err(error) => self
                .errors
                .lock()
                .expect("run persistence errors")
                .push(error.to_string()),
        }
    }
    fn interaction_pending(
        &self,
        _session_id: &str,
        turn_id: &str,
        payload: Value,
    ) -> Result<(), RunError> {
        match self
            .store
            .append_ui_event(turn_id, "ask_user.pending", &payload)
        {
            Ok(_) => {
                notify(&self.notifications);
                Ok(())
            }
            Err(error) => {
                self.errors
                    .lock()
                    .expect("run persistence errors")
                    .push(error.to_string());
                Err(RunError::Tool(error.to_string()))
            }
        }
    }
    fn events_since(&self, session_id: &str) -> Vec<Value> {
        let Ok(runs) = self.store.session_runs(session_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for run in runs {
            let Ok(events) = self.store.journal(&run.id, 0) else {
                continue;
            };
            for event in events {
                out.push(serde_json::json!({
                    "runId":run.id,
                    "sessionId":session_id,
                    "turnId":run.id,
                    "seq":event.run_seq,
                    "type":event.kind,
                    "payload":event.payload,
                }));
            }
        }
        out
    }
}
struct EmbeddedResumeHandler {
    agent: EmbeddedAgent,
}
#[async_trait]
impl ResumeHandler for EmbeddedResumeHandler {
    async fn resume(&self, _session_id: &str, turn_id: &str) -> Result<(), RunError> {
        let max_attempts = self.agent.run_config().max_run_attempts;
        let lease = self
            .agent
            .inner
            .store
            .lease(turn_id)
            .map_err(|error| RunError::Tool(error.to_string()))?;
        if max_attempts > 0 && lease.attempt >= max_attempts {
            let summary = format!(
                "abandoned after {} attempts (process restarted each time)",
                lease.attempt
            );
            self.agent
                .fail_abandoned_run(turn_id.to_string(), summary.clone());
            return Err(RunError::Tool(summary));
        }
        self.agent
            .resume(turn_id)
            .await
            .map(|_| ())
            .map_err(|error| RunError::Tool(error.to_string()))
    }
}

/// Startup recovery view that hides runs some live executor still owns, so
/// their tool pairs are not closed and they are not resumed a second time.
struct LeaseAwareRecoveryStore {
    inner: Arc<SqliteRunStore>,
    owned_elsewhere: BTreeSet<String>,
}
impl agent_runtime::recovery::RecoveryStore for LeaseAwareRecoveryStore {
    fn turns_by_status(&self, status: &str) -> Vec<agent_runtime::recovery::TurnRecord> {
        let turns = self.inner.turns_by_status(status);
        if status == "running" {
            return turns
                .into_iter()
                .filter(|turn| !self.owned_elsewhere.contains(&turn.id))
                .collect();
        }
        turns
    }
    fn update_turn_status(&self, id: &str, status: &str) {
        if !self.owned_elsewhere.contains(id) {
            self.inner.update_turn_status(id, status);
        }
    }
    fn pending_approvals(&self) -> Vec<agent_runtime::recovery::ApprovalRecord> {
        self.inner
            .pending_approvals()
            .into_iter()
            .filter(|approval| !self.owned_elsewhere.contains(&approval.turn_id))
            .collect()
    }
    fn update_approval_status(&self, id: &str, status: &str) {
        self.inner.update_approval_status(id, status);
    }
    fn turn_log_goal(&self, turn_id: &str) -> Option<String> {
        self.inner.turn_log_goal(turn_id)
    }
    fn entries(&self, turn_id: &str) -> Vec<Value> {
        self.inner.entries(turn_id)
    }
    fn settled_tool_results(&self, turn_id: &str) -> Vec<Value> {
        agent_runtime::recovery::RecoveryStore::settled_tool_results(self.inner.as_ref(), turn_id)
    }
    fn append(&self, turn_id: &str, typ: &str, data: Value) {
        agent_runtime::recovery::RecoveryStore::append(self.inner.as_ref(), turn_id, typ, data);
    }
    fn create_turn(&self, turn: agent_runtime::recovery::TurnRecord) {
        if !self.owned_elsewhere.contains(&turn.id) {
            self.inner.create_turn(turn);
        }
    }
    fn end_turn(&self, id: &str, status: &str) {
        if !self.owned_elsewhere.contains(id) {
            self.inner.end_turn(id, status);
        }
    }
    fn sessions(&self) -> Vec<agent_runtime::recovery::SessionRecord> {
        self.inner.sessions()
    }
    fn session(&self, id: &str) -> Option<agent_runtime::recovery::SessionRecord> {
        self.inner.session(id)
    }
    fn update_session_status(&self, id: &str, status: &str) {
        self.inner.update_session_status(id, status);
    }
    fn resolve_turn_id(&self, turn_id: &str) -> String {
        self.inner.resolve_turn_id(turn_id)
    }
}

struct StoreTurnLog {
    store: Arc<SqliteRunStore>,
    run_id: String,
    notifications: tokio::sync::watch::Sender<u64>,
}
impl TurnLog for StoreTurnLog {
    fn append(&self, kind: &str, data: Value) -> Result<(), RunError> {
        self.store
            .append_model(&self.run_id, kind, &data)
            .map(|_| ())
            .map_err(|error| RunError::Persistence(error.to_string()))
    }
    fn append_visible(
        &self,
        kind: &str,
        mut data: Value,
        presentation: Option<Value>,
    ) -> Result<(), RunError> {
        if let Some(presentation) = presentation {
            data["presentation"] = presentation;
        }
        self.store
            .append_visible_model(&self.run_id, kind, &data)
            .map_err(|error| RunError::Persistence(error.to_string()))?;
        notify(&self.notifications);
        Ok(())
    }
    fn settle(&self, call_id: &str, name: &str, output: &str, error: &str) -> Result<(), RunError> {
        self.store
            .settle_tool_result(&self.run_id, call_id, name, output, error)
            .map_err(|error| RunError::Persistence(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime::trace::{TraceChatProvider, TraceToolHandler};
    use futures_util::StreamExt;
    use serde_json::json;

    struct FixedProviderFactory {
        provider: Arc<TraceChatProvider>,
    }
    #[async_trait]
    impl RunProviderFactory for FixedProviderFactory {
        async fn provider_for(
            &self,
            _run: &SubmitRun,
            _snapshot: Option<&Value>,
        ) -> Result<ProviderPreparation, AgentError> {
            Ok(ProviderPreparation {
                provider: self.provider.clone(),
                profile: llm_types::ModelProfile::default(),
                generation: llm_types::GenerationOptions::default(),
                snapshot: None,
            })
        }
    }

    struct DynProviderFactory {
        provider: Arc<dyn ChatProvider>,
    }
    #[async_trait]
    impl RunProviderFactory for DynProviderFactory {
        async fn provider_for(
            &self,
            _run: &SubmitRun,
            _snapshot: Option<&Value>,
        ) -> Result<ProviderPreparation, AgentError> {
            Ok(ProviderPreparation {
                provider: self.provider.clone(),
                profile: llm_types::ModelProfile::default(),
                generation: llm_types::GenerationOptions::default(),
                snapshot: None,
            })
        }
    }

    struct TestSkillProvider {
        reads: Arc<Mutex<Vec<agent_core::SkillReadRequest>>>,
    }
    #[async_trait]
    impl SkillProvider for TestSkillProvider {
        async fn resolve(&self, context: &RunResolveContext) -> Result<SkillSnapshot, AgentError> {
            assert_eq!(context.project_id, "project-1");
            assert_eq!(context.skill_grants, vec!["alpha", "beta"]);
            Ok(SkillSnapshot {
                skills: vec![
                    agent_core::SkillDescriptor {
                        id: "beta".into(),
                        name: "Beta".into(),
                        description: "B".into(),
                        path: "{project}/skills/beta".into(),
                        tool_ids: vec!["skill_tool".into()],
                    },
                    agent_core::SkillDescriptor {
                        id: "alpha".into(),
                        name: "Alpha".into(),
                        description: "A & <A>".into(),
                        path: "{project}/skills/alpha".into(),
                        ..Default::default()
                    },
                ],
                tool_bindings: vec![agent_core::SkillToolBinding {
                    tool_id: "skill_tool".into(),
                    risk_level: "low".into(),
                }],
                spec_version: 1,
                spec_hash: "skills-v1".into(),
            })
        }
        async fn read(
            &self,
            request: agent_core::SkillReadRequest,
        ) -> Result<agent_core::SkillResource, AgentError> {
            self.reads.lock().unwrap().push(request.clone());
            assert_eq!(request.path, "{project}/skills/beta");
            assert_eq!(request.scope.project_id, "project-1");
            Ok(agent_core::SkillResource {
                content: "FULL SKILL BODY".into(),
            })
        }
    }

    #[tokio::test]
    async fn skills_are_injected_read_on_demand_and_bound_to_tools() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            llm_types::ChatResponse {
                tool_calls: vec![llm_types::ToolCall::new(
                    "read-skill-id",
                    "read_skill",
                    json!({"path":"{project}/skills/beta"}),
                )],
                ..Default::default()
            },
            TraceChatProvider::text("skill done"),
        ]));
        let skill_provider = Arc::new(TestSkillProvider {
            reads: Arc::new(Mutex::new(vec![])),
        });
        let agent = EmbeddedAgent::new(
            Arc::new(SqliteRunStore::in_memory().unwrap()),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        )
        .with_skill_provider(skill_provider.clone());
        agent
            .register_tool(
                ToolDescriptor {
                    id: "skill_tool".into(),
                    name: "skill_tool".into(),
                    description: "Skill tool".into(),
                    parameters: json!({"type":"object"}),
                    risk_level: "low".into(),
                    kind: agent_core::ToolKind::Utility,
                    access: vec![],
                    trust: agent_core::ToolTrust::TrustedLocal,
                    executor_url: "local://skill_tool".into(),
                    scope: "test".into(),
                    version: 1,
                    enabled: true,
                    source: "external".into(),
                },
                Arc::new(TraceToolHandler::new("skill_tool")),
            )
            .unwrap();
        let result = agent
            .submit_and_wait(SubmitRun {
                command_id: "skill-command".into(),
                external_session_id: "session-1".into(),
                external_turn_id: "turn-1".into(),
                agent_id: "agent-1".into(),
                model: agent_core::ModelSelection {
                    provider_config_id: "mock".into(),
                    model_id: "mock/model".into(),
                    scope: String::new(),
                },
                project_id: "project-1".into(),
                skill_grants: vec!["alpha".into(), "beta".into()],
                goal: "use a skill".into(),
                max_steps: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(result.summary, "skill done");
        let exchanges = provider.exchanges();
        assert_eq!(exchanges.len(), 2);
        let first = exchanges[0].request.to_string();
        assert!(first.contains("<available_skills>"));
        assert!(first.find("alpha").unwrap() < first.find("beta").unwrap());
        assert!(first.contains("A &amp; &lt;A&gt;"));
        assert!(!first.contains("FULL SKILL BODY"));
        assert!(first.contains("read_skill"));
        assert!(first.contains("skill_tool"));
        assert!(exchanges[1].request.to_string().contains("FULL SKILL BODY"));
        let events = agent.journal(&result.run_id, 0).unwrap();
        assert!(events.iter().any(|event| {
            event.kind == "tool_result" && event.payload["output"] == "FULL SKILL BODY"
        }));
        for name in ["Alpha", "Beta"] {
            assert!(events.iter().any(|event| {
                event.kind == "capability.activated"
                    && event.payload["name"] == name
                    && event.payload["kind"] == "skill"
            }));
        }
        assert_eq!(skill_provider.reads.lock().unwrap().len(), 1);
    }
    #[tokio::test]
    async fn plan_mode_injects_prompt_and_filters_mutating_tools() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("plan"),
            TraceChatProvider::text("execute"),
        ]));
        let agent = EmbeddedAgent::new(
            Arc::new(SqliteRunStore::in_memory().unwrap()),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        for name in ["table_upsert", "table_get", "custom_read", "custom_write"] {
            agent
                .register_tool(
                    ToolDescriptor {
                        id: name.into(),
                        name: name.into(),
                        description: name.into(),
                        parameters: json!({"type":"object"}),
                        risk_level: "low".into(),
                        kind: if matches!(name, "table_get" | "custom_read") {
                            agent_core::ToolKind::Read
                        } else {
                            agent_core::ToolKind::Write
                        },
                        access: vec![agent_core::ToolAccess::ExternalState],
                        trust: agent_core::ToolTrust::TrustedLocal,
                        executor_url: format!("local://{name}"),
                        scope: "test".into(),
                        version: 1,
                        enabled: true,
                        source: "external".into(),
                    },
                    Arc::new(TraceToolHandler::new(name)),
                )
                .unwrap();
        }
        let mut plan_run_id = String::new();
        for (command_id, plan_mode) in [("plan-command", true), ("execute-command", false)] {
            let result = agent
                .submit_and_wait(SubmitRun {
                    command_id: command_id.into(),
                    external_session_id: "session-1".into(),
                    external_turn_id: command_id.into(),
                    agent_id: "agent-1".into(),
                    model: agent_core::ModelSelection {
                        provider_config_id: "mock".into(),
                        model_id: "mock/model".into(),
                        scope: String::new(),
                    },
                    goal: "inspect".into(),
                    context: "test-context".into(),
                    plan_mode,
                    max_steps: 5,
                    tool_grants: vec![
                        "table_upsert".into(),
                        "table_get".into(),
                        "custom_read".into(),
                        "custom_write".into(),
                    ],
                    ..Default::default()
                })
                .await
                .unwrap();
            if plan_mode {
                plan_run_id = result.run_id;
            }
        }
        let exchanges = provider.exchanges();
        let plan_tools = exchanges[0].request["Tools"].to_string();
        assert!(!plan_tools.contains("table_upsert"));
        assert!(plan_tools.contains("table_get"));
        assert!(plan_tools.contains("custom_read"));
        assert!(!plan_tools.contains("custom_write"));
        let context = exchanges[0].request["Messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["Content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(context.contains("<plan-mode>"));
        assert!(context.find("</turn-context>").unwrap() < context.find("<plan-mode>").unwrap());
        let execute_tools = exchanges[1].request["Tools"].to_string();
        assert!(execute_tools.contains("table_upsert"));
        assert!(execute_tools.contains("custom_write"));
        let logs = agent.model_history(&plan_run_id).unwrap();
        assert!(!logs
            .iter()
            .any(|entry| entry.data.to_string().contains("<plan-mode>")));
    }
    #[tokio::test]
    async fn resume_keeps_session_history_and_does_not_dedupe_current_goal_across_turns() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("done"),
        ]));
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        store
            .create_run(&RunRecord {
                id: "run-history".into(),
                command_id: "history-command".into(),
                request: SubmitRun {
                    command_id: "history-command".into(),
                    external_session_id: "session-1".into(),
                    external_turn_id: "turn-2".into(),
                    agent_id: "agent-1".into(),
                    model: agent_core::ModelSelection {
                        provider_config_id: "mock".into(),
                        model_id: "mock/model".into(),
                        scope: String::new(),
                    },
                    goal: "hi".into(),
                    attachments: vec![agent_core::AgentAttachment {
                        mime_type: "image/png".into(),
                        data: "aGk=".into(),
                        ..Default::default()
                    }],
                    max_steps: 5,
                    ..Default::default()
                },
                provider_snapshot: None,
                model_profile: Default::default(),
                status: "running".into(),
                result: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .append_model("run-history", "assistant", &json!({"content":"unfinished"}))
            .unwrap();
        agent.resume("run-history").await.unwrap();
        assert_eq!(
            agent.wait_result("run-history").await.unwrap().status,
            "completed"
        );
        let exchanges = provider.exchanges();
        let messages = exchanges[0].request["Messages"].as_array().unwrap();
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["Content"] == "hi")
                .count(),
            1
        );
        assert_eq!(messages.last().unwrap()["Content"], "hi");
        // Go ResumeTurn appends a crash-recovered goal without replaying stale
        // v1 attachment blobs from the request.
        assert!(messages.last().unwrap()["Parts"].is_null());
    }
    #[tokio::test]
    async fn startup_recovery_closes_tool_pairs_resumes_and_fails_empty_runs() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteRunStore::open(temp.path().join("agent.db")).unwrap());
        let request = SubmitRun {
            command_id: "recovery-command".into(),
            external_session_id: "session-recovery".into(),
            external_turn_id: "external-turn".into(),
            agent_id: "agent-1".into(),
            model: agent_core::ModelSelection {
                provider_config_id: "mock".into(),
                model_id: "mock/model".into(),
                scope: String::new(),
            },
            goal: "hi".into(),
            system_prompt: "persona".into(),
            checkpoint: "checkpoint".into(),
            max_steps: 5,
            tool_grants: vec!["echo".into()],
            ..Default::default()
        };
        for (id, command_id) in [
            ("run-crash", "recovery-command"),
            ("run-empty", "empty-command"),
        ] {
            store
                .create_run(&RunRecord {
                    id: id.into(),
                    command_id: command_id.into(),
                    request: SubmitRun {
                        command_id: command_id.into(),
                        ..request.clone()
                    },
                    provider_snapshot: None,
                    model_profile: Default::default(),
                    status: "running".into(),
                    result: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
        }
        store
            .append_model("run-crash", "user", &json!({"content":"hi"}))
            .unwrap();
        store
            .append_model(
                "run-crash",
                "assistant",
                &json!({"tool_calls":[{"id":"echo-id","name":"echo","arguments":{}}]}),
            )
            .unwrap();

        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("resumed"),
        ]));
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        agent
            .register_tool(
                ToolDescriptor {
                    id: "echo".into(),
                    name: "echo".into(),
                    description: "Echo locally".into(),
                    parameters: json!({"type":"object"}),
                    risk_level: "low".into(),
                    kind: agent_core::ToolKind::Utility,
                    access: vec![],
                    trust: agent_core::ToolTrust::TrustedLocal,
                    executor_url: "local://echo".into(),
                    scope: "test".into(),
                    version: 1,
                    enabled: true,
                    source: "external".into(),
                },
                Arc::new(TraceToolHandler::new("echo")),
            )
            .unwrap();
        assert_eq!(agent.recover_running().await.unwrap(), 2);
        let resumed = agent.wait_result("run-crash").await.unwrap();
        assert_eq!(resumed.status, "completed");
        assert_eq!(resumed.summary, "resumed");
        let empty = agent.wait_result("run-empty").await.unwrap();
        assert_eq!(empty.status, "failed");
        assert_eq!(empty.summary, "expired (process restarted)");

        let entries = agent.model_history("run-crash").unwrap();
        assert!(entries.iter().any(|entry| {
            entry.kind == "tool_result" && entry.data["output"] == "expired (process restarted)"
        }));
        let events = agent.journal("run-crash", 0).unwrap();
        assert!(events.iter().any(|event| {
            event.kind == "tool_result"
                && event.payload["presentation"]["error"] == "expired (process restarted)"
        }));
        assert!(events.iter().any(|event| event.kind == "turn.started"));
        assert!(events.iter().any(|event| event.kind == "session.completed"));
        let exchanges = provider.exchanges();
        assert_eq!(exchanges.len(), 1);
        let request_json = exchanges[0].request.to_string();
        assert!(request_json.contains("expired (process restarted)"));
        assert!(request_json.contains("persona"));
        assert!(request_json.contains("checkpoint"));
        assert!(agent.running().unwrap().is_empty());
    }
    #[tokio::test]
    async fn running_run_can_be_cancelled_and_result_is_durable() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::tool_call("wait-id", "wait"),
        ]));
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let agent = EmbeddedAgent::new(
            store,
            Arc::new(FixedProviderFactory { provider }),
            Arc::new(ToolCatalog::default()),
        );
        agent
            .register_tool(
                ToolDescriptor {
                    id: "wait".into(),
                    name: "wait".into(),
                    description: "Wait locally".into(),
                    parameters: json!({"type":"object"}),
                    risk_level: "low".into(),
                    kind: agent_core::ToolKind::Utility,
                    access: vec![],
                    trust: agent_core::ToolTrust::TrustedLocal,
                    executor_url: "local://wait".into(),
                    scope: "test".into(),
                    version: 1,
                    enabled: true,
                    source: "external".into(),
                },
                Arc::new(TraceToolHandler {
                    name: "wait".into(),
                    delay_ms: 5_000,
                    ..TraceToolHandler::new("wait")
                }),
            )
            .unwrap();
        let accepted = agent
            .submit(SubmitRun {
                command_id: "cancel-command".into(),
                external_session_id: "session-1".into(),
                external_turn_id: "turn-1".into(),
                agent_id: "agent-1".into(),
                model: agent_core::ModelSelection {
                    provider_config_id: "mock".into(),
                    model_id: "mock/model".into(),
                    scope: String::new(),
                },
                goal: "wait".into(),
                max_steps: 5,
                tool_grants: vec!["wait".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        let mut started = false;
        for _ in 0..100 {
            if agent
                .journal(&accepted.run_id, 0)
                .unwrap()
                .iter()
                .any(|event| event.kind == "tool.running")
            {
                started = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(started, "tool did not start");
        assert!(agent.cancel(&accepted.run_id).unwrap());
        let result = agent.wait_result(&accepted.run_id).await.unwrap();
        assert_eq!(result.status, "cancelled");
        assert!(!agent.cancel(&accepted.run_id).unwrap());
        assert_eq!(agent.result(&accepted.run_id).unwrap(), Some(result));
    }
    #[tokio::test]
    async fn embedded_submit_events_result_and_local_tool_form_a_durable_closed_loop() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::tool_call("echo-id", "echo"),
            TraceChatProvider::text("done"),
        ]));
        let tools = Arc::new(ToolCatalog::default());
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory { provider }),
            tools,
        );
        agent
            .register_tool(
                ToolDescriptor {
                    id: "echo".into(),
                    name: "echo".into(),
                    description: "Echo locally".into(),
                    parameters: json!({"type":"object"}),
                    risk_level: "low".into(),
                    kind: agent_core::ToolKind::Utility,
                    access: vec![],
                    trust: agent_core::ToolTrust::TrustedLocal,
                    executor_url: "local://echo".into(),
                    scope: "test".into(),
                    version: 1,
                    enabled: true,
                    source: "external".into(),
                },
                Arc::new(TraceToolHandler::new("echo")),
            )
            .unwrap();
        let request = SubmitRun {
            command_id: "command-1".into(),
            external_session_id: "session-1".into(),
            external_turn_id: "turn-1".into(),
            agent_id: "agent-1".into(),
            model: agent_core::ModelSelection {
                provider_config_id: "mock".into(),
                model_id: "mock/model".into(),
                scope: String::new(),
            },
            goal: "hi".into(),
            max_steps: 5,
            tool_grants: vec!["echo".into()],
            ..Default::default()
        };
        let accepted = agent.submit(request.clone()).await.unwrap();
        assert_eq!(agent.submit(request).await.unwrap(), accepted);
        let result = agent.wait_result(&accepted.run_id).await.unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(result.summary, "done");
        let events: Vec<_> = agent
            .subscribe_journal(&accepted.run_id, 0)
            .unwrap()
            .map(|event| event.unwrap())
            .collect()
            .await;
        assert!(events
            .iter()
            .any(|event| { event.kind == "tool_result" && event.payload["output"] == "echo-ok" }));
        assert_eq!(events[events.len() - 2].kind, "turn.ended");
        assert_eq!(events.last().unwrap().kind, "session.completed");
        assert_eq!(agent.model_history(&accepted.run_id).unwrap().len(), 4);
        assert_eq!(store.pending_outbox().unwrap().len(), events.len());
        assert!(agent.running().unwrap().is_empty());
        assert!(!agent.cancel(&accepted.run_id).unwrap());
    }

    #[tokio::test]
    async fn journal_projects_reasoning_timeline_and_replays_provider_fields() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            llm_types::ChatResponse {
                content: "first".into(),
                reasoning: "think".into(),
                reasoning_signature: Some("sig".into()),
                redacted_reasoning: Some("redacted".into()),
                raw: Value::Null,
                ..Default::default()
            },
            TraceChatProvider::text("second"),
        ]));
        let agent = EmbeddedAgent::new(
            Arc::new(SqliteRunStore::in_memory().unwrap()),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        for (index, goal) in ["first goal", "second goal"].into_iter().enumerate() {
            let accepted = agent
                .submit(SubmitRun {
                    command_id: format!("reasoning-{index}"),
                    external_session_id: "session-reasoning".into(),
                    external_turn_id: format!("turn-{index}"),
                    model: agent_core::ModelSelection {
                        provider_config_id: "mock".into(),
                        model_id: "mock/model".into(),
                        scope: String::new(),
                    },
                    goal: goal.into(),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(
                agent.wait_result(&accepted.run_id).await.unwrap().status,
                "completed"
            );
        }
        let exchanges = provider.exchanges();
        let replay = exchanges[1].request["Messages"].to_string();
        assert!(replay.contains(r#""ReasoningContent":"think""#));
        assert!(replay.contains(r#""ReasoningSignature":"sig""#));
        assert!(replay.contains(r#""ReasoningRedacted":"redacted""#));

        let mut after = Some(0);
        let mut items = Vec::new();
        loop {
            let page = agent
                .timeline(agent_core::TimelineQuery {
                    session_id: "session-reasoning".into(),
                    after,
                    before: None,
                    limit: 3,
                    run_id: None,
                })
                .unwrap();
            let next = page.page.newer_cursor.clone();
            let more = page.page.has_newer;
            items.extend(page.items);
            if !more {
                break;
            }
            after = next.and_then(|cursor| cursor.parse::<u64>().ok());
        }
        let assistants: Vec<_> = items
            .iter()
            .filter(|item| item.kind == "assistant")
            .collect();
        assert_eq!(assistants.len(), 2);
        assert_eq!(assistants[0].blocks[0].kind, "thinking");
        assert_eq!(assistants[0].blocks[0].text.as_deref(), Some("think"));
        assert!(!items
            .iter()
            .any(|item| matches!(item.kind.as_str(), "agent.thinking" | "agent.message")));
        assert!(!items
            .iter()
            .any(|item| item.payload.as_ref().is_some_and(|payload| {
                payload.get("reasoning_signature").is_some()
                    || payload.get("reasoning_redacted").is_some()
            })));
    }

    #[tokio::test]
    async fn tool_context_and_workspace_are_injected_without_argument_pollution() {
        use agent_core::{RunResolveContext, Workspace, WorkspaceContext, WorkspaceResolver};
        use tokio_util::sync::CancellationToken;

        struct TestWorkspace {
            context: WorkspaceContext,
        }
        impl Workspace for TestWorkspace {
            fn context(&self) -> &WorkspaceContext {
                &self.context
            }
            fn resolve_path(
                &self,
                path: &str,
                _mutable: bool,
            ) -> Result<std::path::PathBuf, String> {
                Ok(self.context.root.join(path))
            }
        }
        struct TestResolver {
            root: std::path::PathBuf,
        }
        impl WorkspaceResolver for TestResolver {
            fn resolve(&self, context: &RunResolveContext) -> Option<Arc<dyn Workspace>> {
                assert_eq!(context.project_id, "project-1");
                Some(Arc::new(TestWorkspace {
                    context: WorkspaceContext {
                        root: self.root.clone(),
                    },
                }))
            }
        }
        struct CaptureHandler {
            seen: Arc<Mutex<Option<(agent_core::ToolContext, Value)>>>,
        }
        #[async_trait]
        impl ToolHandler for CaptureHandler {
            fn name(&self) -> &str {
                "context_tool"
            }
            fn schema(&self) -> llm_types::Tool {
                llm_types::Tool {
                    name: "context_tool".into(),
                    description: Some("capture context".into()),
                    parameters: json!({"type":"object"}),
                }
            }
            async fn execute(
                &self,
                arguments: Value,
                context: &agent_core::ToolContext,
                _cancellation: CancellationToken,
            ) -> Result<agent_runtime::ToolResult, RunError> {
                *self.seen.lock().unwrap() = Some((context.clone(), arguments));
                Ok(agent_runtime::ToolResult {
                    content: "ctx-ok".into(),
                    parts: vec![],
                    meta: Value::Null,
                })
            }
        }
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::tool_call("ctx-call", "context_tool"),
            TraceChatProvider::text("done"),
        ]));
        let seen = Arc::new(Mutex::new(None));
        let agent = EmbeddedAgent::new(
            Arc::new(SqliteRunStore::in_memory().unwrap()),
            Arc::new(FixedProviderFactory { provider }),
            Arc::new(ToolCatalog::default()),
        )
        .with_workspace_resolver(Arc::new(TestResolver {
            root: std::path::PathBuf::from("/tmp/test-workspace"),
        }));
        agent
            .register_tool(
                ToolDescriptor {
                    id: "context_tool".into(),
                    name: "context_tool".into(),
                    description: "Capture context".into(),
                    parameters: json!({"type":"object"}),
                    risk_level: "low".into(),
                    kind: agent_core::ToolKind::Read,
                    access: vec![],
                    trust: agent_core::ToolTrust::TrustedLocal,
                    executor_url: "local://context_tool".into(),
                    scope: "test".into(),
                    version: 1,
                    enabled: true,
                    source: "builtin".into(),
                },
                Arc::new(CaptureHandler { seen: seen.clone() }),
            )
            .unwrap();
        let result = agent
            .submit_and_wait(SubmitRun {
                command_id: "ctx-command".into(),
                external_session_id: "session-ctx".into(),
                external_turn_id: "turn-ctx".into(),
                agent_id: "agent-ctx".into(),
                agent_mode: "primary".into(),
                model: agent_core::ModelSelection {
                    provider_config_id: "mock".into(),
                    model_id: "model-x".into(),
                    scope: "scope-1".into(),
                },
                project_id: "project-1".into(),
                context: "turn-context".into(),
                goal: "capture".into(),
                max_steps: 5,
                turn_path: vec![agent_core::TurnPathEntry {
                    turn_id: "turn-ctx".into(),
                    agent_id: "agent-ctx".into(),
                }],
                tool_grants: vec!["context_tool".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.summary, "done");
        let (context, arguments) = seen.lock().unwrap().clone().expect("tool context captured");
        assert_eq!(context.session_id, "session-ctx");
        assert_eq!(context.turn_id, "turn-ctx");
        assert_eq!(context.call_id, "ctx-call");
        assert_eq!(context.agent_id, "agent-ctx");
        assert_eq!(context.agent_mode, "primary");
        assert_eq!(context.project_id, "project-1");
        assert_eq!(context.settings_scope, "scope-1");
        assert_eq!(context.model_ref(), "mock/model-x");
        assert_eq!(context.context, "turn-context");
        assert!(!context.plan_mode);
        assert_eq!(context.turn_path.len(), 1);
        let workspace = context.require_workspace().unwrap();
        assert_eq!(
            workspace.context().root,
            std::path::PathBuf::from("/tmp/test-workspace")
        );
        assert!(arguments
            .as_object()
            .unwrap()
            .keys()
            .all(|key| !key.starts_with("__")));
    }

    #[tokio::test]
    async fn resume_reloads_session_turn_logs_and_checkpoint_prompt_blocks() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let timestamp = agent_store::now_millis();
        for (id, command, turn, status, result) in [
            (
                "run-1",
                "cmd-1",
                "turn-1",
                "completed",
                Some(RunResult {
                    run_id: "run-1".into(),
                    status: "completed".into(),
                    summary: "first answer".into(),
                    confidence: 0.8,
                    steps_used: 1,
                    max_prompt_tokens: 0,
                }),
            ),
            ("run-2", "cmd-2", "turn-2", "running", None),
        ] {
            store
                .create_run(&RunRecord {
                    id: id.into(),
                    command_id: command.into(),
                    request: SubmitRun {
                        command_id: command.into(),
                        external_session_id: "session-1".into(),
                        external_turn_id: turn.into(),
                        agent_id: "agent-1".into(),
                        model: agent_core::ModelSelection {
                            provider_config_id: "mock".into(),
                            model_id: "mock/model".into(),
                            scope: String::new(),
                        },
                        goal: if id == "run-1" {
                            "first goal".into()
                        } else {
                            "second goal".into()
                        },
                        system_prompt: "persona".into(),
                        max_steps: 5,
                        ..Default::default()
                    },
                    provider_snapshot: None,
                    model_profile: Default::default(),
                    status: status.into(),
                    result,
                    created_at: timestamp,
                    updated_at: timestamp,
                })
                .unwrap();
        }
        store
            .append_model("run-1", "user", &json!({"content":"first goal"}))
            .unwrap();
        store
            .append_model("run-1", "assistant", &json!({"content":"first answer"}))
            .unwrap();
        store
            .append_model("run-2", "user", &json!({"content":"second goal"}))
            .unwrap();
        store
            .append_model(
                "run-2",
                "assistant",
                &json!({"tool_calls":[{"id":"call-1","name":"write","arguments":{}}]}),
            )
            .unwrap();
        store
            .save_checkpoint(
                "run-2",
                &AgentCheckpoint {
                    session_id: "session-1".into(),
                    turn_id: "turn-2".into(),
                    summary: "cp summary".into(),
                    todos: vec![json!({"content":"ship","status":"in_progress","priority":"high"})],
                    file_changes: vec![
                        json!({"path":"a.rs","op":"update","tools":["edit"],"turnIds":["turn-1"]}),
                    ],
                    turn_count: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("resumed answer"),
        ]));
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        assert_eq!(agent.recover_running().await.unwrap(), 1);
        let result = agent.wait_result("run-2").await.unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(result.summary, "resumed answer");
        let exchange = &provider.exchanges()[0];
        let system = exchange.request["Messages"][0]["Content"].as_str().unwrap();
        assert!(system.contains("<compaction-checkpoint>\ncp summary\n</compaction-checkpoint>"));
        assert!(system.contains("<active-todos>\n1. [in_progress] ship (high)\n</active-todos>"));
        assert!(system.contains("- update a.rs (edit) turns=turn-1"));
        let messages = exchange.request["Messages"].as_array().unwrap();
        let contents: Vec<&str> = messages
            .iter()
            .filter_map(|message| message["Content"].as_str())
            .collect();
        assert!(contents.contains(&"first goal"));
        assert!(contents.contains(&"first answer"));
        assert_eq!(
            contents
                .iter()
                .filter(|content| **content == "second goal")
                .count(),
            1
        );
        assert!(contents.contains(&"expired (process restarted)"));
        let log = store.model_history("run-2").unwrap();
        assert_eq!(log.len(), 4);
        assert_eq!(log[2].kind, "tool_result");
        assert_eq!(log[3].data["content"], "resumed answer");
    }

    #[tokio::test]
    async fn parent_session_reservation_rejects_overlap_and_releases_on_finish() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::tool_call("wait-id", "wait"),
        ]));
        let agent = EmbeddedAgent::new(
            Arc::new(SqliteRunStore::in_memory().unwrap()),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        agent
            .register_tool(
                ToolDescriptor {
                    id: "wait".into(),
                    name: "wait".into(),
                    description: "Wait locally".into(),
                    parameters: json!({"type":"object"}),
                    risk_level: "low".into(),
                    kind: agent_core::ToolKind::Utility,
                    access: vec![],
                    trust: agent_core::ToolTrust::TrustedLocal,
                    executor_url: "local://wait".into(),
                    scope: "test".into(),
                    version: 1,
                    enabled: true,
                    source: "external".into(),
                },
                Arc::new(TraceToolHandler {
                    name: "wait".into(),
                    delay_ms: 5_000,
                    ..TraceToolHandler::new("wait")
                }),
            )
            .unwrap();
        let request = SubmitRun {
            command_id: "reservation-1".into(),
            external_session_id: "session-reservation".into(),
            external_turn_id: "turn-1".into(),
            agent_id: "agent-1".into(),
            model: agent_core::ModelSelection {
                provider_config_id: "mock".into(),
                model_id: "mock/model".into(),
                scope: String::new(),
            },
            goal: "wait".into(),
            max_steps: 5,
            tool_grants: vec!["wait".into()],
            ..Default::default()
        };
        let accepted = agent.submit(request.clone()).await.unwrap();
        for _ in 0..100 {
            if agent
                .journal(&accepted.run_id, 0)
                .unwrap()
                .iter()
                .any(|event| event.kind == "tool.running")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let blocked = agent
            .submit(SubmitRun {
                command_id: "reservation-2".into(),
                external_turn_id: "turn-2".into(),
                ..request.clone()
            })
            .await;
        assert!(matches!(
            blocked,
            Err(AgentError::SessionRunning(session)) if session == "session-reservation"
        ));
        agent.cancel(&accepted.run_id).unwrap();
        assert_eq!(
            agent.wait_result(&accepted.run_id).await.unwrap().status,
            "cancelled"
        );
        let next = agent
            .submit(SubmitRun {
                command_id: "reservation-3".into(),
                external_turn_id: "turn-3".into(),
                goal: "next".into(),
                ..request
            })
            .await
            .unwrap();
        assert_eq!(
            agent.wait_result(&next.run_id).await.unwrap().status,
            "completed"
        );
    }

    #[tokio::test]
    async fn startup_recovery_resumes_only_one_parent_per_session() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        for id in ["run-a", "run-b"] {
            store
                .create_run(&RunRecord {
                    id: id.into(),
                    command_id: id.into(),
                    request: SubmitRun {
                        command_id: id.into(),
                        external_session_id: "session-recovery-race".into(),
                        external_turn_id: format!("turn-{id}"),
                        agent_id: "agent-1".into(),
                        model: agent_core::ModelSelection {
                            provider_config_id: "mock".into(),
                            model_id: "mock/model".into(),
                            scope: String::new(),
                        },
                        goal: "goal".into(),
                        max_steps: 5,
                        ..Default::default()
                    },
                    provider_snapshot: None,
                    model_profile: Default::default(),
                    status: "running".into(),
                    result: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            store
                .append_model(id, "user", &json!({"content":"goal"}))
                .unwrap();
        }
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("resumed"),
        ]));
        let agent = EmbeddedAgent::new(
            store,
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        assert_eq!(agent.recover_running().await.unwrap(), 2);
        assert_eq!(
            agent.wait_result("run-b").await.unwrap().status,
            "completed"
        );
        assert_eq!(agent.wait_result("run-a").await.unwrap().status, "failed");
        assert_eq!(provider.exchanges().len(), 1);
        assert!(agent.running().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sqlite_recovery_closes_duplicate_id_in_latest_assistant() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        store
            .create_run(&RunRecord {
                id: "run-duplicate".into(),
                command_id: "duplicate-command".into(),
                request: SubmitRun {
                    command_id: "duplicate-command".into(),
                    external_session_id: "session-duplicate".into(),
                    external_turn_id: "turn-duplicate".into(),
                    agent_id: "agent-1".into(),
                    model: agent_core::ModelSelection {
                        provider_config_id: "mock".into(),
                        model_id: "mock/model".into(),
                        scope: String::new(),
                    },
                    goal: "goal".into(),
                    max_steps: 5,
                    ..Default::default()
                },
                provider_snapshot: None,
                model_profile: Default::default(),
                status: "running".into(),
                result: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .append_model("run-duplicate", "user", &json!({"content":"goal"}))
            .unwrap();
        store
            .append_model(
                "run-duplicate",
                "assistant",
                &json!({"content":"first","tool_calls":[{"id":"shared","name":"echo","arguments":{"value":1}}]}),
            )
            .unwrap();
        store
            .append_model(
                "run-duplicate",
                "tool_result",
                &json!({"call_id":"shared","name":"echo","output":"first result"}),
            )
            .unwrap();
        store
            .append_model(
                "run-duplicate",
                "assistant",
                &json!({"content":"second","tool_calls":[{"id":"shared","name":"echo","arguments":{"value":2}}]}),
            )
            .unwrap();
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("resumed"),
        ]));
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        assert_eq!(agent.recover_running().await.unwrap(), 1);
        assert_eq!(
            agent.wait_result("run-duplicate").await.unwrap().status,
            "completed"
        );
        let history = store.model_history("run-duplicate").unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|entry| entry.kind == "tool_result")
                .count(),
            2
        );
        let request = provider.exchanges()[0].request.to_string();
        assert!(request.contains("first result"));
        assert!(request.contains("expired (process restarted)"));
        assert!(request.contains("second"));
    }

    #[tokio::test]
    async fn submit_uses_one_persisted_checkpoint_for_prompt_and_history() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("first answer"),
            TraceChatProvider::text("second answer"),
        ]));
        let agent = EmbeddedAgent::new(
            Arc::new(SqliteRunStore::in_memory().unwrap()),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        let first = agent
            .submit(SubmitRun {
                command_id: "checkpoint-first".into(),
                external_session_id: "session-checkpoint".into(),
                external_turn_id: "turn-1".into(),
                agent_id: "agent-1".into(),
                model: agent_core::ModelSelection {
                    provider_config_id: "mock".into(),
                    model_id: "mock/model".into(),
                    scope: String::new(),
                },
                goal: "first goal".into(),
                max_steps: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        agent.wait_result(&first.run_id).await.unwrap();
        agent
            .save_checkpoint(
                &first.run_id,
                AgentCheckpoint {
                    session_id: "session-checkpoint".into(),
                    turn_id: "turn-1".into(),
                    summary: "stored summary".into(),
                    todos: vec![json!({"content":"next","status":"pending"})],
                    file_changes: vec![json!({"path":"a.rs","op":"update"})],
                    turn_count: 1,
                    retain_from_turn_id: "turn-1".into(),
                    retain_skip_messages: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        let second = agent
            .submit(SubmitRun {
                command_id: "checkpoint-second".into(),
                external_session_id: "session-checkpoint".into(),
                external_turn_id: "turn-2".into(),
                agent_id: "agent-1".into(),
                model: agent_core::ModelSelection {
                    provider_config_id: "mock".into(),
                    model_id: "mock/model".into(),
                    scope: String::new(),
                },
                goal: "second goal".into(),
                max_steps: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        agent.wait_result(&second.run_id).await.unwrap();
        let exchange = &provider.exchanges()[1];
        let system = exchange.request["Messages"][0]["Content"].as_str().unwrap();
        assert!(system.contains("stored summary"));
        assert!(system.contains("next"));
        assert!(system.contains("a.rs"));
        let contents = exchange.request["Messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["Content"].as_str())
            .collect::<Vec<_>>();
        assert!(!contents.contains(&"first goal"));
        assert!(contents.contains(&"first answer"));
        assert_eq!(
            contents
                .iter()
                .filter(|content| **content == "second goal")
                .count(),
            1
        );
    }

    #[test]
    fn cancel_eagerly_marks_session_runs_cancelled_and_late_finish_cannot_resurrect() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let timestamp = agent_store::now_millis();
        for (id, turn) in [("run-a", "turn-a"), ("run-b", "turn-b")] {
            store
                .create_run(&RunRecord {
                    id: id.into(),
                    command_id: format!("cmd-{id}"),
                    request: SubmitRun {
                        command_id: format!("cmd-{id}"),
                        external_session_id: "session-c".into(),
                        external_turn_id: turn.into(),
                        agent_id: "agent-1".into(),
                        model: agent_core::ModelSelection {
                            provider_config_id: "mock".into(),
                            model_id: "mock/model".into(),
                            scope: String::new(),
                        },
                        goal: "goal".into(),
                        ..Default::default()
                    },
                    provider_snapshot: None,
                    model_profile: Default::default(),
                    status: "running".into(),
                    result: None,
                    created_at: timestamp,
                    updated_at: timestamp,
                })
                .unwrap();
        }
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: Arc::new(TraceChatProvider::default()),
            }),
            Arc::new(ToolCatalog::default()),
        );
        let token_a = CancellationToken::new();
        let token_b = CancellationToken::new();
        agent.inner.active.insert("run-a".into(), token_a.clone());
        agent.inner.active.insert("run-b".into(), token_b.clone());
        assert!(agent.cancel("run-a").unwrap());
        assert!(token_a.is_cancelled());
        assert!(token_b.is_cancelled());
        assert_eq!(store.get("run-a").unwrap().status, "cancelled");
        assert_eq!(store.get("run-b").unwrap().status, "cancelled");
        for (id, turn) in [("run-a", "turn-a"), ("run-b", "turn-b")] {
            let events = store.journal(id, 0).unwrap();
            assert!(events.iter().any(|event| {
                event.kind == "turn.failed"
                    && event.payload["turnId"] == turn
                    && event.payload["status"] == "cancelled"
                    && event.payload["summary"] == "cancelled"
            }));
        }
        agent.finish_execution(
            "run-a".into(),
            Ok(agent_runtime::RunReport {
                status: "done".into(),
                summary: "late".into(),
                confidence: 0.8,
                steps_used: 1,
                max_prompt_tokens: 0,
            }),
            Arc::new(Mutex::new(vec![])),
        );
        let result = store.get("run-a").unwrap().result.unwrap();
        assert_eq!(result.status, "cancelled");
        assert_eq!(result.summary, "cancelled");
    }

    fn idle_run(store: &SqliteRunStore, id: &str, status: &str) {
        let timestamp = agent_store::now_millis();
        store
            .create_run(&RunRecord {
                id: id.into(),
                command_id: format!("cmd-{id}"),
                request: SubmitRun {
                    command_id: format!("cmd-{id}"),
                    external_session_id: format!("session-{id}"),
                    external_turn_id: format!("turn-{id}"),
                    agent_id: "agent-1".into(),
                    model: agent_core::ModelSelection::new("mock", "mock/model"),
                    goal: "goal".into(),
                    ..Default::default()
                },
                provider_snapshot: None,
                model_profile: Default::default(),
                status: status.into(),
                result: None,
                created_at: timestamp,
                updated_at: timestamp,
            })
            .unwrap();
    }

    #[tokio::test]
    async fn cancelling_an_idle_run_writes_a_terminal_result_waiters_can_see() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        idle_run(&store, "run-idle", "accepted");
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: Arc::new(TraceChatProvider::default()),
            }),
            Arc::new(ToolCatalog::default()),
        );
        assert!(agent.cancel("run-idle").unwrap());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            agent.wait_result("run-idle"),
        )
        .await
        .expect("wait_result must not hang")
        .unwrap();
        assert_eq!(result.status, "cancelled");
        assert!(!store.mark_running("run-idle").unwrap());
        assert_eq!(store.get("run-idle").unwrap().status, "cancelled");
        let events = store.journal("run-idle", 0).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "turn.failed")
                .count(),
            1
        );
    }

    struct PanickingProvider;
    #[async_trait]
    impl ChatProvider for PanickingProvider {
        async fn chat(
            &self,
            _request: llm_types::ChatRequest,
            _cancellation: CancellationToken,
        ) -> Result<llm_types::ChatResponse, RunError> {
            panic!("provider exploded");
        }
    }

    #[tokio::test]
    async fn a_panicking_loop_still_ends_the_run_and_frees_the_session() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(DynProviderFactory {
                provider: Arc::new(PanickingProvider),
            }),
            Arc::new(ToolCatalog::default()),
        );
        let request = SubmitRun {
            command_id: "command-panic".into(),
            external_session_id: "session-panic".into(),
            external_turn_id: "turn-1".into(),
            agent_id: "agent-1".into(),
            model: agent_core::ModelSelection::new("mock", "mock/model"),
            goal: "hi".into(),
            max_steps: 3,
            ..Default::default()
        };
        let accepted = agent.submit(request.clone()).await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            agent.wait_result(&accepted.run_id),
        )
        .await
        .expect("wait_result must not hang after a panic")
        .unwrap();
        assert_eq!(result.status, "failed");
        assert!(result.summary.contains("provider exploded"));
        assert!(store
            .journal(&accepted.run_id, 0)
            .unwrap()
            .iter()
            .any(|event| event.kind == "turn.failed"));
        assert!(agent.inner.active.is_empty());
        let next = SubmitRun {
            command_id: "command-panic-2".into(),
            external_turn_id: "turn-2".into(),
            ..request
        };
        agent
            .submit(next)
            .await
            .expect("session reservation released");
    }

    fn crashed_run(store: &SqliteRunStore, id: &str, owner: &str, lease_until: u64, attempts: u32) {
        idle_run(store, id, "running");
        store
            .append_visible_model(id, "user", &json!({"content":"goal"}))
            .unwrap();
        for _ in 0..attempts {
            store.claim_run(id, owner, lease_until).unwrap();
        }
    }

    #[tokio::test]
    async fn recovery_leaves_live_leases_alone_and_takes_over_expired_ones() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let now = agent_store::now_millis();
        crashed_run(&store, "run-live", "other-process", now + 60_000, 1);
        crashed_run(
            &store,
            "run-dead",
            "other-process",
            now.saturating_sub(1),
            1,
        );
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: Arc::new(TraceChatProvider::with_responses(vec![
                    TraceChatProvider::text("resumed"),
                ])),
            }),
            Arc::new(ToolCatalog::default()),
        );
        assert_eq!(agent.recover_running().await.unwrap(), 1);
        let resumed = agent.wait_result("run-dead").await.unwrap();
        assert_eq!(resumed.status, "completed");
        assert_eq!(store.lease("run-dead").unwrap().attempt, 2);
        let live = store.get("run-live").unwrap();
        assert_eq!(live.status, "running");
        assert!(live.result.is_none());
        assert_eq!(store.lease("run-live").unwrap().attempt, 1);
        assert_eq!(store.model_history("run-live").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn recovery_stops_resuming_a_run_that_keeps_crashing() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        crashed_run(&store, "run-crashy", "dead-process", 1, 3);
        let provider = Arc::new(TraceChatProvider::default());
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        agent.recover_running().await.unwrap();
        let result = store.get("run-crashy").unwrap().result.unwrap();
        assert_eq!(result.status, "failed");
        assert!(result.summary.contains("abandoned after 3 attempts"));
        assert!(provider.exchanges().is_empty());
        assert!(store
            .journal("run-crashy", 0)
            .unwrap()
            .iter()
            .any(|event| event.kind == "turn.failed"));
    }

    #[tokio::test]
    async fn recovery_rejects_approvals_and_expires_questions_left_open_by_a_crash() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        crashed_run(&store, "run-waiting", "dead-process", 1, 1);
        store
            .append_visible_model(
                "run-waiting",
                "assistant",
                &json!({"content":"","tool_calls":[
                    {"id":"ask-1","type":"function","function":{"name":"ask_user","arguments":"{}"}}
                ]}),
            )
            .unwrap();
        store
            .append_ui_event(
                "run-waiting",
                "permission.ask",
                &json!({"approvalId":"approval-1"}),
            )
            .unwrap();
        store
            .append_ui_event(
                "run-waiting",
                "ask_user.pending",
                &json!({"callId":"ask-1"}),
            )
            .unwrap();
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: Arc::new(TraceChatProvider::with_responses(vec![
                    TraceChatProvider::text("resumed"),
                ])),
            }),
            Arc::new(ToolCatalog::default()),
        );
        agent.recover_running().await.unwrap();
        agent.wait_result("run-waiting").await.unwrap();
        let journal = store.journal("run-waiting", 0).unwrap();
        assert!(journal.iter().any(|event| {
            event.kind == "permission.decided"
                && event.payload["approvalId"] == "approval-1"
                && event.payload["approved"] == false
        }));
        assert!(journal
            .iter()
            .any(|event| event.kind == "ask_user.expired" && event.payload["callId"] == "ask-1"));
        assert_eq!(agent.waiting_for("run-waiting").unwrap(), None);
    }

    #[test]
    fn later_turns_do_not_replay_loop_control_prompts_from_earlier_turns() {
        let store = SqliteRunStore::in_memory().unwrap();
        for (id, turn) in [("run-1", "turn-1"), ("run-2", "turn-2")] {
            store
                .create_run(&RunRecord {
                    id: id.into(),
                    command_id: format!("cmd-{id}"),
                    request: SubmitRun {
                        command_id: format!("cmd-{id}"),
                        external_session_id: "shared".into(),
                        external_turn_id: turn.into(),
                        goal: "goal".into(),
                        ..Default::default()
                    },
                    provider_snapshot: None,
                    model_profile: Default::default(),
                    status: "running".into(),
                    result: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
        }
        for entry in [
            json!({"content":"first goal"}),
            json!({"content":agent_runtime::MAX_STEPS_PROMPT}),
        ] {
            store.append_visible_model("run-1", "user", &entry).unwrap();
        }
        store
            .append_visible_model("run-1", "assistant", &json!({"content":"summary"}))
            .unwrap();
        let retry = format!(
            "{}boom. Please retry or respond in text.]",
            agent_runtime::LLM_RETRY_PROMPT_PREFIX
        );
        store
            .append_visible_model("run-2", "user", &json!({"content":"second goal"}))
            .unwrap();
        store
            .append_visible_model("run-2", "user", &json!({"content":retry}))
            .unwrap();
        let record = store.get("run-2").unwrap();
        let (messages, _) = retained_resume_history(&store, &record, None).unwrap();
        let texts: Vec<String> = messages
            .iter()
            .map(|message| message.text_content())
            .collect();
        assert!(texts.contains(&"first goal".to_string()));
        assert!(texts.contains(&"summary".to_string()));
        assert!(!texts
            .iter()
            .any(|text| text == agent_runtime::MAX_STEPS_PROMPT));
        assert!(
            texts.contains(&retry),
            "the current turn keeps its own retry notice"
        );
    }

    #[tokio::test]
    async fn resumed_runs_only_get_the_steps_they_have_left() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        idle_run(&store, "run-budget", "running");
        for step in 1..=4 {
            store
                .append_ui_event("run-budget", "step.started", &json!({"step":step}))
                .unwrap();
        }
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: Arc::new(TraceChatProvider::default()),
            }),
            Arc::new(ToolCatalog::default()),
        );
        let mut record = store.get("run-budget").unwrap();
        record.request.max_steps = 6;
        assert_eq!(agent.remaining_step_budget(&record), 2);
        record.request.max_steps = 3;
        assert_eq!(agent.remaining_step_budget(&record), 1);
    }

    fn assistant_with_calls(ids: &[&str]) -> Value {
        json!({"content":"","tool_calls": ids.iter().map(|id| json!({
            "id":id,"type":"function","function":{"name":"write","arguments":"{}"}
        })).collect::<Vec<_>>()})
    }

    async fn recover_one(store: &Arc<SqliteRunStore>, run_id: &str) -> RunResult {
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(FixedProviderFactory {
                provider: Arc::new(TraceChatProvider::with_responses(vec![
                    TraceChatProvider::text("resumed"),
                ])),
            }),
            Arc::new(ToolCatalog::default()),
        );
        assert_eq!(agent.recover_running().await.unwrap(), 1);
        agent.wait_result(run_id).await.unwrap()
    }

    fn tool_results(store: &SqliteRunStore, run_id: &str) -> Vec<(String, String)> {
        store
            .model_history(run_id)
            .unwrap()
            .into_iter()
            .filter(|entry| entry.kind == "tool_result")
            .map(|entry| {
                (
                    entry.data["call_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    entry.data["output"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn crash_after_assistant_tool_calls_expires_the_calls_and_resumes() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        crashed_run(&store, "run-c1", "dead", 1, 1);
        store
            .append_visible_model("run-c1", "assistant", &assistant_with_calls(&["c1"]))
            .unwrap();
        let result = recover_one(&store, "run-c1").await;
        assert_eq!(result.status, "completed");
        assert_eq!(
            tool_results(&store, "run-c1"),
            vec![("c1".to_string(), "expired (process restarted)".to_string())]
        );
    }

    #[tokio::test]
    async fn crash_mid_batch_keeps_committed_and_settled_results_and_expires_only_lost_calls() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        crashed_run(&store, "run-c2", "dead", 1, 1);
        store
            .append_visible_model(
                "run-c2",
                "assistant",
                &assistant_with_calls(&["a", "b", "c"]),
            )
            .unwrap();
        store
            .append_visible_model(
                "run-c2",
                "tool_result",
                &json!({"call_id":"a","name":"write","output":"a-done"}),
            )
            .unwrap();
        store
            .settle_tool_result("run-c2", "b", "write", "b-done", "")
            .unwrap();
        let result = recover_one(&store, "run-c2").await;
        assert_eq!(result.status, "completed");
        assert_eq!(
            tool_results(&store, "run-c2"),
            vec![
                ("a".to_string(), "a-done".to_string()),
                ("b".to_string(), "b-done".to_string()),
                ("c".to_string(), "expired (process restarted)".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn crash_before_finish_resumes_to_a_single_terminal_result() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        crashed_run(&store, "run-c3", "dead", 1, 1);
        store
            .append_visible_model("run-c3", "assistant", &json!({"content":"almost done"}))
            .unwrap();
        let result = recover_one(&store, "run-c3").await;
        assert_eq!(result.status, "completed");
        let terminal = store
            .journal("run-c3", 0)
            .unwrap()
            .into_iter()
            .filter(|event| matches!(event.kind.as_str(), "turn.ended" | "turn.failed"))
            .count();
        assert!(
            terminal <= 1,
            "at most one terminal timeline event, got {terminal}"
        );
        assert!(store.lease("run-c3").unwrap().lease_until.is_none());
    }
}
