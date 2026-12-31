mod attachments;
mod compaction;
mod policy;
pub use policy::SessionCompactionConfig;
mod context;
mod history;
mod recovery;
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
    ChatProvider, EventSink, RunConfig, RunError, SummaryUpdate, ToolHandler, ToolRegistry,
    TurnContext, TurnLog, TurnRunner,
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
    pub profile: model_types::ModelProfile,
    pub generation: model_types::GenerationOptions,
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
    summaries: policy::Summaries,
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
                summaries: Default::default(),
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
        self.submit_inner(request, false, None, None).await
    }

    pub async fn submit_product(
        &self,
        request: SubmitRun,
        inbox_id: Option<&str>,
    ) -> Result<RunAccepted, AgentError> {
        self.submit_inner(request, true, inbox_id, None).await
    }

    pub async fn submit_delegate(
        &self,
        request: SubmitRun,
        link: agent_store::Delegation<'_>,
    ) -> Result<RunAccepted, AgentError> {
        self.submit_inner(request, true, None, Some(link)).await
    }

    async fn submit_inner(
        &self,
        request: SubmitRun,
        project: bool,
        inbox_id: Option<&str>,
        parent: Option<agent_store::Delegation<'_>>,
    ) -> Result<RunAccepted, AgentError> {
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
        if request.agent_mode != "subagent"
            && self
                .inner
                .store
                .has_suspended_root(&request.external_session_id)?
        {
            return Err(AgentError::SessionRunning(
                request.external_session_id.clone(),
            ));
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
        let previous_model = self
            .inner
            .store
            .session_runs(&record.request.external_session_id)?
            .last()
            .map(|run| run.request.model.model_ref())
            .filter(|model| !model.is_empty());
        let current_model = record.request.model.model_ref();
        let mut user_entry = serde_json::json!({"content":record.request.goal});
        if !record.request.attachments.is_empty() {
            user_entry["attachments"] =
                serde_json::to_value(&record.request.attachments).unwrap_or(Value::Null);
        }
        user_entry["presentation"] =
            user_message_payload(&record.request.goal, &record.request.attachments);
        let mut initial = vec![NewJournalEntry::timeline(
            "turn.started",
            serde_json::json!({"turnId":record.request.external_turn_id,"agentId":record.request.agent_id,"goal":record.request.goal}),
        )];
        if previous_model
            .as_ref()
            .is_some_and(|model| model != &current_model)
        {
            initial.push(NewJournalEntry::timeline(
                "model.switched",
                serde_json::json!({
                    "status":"succeeded",
                    "trigger":"host",
                    "reason":"session_model_changed",
                    "fromModel":previous_model,
                    "toModel":current_model,
                    "effectiveAt":"next_turn"
                }),
            ));
        }
        initial.push(NewJournalEntry::model("user", user_entry, true));
        let (record, lease) = self.inner.store.admit_linked(
            &record,
            initial,
            Some((&self.inner.owner_id, self.lease_deadline())),
            project,
            inbox_id,
            parent,
        )?;
        let Some(lease) = lease else {
            return Ok(accepted(record));
        };
        notify(&self.inner.notifications);
        let cancellation = CancellationToken::new();
        self.inner
            .active
            .insert(record.id.clone(), cancellation.clone());
        self.inner.executing.insert(record.id.clone());
        let agent = self.clone();
        let task_record = record.clone();
        self.spawn_supervised(record.id.clone(), lease, async move {
            agent
                .execute(
                    task_record,
                    preparation.provider,
                    preparation.profile,
                    generation,
                    execution,
                    cancellation,
                    false,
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
        let chat_request = model_types::ChatRequest {
            messages: vec![
                model_types::Message::new(
                    model_types::Role::System,
                    vec![model_types::ContentPart::text(
                        "You are a session title generator. Generate a concise title (max 8 words) for the given session description. Reply with ONLY the title, no extra text.",
                    )],
                ),
                model_types::Message::user(content),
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
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(1), notifications.changed())
                    .await;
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
            let mut terminal=false;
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
                    Ok(record) if record.result.is_some() => {
                        if terminal {break}
                        // The terminal transaction may have committed between the
                        // journal read and the status read. Drain once more.
                        terminal=true;
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        yield Err(error.into());
                        break;
                    }
                }
                let _=tokio::time::timeout(std::time::Duration::from_secs(1),notifications.changed()).await;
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
            &self.recall_entries(&run.id, call_id)?,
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
                &self.recall_entries(&run.id, call_id)?,
                &run.request.external_turn_id,
                call_id,
            ) {
                return Ok(Some(recalled));
            }
        }
        Ok(None)
    }
    pub fn runtime_store(&self) -> Arc<SqliteRunStore> {
        self.inner.store.clone()
    }
    pub fn signal(&self, id: &str, kind: &str, value: Value) -> Result<bool, AgentError> {
        let Some(run) = self.inner.store.signal(id, kind, value)? else {
            return Ok(false);
        };
        notify(&self.inner.notifications);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let agent = self.clone();
            handle.spawn(async move {
                while agent.inner.active.contains_key(&run) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await
                }
                if agent.get(&run).is_ok_and(|r| r.status == "accepted") {
                    if let Err(e) = agent.recover_running().await {
                        tracing::warn!(%e,"wake scan failed")
                    }
                }
            });
        }
        Ok(true)
    }
    pub fn export_session(&self, session_id: &str) -> Result<Vec<u8>, AgentError> {
        Ok(self.inner.store.export_session(session_id)?)
    }
    pub fn execution_state(&self, run_id: &str) -> Result<Value, AgentError> {
        Ok(self.inner.store.execution(run_id)?)
    }
    fn recall_entries(&self, run: &str, call: &str) -> Result<Vec<ModelHistoryEntry>, AgentError> {
        let mut entries = self.inner.store.model_history(run)?;
        if let Some(entry) = entries
            .iter_mut()
            .rev()
            .find(|e| e.kind == "tool_result" && e.data["call_id"] == call)
        {
            if let Some(id) = entry.data["outputRef"].as_str() {
                let bytes = self.inner.store.read_object(run, id)?;
                entry.data["output"] = Value::String(
                    String::from_utf8(bytes).map_err(|e| AgentError::InvalidRun(e.to_string()))?,
                );
            }
        }
        Ok(entries)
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
        let runs = self
            .inner
            .store
            .runs_in_session(&record.request.external_session_id)?;
        let mut descendants = BTreeSet::from([run_id.to_string()]);
        loop {
            let before = descendants.len();
            for run in &runs {
                if descendants.contains(&run.request.parent_run_id) {
                    descendants.insert(run.id.clone());
                }
            }
            if descendants.len() == before {
                break;
            }
        }
        for run in runs {
            if !descendants.contains(&run.id) {
                continue;
            }
            if !matches!(
                run.status.as_str(),
                "accepted" | "running" | "pausing" | "paused" | "waiting"
            ) {
                continue;
            }
            let live = self.inner.store.lease(&run.id)?.is_live(now_millis());
            if live
                && self.inner.store.control(
                    &run.id,
                    &["running", "accepted", "pausing"],
                    "cancelling",
                )?
            {
                // Commit cancellation before notifying the task. A crash
                // between these operations leaves a recoverable intent.
            } else {
                self.inner.store.finish_with_event(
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
            if let Some(token) = self.inner.active.get(&run.id) {
                token.cancel();
            }
            cancelled = true;
        }
        if cancelled {
            notify(&self.inner.notifications);
        }
        Ok(cancelled)
    }

    pub fn pause(&self, id: &str) -> Result<bool, AgentError> {
        let run = self.get(id)?;
        if is_subagent(&run) {
            return Err(AgentError::InvalidRun(
                "cannot pause a nested run independently".into(),
            ));
        }
        let changed = if run.status == "waiting" {
            self.inner.store.control(id, &["waiting"], "paused")?
        } else {
            self.inner
                .store
                .control(id, &["accepted", "running"], "pausing")?
        };
        notify(&self.inner.notifications);
        Ok(changed)
    }
    pub async fn resume(&self, run_id: &str) -> Result<RunAccepted, AgentError> {
        let record = self.get(run_id)?;
        if is_subagent(&record) || record.result.is_some() {
            return Err(AgentError::InvalidRun(
                "only an unfinished root run can resume".into(),
            ));
        }
        if record.status == "paused" {
            if self.inner.active.contains_key(run_id) {
                return Err(AgentError::InvalidRun("pause still in progress".into()));
            }
            self.inner.store.control(run_id, &["paused"], "running")?;
            let resumed = self.get(run_id)?;
            if resumed.status == "waiting" {
                return Ok(accepted(resumed));
            }
        } else if self.inner.active.contains_key(run_id) {
            return Ok(accepted(record));
        }
        let lease =
            self.inner
                .store
                .claim_run(run_id, &self.inner.owner_id, self.lease_deadline())?;
        agent_store::fenced(
            run_id.into(),
            lease.clone(),
            self.resume_claimed(run_id, lease),
        )
        .await
    }
    async fn resume_claimed(
        &self,
        run_id: &str,
        lease: agent_store::RunLease,
    ) -> Result<RunAccepted, AgentError> {
        let record = self.get(run_id)?;
        let history = self.inner.store.model_history(run_id)?;
        if history.is_empty() {
            return Err(AgentError::InvalidRun(
                "cannot resume a run without persisted turn log entries".into(),
            ));
        }
        if !history.iter().any(|entry| entry.kind == "user") {
            self.inner.store.append_model(
                run_id,
                "user",
                &serde_json::json!({"content": record.request.goal}),
            )?;
        }
        let reservation = self.reserve_session(&record.request)?;
        if self
            .inner
            .store
            .open_operations(run_id)?
            .iter()
            .any(|op| op["state"] == "executing")
        {
            return Err(AgentError::InvalidRun("unverified tool operation".into()));
        }
        if !self.inner.store.has_prepared_batch(run_id)? {
            recovery::repair_interrupted_run(&self.inner.store, run_id)?;
        }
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

        let cancellation = CancellationToken::new();
        self.inner
            .active
            .insert(run_id.into(), cancellation.clone());
        self.inner.executing.insert(run_id.into());

        let agent = self.clone();
        let task_record = record.clone();
        self.spawn_supervised(run_id.to_string(), lease, async move {
            agent
                .execute(
                    task_record,
                    preparation.provider,
                    preparation.profile,
                    generation,
                    execution,
                    cancellation,
                    true,
                )
                .await;
        });
        Ok(accepted(record))
    }

    /// Takes over runs whose executor is gone: runs this instance is not
    /// driving and no other process holds a live lease on. Each one is
    /// repaired, then the newest parent run per session is resumed and the
    /// rest are failed.
    pub async fn recover_running(&self) -> Result<usize, AgentError> {
        self.recover_running_with(|_| true).await
    }

    /// Recovers only runs accepted by the host policy. Excluded orphans are
    /// closed as failed rather than being resumed with stale authorization.
    pub async fn recover_running_with<F>(&self, should_resume: F) -> Result<usize, AgentError>
    where
        F: Fn(&RunRecord) -> bool,
    {
        let store = &self.inner.store;
        let now = now_millis();
        store.expire_due()?;
        let max_attempts = self.run_config().max_run_attempts;
        let mut orphans = Vec::new();
        for run in store.recoverable(now)? {
            if !self.inner.active.contains_key(&run.id) {
                orphans.push(run);
            }
        }
        // Children first so their parents see finished delegations.
        orphans.sort_by(|a, b| {
            is_subagent(b)
                .cmp(&is_subagent(a))
                .then(b.created_at.cmp(&a.created_at))
                .then(b.id.cmp(&a.id))
        });
        let mut resumed_sessions = BTreeSet::new();
        let mut acquired = 0;
        for run in &orphans {
            let lease = match store.claim_run(&run.id, &self.inner.owner_id, self.lease_deadline())
            {
                Ok(l) => l,
                Err(StoreError::LeaseLost(_)) => continue,
                Err(e) => return Err(e.into()),
            };
            if !should_resume(run) {
                recovery::repair_interrupted_run(store, &run.id)?;
                self.fail_run(&run.id, "recovery rejected by current host policy")?;
                continue;
            }
            acquired += 1;
            let task = self.recover_claimed(
                run,
                lease.clone(),
                store.interrupted_attempts(&run.id)?,
                max_attempts,
                &mut resumed_sessions,
            );
            agent_store::fenced(run.id.clone(), lease, task).await?;
        }
        if acquired > 0 {
            notify(&self.inner.notifications);
        }
        Ok(acquired)
    }

    async fn recover_claimed(
        &self,
        run: &RunRecord,
        lease: agent_store::RunLease,
        attempts: u32,
        max_attempts: u32,
        resumed_sessions: &mut BTreeSet<String>,
    ) -> Result<(), AgentError> {
        let store = &self.inner.store;
        if run.status == "cancelling" {
            self.fail_run(&run.id, "cancelled")?;
            return Ok::<(), AgentError>(());
        }
        if run.status == "pausing" {
            store.control(&run.id, &["pausing"], "paused")?;
            return Ok(());
        }
        // Never guess a continuation for an unfinished pre-journal run.
        if store.execution(&run.id)?.is_null() && !store.model_history(&run.id)?.is_empty() {
            store.append_ui_event(&run.id,"tool.uncertain",&serde_json::json!({"turnId":run.request.external_turn_id,"reason":"missing durable execution state"}))?;
            self.fail_run(
                &run.id,
                "Missing durable execution state. Verify previous operations before retrying.",
            )?;
            return Ok(());
        }
        let waking = store.has_prepared_batch(&run.id)?;
        if !waking {
            store.recover_child_receipts(&run.id)?;
            if store
                .open_operations(&run.id)?
                .iter()
                .any(|op| op["state"] == "executing")
            {
                self.fail_run(
                    &run.id,
                    "External operation may have run. Verify its effects before retrying.",
                )?;
                return Ok(());
            }
            recovery::repair_interrupted_run(store, &run.id)?;
        }
        if is_subagent(run) && !waking && !store.is_linked_child(&run.id)? {
            self.fail_run(&run.id, recovery::RESTART_REASON)?;
            if let Some(parent) = recovery::parent_run_id(store, run)? {
                recovery::settle_finished_delegations(store, &parent)?;
            }
            return Ok(());
        }
        recovery::settle_finished_delegations(store, &run.id)?;
        // Only the newest run of a session resumes; older ones would race it.
        let history = store.model_history(&run.id)?;
        if store.execution(&run.id)?["step"]
            .as_u64()
            .unwrap_or_default()
            > 0
        {
            if let Some(last) = history.last().filter(|entry| {
                entry.kind == "assistant"
                    && entry.data["tool_calls"]
                        .as_array()
                        .is_none_or(Vec::is_empty)
            }) {
                let report = agent_runtime::RunReport {
                    status: "done".into(),
                    summary: last.data["content"].as_str().unwrap_or_default().into(),
                    confidence: 0.8,
                    steps_used: store.execution(&run.id)?["step"]
                        .as_u64()
                        .unwrap_or_default() as usize,
                    max_prompt_tokens: 0,
                };
                self.finish_execution(run.id.clone(), Ok(report), Arc::new(Mutex::new(Vec::new())));
                return Ok(());
            }
        }
        let failure = if history.is_empty()
            || (!is_subagent(run)
                && !resumed_sessions.insert(run.request.external_session_id.clone()))
        {
            Some(recovery::RESTART_REASON.to_string())
        } else if max_attempts > 0 && attempts >= max_attempts {
            Some(format!(
                "abandoned after {attempts} attempts (process restarted each time)"
            ))
        } else {
            self.resume_claimed(&run.id, lease)
                .await
                .err()
                .map(|error| error.to_string())
        };
        if let Some(reason) = failure {
            self.fail_run(&run.id, &reason)?;
        }
        Ok(())
    }

    pub fn start_scheduler(&self) {
        let weak = self.downgrade();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let Ok(agent) = weak.upgrade() else { break };
                if let Err(e) = agent.recover_running().await {
                    tracing::warn!(%e,"runtime recovery scan failed")
                }
            }
        });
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

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        self,
        record: RunRecord,
        provider: Arc<dyn ChatProvider>,
        profile: model_types::ModelProfile,
        generation: model_types::GenerationOptions,
        mut execution: ExecutionPreparation,
        cancellation: CancellationToken,
        resumed: bool,
    ) {
        let _reservation = execution.reservation.take();
        // Serialize summary generation with all model calls for this session.
        let _gate = if is_subagent(&record) {
            None
        } else {
            Some(self.session_gate(&record.request.external_session_id).await)
        };
        execution.tool_context.model_profile = profile.clone();
        let run_id = record.id.clone();
        if let Err(error) = self.inner.store.mark_running(&run_id) {
            let _ = self.fail_run(&run_id, &error.to_string());
            return;
        }
        let errors = Arc::new(Mutex::new(vec![]));
        let stream = Arc::new(StoreEventSink {
            store: self.inner.store.clone(),
            notifications: self.inner.notifications.clone(),
            errors: errors.clone(),
        });
        if resumed {
            stream.publish(
                &record.request.external_session_id,
                &run_id,
                "turn.started",
                serde_json::json!({
                    "turnId": record.request.external_turn_id,
                    "agentId": record.request.agent_id,
                    "goal": record.request.goal,
                }),
            );
        }
        let log = Arc::new(StoreTurnLog {
            agent: self.clone(),
            store: self.inner.store.clone(),
            run_id: run_id.clone(),
            notifications: self.inner.notifications.clone(),
        });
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
        let checkpoint = match self
            .inner
            .store
            .checkpoint(&record.request.external_session_id)
        {
            Ok(value) => value,
            Err(e) => {
                self.finish_execution(run_id, Err(RunError::Persistence(e.to_string())), errors);
                return;
            }
        };
        let mut messages =
            checkpoint_prompt(&record, &execution.snapshot.skills, checkpoint.as_ref());
        match retained_resume_history(&self.inner.store, &record, checkpoint.as_ref()) {
            Ok(history) => messages.extend(history),
            Err(error) => {
                self.finish_execution(run_id, Err(RunError::Tool(error.to_string())), errors);
                return;
            }
        }
        let context = TurnContext {
            session_id: record.request.external_session_id.clone(),
            turn_id: run_id.clone(),
            agent_id: record.request.agent_id.clone(),
            model: record.request.model.model_ref(),
            profile,
            generation,
            max_steps: self.remaining_step_budget(&record),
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
        if matches!(outcome, Err(RunError::Parked)) {
            self.inner.active.remove(&run_id);
            self.inner.executing.remove(&run_id);
            notify(&self.inner.notifications);
            return;
        }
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
            .execution(&record.id)
            .map(|v| v["step"].as_u64().unwrap_or_default() as usize)
            .unwrap_or(budget);
        budget.saturating_sub(used).max(1)
    }

    /// A panic inside the loop must still end the run; otherwise the result
    /// never lands and waiters hang until the next process restart.
    fn spawn_supervised(
        &self,
        run_id: String,
        lease: agent_store::RunLease,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let supervisor = self.clone();
        let mut handle = tokio::spawn(agent_store::fenced(run_id.clone(), lease.clone(), task));
        tokio::spawn(async move {
            let ttl = supervisor.run_config().run_lease_ttl;
            let renew_every = (ttl / 3).max(std::time::Duration::from_millis(10));
            let joined = loop {
                tokio::select! {
                    joined = &mut handle => break joined,
                    _ = tokio::time::sleep(renew_every) => {
                        if !matches!(supervisor.inner.store.renew_claim(&run_id,&lease,supervisor.lease_deadline()),Ok(true)){
                            if let Some(token)=supervisor.inner.active.get(&run_id){token.cancel()}
                            handle.abort();
                            let _=handle.await;
                            supervisor.inner.active.remove(&run_id);
                            supervisor.inner.executing.remove(&run_id);
                            return
                        }
                    },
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
            if let Err(error) = agent_store::fenced(run_id.clone(), lease, async {
                supervisor.fail_run(&run_id, &message)
            })
            .await
            {
                tracing::error!(%error, %run_id, "failed to record abandoned run");
            }
        });
    }

    fn lease_deadline(&self) -> u64 {
        now_millis() + self.run_config().run_lease_ttl.as_millis() as u64
    }

    /// Ends a run that no loop will finish, with its timeline event, in one
    /// transaction, and releases its slots.
    fn fail_run(&self, run_id: &str, summary: &str) -> Result<(), AgentError> {
        let record = self.get(run_id)?;
        self.inner.store.finish_with_event(
            &RunResult {
                run_id: run_id.to_string(),
                status: "failed".into(),
                summary: summary.to_string(),
                confidence: 0.0,
                steps_used: 0,
                max_prompt_tokens: 0,
            },
            NewJournalEntry::timeline(
                "turn.failed",
                serde_json::json!({
                    "turnId": record.request.external_turn_id,
                    "status": "failed",
                    "summary": summary,
                }),
            ),
        )?;
        self.inner.active.remove(run_id);
        self.inner.executing.remove(run_id);
        notify(&self.inner.notifications);
        Ok(())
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
        let finished = self.get(&run_id).and_then(|record| {
            let completed = result.status == "completed";
            let kind = if completed {
                "turn.ended"
            } else {
                "turn.failed"
            };
            let status = if completed { "done" } else { &result.status };
            let event = NewJournalEntry::timeline(
                kind,
                serde_json::json!({
                    "turnId":record.request.external_turn_id,
                    "status":status,
                    "summary":result.summary
                }),
            );
            Ok(self.inner.store.finish_with_event(&result, event)?)
        });
        if let Err(error) = finished {
            tracing::error!(%error, %run_id, "failed to persist run result");
        }
        self.inner.active.remove(&run_id);
        self.inner.executing.remove(&run_id);
        notify(&self.inner.notifications);
    }
}

fn checkpoint_prompt(
    record: &RunRecord,
    skills: &[agent_core::SkillDescriptor],
    checkpoint: Option<&AgentCheckpoint>,
) -> Vec<model_types::Message> {
    let (checkpoint_text, active_todos, file_changes) = match checkpoint {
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
        skills,
        &checkpoint_text,
        &active_todos,
        &file_changes,
        Some(&record.request.runtime_environment),
    );
    vec![model_types::Message::new(
        model_types::Role::System,
        vec![model_types::ContentPart::text(system)],
    )]
}

fn retained_resume_history(
    store: &SqliteRunStore,
    record: &RunRecord,
    checkpoint: Option<&AgentCheckpoint>,
) -> Result<Vec<model_types::Message>, AgentError> {
    let retain_from = checkpoint
        .map(|value| value.retain_from_turn_id.as_str())
        .unwrap_or_default();
    let ordinal = checkpoint
        .filter(|_| {
            !retain_from.is_empty()
                && (!is_subagent(record) || record.request.external_turn_id == retain_from)
        })
        .map_or(0, |cp| cp.retain_from_ordinal);
    let ids = if is_subagent(record) {
        vec![record.id.clone()]
    } else {
        store.replay_run_ids(&record.request.external_session_id, retain_from, &record.id)?
    };
    let mut messages = Vec::new();
    for (index, run_id) in ids.iter().enumerate() {
        let mut entries = store.model_history_from(run_id, if index == 0 { ordinal } else { 0 })?;
        if index == 0 && ordinal > 1 && run_id == &record.id && !record.request.goal.is_empty() {
            messages.push(agent_core::AgentMessage {
                role: "user".into(),
                content: record.request.goal.clone(),
                ..Default::default()
            });
        }
        for entry in &mut entries {
            if let Some(id) = entry.data["mediaRef"].as_str() {
                let bytes = store.read_object(run_id, id)?;
                entry.data["media"] = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
            }
        }
        let mut retained = model_history_to_messages(&entries);
        if run_id != &record.id {
            retained.retain(|message| !history::is_synthetic_turn_prompt(message));
        }
        messages.extend(keep_complete_turn_pairs(retained));
    }
    Ok(history_to_messages(&messages))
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
        let ingest_truncated = entry.data["outputRef"].is_string()
            || output.contains("\n...[truncated, ")
                && (output.contains(" total chars]") || output.contains(" total bytes]"));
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

fn is_subagent(record: &RunRecord) -> bool {
    record.request.agent_mode == "subagent"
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
            "turn.ended"
                | "turn.failed"
                | "user.message"
                | "agent.thinking"
                | "agent.message"
                | "tool.completed"
                | "tool.error"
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
}
struct StoreTurnLog {
    agent: EmbeddedAgent,
    store: Arc<SqliteRunStore>,
    run_id: String,
    notifications: tokio::sync::watch::Sender<u64>,
}
#[async_trait]
impl TurnLog for StoreTurnLog {
    async fn summarize(
        &self,
        context: &TurnContext,
        emergency: bool,
        pressure: u64,
    ) -> Result<SummaryUpdate, RunError> {
        self.agent
            .summary_boundary(context, emergency, pressure)
            .await
    }
    fn append_result(
        &self,
        slot: usize,
        mut data: Value,
        presentation: Value,
    ) -> Result<(), RunError> {
        data["slot"] = serde_json::json!(slot);
        self.append_visible("tool_result", data, Some(presentation))
            .map(|_| ())
    }
    fn gate(
        &self,
        slot: usize,
        kind: &str,
        payload: Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<Option<Value>, RunError> {
        let deadline = timeout.map(|d| now_millis().saturating_add(d.as_millis() as u64));
        let result = self
            .store
            .gate(&self.run_id, slot, kind, payload, deadline)
            .map_err(|e| RunError::Persistence(e.to_string()))?;
        notify(&self.notifications);
        result.map(Some).ok_or(RunError::Parked)
    }
    fn pending_batch(&self) -> Result<Option<model_types::Message>, RunError> {
        let err = |e: StoreError| RunError::Persistence(e.to_string());
        if !self.store.has_prepared_batch(&self.run_id).map_err(err)? {
            return Ok(None);
        }
        let entries = self.store.model_history(&self.run_id).map_err(err)?;
        let entry = entries
            .last()
            .filter(|v| v.kind == "assistant")
            .ok_or_else(|| RunError::Persistence("missing assistant batch".into()))?;
        let mut assistant = history::pending_assistant(&entry.data);
        assistant.entry_id = entry.entry_id;
        Ok(Some(assistant))
    }
    fn consume_inbox(&self) -> Result<Vec<model_types::Message>, RunError> {
        let rows = self
            .store
            .consume_steers(&self.run_id)
            .map_err(|e| RunError::Persistence(e.to_string()))?;
        if !rows.is_empty() {
            notify(&self.notifications)
        }
        Ok(rows
            .iter()
            .map(|m| agent_runtime::user_message_with_attachments(&m.content, &m.attachments))
            .collect())
    }
    fn generation(
        &self,
        request: &model_types::ChatRequest,
        estimate: u64,
    ) -> Result<(), RunError> {
        let input =
            serde_json::to_vec(request).map_err(|e| RunError::Persistence(e.to_string()))?;
        self.store
            .record_request(&self.run_id, &input, estimate, &request.messages)
            .map_err(|e| RunError::Persistence(e.to_string()))
    }
    fn boundary(&self) -> Result<(), RunError> {
        let status = self
            .store
            .get(&self.run_id)
            .map_err(|e| RunError::Persistence(e.to_string()))?
            .status;
        if status == "cancelling" {
            return Err(RunError::Cancelled);
        }
        if status == "pausing"
            && self
                .store
                .control(&self.run_id, &["pausing"], "paused")
                .map_err(|e| RunError::Persistence(e.to_string()))?
        {
            return Err(RunError::Parked);
        }
        Ok(())
    }
    fn intent(&self, slot: usize, call: &model_types::ToolCall) -> Result<(), RunError> {
        self.store
            .append_journal(
                &self.run_id,
                "tool.intent",
                serde_json::json!({"slot":slot,"call_id":call.id,"name":call.name}),
                false,
                false,
            )
            .map(|_| ())
            .map_err(|e| RunError::Persistence(e.to_string()))
    }
    fn object(&self, data: &[u8]) -> Result<Option<String>, RunError> {
        self.store
            .put_object(&self.run_id, data)
            .map(Some)
            .map_err(|e| RunError::Persistence(e.to_string()))
    }
    fn receipt(&self, data: Value) -> Result<(), RunError> {
        self.store
            .append_journal(&self.run_id, "tool.settled", data, false, false)
            .map(|_| ())
            .map_err(|e| RunError::Persistence(e.to_string()))
    }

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
    ) -> Result<u64, RunError> {
        if let Some(presentation) = presentation {
            data["presentation"] = presentation;
        }
        let entry = self
            .store
            .append_visible_model(&self.run_id, kind, &data)
            .map_err(|error| RunError::Persistence(error.to_string()))?;
        notify(&self.notifications);
        Ok(entry.entry_id)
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

    #[tokio::test]
    #[ignore = "file-backed multi-turn benchmark with an immediate local provider"]
    async fn retained_turn_latency() {
        use std::time::Instant;
        struct Probe(tokio::sync::mpsc::UnboundedSender<(Instant, usize)>);
        #[async_trait]
        impl ChatProvider for Probe {
            async fn chat(
                &self,
                request: model_types::ChatRequest,
                _: CancellationToken,
            ) -> Result<model_types::ChatResponse, RunError> {
                self.0
                    .send((Instant::now(), request.messages.len()))
                    .unwrap();
                Ok(TraceChatProvider::text("ok"))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteRunStore::open(dir.path().join("agent.db")).unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agent = EmbeddedAgent::new(
            store.clone(),
            Arc::new(DynProviderFactory {
                provider: Arc::new(Probe(tx)),
            }),
            Arc::new(ToolCatalog::default()),
        );
        for n in [100, 1000] {
            let session = format!("session-{n}");
            let request = |i| SubmitRun {
                command_id: format!("{session}-{i}"),
                external_session_id: session.clone(),
                external_turn_id: format!("turn-{i}"),
                agent_id: "agent".into(),
                model: agent_core::ModelSelection {
                    provider_config_id: "mock".into(),
                    model_id: "mock/model".into(),
                    scope: String::new(),
                },
                goal: format!("{i} {}", "x".repeat(1024)),
                max_steps: 5,
                ..Default::default()
            };
            for i in 0..n {
                let req = request(i);
                let id = req.command_id.clone();
                let initial = vec![
                    NewJournalEntry::model("user", json!({"content":req.goal}), true),
                    NewJournalEntry::model("assistant", json!({"content":"ok"}), true),
                ];
                store
                    .accept_run(
                        &RunRecord {
                            id: id.clone(),
                            command_id: id.clone(),
                            request: req,
                            status: "running".into(),
                            result: None,
                            provider_snapshot: None,
                            model_profile: Default::default(),
                            created_at: 1,
                            updated_at: 1,
                        },
                        initial,
                    )
                    .unwrap();
                store
                    .finish(&RunResult {
                        run_id: id,
                        status: "completed".into(),
                        summary: "ok".into(),
                        confidence: 1.0,
                        steps_used: 1,
                        max_prompt_tokens: 0,
                    })
                    .unwrap();
            }
            let mut times = vec![];
            let mut totals = vec![];
            let mut last = request(n - 1).command_id;
            for i in n..n + 5 {
                store
                    .save_checkpoint(
                        &last,
                        &AgentCheckpoint {
                            session_id: session.clone(),
                            turn_id: format!("turn-{}", i - 1),
                            retain_from_turn_id: format!("turn-{}", i - 5),
                            summary: "summary".into(),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                let req = request(i);
                let start = Instant::now();
                last = agent.submit(req).await.unwrap().run_id;
                let result = agent.wait_result(&last).await.unwrap();
                let elapsed = start.elapsed();
                assert_eq!(result.status, "completed");
                let (at, len) = rx.try_recv().unwrap();
                assert_eq!(len, 12);
                times.push(at - start);
                totals.push(elapsed);
            }
            times.sort();
            totals.sort();
            eprintln!(
                "turns={n} provider={:?} completed={:?}",
                times[2], totals[2]
            );
        }
    }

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
                profile: model_types::ModelProfile::default(),
                generation: model_types::GenerationOptions::default(),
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
                profile: model_types::ModelProfile::default(),
                generation: model_types::GenerationOptions::default(),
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
            model_types::ChatResponse {
                tool_calls: vec![model_types::ToolCall::new(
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
    async fn sequential_turns_send_turn_context_with_the_current_goal() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("intent done"),
            TraceChatProvider::text("execution done"),
        ]));
        let agent = EmbeddedAgent::new(
            Arc::new(SqliteRunStore::in_memory().unwrap()),
            Arc::new(FixedProviderFactory {
                provider: provider.clone(),
            }),
            Arc::new(ToolCatalog::default()),
        );
        let mut current_run_id = String::new();
        for (index, goal) in ["author shot intent", "author direction execution"]
            .into_iter()
            .enumerate()
        {
            let accepted = agent
                .submit(SubmitRun {
                    command_id: format!("film-turn-{index}"),
                    external_session_id: "blueprint-ep1".into(),
                    external_turn_id: format!("turn-{index}"),
                    model: agent_core::ModelSelection {
                        provider_config_id: "mock".into(),
                        model_id: "mock/model".into(),
                        scope: String::new(),
                    },
                    goal: goal.into(),
                    context: "workspace=/tmp/film; episode_id=ep1".into(),
                    max_steps: 5,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(
                agent.wait_result(&accepted.run_id).await.unwrap().status,
                "completed"
            );
            current_run_id = accepted.run_id;
        }

        let exchanges = provider.exchanges();
        let messages = exchanges[1].request["Messages"].as_array().unwrap();
        let current = messages.last().unwrap()["Content"].as_str().unwrap();
        assert!(current.contains("author direction execution"));
        assert!(current
            .contains("<turn-context>\nworkspace=/tmp/film; episode_id=ep1\n</turn-context>"));
        assert!(
            current.find("<turn-context>").unwrap()
                < current.find("author direction execution").unwrap()
        );
        assert!(exchanges[1].request["Messages"]
            .to_string()
            .contains("author shot intent"));
        let journal = agent.model_history(&current_run_id).unwrap();
        assert_eq!(journal[0].data["content"], "author direction execution");
        assert!(!journal[0].data.to_string().contains("turn-context"));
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
        assert_eq!(
            agent
                .recover_running_with(|record| record.id == "run-crash")
                .await
                .unwrap(),
            1
        );
        let resumed = agent.wait_result("run-crash").await.unwrap();
        assert_eq!(resumed.status, "completed");
        assert_eq!(resumed.summary, "resumed");
        let empty = agent.wait_result("run-empty").await.unwrap();
        assert_eq!(empty.status, "failed");
        assert_eq!(empty.summary, "recovery rejected by current host policy");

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
    fn echo_agent(
        provider: Arc<TraceChatProvider>,
    ) -> (EmbeddedAgent, Arc<SqliteRunStore>, SubmitRun) {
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
        (agent, store, request)
    }

    #[tokio::test]
    async fn serial_summary_switches_between_batches_and_survives_replay() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::tool_call("first", "echo"),
            TraceChatProvider::tool_call("second", "echo"),
            TraceChatProvider::text("compact handoff"),
            TraceChatProvider::text("done"),
        ]));
        let (agent, store, request) = echo_agent(provider.clone());
        let cfg = SessionCompactionConfig {
            trigger_ratio: 0.00002,
            after_turn_ratio: 0.00001,
            cut_tokens: 1,
            ..Default::default()
        };
        agent.set_run_config(RunConfig {
            compaction_enabled: true,
            compaction_trigger_ratio: cfg.trigger_ratio,
            ..Default::default()
        });
        agent.configure_compaction(cfg.clone(), |_| Ok(()));
        let id = agent.submit(request).await.unwrap().run_id;
        let result = agent.wait_result(&id).await.unwrap();
        assert_eq!(result.summary, "done");
        let cp = store.checkpoint("session-1").unwrap().unwrap();
        assert_eq!(cp.summary, "compact handoff");
        assert_eq!(cp.retain_from_ordinal, 4);
        let exchanges = provider.exchanges();
        assert_eq!(exchanges.len(), 4);
        let continued = exchanges[3].request.to_string();
        assert!(continued.contains("compact handoff") && continued.contains("second"));
        assert_eq!(tool_results(&store, &id).len(), 2);
        agent
            .compact_after_turn("session-1", &id, &cfg)
            .await
            .unwrap();
        assert_eq!(provider.exchanges().len(), 4);
        let compacted = store.journal_by_kind("context.compacted").unwrap();
        assert_eq!(compacted.len(), 1);
        assert_eq!(compacted[0].payload["status"], "succeeded");
        assert_eq!(compacted[0].payload["operation"], "deep_summary");
        assert_eq!(compacted[0].payload["summary"], "compact handoff");
        assert_eq!(compacted[0].payload["retainFromOrdinal"], 4);
        let history = retained_resume_history(&store, &store.get(&id).unwrap(), Some(&cp)).unwrap();
        assert_eq!(history[0].text_content(), "hi");
        assert_eq!(history[1].tool_calls[0].id, "second");
    }

    #[tokio::test]
    async fn embedded_submit_events_result_and_local_tool_form_a_durable_closed_loop() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::tool_call("echo-id", "echo"),
            TraceChatProvider::text("done"),
        ]));
        let (agent, store, request) = echo_agent(provider);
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
    async fn timeline_marks_model_changes_without_repeating_same_model_events() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("first"),
            TraceChatProvider::text("second"),
            TraceChatProvider::text("third"),
        ]));
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let agent = EmbeddedAgent::new(
            store,
            Arc::new(FixedProviderFactory { provider }),
            Arc::new(ToolCatalog::default()),
        );
        let request = SubmitRun {
            command_id: "model-1".into(),
            external_session_id: "session-models".into(),
            external_turn_id: "turn-1".into(),
            agent_id: "agent-1".into(),
            model: agent_core::ModelSelection::new("mock", "model-a"),
            goal: "first".into(),
            ..Default::default()
        };
        for (command, turn, model, goal) in [
            ("model-1", "turn-1", "model-a", "first"),
            ("model-2", "turn-2", "model-b", "second"),
            ("model-3", "turn-3", "model-b", "third"),
        ] {
            let accepted = agent
                .submit(SubmitRun {
                    command_id: command.into(),
                    external_turn_id: turn.into(),
                    model: agent_core::ModelSelection::new("mock", model),
                    goal: goal.into(),
                    ..request.clone()
                })
                .await
                .unwrap();
            assert_eq!(
                agent.wait_result(&accepted.run_id).await.unwrap().status,
                "completed"
            );
        }
        let page = agent
            .timeline(agent_core::TimelineQuery {
                session_id: "session-models".into(),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        let switches: Vec<_> = page
            .items
            .iter()
            .filter(|item| item.kind == "model.switched")
            .collect();
        assert_eq!(switches.len(), 1);
        assert_eq!(switches[0].turn_id, "turn-2");
        let payload = switches[0].payload.as_ref().unwrap();
        assert_eq!(payload["fromModel"], "mock/model-a");
        assert_eq!(payload["toModel"], "mock/model-b");
        assert_eq!(payload["effectiveAt"], "next_turn");
        assert_eq!(payload["status"], "succeeded");
    }

    #[tokio::test]
    async fn journal_projects_reasoning_timeline_and_replays_provider_fields() {
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            model_types::ChatResponse {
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
                        ..Default::default()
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
            fn schema(&self) -> model_types::Tool {
                model_types::Tool {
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
                    retain_from_ordinal: 2,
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
    fn cancel_targets_descendants_and_late_finish_cannot_resurrect() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        let timestamp = agent_store::now_millis();
        for (id, turn) in [
            ("run-a", "turn-a"),
            ("run-b", "turn-b"),
            ("run-c", "turn-c"),
        ] {
            store
                .create_run(&RunRecord {
                    id: id.into(),
                    command_id: format!("cmd-{id}"),
                    request: SubmitRun {
                        command_id: format!("cmd-{id}"),
                        external_session_id: "session-c".into(),
                        parent_run_id: if id == "run-b" {
                            "run-a".into()
                        } else {
                            String::new()
                        },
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
        assert_eq!(store.get("run-c").unwrap().status, "running");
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
            _request: model_types::ChatRequest,
            _cancellation: CancellationToken,
        ) -> Result<model_types::ChatResponse, RunError> {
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
    fn checkpoint_preserves_source_positions_across_tool_repair() {
        let store = SqliteRunStore::in_memory().unwrap();
        let run = RunRecord {
            id: "r".into(),
            command_id: "c".into(),
            request: SubmitRun {
                external_session_id: "s".into(),
                external_turn_id: "t".into(),
                command_id: "c".into(),
                ..Default::default()
            },
            provider_snapshot: None,
            model_profile: Default::default(),
            status: "running".into(),
            result: None,
            created_at: 1,
            updated_at: 1,
        };
        store.create_run(&run).unwrap();
        for (kind, data) in [
            ("user", json!({"content":"old"})),
            (
                "tool_result",
                json!({"call_id":"orphan","mediaRef":"missing"}),
            ),
            ("user", json!({"content":"keep"})),
            (
                "assistant",
                json!({"tool_calls":[{"id":"a","name":"read","arguments":{}},{"id":"b","name":"read","arguments":{}}]}),
            ),
            ("tool_result", json!({"call_id":"b","output":"B"})),
            ("tool_result", json!({"call_id":"a","output":"A"})),
        ] {
            store.append_model("r", kind, &data).unwrap();
        }
        let entries = store.model_history("r").unwrap();
        let ordinals = indexed_model_history(&entries)
            .map(|(pos, _)| pos)
            .collect::<Vec<_>>();
        assert_eq!(ordinals, [1, 3, 4, 6, 5]);
        let cp = AgentCheckpoint {
            session_id: "s".into(),
            retain_from_turn_id: "t".into(),
            retain_from_ordinal: ordinals[1],
            ..Default::default()
        };
        let history = retained_resume_history(&store, &run, Some(&cp)).unwrap();
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].text_content(), "keep");
        assert_eq!(history[2].text_content(), "A");
        assert_eq!(history[3].text_content(), "B");
        assert!(store.model_history_from("r", 5).is_err());
        assert!(store.model_history_from("r", 7).is_err());
    }

    #[test]
    fn later_turns_do_not_replay_loop_control_prompts_from_earlier_turns() {
        let store = SqliteRunStore::in_memory().unwrap();
        for (id, turn) in [("run-1", "turn-2"), ("run-2", "turn-10")] {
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
        let messages = retained_resume_history(&store, &record, None).unwrap();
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
    async fn hard_exit_at_tool_commit_boundaries() {
        const KEY: &str = "DANMO_TEST_INTERRUPT_TOOL";
        if let Some(path) = std::env::var_os(KEY) {
            let path = std::path::PathBuf::from(path);
            let store = SqliteRunStore::open(path.join("agent.db")).unwrap();
            crashed_run(&store, "external", "dead", 1, 1);
            store
                .append_ui_event("external", "step.started", &json!({}))
                .unwrap();
            store
                .append_visible_model("external", "assistant", &assistant_with_calls(&["op"]))
                .unwrap();
            store
                .append_journal(
                    "external",
                    "tool.intent",
                    json!({"slot":0,"call_id":"op"}),
                    false,
                    false,
                )
                .unwrap();
            std::fs::write(path.join("effect"), "applied").unwrap();
            if path.join("with-receipt").exists() {
                store
                    .append_journal(
                        "external",
                        "tool.settled",
                        json!({"slot":0,"call_id":"op","name":"write","output":"applied"}),
                        false,
                        false,
                    )
                    .unwrap();
            }
            // Bypass Rust destructors and SQLite connection close.
            std::process::exit(83)
        }
        for settled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            if settled {
                std::fs::write(dir.path().join("with-receipt"), "").unwrap();
            }
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::hard_exit_at_tool_commit_boundaries"])
                .env(KEY, dir.path())
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(83), "{result:?}");
            let store = Arc::new(SqliteRunStore::open(dir.path().join("agent.db")).unwrap());
            let result = recover_one(&store, "external").await;
            assert_eq!(
                std::fs::read_to_string(dir.path().join("effect")).unwrap(),
                "applied"
            );
            assert_eq!(
                store.requires_verification("session-external").unwrap(),
                !settled
            );
            assert_eq!(result.status, if settled { "completed" } else { "failed" });
            assert_eq!(
                String::from_utf8(store.export_session("session-external").unwrap())
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .filter(|e| e["entry"]["type"] == "tool.intent")
                    .count(),
                1
            );
            if settled {
                assert_eq!(
                    tool_results(&store, "external"),
                    [("op".into(), "applied".into())]
                );
            } else {
                assert!(tool_results(&store, "external").is_empty());
            }
        }
    }

    #[tokio::test]
    async fn restart_joins_children_by_slot_before_continuing_parent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteRunStore::open(&path).unwrap();
        crashed_run(&store, "parent", "dead", 1, 1);
        store
            .append_ui_event("parent", "step.started", &json!({}))
            .unwrap();
        store
            .append_visible_model(
                "parent",
                "assistant",
                &json!({"tool_calls":[
                    {"id":"same","name":"delegate","arguments":{}},
                    {"id":"same","name":"delegate","arguments":{}}
                ]}),
            )
            .unwrap();
        for slot in 0..2 {
            store
                .append_journal(
                    "parent",
                    "tool.intent",
                    json!({"slot":slot,"call_id":"same"}),
                    false,
                    false,
                )
                .unwrap();
            let mut child = store.get("parent").unwrap();
            child.id = format!("child-{slot}");
            child.command_id = child.id.clone();
            child.request.command_id = child.id.clone();
            child.request.external_turn_id = format!("turn-child-{slot}");
            child.request.parent_run_id = "parent".into();
            child.request.agent_mode = "subagent".into();
            child.request.agent_id = "worker".into();
            store
                .admit_linked(
                    &child,
                    vec![NewJournalEntry::model(
                        "user",
                        json!({"content":"child request"}),
                        true,
                    )],
                    Some(("dead", 1)),
                    true,
                    None,
                    Some(agent_store::Delegation {
                        slot,
                        call_id: "same",
                        worker_name: "test",
                    }),
                )
                .unwrap();
        }
        store
            .finish(&RunResult {
                run_id: "child-1".into(),
                status: "completed".into(),
                summary: "second result".into(),
                confidence: 1.0,
                steps_used: 1,
                max_prompt_tokens: 10,
            })
            .unwrap();
        drop(store);
        let store = Arc::new(SqliteRunStore::open(path).unwrap());
        let provider = Arc::new(TraceChatProvider::with_responses(vec![
            TraceChatProvider::text("first result"),
            TraceChatProvider::text("joined"),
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
            agent.wait_result("child-0").await.unwrap().summary,
            "first result"
        );
        assert_eq!(agent.recover_running().await.unwrap(), 1);
        assert_eq!(agent.wait_result("parent").await.unwrap().summary, "joined");
        let results = tool_results(&store, "parent");
        assert_eq!(results.len(), 2);
        assert!(results[0].1.contains("first result"));
        assert!(results[1].1.contains("second result"));
        assert_eq!(provider.exchanges().len(), 2);
        assert_eq!(
            store
                .journal("parent", 0)
                .unwrap()
                .iter()
                .filter(|e| e.kind == "delegate.completed")
                .count(),
            2
        );
        assert_eq!(agent.recover_running().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn crash_with_an_unverified_external_operation_stops_the_queue() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        crashed_run(&store, "uncertain", "dead", 1, 1);
        store
            .append_ui_event("uncertain", "step.started", &json!({}))
            .unwrap();
        store
            .append_visible_model("uncertain", "assistant", &assistant_with_calls(&["x"]))
            .unwrap();
        store
            .append_journal(
                "uncertain",
                "tool.intent",
                json!({"slot":0,"call_id":"x"}),
                false,
                false,
            )
            .unwrap();
        assert_eq!(recover_one(&store, "uncertain").await.status, "failed");
        assert!(store.requires_verification("session-uncertain").unwrap());
        assert!(tool_results(&store, "uncertain").is_empty());
    }

    #[tokio::test]
    async fn recovery_finishes_the_persisted_answer_without_another_generation() {
        let store = Arc::new(SqliteRunStore::in_memory().unwrap());
        crashed_run(&store, "answered", "dead", 1, 1);
        store
            .append_ui_event("answered", "step.started", &json!({}))
            .unwrap();
        store
            .append_visible_model("answered", "assistant", &json!({"content":"original"}))
            .unwrap();
        assert_eq!(recover_one(&store, "answered").await.summary, "original");
        assert_eq!(store.model_history("answered").unwrap().len(), 2);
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
