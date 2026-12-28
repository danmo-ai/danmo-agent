use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use futures::FutureExt;
use model_types::{
    ChatRequest, ChatResponse, ContentPart, GenerationOptions, Message, ModelProfile,
    ReasoningReplay, Role, Tool, ToolCall, ToolChoice,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub const MAX_STEPS_PROMPT: &str = r#"<system-reminder>
CRITICAL - MAXIMUM STEPS REACHED

This agent has reached its maximum step limit. Tools are NO LONGER available.

STRICT REQUIREMENTS:
1. Do NOT attempt any more tool calls
2. MUST provide a text-only response summarizing what was accomplished
3. List any remaining tasks that were NOT completed
4. Recommend what the user should do next

This is your FINAL response for this turn.
</system-reminder>"#;
pub const LLM_RETRY_PROMPT_PREFIX: &str = "[System: LLM call failed — ";
const TOOL_ERROR_HINT: &str = "\n[Analyze the error above and try a different approach.]";
const READ_SKILL_PRUNE_MARKER: &str = "[read_skill result truncated by context compaction";
const READ_SKILL_PRUNE_PLACEHOLDER: &str = "[read_skill result truncated by context compaction — original text omitted. Call read_skill again with the same path if you still need it.]";
const DEFAULT_MAX_TOOL_OUTPUT_CHARS: usize = 32_768;

/// Explicit approvals remembered for the lifetime of an embedded agent.
///
/// Clones share the same store so separate turns in one product session see
/// the same grants. This is intentionally in-memory: a restart starts a new
/// authorization session instead of resurrecting stale approvals.
#[derive(Debug, Clone, Default)]
pub struct SessionGrants {
    by_session: Arc<std::sync::Mutex<BTreeMap<String, BTreeSet<String>>>>,
}

impl SessionGrants {
    fn contains(&self, session_id: &str, key: &str) -> bool {
        self.by_session
            .lock()
            .expect("session grants lock")
            .get(session_id)
            .is_some_and(|grants| grants.contains(key))
    }

    fn grant(&self, session_id: &str, key: String) {
        self.by_session
            .lock()
            .expect("session grants lock")
            .entry(session_id.to_owned())
            .or_default()
            .insert(key);
    }
}

/// Stable identity of an approval that may be reused within one session.
/// Dangerous commands, unsandboxed execution and deny decisions must always
/// be evaluated again and therefore never receive a reusable key.
pub fn session_grant_key(reason: &str, domain: &str, tool_name: &str) -> Option<String> {
    match reason {
        "network" => Some("network".into()),
        "network_domain" if !domain.is_empty() => Some(format!("domain:{domain}")),
        "dangerous_command" | "unsandboxed" | "rule_deny" | "mode_deny" => None,
        _ if !tool_name.is_empty() => Some(format!("tool:{tool_name}")),
        _ => None,
    }
}

fn permission_mode_denies(
    tool_name: &str,
    classification: &agent_core::ToolClassification,
    risk_high: bool,
) -> bool {
    risk_high
        || tool_name.starts_with("mcp_")
        || classification.kind == agent_core::ToolKind::Write
        || classification.requires_approval()
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub doom_loop_threshold: usize,
    pub max_steps: usize,
    pub max_llm_failures: usize,
    pub max_tool_output_chars: usize,
    pub auto_approve: bool,
    pub interactive_permissions: bool,
    /// Permission preset: discuss, plan, interactive or auto.
    pub permission_mode: String,
    pub session_grants: SessionGrants,
    pub compaction_enabled: bool,
    pub compaction_trigger_ratio: f64,
    pub compaction_low_water_ratio: f64,
    pub tool_truncate_chars: usize,
    pub keep_recent_tool_steps: usize,
    pub context_window: u64,
    pub max_output_tokens: u64,
    /// Upper bound for one provider call; a timeout counts as a retryable LLM failure.
    pub llm_call_timeout: Option<Duration>,
    /// Default upper bound for non-interaction tools without their own limit.
    pub tool_timeout: Option<Duration>,
    /// How long a permission prompt may stay unanswered before it is rejected.
    pub approval_timeout: Option<Duration>,
    /// Execution attempts (first run plus resumes) before startup recovery
    /// gives up on a run instead of resuming it into another crash.
    pub max_run_attempts: u32,
    /// Ownership lease an executing process keeps renewing; recovery in
    /// another process only takes over runs whose lease has expired.
    pub run_lease_ttl: Duration,
}
impl Default for RunConfig {
    fn default() -> Self {
        Self {
            doom_loop_threshold: 10,
            max_steps: 200,
            max_llm_failures: 3,
            max_tool_output_chars: DEFAULT_MAX_TOOL_OUTPUT_CHARS,
            auto_approve: false,
            interactive_permissions: false,
            permission_mode: "interactive".into(),
            session_grants: SessionGrants::default(),
            compaction_enabled: false,
            compaction_trigger_ratio: 0.80,
            compaction_low_water_ratio: 0.50,
            tool_truncate_chars: 4096,
            keep_recent_tool_steps: 3,
            context_window: 128_000,
            max_output_tokens: 8192,
            llm_call_timeout: None,
            tool_timeout: None,
            approval_timeout: None,
            max_run_attempts: 3,
            run_lease_ttl: Duration::from_secs(30),
        }
    }
}

#[derive(Clone)]
pub struct TurnContext {
    pub session_id: String,
    pub turn_id: String,
    pub agent_id: String,
    pub model: String,
    pub profile: ModelProfile,
    pub generation: GenerationOptions,
    pub max_steps: usize,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub turn_context: String,
    pub steers: Option<Arc<dyn SteerSource>>,
    pub active_skills: Vec<agent_core::SkillDescriptor>,
    pub skill_tools_active: bool,
    pub plan_mode: bool,
    pub tool_context: agent_core::ToolContext,
}
impl TurnContext {
    pub fn minimal(model: &str) -> Self {
        Self {
            session_id: "session-1".into(),
            turn_id: "turn-1".into(),
            agent_id: "agent-1".into(),
            model: model.into(),
            profile: ModelProfile::default(),
            generation: GenerationOptions::default(),
            max_steps: 5,
            messages: vec![Message::user("hi")],
            tools: vec![],
            turn_context:
                "Current time: <normalized>)\nWorking directory: <normalized>Model: mock/model"
                    .into(),
            steers: None,
            active_skills: vec![],
            skill_tools_active: false,
            plan_mode: false,
            tool_context: agent_core::ToolContext::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunReport {
    pub status: String,
    pub summary: String,
    pub confidence: f64,
    pub steps_used: usize,
    pub max_prompt_tokens: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("execution parked")]
    Parked,
    #[error("context canceled")]
    Cancelled,
    #[error("{0}")]
    Llm(String),
    #[error("{0}")]
    Tool(String),
    #[error("turn log persistence failed: {0}")]
    Persistence(String),
    /// Provider error that retrying cannot fix (bad credentials, unknown model,
    /// malformed request).
    #[error("{0}")]
    LlmFatal(String),
    /// The provider rejected the prompt for exceeding the context window.
    #[error("{0}")]
    ContextOverflow(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmErrorKind {
    Retryable,
    Fatal,
    ContextOverflow,
}

impl RunError {
    /// Maps a provider error message to the variant the step loop acts on.
    /// Providers that know the HTTP status should construct the variant
    /// directly; this is the fallback for plain messages.
    pub fn from_llm_message(message: impl Into<String>) -> Self {
        let message = message.into();
        match classify_llm_message(&message) {
            LlmErrorKind::Retryable => RunError::Llm(message),
            LlmErrorKind::Fatal => RunError::LlmFatal(message),
            LlmErrorKind::ContextOverflow => RunError::ContextOverflow(message),
        }
    }

    pub fn llm_kind(&self) -> LlmErrorKind {
        match self {
            RunError::LlmFatal(_) => LlmErrorKind::Fatal,
            RunError::ContextOverflow(_) => LlmErrorKind::ContextOverflow,
            RunError::Llm(message)
                if classify_llm_message(message) == LlmErrorKind::ContextOverflow =>
            {
                LlmErrorKind::ContextOverflow
            }
            _ => LlmErrorKind::Retryable,
        }
    }
}

fn classify_llm_message(message: &str) -> LlmErrorKind {
    let lower = message.to_ascii_lowercase();
    const OVERFLOW: &[&str] = &[
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "prompt is too long",
        "too many tokens",
        "input is too long",
    ];
    const FATAL: &[&str] = &[
        "invalid_api_key",
        "invalid api key",
        "incorrect api key",
        "unauthorized",
        "authentication",
        "permission_denied",
        "model_not_found",
        "does not exist",
        "invalid_request_error",
    ];
    if OVERFLOW.iter().any(|needle| lower.contains(needle)) {
        LlmErrorKind::ContextOverflow
    } else if FATAL.iter().any(|needle| lower.contains(needle)) {
        LlmErrorKind::Fatal
    } else {
        LlmErrorKind::Retryable
    }
}

#[async_trait]
pub trait ChatProvider: Send + Sync {
    async fn chat(
        &self,
        request: ChatRequest,
        cancellation: CancellationToken,
    ) -> Result<ChatResponse, RunError>;
}

#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub content: String,
    pub parts: Vec<ContentPart>,
    pub meta: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolApprovalRequirement {
    pub reason: String,
    pub domain: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApprovalOutcome {
    pub approved: bool,
    pub scope: String,
}

#[async_trait]
pub trait ToolHandler: Send + Sync {
    fn name(&self) -> &str;
    fn approval_requirement(
        &self,
        _arguments: &Value,
        _context: &agent_core::ToolContext,
    ) -> Option<ToolApprovalRequirement> {
        None
    }
    fn describe(&self, _arguments: &Value) -> String {
        self.name().into()
    }
    fn schema(&self) -> Tool;
    fn risk_high(&self) -> bool {
        false
    }
    fn classification(&self) -> agent_core::ToolClassification {
        agent_core::ToolClassification::default()
    }
    /// Per-tool execution limit; `None` falls back to `RunConfig::tool_timeout`.
    /// Interaction tools that wait on a person should keep this `None`.
    fn timeout(&self) -> Option<Duration> {
        None
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &agent_core::ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError>;
}

#[derive(Default)]
pub struct ToolRegistry {
    handlers: BTreeMap<String, Arc<dyn ToolHandler>>,
    order: Vec<String>,
}
impl ToolRegistry {
    pub fn register(&mut self, handler: Arc<dyn ToolHandler>) {
        let name = handler.name().to_owned();
        if !self.handlers.contains_key(&name) {
            self.order.push(name.clone());
        }
        self.handlers.insert(name, handler);
    }
    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolHandler>> {
        self.handlers.get(name).cloned()
    }
    pub fn contains(&self, name: &str) -> bool {
        self.handlers.contains_key(name)
    }
    pub fn retain_plan_mode(&mut self) {
        self.handlers
            .retain(|_, handler| handler.classification().plan_allowed());
        let handlers = &self.handlers;
        self.order.retain(|name| handlers.contains_key(name));
    }
    pub fn schemas(&self) -> Vec<Tool> {
        self.order
            .iter()
            .filter_map(|name| self.handlers.get(name))
            .map(|handler| handler.schema())
            .collect()
    }
}

#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn create_approval(&self, tool: &str, description: &str) -> Result<String, RunError>;
    async fn wait_approval(
        &self,
        approval_id: &str,
        cancellation: CancellationToken,
    ) -> Result<bool, RunError>;
    fn abandon_approval(&self, _approval_id: &str) {}
    async fn wait_approval_outcome(
        &self,
        approval_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ApprovalOutcome, RunError> {
        let approved = self.wait_approval(approval_id, cancellation).await?;
        Ok(ApprovalOutcome {
            approved,
            scope: "once".into(),
        })
    }
}

pub trait EventSink: Send + Sync {
    fn publish(&self, session_id: &str, turn_id: &str, typ: &str, payload: Value);
    fn publish_checked(
        &self,
        session_id: &str,
        turn_id: &str,
        typ: &str,
        payload: Value,
    ) -> Result<(), RunError> {
        self.publish(session_id, turn_id, typ, payload);
        Ok(())
    }
    /// Interaction adapters may persist a pending presentation without making
    /// the generic trace stream aware of host-only interaction cards.
    fn interaction_pending(
        &self,
        _session_id: &str,
        _turn_id: &str,
        _payload: Value,
    ) -> Result<(), RunError> {
        Ok(())
    }
}
pub enum SummaryUpdate {
    Skipped,
    Failed,
    Applied(Vec<Message>),
}

/// Model history is write-ahead: a failed append aborts the step before any
/// tool side effect so recovery never runs into calls it cannot see.
#[async_trait]
pub trait TurnLog: Send + Sync {
    async fn summarize(
        &self,
        _context: &TurnContext,
        _emergency: bool,
        _pressure: u64,
    ) -> Result<SummaryUpdate, RunError> {
        Ok(SummaryUpdate::Skipped)
    }
    /// Appends a model-only fact. Internal prompts and retries use this path.
    fn append(&self, typ: &str, data: Value) -> Result<(), RunError>;
    /// Appends a model fact that is also the canonical source for its UI projection.
    /// The default keeps non-persistent trace sinks behaviorally unchanged.
    fn append_visible(
        &self,
        typ: &str,
        data: Value,
        _presentation: Option<Value>,
    ) -> Result<u64, RunError> {
        self.append(typ, data).map(|()| 0)
    }
    fn append_result(
        &self,
        _slot: usize,
        data: Value,
        presentation: Value,
    ) -> Result<(), RunError> {
        self.append_visible("tool_result", data, Some(presentation))
            .map(|_| ())
    }
    fn gate(
        &self,
        _slot: usize,
        _kind: &str,
        _payload: Value,
        _timeout: Option<Duration>,
    ) -> Result<Option<Value>, RunError> {
        Ok(None)
    }
    fn pending_batch(&self) -> Result<Option<Message>, RunError> {
        Ok(None)
    }
    fn consume_inbox(&self) -> Result<Vec<Message>, RunError> {
        Ok(Vec::new())
    }
    fn generation(&self, _request: &ChatRequest, _estimate: u64) -> Result<(), RunError> {
        Ok(())
    }
    fn boundary(&self) -> Result<(), RunError> {
        Ok(())
    }
    fn intent(&self, _slot: usize, _call: &ToolCall) -> Result<(), RunError> {
        Ok(())
    }
    fn object(&self, _data: &[u8]) -> Result<Option<String>, RunError> {
        Ok(None)
    }
    fn receipt(&self, data: Value) -> Result<(), RunError> {
        self.settle(
            data["call_id"].as_str().unwrap_or_default(),
            data["name"].as_str().unwrap_or_default(),
            data["output"].as_str().unwrap_or_default(),
            data["error"].as_str().unwrap_or_default(),
        )
    }
    /// Durably records a finished tool before its in-order commit so a crash
    /// mid-batch can replay the real outcome instead of reporting it as lost.
    fn settle(
        &self,
        _call_id: &str,
        _name: &str,
        _output: &str,
        _error: &str,
    ) -> Result<(), RunError> {
        Ok(())
    }
}
pub trait ToolResultObserver: Send + Sync {
    fn observe(
        &self,
        context: &agent_core::ToolContext,
        tool_name: &str,
        arguments: &Value,
        result: &ToolResult,
    );
}
pub trait SteerSource: Send + Sync {
    fn claim(&self) -> Vec<Message>;
}

pub struct TurnRunner {
    pub provider: Arc<dyn ChatProvider>,
    pub stream: Arc<dyn EventSink>,
    pub log: Arc<dyn TurnLog>,
    pub registry: ToolRegistry,
    pub approval: Option<Arc<dyn ApprovalHandler>>,
    pub observer: Option<Arc<dyn ToolResultObserver>>,
}

impl TurnRunner {
    pub async fn run(
        &self,
        context: TurnContext,
        config: RunConfig,
        cancellation: CancellationToken,
    ) -> Result<RunReport, RunError> {
        use tracing::Instrument;
        let span = tracing::info_span!(
            "turn",
            session_id = %context.session_id,
            turn_id = %context.turn_id,
            model = %context.model,
        );
        async move {
            let started = std::time::Instant::now();
            let outcome = self.run_steps(context, config, cancellation).await;
            match &outcome {
                Ok(report) => tracing::info!(
                    status = %report.status,
                    steps = report.steps_used,
                    duration_ms = started.elapsed().as_millis() as u64,
                    "turn finished"
                ),
                Err(error) => tracing::warn!(
                    %error,
                    duration_ms = started.elapsed().as_millis() as u64,
                    "turn aborted"
                ),
            }
            outcome
        }
        .instrument(span)
        .await
    }

    async fn run_steps(
        &self,
        mut context: TurnContext,
        config: RunConfig,
        cancellation: CancellationToken,
    ) -> Result<RunReport, RunError> {
        let max_steps = if context.max_steps == 0 {
            config.max_steps
        } else {
            context.max_steps
        };
        let tools = if context.tools.is_empty() {
            self.registry.schemas()
        } else {
            context.tools.clone()
        };
        if context.skill_tools_active {
            for skill in &context.active_skills {
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "capability.activated",
                    json!({"name":skill.name,"kind":"skill"}),
                );
            }
        }
        let schema_tokens = (serde_json::to_vec(&tools)
            .map_err(|e| RunError::Persistence(e.to_string()))?
            .len() as u64)
            .div_ceil(4);
        let overhead = schema_tokens
            + estimate_turn_tokens(&append_call_time_context(
                Vec::new(),
                &context.turn_context,
                context.plan_mode,
            ));
        let mut limits = context.profile.clone();
        if let Some(max) = context.generation.max_output_tokens {
            limits.max_output_tokens = max;
        }
        let mut final_report = None;
        let mut max_prompt_tokens = 0;
        let mut last_actual_tokens = 0_u64;
        let mut est_sent_tokens = 0;
        if config.compaction_enabled {
            cap_replayed_batches(&mut context.messages, &config, &limits);
        }
        let mut summary_failures = 0;
        let mut failures = 0;
        let mut doom = DoomState::default();

        if let Some(assistant) = self.log.pending_batch()? {
            self.log.boundary()?;
            let pending = assistant.tool_calls.clone();
            context.messages.push(assistant);
            let (results, doom_summary) = self
                .run_tool_batch(&context, &config, pending, &mut doom, cancellation.clone())
                .await?;
            if let Some(reason) = doom_summary {
                return Err(RunError::Tool(reason));
            }
            context.messages.extend(results);
            let messages = std::mem::take(&mut context.messages);
            context.messages = self.apply_soft_steers(&context, messages)?;
        }
        for step in 1..=max_steps {
            if cancellation.is_cancelled() {
                return Err(RunError::Cancelled);
            }
            self.log.boundary()?;
            if config.compaction_enabled {
                let before = context.messages.clone();
                let compacted = compact_messages(
                    std::mem::take(&mut context.messages),
                    &config,
                    last_actual_tokens,
                    est_sent_tokens,
                    &limits,
                    overhead,
                );
                publish_context_trim(
                    self.stream.as_ref(),
                    &context,
                    &before,
                    &compacted,
                    "context_pressure",
                    overhead,
                )?;
                context.messages = compacted;
                let pressure = context_pressure(
                    &context.messages,
                    last_actual_tokens,
                    est_sent_tokens,
                    overhead,
                );
                let high = high_water_tokens(&config, &limits);
                if high > 0 && pressure >= high && summary_failures < 2 {
                    let (window, out) = model_context_limits(&config, &limits);
                    let emergency = pressure >= window.saturating_sub(out) * 92 / 100;
                    let updated = tokio::select! {
                        _=cancellation.cancelled()=>return Err(RunError::Cancelled),
                        result=self.log.summarize(&context,emergency,pressure)=>result?,
                    };
                    match updated {
                        SummaryUpdate::Applied(mut messages) => {
                            cap_replayed_batches(&mut messages, &config, &limits);
                            let messages =
                                compact_messages(messages, &config, 0, 0, &limits, overhead);
                            publish_context_trim(
                                self.stream.as_ref(),
                                &context,
                                &context.messages,
                                &messages,
                                "post_summary",
                                overhead,
                            )?;
                            let after = estimate_turn_tokens(&messages) + overhead;
                            context.messages = messages;
                            last_actual_tokens = 0;
                            est_sent_tokens = 0;
                            summary_failures = if after >= pressure * 95 / 100 {
                                summary_failures + 1
                            } else {
                                0
                            };
                            self.log.boundary()?;
                        }
                        SummaryUpdate::Failed => summary_failures += 1,
                        SummaryUpdate::Skipped => {}
                    }
                } else if pressure < high {
                    summary_failures = 0;
                }
                let (window, out) = model_context_limits(&config, &limits);
                let available = window.saturating_sub(out);
                if available > 0
                    && context_pressure(
                        &context.messages,
                        last_actual_tokens,
                        est_sent_tokens,
                        overhead,
                    ) >= available * 92 / 100
                {
                    let budget = light_target(&config, available, overhead);
                    let before = context.messages.clone();
                    let compacted = snip_head(
                        std::mem::take(&mut context.messages),
                        budget,
                        config.keep_recent_tool_steps,
                    );
                    publish_context_trim(
                        self.stream.as_ref(),
                        &context,
                        &before,
                        &compacted,
                        "emergency_pressure",
                        overhead,
                    )?;
                    context.messages = compacted;
                }
            }
            let last_step = step == max_steps;
            if last_step {
                context.messages.push(Message::user(MAX_STEPS_PROMPT));
                self.log
                    .append("user", json!({"content":MAX_STEPS_PROMPT}))?;
            }
            est_sent_tokens = estimate_turn_tokens(&context.messages);
            tracing::debug!(step, est_tokens = est_sent_tokens, "step started");
            self.stream.publish_checked(
                &context.session_id,
                &context.turn_id,
                "step.started",
                json!({"step":step}),
            )?;
            let mut request = ChatRequest {
                messages: append_call_time_context(
                    context.messages.clone(),
                    &context.turn_context,
                    context.plan_mode,
                ),
                tools: tools.clone(),
                tool_choice: if last_step {
                    Some(ToolChoice::None)
                } else {
                    None
                },
                ..Default::default()
            };
            request.max_tokens = context.generation.max_output_tokens;
            request.temperature = context.generation.temperature;
            request.top_p = context.generation.top_p;
            request.frequency_penalty = context.generation.frequency_penalty;
            request.presence_penalty = context.generation.presence_penalty;
            request.stop = context.generation.stop.clone();
            request.reasoning = context.generation.reasoning.clone();
            let started = std::time::Instant::now();
            let projected = fit_request(&mut request, &config, &context.profile, schema_tokens)?;
            self.log.generation(&request, projected)?;
            let chat = self.provider.chat(request, cancellation.clone());
            let response = match config.llm_call_timeout {
                Some(limit) => match tokio::time::timeout(limit, chat).await {
                    Ok(response) => response,
                    Err(_) => Err(RunError::Llm(format!("LLM call timed out after {limit:?}"))),
                },
                None => chat.await,
            };
            tracing::debug!(
                step,
                duration_ms = started.elapsed().as_millis() as u64,
                ok = response.is_ok(),
                "llm call"
            );
            let response = match response {
                Ok(response) => response,
                Err(RunError::Cancelled) => return Err(RunError::Cancelled),
                Err(error) => {
                    if cancellation.is_cancelled() {
                        return Err(RunError::Cancelled);
                    }
                    failures += 1;
                    let kind = error.llm_kind();
                    let message = error.to_string();
                    self.stream.publish(
                        &context.session_id,
                        &context.turn_id,
                        "error",
                        json!({"message":message,"kind":"llm"}),
                    );
                    let overflow_unfixable = kind == LlmErrorKind::ContextOverflow && {
                        let before = messages_byte_size(&context.messages);
                        let summary = if config.compaction_enabled && summary_failures < 2 {
                            tokio::select! {
                                _=cancellation.cancelled()=>return Err(RunError::Cancelled),
                                result=self.log.summarize(&context,true,est_sent_tokens)=>result?,
                            }
                        } else {
                            SummaryUpdate::Skipped
                        };
                        context.messages = match summary {
                            SummaryUpdate::Applied(mut messages) => {
                                cap_replayed_batches(&mut messages, &config, &limits);
                                let compacted =
                                    compact_messages(messages, &config, 0, 0, &limits, overhead);
                                publish_context_trim(
                                    self.stream.as_ref(),
                                    &context,
                                    &context.messages,
                                    &compacted,
                                    "overflow_post_summary",
                                    overhead,
                                )?;
                                compacted
                            }
                            _ => {
                                let before = std::mem::take(&mut context.messages);
                                let compacted = force_compact_messages(before.clone(), &config);
                                publish_context_trim(
                                    self.stream.as_ref(),
                                    &context,
                                    &before,
                                    &compacted,
                                    "context_overflow",
                                    overhead,
                                )?;
                                compacted
                            }
                        };
                        last_actual_tokens = 0;
                        messages_byte_size(&context.messages) >= before
                    };
                    if kind == LlmErrorKind::Fatal
                        || overflow_unfixable
                        || failures >= config.max_llm_failures
                    {
                        final_report = Some(RunReport {
                            status: "failed".into(),
                            summary: if failures >= config.max_llm_failures {
                                format!("LLM call failed {failures} times in a row: {message}")
                            } else {
                                format!("LLM call failed and cannot be retried: {message}")
                            },
                            confidence: 0.2,
                            steps_used: step,
                            max_prompt_tokens,
                        });
                        self.stream.publish(
                            &context.session_id,
                            &context.turn_id,
                            "step.ended",
                            json!({"step":step}),
                        );
                        break;
                    }
                    if kind == LlmErrorKind::ContextOverflow {
                        continue;
                    }
                    let retry = format!(
                        "{LLM_RETRY_PROMPT_PREFIX}{message}. Please retry or respond in text.]"
                    );
                    context.messages.push(Message::user(&retry));
                    self.log.append("user", json!({"content":retry}))?;
                    tokio::select! {
                        _ = cancellation.cancelled() => return Err(RunError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_secs(failures as u64 * 2)) => {}
                    }
                    continue;
                }
            };
            failures = 0;
            if let Some(usage) = &response.usage {
                max_prompt_tokens = max_prompt_tokens.max(usage.input_tokens);
                if usage.input_tokens > 0 {
                    last_actual_tokens = usage.input_tokens;
                }
                self.stream.publish(&context.session_id, &context.turn_id, "llm.usage", json!({
                    "promptTokens":usage.input_tokens,"completionTokens":usage.output_tokens,"totalTokens":usage.total_tokens,
                    "cacheReadTokens":usage.cache_read_tokens,"cacheCreationTokens":usage.cache_write_tokens,
                    "model":context.model,"agentId":context.agent_id,
                }));
            }
            if response.tool_calls.is_empty() {
                if !response.reasoning.is_empty() {
                    self.stream.publish(
                        &context.session_id,
                        &context.turn_id,
                        "agent.thinking",
                        json!({"text":response.reasoning}),
                    );
                }
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "agent.message",
                    json!({"text":response.content}),
                );
                let mut assistant = Message::new(Role::Assistant, text_parts(&response.content));
                assistant.reasoning = Some(ReasoningReplay {
                    text: nonempty(&response.reasoning),
                    signature: response.reasoning_signature.clone(),
                    redacted: response.redacted_reasoning.clone(),
                });
                context.messages.push(assistant.clone());
                self.log
                    .append_visible("assistant", assistant_log(&assistant), None)?;
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "step.ended",
                    json!({"step":step}),
                );
                // Steers claimed on the final step could never be answered, so
                // they stay queued for the host's next turn.
                if !last_step {
                    let before = context.messages.len();
                    let messages = std::mem::take(&mut context.messages);
                    context.messages = self.apply_soft_steers(&context, messages)?;
                    if context.messages.len() > before {
                        continue;
                    }
                }
                final_report = Some(RunReport {
                    status: "done".into(),
                    summary: response.content.clone(),
                    confidence: 0.8,
                    steps_used: step,
                    max_prompt_tokens,
                });
                break;
            }
            if !response.reasoning.is_empty() {
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "agent.thinking",
                    json!({"text":response.reasoning}),
                );
            }
            if !response.content.is_empty() {
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "agent.message",
                    json!({"text":response.content}),
                );
            }
            for call in &response.tool_calls {
                if let Some(raw) = &call.repaired_from {
                    self.stream.publish(
                        &context.session_id,
                        &context.turn_id,
                        "tool.args_repaired",
                        json!({"callId":call.id,"name":call.name,"rawArguments":raw}),
                    );
                }
            }
            let mut assistant = Message::new(Role::Assistant, text_parts(&response.content));
            assistant.tool_calls = response.tool_calls.clone();
            assistant.reasoning = Some(ReasoningReplay {
                text: nonempty(&response.reasoning),
                signature: response.reasoning_signature.clone(),
                redacted: response.redacted_reasoning.clone(),
            });
            assistant.entry_id =
                self.log
                    .append_visible("assistant", assistant_log(&assistant), None)?;
            context.messages.push(assistant);
            self.log.boundary()?;
            let (results, doom_summary) = self
                .run_tool_batch(
                    &context,
                    &config,
                    response.tool_calls.clone(),
                    &mut doom,
                    cancellation.clone(),
                )
                .await?;
            context.messages.extend(results);
            if let Some(summary) = doom_summary {
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "step.ended",
                    json!({"step":step}),
                );
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "turn.failed",
                    json!({"turnId":context.turn_id,"status":"failed","summary":summary}),
                );
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "error",
                    json!({"message":summary,"kind":"doom_loop"}),
                );
                final_report = Some(RunReport {
                    status: "failed".into(),
                    summary,
                    confidence: 0.0,
                    steps_used: 0,
                    max_prompt_tokens,
                });
                break;
            }
            let messages = std::mem::take(&mut context.messages);
            context.messages = self.apply_soft_steers(&context, messages)?;
            self.stream.publish(
                &context.session_id,
                &context.turn_id,
                "step.ended",
                json!({"step":step}),
            );
        }
        let report = final_report.unwrap_or(RunReport {
            status: "failed".into(),
            summary: "max steps reached".into(),
            confidence: 0.3,
            steps_used: 0,
            max_prompt_tokens,
        });
        self.stream.publish(
            &context.session_id,
            &context.turn_id,
            "report",
            report_json(&report),
        );
        self.stream.publish(
            &context.session_id,
            &context.turn_id,
            "turn.ended",
            json!({"turnId":context.turn_id,"status":report.status,"summary":report.summary}),
        );
        Ok(report)
    }

    fn apply_soft_steers(
        &self,
        context: &TurnContext,
        mut messages: Vec<Message>,
    ) -> Result<Vec<Message>, RunError> {
        messages.extend(self.log.consume_inbox()?);
        let Some(steers) = &context.steers else {
            return Ok(messages);
        };
        for message in steers.claim() {
            let content = message.text_content();
            let attachments = user_message_attachments(&message);
            let mut data = json!({"content":content});
            if !attachments.is_empty() {
                data["attachments"] = Value::Array(
                    message
                        .content
                        .iter()
                        .filter_map(|p| match p {
                            ContentPart::Image {
                                image: model_types::ImageSource::Base64 { data, media_type },
                            } => Some(json!({"type":"image","mimeType":media_type,"data":data})),
                            _ => None,
                        })
                        .collect(),
                );
            }
            messages.push(message);
            self.log.append_visible("user", data, None)?;
            let mut payload = json!({"content":content});
            if !attachments.is_empty() {
                payload["attachments"] = Value::Array(attachments);
            }
            self.stream.publish(
                &context.session_id,
                &context.turn_id,
                "user.message",
                payload,
            );
        }
        Ok(messages)
    }

    async fn run_tool_batch(
        &self,
        context: &TurnContext,
        config: &RunConfig,
        calls: Vec<ToolCall>,
        doom: &mut DoomState,
        cancellation: CancellationToken,
    ) -> Result<(Vec<Message>, Option<String>), RunError> {
        let all_calls = calls.clone();
        let mut slots: Vec<Arc<tokio::sync::Mutex<ToolSlot>>> = Vec::new();
        let mut doom_summary = None;
        let mut calls = calls.into_iter();
        while let Some(call) = calls.next() {
            if cancellation.is_cancelled() {
                self.close_missing_tool_calls(context, &all_calls, &mut BTreeMap::new())?;
                return Err(RunError::Cancelled);
            }
            let mut slot = ToolSlot::new(call.clone());
            slot.ordinal = slots.len();
            if let Some(handler) = self.registry.get(&call.name) {
                slot.describe = handler.describe(&call.arguments);
                slot.handler = Some(handler.clone());
            }
            if doom.track(
                &call.name,
                &slot.describe,
                &call.arguments,
                config.doom_loop_threshold,
            ) {
                slot.content = "doom loop detected".into();
                slot.done = true;
                slot.doom = true;
                doom_summary = Some(format!("doom loop for {}", call.name));
                slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                for call in calls.by_ref() {
                    let mut cancelled = ToolSlot::new(call.clone());
                    if let Some(handler) = self.registry.get(&call.name) {
                        cancelled.describe = handler.describe(&call.arguments);
                    }
                    cancelled.content = "cancelled".into();
                    cancelled.err_label = "cancelled".into();
                    cancelled.done = true;
                    slots.push(Arc::new(tokio::sync::Mutex::new(cancelled)));
                }
                break;
            }
            if let Some(handler) = slot.handler.clone() {
                let classification = handler.classification();
                if context.plan_mode && !classification.plan_allowed() {
                    slot.content = format!("tool {} is not allowed in plan mode", call.name);
                    slot.err_label = "plan mode denied".into();
                    slot.done = true;
                    slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                    continue;
                }
                if matches!(config.permission_mode.as_str(), "discuss" | "plan")
                    && permission_mode_denies(&call.name, &classification, handler.risk_high())
                {
                    slot.content = "permission denied".into();
                    slot.err_label = "permission denied".into();
                    slot.done = true;
                    slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                    continue;
                }
                let approval_policy =
                    handler.approval_requirement(&call.arguments, &context.tool_context);
                let policy_auto_allows = approval_policy
                    .as_ref()
                    .is_some_and(|request| request.reason == "auto_allow");
                let approval_required = if policy_auto_allows {
                    false
                } else {
                    approval_policy.is_some()
                        || handler.risk_high()
                        || classification.requires_approval()
                };
                let default_reason = if classification.kind == agent_core::ToolKind::External
                    || call.name.starts_with("mcp_")
                {
                    "external".to_string()
                } else if handler.risk_high() {
                    "high_risk".to_string()
                } else {
                    format!("tool_kind:{}", classification.kind.as_str())
                };
                let (reason, domain, description) = match &approval_policy {
                    Some(request) => {
                        let description =
                            if request.reason == "network_domain" && !request.domain.is_empty() {
                                format!("allow domain {} — {}", request.domain, slot.describe)
                            } else if request.reason == "network" {
                                format!(
                                    "full outbound network (deny mode escape) — {}",
                                    slot.describe
                                )
                            } else {
                                slot.describe.clone()
                            };
                        (request.reason.clone(), request.domain.clone(), description)
                    }
                    None => (default_reason, String::new(), slot.describe.clone()),
                };
                let grant_key = session_grant_key(&reason, &domain, &call.name);
                let session_approved = grant_key
                    .as_ref()
                    .is_some_and(|key| config.session_grants.contains(&context.session_id, key));
                let mut approved_scope = if session_approved {
                    "session".into()
                } else {
                    String::new()
                };
                let mut approved_via_gate = session_approved;
                let non_auto_reason = matches!(
                    reason.as_str(),
                    "dangerous_command" | "unsandboxed" | "desktop_control" | "desktop_sandbox"
                );
                // Permission mode=auto allows ordinary in-sandbox risk, but
                // external/network and explicit always-ask reasons still wait.
                let mode_auto_allows = config.permission_mode == "auto"
                    && !non_auto_reason
                    && !matches!(reason.as_str(), "external" | "network" | "network_domain");
                let skipped_approval = ((!config.interactive_permissions || config.auto_approve)
                    && !non_auto_reason)
                    || mode_auto_allows;
                if config.interactive_permissions
                    && !skipped_approval
                    && approval_required
                    && !approved_via_gate
                {
                    if let Some(approval) = &self.approval {
                        let scope_options = if grant_key.is_some() {
                            vec!["once", "session"]
                        } else {
                            vec!["once"]
                        };
                        let gate = json!({"callId":call.id,"tool":call.name,"arguments":call.arguments,"description":description,"reason":reason,"domain":domain,"scopeOptions":scope_options});
                        if let Some(decision) = self.log.gate(
                            slot.ordinal,
                            "approval",
                            gate,
                            config.approval_timeout,
                        )? {
                            if decision["approved"] != true {
                                slot.finish_error("approval rejected".into(),"Approval rejected or expired. Do not repeat the same operation.".into());
                                slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                                continue;
                            }
                            approved_via_gate = true;
                            approved_scope =
                                decision["scope"].as_str().unwrap_or("once").to_string();
                            if approved_scope == "session" {
                                if let Some(key) = grant_key {
                                    config.session_grants.grant(&context.session_id, key);
                                }
                            }
                        } else {
                            let id = match approval.create_approval(&call.name, &description).await
                            {
                                Ok(id) => id,
                                Err(error) => {
                                    slot.content = format!(
                                        "approval could not be persisted: {error}{TOOL_ERROR_HINT}"
                                    );
                                    slot.err_label = "approval persist failed".into();
                                    slot.done = true;
                                    slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                                    continue;
                                }
                            };
                            let mut payload = json!({
                                "approvalId": id,
                                "callId": call.id,
                                "tool": call.name,
                                "description": description,
                                "reason": reason,
                                "scopeOptions": scope_options,
                            });
                            if !domain.is_empty() {
                                payload["domain"] = json!(domain);
                            }
                            if let Err(error) = self.stream.publish_checked(
                                &context.session_id,
                                &context.turn_id,
                                "permission.ask",
                                payload,
                            ) {
                                approval.abandon_approval(&id);
                                slot.content = format!(
                                "permission ask could not be persisted: {error}{TOOL_ERROR_HINT}"
                            );
                                slot.err_label = "approval event persist failed".into();
                                slot.done = true;
                                slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                                continue;
                            }
                            let wait = approval.wait_approval_outcome(&id, cancellation.clone());
                            let waited = match config.approval_timeout {
                                Some(limit) => tokio::time::timeout(limit, wait).await.ok(),
                                None => Some(wait.await),
                            };
                            match waited {
                                None => {
                                    approval.abandon_approval(&id);
                                    self.stream.publish(
                                    &context.session_id,
                                    &context.turn_id,
                                    "permission.decided",
                                    json!({"approvalId":id,"approved":false,"scope":"once","reason":"timeout"}),
                                );
                                    slot.content =
                                    "Approval timed out without a decision; the tool was not run."
                                        .into();
                                    slot.content.push_str(TOOL_ERROR_HINT);
                                    slot.err_label = "approval timeout".into();
                                    slot.done = true;
                                    slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                                    continue;
                                }
                                Some(Ok(outcome)) if outcome.approved => {
                                    approved_via_gate = true;
                                    approved_scope = if outcome.scope.is_empty() {
                                        "once".into()
                                    } else {
                                        outcome.scope
                                    };
                                    if approved_scope == "session" {
                                        if let Some(key) = grant_key {
                                            config.session_grants.grant(&context.session_id, key);
                                        }
                                    }
                                }
                                Some(Ok(_)) => {
                                    slot.content = "User rejected this tool call. Do not retry the same command; choose a safer alternative or ask the user.".into();
                                    slot.content.push_str(TOOL_ERROR_HINT);
                                    slot.err_label = "approval rejected".into();
                                    slot.done = true;
                                    slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                                    continue;
                                }
                                Some(Err(error)) => {
                                    if cancellation.is_cancelled()
                                        || matches!(error, RunError::Cancelled)
                                    {
                                        approval.abandon_approval(&id);
                                        slot.content = "cancelled".into();
                                        slot.err_label = "cancelled".into();
                                        slot.done = true;
                                        slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                                        return Err(self
                                            .abort_batch(
                                                context,
                                                &all_calls,
                                                slots,
                                                RunError::Cancelled,
                                            )
                                            .await);
                                    }
                                    approval.abandon_approval(&id);
                                    slot.content =
                                        format!("approval wait failed: {error}{TOOL_ERROR_HINT}");
                                    slot.err_label = "approval wait failed".into();
                                    slot.done = true;
                                    slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                                    continue;
                                }
                            }
                        }
                    } else {
                        slot.content =
                            "permission ask required but approval gate unavailable".into();
                        slot.content.push_str(TOOL_ERROR_HINT);
                        slot.err_label = "approval unavailable".into();
                        slot.done = true;
                        slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                        continue;
                    }
                } else if !approved_via_gate
                    && approval_required
                    && (skipped_approval || (!config.interactive_permissions && non_auto_reason))
                {
                    approved_via_gate = true;
                    approved_scope = "once".into();
                }
                if approved_via_gate {
                    if let Some(request) = &approval_policy {
                        if request.reason == "network" {
                            slot.network_approved = true;
                        } else if request.reason == "network_domain" && !request.domain.is_empty() {
                            slot.approved_domain = request.domain.clone();
                        }
                        slot.approval_scope = if approved_scope.is_empty() {
                            "once".into()
                        } else {
                            approved_scope
                        };
                    }
                }
                if call.name == "ask_user"
                    && call.arguments["question"]
                        .as_str()
                        .is_some_and(|q| !q.is_empty())
                {
                    let input = &call.arguments;
                    let mut payload = json!({"callId":call.id,"question":input["question"],"arguments":input,"description":slot.describe});
                    for (src, dst) in [
                        ("options", "options"),
                        ("defaultOption", "defaultOption"),
                        ("form_fields", "formFields"),
                    ] {
                        if let Some(value) = input.get(src) {
                            payload[dst] = value.clone();
                        }
                    }
                    if let Some(decision) = self.log.gate(slot.ordinal, "input", payload, None)? {
                        slot.set_result(ToolResult {
                            content: decision["answer"].as_str().unwrap_or_default().into(),
                            ..Default::default()
                        });
                        slot.exec = false;
                        slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
                        continue;
                    }
                }
                slot.args = call.arguments.clone();
                slot.exec = true;
            } else {
                slot.content = format!("unknown tool: {}{}", call.name, TOOL_ERROR_HINT);
                slot.done = true;
            }
            slots.push(Arc::new(tokio::sync::Mutex::new(slot)));
        }

        let mut interactive = Vec::new();
        let mut parallel = Vec::new();
        for slot in &slots {
            let guard = slot.lock().await;
            if !guard.exec {
                continue;
            }
            let is_interaction = guard.handler.as_ref().is_some_and(|handler| {
                handler.classification().kind == agent_core::ToolKind::Interaction
            });
            drop(guard);
            if is_interaction {
                interactive.push(slot.clone());
            } else {
                parallel.push(slot.clone());
            }
        }
        for slot in &interactive {
            let started = self.publish_tool_start(context, slot).await;
            let outcome = match started {
                Ok(()) => {
                    self.execute_tool_slot(context, config, slot, cancellation.clone())
                        .await
                }
                Err(error) => Err(error),
            };
            if let Err(error) = outcome {
                return Err(self.abort_batch(context, &all_calls, slots, error).await);
            }
        }
        for slot in &parallel {
            if let Err(error) = self.publish_tool_start(context, slot).await {
                return Err(self.abort_batch(context, &all_calls, slots, error).await);
            }
        }
        // Stop admitting new calls after a journal failure. Already started calls
        // must still get a chance to persist their receipts.
        let failed = std::sync::atomic::AtomicBool::new(false);
        let executions: Vec<_> = parallel
            .iter()
            .map(|slot| async {
                use std::sync::atomic::Ordering;
                if failed.load(Ordering::Relaxed) {
                    return Err(RunError::Cancelled);
                }
                let result = self
                    .execute_tool_slot(context, config, slot, cancellation.clone())
                    .await;
                if matches!(result, Err(RunError::Persistence(_))) {
                    failed.store(true, Ordering::Relaxed);
                }
                result
            })
            .collect();
        let results = futures::future::join_all(executions).await;
        if let Some(error) = results.iter().find_map(|r| match r {
            Err(RunError::Persistence(msg)) => Some(msg.clone()),
            _ => None,
        }) {
            return Err(RunError::Persistence(error));
        }
        let cancelled = results
            .iter()
            .any(|result| matches!(result, Err(RunError::Cancelled)));
        if cancellation.is_cancelled() || cancelled {
            return Err(self
                .abort_batch(context, &all_calls, slots, RunError::Cancelled)
                .await);
        }
        let mut messages = self.commit_tool_results(context, slots).await?;
        if config.compaction_enabled {
            limit_batch(&mut messages, config, &context.profile);
        }
        Ok((messages, doom_summary))
    }

    async fn execute_tool_slot(
        &self,
        context: &TurnContext,
        config: &RunConfig,
        slot: &Arc<tokio::sync::Mutex<ToolSlot>>,
        cancellation: CancellationToken,
    ) -> Result<(), RunError> {
        let mut slot = slot.lock().await;
        let Some(handler) = slot.handler.clone() else {
            let content = format!("unknown tool: {}{}", slot.call.name, TOOL_ERROR_HINT);
            slot.finish_error("unknown tool".into(), content);
            return Ok(());
        };
        let mut tool_context = context.tool_context.clone();
        tool_context.call_id = slot.call.id.clone();
        tool_context.call_slot = slot.ordinal;
        tool_context.network_approved = slot.network_approved;
        tool_context.approved_domain = slot.approved_domain.clone();
        tool_context.approval_scope = slot.approval_scope.clone();
        let waits_on_person = handler.classification().kind == agent_core::ToolKind::Interaction;
        let timeout = handler.timeout().or(if waits_on_person {
            None
        } else {
            config.tool_timeout
        });
        let tool_cancellation = cancellation.child_token();
        let started = std::time::Instant::now();
        let span = tracing::info_span!(
            "tool",
            turn_id = %context.turn_id,
            call_id = %slot.call.id,
            tool = %slot.call.name
        );
        if cancellation.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        self.log.intent(slot.ordinal, &slot.call)?;
        let execution = std::panic::AssertUnwindSafe(handler.execute(
            slot.args.clone(),
            &tool_context,
            tool_cancellation.clone(),
        ))
        .catch_unwind();
        let execution = match timeout {
            Some(limit) => match tokio::time::timeout(limit, execution).await {
                Ok(execution) => Some(execution),
                Err(_) => {
                    tool_cancellation.cancel();
                    None
                }
            },
            None => Some(execution.await),
        };
        let outcome = self.finish_tool_slot(&mut slot, execution, timeout, &cancellation);
        if outcome.is_ok() && (!waits_on_person || !slot.err_label.is_empty()) {
            self.cap_output(
                &mut slot,
                config.max_tool_output_chars,
                &context.tool_context.turn_id,
            )?;
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        span.in_scope(|| {
            tracing::debug!(duration_ms, error = %slot.err_label, "tool finished");
        });
        if slot.done && slot.err_label != "cancelled" {
            let mut data = json!({"slot":slot.ordinal,"call_id":slot.call.id,"name":slot.call.name,"output":slot.content,"error":slot.err_label});
            slot.add_refs(&mut data);
            self.log.receipt(data)?;
        }
        outcome
    }

    // Archive successes and failures before the durable receipt. The notice
    // is metadata outside the byte cap and only promises an existing object.
    fn cap_output(&self, slot: &mut ToolSlot, max: usize, turn: &str) -> Result<(), RunError> {
        if max == 0 || slot.content.len() <= max {
            return Ok(());
        }
        slot.full_output = self.log.object(slot.content.as_bytes())?;
        slot.content = limit_tool_output(&slot.content, max);
        if slot.full_output.is_some() {
            let mut args = json!({"call_id":slot.call.id,"offset":0});
            if !turn.is_empty() {
                args["turn_id"] = json!(turn);
            }
            slot.content
                .push_str(&format!("\n[Recall via recall_tool_result {args}]"));
        }
        if slot.err_label.is_empty() {
            slot.result.content.clone_from(&slot.content);
        }
        Ok(())
    }

    fn finish_tool_slot(
        &self,
        slot: &mut ToolSlot,
        execution: Option<std::thread::Result<Result<ToolResult, RunError>>>,
        timeout: Option<Duration>,
        cancellation: &CancellationToken,
    ) -> Result<(), RunError> {
        let Some(execution) = execution else {
            let text = format!("tool timed out after {:?}", timeout.unwrap_or_default());
            slot.finish_error("timeout".into(), format!("{text}{TOOL_ERROR_HINT}"));
            return Ok(());
        };
        let result = match execution {
            Ok(result) => result,
            Err(panic) => {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|value| value.to_string()))
                    .unwrap_or_else(|| "unknown panic".into());
                slot.finish_error(
                    format!("panic: {message}"),
                    format!("tool panicked: {message}{TOOL_ERROR_HINT}"),
                );
                return Ok(());
            }
        };
        match result {
            Ok(result) => {
                let media: Vec<_> = result
                    .parts
                    .iter()
                    .filter(|part| matches!(part, ContentPart::Image { .. }))
                    .collect();
                if !media.is_empty() {
                    slot.media = self.log.object(
                        &serde_json::to_vec(&media)
                            .map_err(|e| RunError::Persistence(e.to_string()))?,
                    )?;
                }
                slot.set_result(result);
                Ok(())
            }
            Err(error) if matches!(error, RunError::Cancelled) || cancellation.is_cancelled() => {
                slot.finish_error("cancelled".into(), format!("cancelled{TOOL_ERROR_HINT}"));
                Err(RunError::Cancelled)
            }
            Err(error) => {
                let text = error.to_string();
                slot.finish_error(text.clone(), format!("{text}{TOOL_ERROR_HINT}"));
                Ok(())
            }
        }
    }

    async fn publish_tool_start(
        &self,
        context: &TurnContext,
        slot: &Arc<tokio::sync::Mutex<ToolSlot>>,
    ) -> Result<(), RunError> {
        let slot = slot.lock().await;
        for (typ, status) in [("tool.pending", "pending"), ("tool.running", "running")] {
            let mut payload = json!({"callId":slot.call.id,"name":slot.call.name,"status":status});
            if !slot.describe.is_empty() {
                payload["description"] = json!(slot.describe);
            }
            if slot
                .call
                .arguments
                .as_object()
                .is_some_and(|arguments| !arguments.is_empty())
            {
                payload["input"] = slot.call.arguments.clone();
            }
            self.stream
                .publish(&context.session_id, &context.turn_id, typ, payload);
        }
        if slot.handler.as_ref().is_some_and(|handler| {
            handler.classification().kind == agent_core::ToolKind::Interaction
        }) {
            let input = &slot.call.arguments;
            let mut payload = json!({
                "askId":slot.call.id,
                "callId":slot.call.id,
                "question":input.get("question").cloned().unwrap_or_else(|| json!("")),
            });
            if let Some(options) = input.get("options") {
                payload["options"] = options.clone();
            }
            if let Some(default_option) = input.get("defaultOption") {
                payload["defaultOption"] = default_option.clone();
            }
            if let Some(fields) = input.get("form_fields") {
                payload["formFields"] = fields.clone();
            }
            self.stream
                .interaction_pending(&context.session_id, &context.turn_id, payload)?;
        }
        Ok(())
    }

    async fn commit_tool_results(
        &self,
        context: &TurnContext,
        slots: Vec<Arc<tokio::sync::Mutex<ToolSlot>>>,
    ) -> Result<Vec<Message>, RunError> {
        let mut messages = vec![];
        for slot in slots {
            let slot = slot.lock().await;
            if !slot.done {
                continue;
            }
            if !slot.err_label.is_empty() {
                let mut payload =
                    json!({"callId":slot.call.id,"name":slot.call.name,"status":"error"});
                if !slot.describe.is_empty() {
                    payload["description"] = json!(slot.describe);
                }
                if !slot.err_label.is_empty() {
                    payload["error"] = json!(slot.err_label);
                }
                self.stream
                    .publish(&context.session_id, &context.turn_id, "tool.error", payload);
            } else if (slot.exec || slot.call.name == "ask_user") && !slot.doom {
                let mut payload = json!({
                    "callId":slot.call.id,"name":slot.call.name,"status":"completed",
                });
                if !slot.describe.is_empty() {
                    payload["description"] = json!(slot.describe);
                }
                if !slot.content.is_empty() {
                    payload["output"] = json!(slot.content);
                }
                self.stream.publish(
                    &context.session_id,
                    &context.turn_id,
                    "tool.completed",
                    payload,
                );
                if let Some(observer) = &self.observer {
                    let mut tool_context = context.tool_context.clone();
                    tool_context.call_id = slot.call.id.clone();
                    observer.observe(
                        &tool_context,
                        &slot.call.name,
                        &slot.call.arguments,
                        &slot.result,
                    );
                }
            } else if !slot.doom {
                let mut payload =
                    json!({"callId":slot.call.id,"name":slot.call.name,"status":"error"});
                if !slot.describe.is_empty() {
                    payload["description"] = json!(slot.describe);
                }
                let error = truncate(&slot.content, 200);
                if !error.is_empty() {
                    payload["error"] = json!(error);
                }
                self.stream
                    .publish(&context.session_id, &context.turn_id, "tool.error", payload);
            }
            let mut message = tool_result_message(
                &slot.call.id,
                &slot.call.name,
                &slot.content,
                &slot.result.parts,
            );
            message.name = Some(slot.call.name.clone());
            let mut data =
                json!({"call_id":slot.call.id,"name":slot.call.name,"output":slot.content});
            slot.add_refs(&mut data);
            let presentation = if !slot.err_label.is_empty() {
                json!({"description":slot.describe,"status":"error","error":slot.err_label})
            } else if (slot.exec || slot.call.name == "ask_user") && !slot.doom {
                json!({"description":slot.describe,"status":"completed"})
            } else {
                json!({"description":slot.describe,"status":"error","error":truncate(&slot.content, 200)})
            };
            self.log.append_result(slot.ordinal, data, presentation)?;
            messages.push(message);
        }
        Ok(messages)
    }

    /// Commits whatever finished, then closes every remaining call so the
    /// model history never keeps an unpaired assistant(tool_calls).
    async fn abort_batch(
        &self,
        context: &TurnContext,
        calls: &[ToolCall],
        slots: Vec<Arc<tokio::sync::Mutex<ToolSlot>>>,
        error: RunError,
    ) -> RunError {
        if matches!(error, RunError::Persistence(_)) {
            return error;
        }
        let committed = match self.commit_tool_results(context, slots).await {
            Ok(committed) => committed,
            Err(persist) => return persist,
        };
        match self.close_unfinished_with_messages(context, calls, &committed) {
            Ok(_) => error,
            Err(persist) => persist,
        }
    }

    fn close_unfinished_with_messages(
        &self,
        context: &TurnContext,
        calls: &[ToolCall],
        completed: &[Message],
    ) -> Result<Vec<Message>, RunError> {
        let mut done: BTreeMap<String, usize> = BTreeMap::new();
        for call_id in completed
            .iter()
            .filter_map(|message| message.tool_call_id.as_deref())
        {
            *done.entry(call_id.to_owned()).or_default() += 1;
        }
        self.close_missing_tool_calls(context, calls, &mut done)
    }

    fn close_missing_tool_calls(
        &self,
        context: &TurnContext,
        calls: &[ToolCall],
        done: &mut BTreeMap<String, usize>,
    ) -> Result<Vec<Message>, RunError> {
        let mut messages = vec![];
        for call in calls {
            if let Some(remaining) = done.get_mut(&call.id) {
                if *remaining > 0 {
                    *remaining -= 1;
                    continue;
                }
            }
            let describe = self
                .registry
                .get(&call.name)
                .map(|handler| handler.describe(&call.arguments))
                .unwrap_or_else(|| call.name.clone());
            self.stream.publish(&context.session_id, &context.turn_id, "tool.error", json!({
                "callId":call.id,"name":call.name,"description":describe,"status":"error","error":"cancelled",
            }));
            let mut message = Message::tool(&call.id, "cancelled");
            message.name = Some(call.name.clone());
            self.log.append_visible(
                "tool_result",
                json!({"call_id":call.id,"name":call.name,"output":"cancelled"}),
                Some(json!({"description":describe,"status":"error","error":"cancelled"})),
            )?;
            messages.push(message);
        }
        Ok(messages)
    }
}

#[derive(Debug, Default)]
struct DoomState {
    last_key: String,
    streak: usize,
    patterns: Vec<String>,
}
impl DoomState {
    /// The description alone is lossy (truncated, and often just the target
    /// path), so the full argument set is part of the key: editing one file
    /// with different content is progress, not a loop.
    fn track(&mut self, tool: &str, describe: &str, arguments: &Value, threshold: usize) -> bool {
        use std::hash::{Hash, Hasher};
        let description = if describe.len() > 200 {
            &describe[..truncate_utf8(describe, 200)]
        } else {
            describe
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        tool_input_key(arguments).hash(&mut hasher);
        let key = format!("{tool}\0{description}\0{:016x}", hasher.finish());
        if self.last_key == key {
            self.streak += 1;
        } else {
            self.last_key = key.clone();
            self.streak = 1;
        }
        self.patterns.push(key);
        if self.patterns.len() > 8 {
            self.patterns.remove(0);
        }
        self.streak >= threshold || alternating_loop(&self.patterns, threshold)
    }
}
fn alternating_loop(patterns: &[String], threshold: usize) -> bool {
    if threshold < 2 || patterns.len() < threshold * 2 {
        return false;
    }
    let a = &patterns[patterns.len() - 1];
    let b = &patterns[patterns.len() - 2];
    if a == b {
        return false;
    }
    let mut count = 0;
    for (offset, value) in patterns.iter().rev().enumerate() {
        let expected = if offset % 2 == 0 { a } else { b };
        if value != expected {
            break;
        }
        count += 1;
    }
    count >= (threshold * 2).max(8)
}

struct ToolSlot {
    ordinal: usize,
    full_output: Option<String>,
    media: Option<String>,
    call: ToolCall,
    handler: Option<Arc<dyn ToolHandler>>,
    describe: String,
    args: Value,
    network_approved: bool,
    approved_domain: String,
    approval_scope: String,
    exec: bool,
    content: String,
    err_label: String,
    result: ToolResult,
    done: bool,
    doom: bool,
}
impl ToolSlot {
    fn new(call: ToolCall) -> Self {
        Self {
            ordinal: 0,
            full_output: None,
            media: None,
            describe: call.name.clone(),
            call,
            handler: None,
            args: Value::Null,
            network_approved: false,
            approved_domain: String::new(),
            approval_scope: String::new(),
            exec: false,
            content: String::new(),
            err_label: String::new(),
            result: ToolResult::default(),
            done: false,
            doom: false,
        }
    }
    fn add_refs(&self, data: &mut Value) {
        if let Some(id) = &self.full_output {
            data["outputRef"] = json!(id);
        }
        if let Some(id) = &self.media {
            data["mediaRef"] = json!(id);
        }
    }
    fn set_result(&mut self, result: ToolResult) {
        self.content = result.content.clone();
        self.result = result;
        self.done = true;
    }
    fn finish_error(&mut self, label: String, content: String) {
        self.err_label = label;
        self.content = content;
        self.done = true;
    }
}

fn append_call_time_context(
    mut messages: Vec<Message>,
    context: &str,
    plan_mode: bool,
) -> Vec<Message> {
    let mut content = context.to_string();
    if plan_mode {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(crate::prompt::PLAN_MODE_PROMPT);
    }
    if !content.is_empty() {
        let wrapped = if context.is_empty() {
            content
        } else {
            format!(
                "<turn-context>\n{context}\n</turn-context>{}",
                &content[context.len()..]
            )
        };
        // Keep call-time environment in the same user message as the current
        // goal. A separate trailing user message makes some models treat the
        // environment as the newest instruction and ignore the actual goal.
        if let Some(index) = messages
            .iter()
            .rposition(|message| message.role == Role::User)
        {
            messages[index]
                .content
                .insert(0, ContentPart::text(format!("{wrapped}\n\n")));
        } else {
            messages.push(Message::user(wrapped));
        }
    }
    messages
}
pub fn user_message_with_attachments(
    content: &str,
    attachments: &[agent_core::AgentAttachment],
) -> Message {
    let mut parts = text_parts(content);
    parts.extend(attachments.iter().map(|attachment| ContentPart::Image {
        image: model_types::ImageSource::Base64 {
            media_type: attachment.mime_type.clone(),
            data: attachment.data.clone(),
        },
    }));
    Message::new(Role::User, parts)
}
fn text_parts(text: &str) -> Vec<ContentPart> {
    if text.is_empty() {
        vec![]
    } else {
        vec![ContentPart::text(text)]
    }
}
fn nonempty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.into())
    }
}
fn assistant_log(message: &Message) -> Value {
    let mut data = json!({});
    if !message.text_content().is_empty() {
        data["content"] = json!(message.text_content());
    }
    if let Some(reasoning) = &message.reasoning {
        if let Some(text) = reasoning.text.as_ref().filter(|text| !text.is_empty()) {
            data["reasoning_content"] = json!(text);
        }
        if let Some(signature) = reasoning
            .signature
            .as_ref()
            .filter(|value| !value.is_empty())
        {
            data["reasoning_signature"] = json!(signature);
        }
        if let Some(redacted) = reasoning
            .redacted
            .as_ref()
            .filter(|value| !value.is_empty())
        {
            data["reasoning_redacted"] = json!(redacted);
        }
    }
    if !message.tool_calls.is_empty() {
        data["tool_calls"] = Value::Array(
            message
                .tool_calls
                .iter()
                .map(|call| json!({"id":call.id,"name":call.name,"arguments":call.arguments}))
                .collect(),
        );
    }
    data
}
fn report_json(report: &RunReport) -> Value {
    let confidence = if report.confidence.fract() == 0.0 {
        json!(report.confidence as i64)
    } else {
        json!(report.confidence)
    };
    let mut value = json!({"status":report.status,"summary":report.summary,"confidence":confidence,"stepsUsed":report.steps_used});
    if report.max_prompt_tokens > 0 {
        value["maxPromptTokens"] = json!(report.max_prompt_tokens);
    }
    value
}
fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.into()
    } else {
        format!("{}...", &text[..truncate_utf8(text, max)])
    }
}

fn tool_result_message(call_id: &str, name: &str, content: &str, parts: &[ContentPart]) -> Message {
    let mut content_parts = Vec::new();
    if !content.is_empty() {
        content_parts.push(ContentPart::text(content));
    }
    for part in parts {
        if let ContentPart::Image { image } = part {
            let keep = match image {
                model_types::ImageSource::Base64 { data, .. } => !data.is_empty(),
                model_types::ImageSource::Url { url } => !url.is_empty(),
            };
            if keep {
                content_parts.push(part.clone());
            }
        }
    }
    let mut message = Message::new(Role::Tool, content_parts);
    message.tool_call_id = Some(call_id.into());
    message.name = Some(name.into());
    message
}

fn user_message_attachments(message: &Message) -> Vec<Value> {
    let mut out = vec![];
    for part in &message.content {
        if let ContentPart::Image {
            image: model_types::ImageSource::Base64 { media_type, data },
        } = part
        {
            if data.is_empty() {
                continue;
            }
            let mime = if media_type.is_empty() {
                "image/png"
            } else {
                media_type.as_str()
            };
            let mut item = serde_json::Map::new();
            item.insert("type".into(), json!("image"));
            if !mime.is_empty() {
                item.insert("mimeType".into(), json!(mime));
            }
            item.insert(
                "dataUrl".into(),
                json!(format!("data:{mime};base64,{data}")),
            );
            out.push(Value::Object(item));
        }
    }
    out
}
fn limit_tool_output(content: &str, max: usize) -> String {
    if max == 0 || content.len() <= max {
        return content.into();
    }
    let cut = truncate_utf8(content, max);
    format!(
        "{}\n...[truncated, {} total bytes]",
        &content[..cut],
        content.len()
    )
}
fn truncate_utf8(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return text.len();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

/// Include call-time instructions, schema and output reservation. Only
/// reduce the projected request, never the persisted conversation.
fn fit_request(
    request: &mut ChatRequest,
    config: &RunConfig,
    profile: &ModelProfile,
    schema: u64,
) -> Result<u64, RunError> {
    let (window, max_output) = model_context_limits(config, profile);
    let reserved = request.max_tokens.unwrap_or(max_output);
    let mut projected = estimate_turn_tokens(&request.messages).saturating_add(schema);
    if !config.compaction_enabled || window == 0 {
        return Ok(projected);
    }
    let available = window.saturating_sub(reserved);
    if projected <= available {
        return Ok(projected);
    }
    let mut messages = std::mem::take(&mut request.messages);
    // The final reminder is synthetic and must not displace the actual goal.
    let reminder = if messages
        .last()
        .is_some_and(|m| m.role == Role::User && m.text_content().ends_with(MAX_STEPS_PROMPT))
    {
        messages.pop()
    } else {
        None
    };
    let extra = schema
        + reminder
            .as_ref()
            .map_or(0, |m| estimate_turn_tokens(std::slice::from_ref(m)));
    let budget = available.saturating_sub(extra);
    messages = snip_head(messages, budget, config.keep_recent_tool_steps);
    messages.extend(reminder);
    projected = estimate_turn_tokens(&messages).saturating_add(schema);
    if projected > available {
        return Err(RunError::Llm(format!("protected context needs approximately {projected} input tokens, only {available} available after output reservation")));
    }
    request.messages = messages;
    Ok(projected)
}

fn limit_batch(messages: &mut [Message], config: &RunConfig, profile: &ModelProfile) {
    let (window, out) = model_context_limits(config, profile);
    let budget = (window.saturating_sub(out) * 12 / 100).min(24000);
    if budget > 0 && estimate_turn_tokens(messages) > budget {
        let share = (budget as usize * 4) / messages.len().max(1);
        for message in messages {
            if message.name.as_deref() == Some("ask_user") {
                continue;
            }
            let id = message.tool_call_id.as_deref().unwrap_or_default();
            let hint = recall_hint(id);
            let content = message.text_content();
            if content.len() > share {
                let cut = truncate_utf8(&content, share.saturating_sub(hint.len() + 32));
                set_message_text(
                    message,
                    &format!("{}...[batch truncated]{hint}", &content[..cut]),
                );
            }
        }
    }
}

fn cap_replayed_batches(messages: &mut [Message], config: &RunConfig, profile: &ModelProfile) {
    for batch in messages
        .split_mut(|m| m.role != Role::Tool)
        .filter(|b| !b.is_empty())
    {
        limit_batch(batch, config, profile);
    }
}

fn publish_context_trim(
    stream: &dyn EventSink,
    context: &TurnContext,
    before: &[Message],
    after: &[Message],
    reason: &str,
    overhead: u64,
) -> Result<(), RunError> {
    if before == after {
        return Ok(());
    }
    let tokens_before = estimate_turn_tokens(before).saturating_add(overhead);
    let tokens_after = estimate_turn_tokens(after).saturating_add(overhead);
    stream.publish_checked(
        &context.session_id,
        &context.turn_id,
        "context.trimmed",
        json!({
            "status":"succeeded",
            "trigger":"automatic",
            "operation":"light_trim",
            "reason":reason,
            "messagesBefore":before.len(),
            "messagesAfter":after.len(),
            "messagesRemoved":before.len().saturating_sub(after.len()),
            "tokensBefore":tokens_before,
            "tokensAfter":tokens_after,
            "tokensFreed":tokens_before.saturating_sub(tokens_after),
        }),
    )
}

fn compact_messages(
    mut messages: Vec<Message>,
    config: &RunConfig,
    last_actual: u64,
    est_sent: u64,
    profile: &ModelProfile,
    overhead: u64,
) -> Vec<Message> {
    if messages.len() <= 1 {
        return messages;
    }
    messages = keep_complete_tool_pairs(messages);
    let high = high_water_tokens(config, profile);
    if high == 0 {
        return messages;
    }
    let (window, out) = model_context_limits(config, profile);
    let available = window.saturating_sub(out);
    if context_pressure(&messages, last_actual, est_sent, overhead)
        <= high.min(available * 70 / 100)
    {
        return messages;
    }
    let budget = light_target(config, available, overhead);
    shrink_messages(messages, config, budget, false, available)
}

fn context_pressure(messages: &[Message], last_actual: u64, est_sent: u64, overhead: u64) -> u64 {
    let estimated = estimate_turn_tokens(messages);
    let actual = if estimated >= est_sent {
        last_actual.saturating_add(estimated - est_sent)
    } else {
        last_actual.saturating_sub(est_sent - estimated)
    };
    estimated.saturating_add(overhead).max(actual)
}

fn light_target(config: &RunConfig, available: u64, overhead: u64) -> u64 {
    let low = config.compaction_low_water_ratio;
    let ratio = if low > 0. && low < config.compaction_trigger_ratio {
        low
    } else {
        0.50_f64.min(config.compaction_trigger_ratio * 0.75)
    };
    ((available as f64 * ratio) as u64).saturating_sub(overhead)
}

// A provider rejection overrides local estimates. Force a strictly smaller retry.
fn force_compact_messages(messages: Vec<Message>, config: &RunConfig) -> Vec<Message> {
    let budget = estimate_turn_tokens(&messages) / 2;
    shrink_messages(
        keep_complete_tool_pairs(messages),
        config,
        budget,
        true,
        budget * 2,
    )
}

fn shrink_messages(
    mut messages: Vec<Message>,
    config: &RunConfig,
    budget: u64,
    emergency: bool,
    available: u64,
) -> Vec<Message> {
    let mut protected = recent_tool_positions(&messages, config.keep_recent_tool_steps);
    let mut remaining = available / 5;
    for i in protected.clone().into_iter().rev() {
        let size = estimate_turn_tokens(&messages[i..=i]);
        if size > remaining {
            protected.remove(&i);
        } else {
            remaining -= size;
        }
    }
    messages = dedup_tool_results(messages, &protected);
    messages = prune_tool_results(messages, config.tool_truncate_chars, &protected);
    let mut total = estimate_turn_tokens(&messages);
    let newest = messages
        .iter()
        .rposition(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
        .unwrap_or(0);
    // Reduce older tool observations only. Keep the active batch's images and
    // all user attachments intact. Reopening the journal restores the media.
    for (i, m) in messages.iter_mut().enumerate() {
        if total <= budget {
            break;
        }
        if i >= newest
            || protected.contains(&i)
            || m.role != Role::Tool
            || m.name.as_deref() == Some("ask_user")
        {
            continue;
        }
        let before = estimate_turn_tokens(std::slice::from_ref(m));
        let old = m.content.len();
        m.content
            .retain(|p| !matches!(p, ContentPart::Image { .. }));
        if old != m.content.len() {
            m.content.push(ContentPart::text(
                "[Earlier image omitted. Re-read the source if needed.]",
            ));
        }
        if before > 256 {
            let hint = recall_hint(m.tool_call_id.as_deref().unwrap_or_default());
            let content = m.text_content();
            if content.len() > 1024 && old == m.content.len() {
                let cut = truncate_utf8(&content, 768);
                set_message_text(
                    m,
                    &format!("{}...[older output shortened]{hint}", &content[..cut]),
                );
            }
        }
        total = total.saturating_sub(before) + estimate_turn_tokens(std::slice::from_ref(m));
    }
    if total > budget {
        messages = preview_file_mutations(messages, false);
        total = estimate_turn_tokens(&messages);
        if total > budget {
            messages = preview_file_mutations(messages, true);
            total = estimate_turn_tokens(&messages);
        }
    }
    if !emergency || total <= budget {
        return messages;
    }
    snip_head(messages, budget, config.keep_recent_tool_steps)
}

/// Turn complete calls with large file payloads into ordinary historical text.
/// Prefer the older batches before projecting the latest completed batch.
fn preview_file_mutations(messages: Vec<Message>, include_latest: bool) -> Vec<Message> {
    let newest = messages
        .iter()
        .rposition(|m| m.role == Role::User || !m.tool_calls.is_empty());
    let mut projected = Vec::with_capacity(messages.len());
    let mut iter = messages.into_iter().enumerate().peekable();
    while let Some((index, mut assistant)) = iter.next() {
        if (!include_latest && newest.is_none_or(|last| index >= last))
            || assistant.entry_id == 0
            || assistant.tool_calls.is_empty()
        {
            projected.push(assistant);
            continue;
        }
        let mut retained_results = Vec::new();
        for call in std::mem::take(&mut assistant.tool_calls) {
            if !iter.peek().is_some_and(|(_, result)| {
                result.role == Role::Tool && result.tool_call_id.as_deref() == Some(&call.id)
            }) {
                assistant.tool_calls.push(call);
                continue;
            }
            let (_, result) = iter.next().expect("paired result");
            if result
                .content
                .iter()
                .all(|part| matches!(part, ContentPart::Text { .. }))
            {
                if let Some(preview) = agent_core::file_mutation_preview(
                    assistant.entry_id,
                    &call.id,
                    &call.name,
                    &call.arguments,
                ) {
                    assistant.reasoning = None;
                    assistant.content.push(ContentPart::text(format!(
                        "\n[{preview}]\nTool result: {}",
                        result.text_content()
                    )));
                    continue;
                }
            }
            assistant.tool_calls.push(call);
            retained_results.push(result);
        }
        projected.push(assistant);
        projected.extend(retained_results);
    }
    projected
}

fn model_context_limits(config: &RunConfig, profile: &ModelProfile) -> (u64, u64) {
    let window = if profile.context_window > 0 {
        profile.context_window
    } else {
        config.context_window
    };
    let max_out = if profile.max_output_tokens > 0 {
        profile.max_output_tokens
    } else {
        config.max_output_tokens
    };
    (window, max_out)
}

fn high_water_tokens(config: &RunConfig, profile: &ModelProfile) -> u64 {
    if config.compaction_trigger_ratio <= 0.0 {
        return 0;
    }
    let (window, max_out) = model_context_limits(config, profile);
    if window == 0 {
        return 0;
    }
    let usable = window.saturating_sub(max_out);
    let usable = if usable == 0 { window } else { usable };
    (usable as f64 * config.compaction_trigger_ratio) as u64
}

fn set_message_text(message: &mut Message, value: &str) {
    let images: Vec<ContentPart> = std::mem::take(&mut message.content)
        .into_iter()
        .filter(|part| !matches!(part, ContentPart::Text { .. }))
        .collect();
    let mut parts = Vec::with_capacity(images.len() + 1);
    if !value.is_empty() {
        parts.push(ContentPart::text(value));
    }
    parts.extend(images);
    message.content = parts;
}

fn recent_tool_positions(messages: &[Message], keep: usize) -> BTreeSet<usize> {
    messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| m.role == Role::Assistant && !m.tool_calls.is_empty())
        .take(keep)
        .flat_map(|(i, m)| i + 1..i + 1 + m.tool_calls.len())
        .collect()
}

fn recall_hint(id: &str) -> String {
    format!(
        "\n[Recall via recall_tool_result {}]",
        json!({"call_id":id,"offset":0})
    )
}

fn is_pinned_compaction_tool(name: &str) -> bool {
    name == "ask_user"
}

fn tool_call_names_by_id(messages: &[Message]) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for message in messages {
        if message.role == Role::Assistant {
            for call in &message.tool_calls {
                if !call.id.is_empty() && !call.name.is_empty() {
                    names.insert(call.id.clone(), call.name.clone());
                }
            }
        }
        if message.role == Role::Tool {
            if let (Some(id), Some(name)) = (&message.tool_call_id, &message.name) {
                if !id.is_empty() && !name.is_empty() {
                    names.entry(id.clone()).or_insert_with(|| name.clone());
                }
            }
        }
    }
    names
}

fn compaction_tool_name(
    messages: &[Message],
    index: usize,
    names: &BTreeMap<String, String>,
) -> String {
    let Some(message) = messages.get(index) else {
        return String::new();
    };
    if let Some(name) = &message.name {
        if !name.is_empty() {
            return name.clone();
        }
    }
    message
        .tool_call_id
        .as_ref()
        .and_then(|id| names.get(id))
        .cloned()
        .unwrap_or_default()
}

fn assistant_has_pinned_tools(message: &Message, names: &BTreeMap<String, String>) -> bool {
    for call in &message.tool_calls {
        let name = if call.name.is_empty() {
            names.get(&call.id).cloned().unwrap_or_default()
        } else {
            call.name.clone()
        };
        if is_pinned_compaction_tool(&name) {
            return true;
        }
    }
    false
}

fn tool_input_key(arguments: &Value) -> String {
    let mut key = arguments.clone();
    if let Some(obj) = key.as_object_mut() {
        obj.retain(|name, _| !name.starts_with("__"));
    }
    key.sort_all_objects();
    key.to_string()
}

/// Pair by position within the assistant block. A repeated call with a new
/// result (such as a file before/after an edit) must keep both observations.
fn dedup_tool_results(mut messages: Vec<Message>, protected: &BTreeSet<usize>) -> Vec<Message> {
    let mut seen = BTreeSet::new();
    let mut duplicate = Vec::new();
    for (i, msg) in messages.iter().enumerate().rev() {
        for (n, call) in msg.tool_calls.iter().enumerate() {
            let idx = i + 1 + n;
            let Some(result) = messages.get(idx) else {
                continue;
            };
            if result.role != Role::Tool
                || result.tool_call_id.as_deref() != Some(&call.id)
                || is_pinned_compaction_tool(&call.name)
                || result
                    .content
                    .iter()
                    .any(|p| !matches!(p, ContentPart::Text { .. }))
            {
                continue;
            }
            let text = result.text_content();
            if text.len() > 96
                && !seen.insert((call.name.clone(), call.arguments.to_string(), text))
                && !protected.contains(&idx)
            {
                duplicate.push((idx, call.name.clone()));
            }
        }
    }
    for (idx, name) in duplicate {
        let hint = recall_hint(messages[idx].tool_call_id.as_deref().unwrap_or_default());
        set_message_text(
            &mut messages[idx],
            &format!("[dedup] {name}: identical output retained in later call{hint}"),
        );
    }
    messages
}

const TOOL_RESULT_PRUNE_MARKER: &str = "\n\n[... tool result middle pruned ...]\n\n";

fn is_read_skill_pruned(content: &str) -> bool {
    content.starts_with(READ_SKILL_PRUNE_MARKER)
}

fn is_tool_result_pruned(content: &str) -> bool {
    content.contains(TOOL_RESULT_PRUNE_MARKER) || is_read_skill_pruned(content)
}

fn tool_result_prune_head_tail(threshold: usize) -> (usize, usize) {
    let marker_len = TOOL_RESULT_PRUNE_MARKER.len();
    if threshold <= marker_len {
        return (threshold / 2, 0);
    }
    let budget = threshold - marker_len;
    if budget < 64 {
        return (threshold / 2, 0);
    }
    let mut head = budget * 3 / 4;
    let mut tail = budget / 8;
    if head + tail > budget {
        tail = budget - head;
    }
    if head == 0 {
        head = 0;
    }
    (head, tail)
}

fn prune_tool_result_content(content: &str, mut threshold: usize) -> String {
    if threshold == 0 {
        threshold = 4096;
    }
    if content.len() <= threshold || is_tool_result_pruned(content) {
        return content.into();
    }
    let (head, tail) = tool_result_prune_head_tail(threshold);
    let head_end = truncate_utf8(content, head);
    let head_part = &content[..head_end];
    if tail == 0 {
        return format!("{head_part}{TOOL_RESULT_PRUNE_MARKER}");
    }
    let mut tail_start = content.len().saturating_sub(tail);
    while tail_start > head_end
        && tail_start < content.len()
        && !content.is_char_boundary(tail_start)
    {
        tail_start += 1;
    }
    if tail_start <= head_end {
        return format!("{head_part}{TOOL_RESULT_PRUNE_MARKER}");
    }
    format!(
        "{head_part}{TOOL_RESULT_PRUNE_MARKER}{}",
        &content[tail_start..]
    )
}

fn stub_read_skill_result(content: &str) -> String {
    if is_read_skill_pruned(content) {
        content.into()
    } else {
        READ_SKILL_PRUNE_PLACEHOLDER.into()
    }
}

fn prune_tool_results(
    mut messages: Vec<Message>,
    mut threshold: usize,
    protected: &BTreeSet<usize>,
) -> Vec<Message> {
    if threshold == 0 {
        threshold = 4096;
    }
    let names = tool_call_names_by_id(&messages);
    for index in 0..messages.len() {
        if messages[index].role != Role::Tool {
            continue;
        }
        let name = compaction_tool_name(&messages, index, &names);
        if is_pinned_compaction_tool(&name) {
            continue;
        }
        if name == "read_skill" {
            let content = messages[index].text_content();
            let mut stubbed = stub_read_skill_result(&content);
            if stubbed != content {
                stubbed.push_str(&recall_hint(
                    messages[index].tool_call_id.as_deref().unwrap_or_default(),
                ));
            }
            set_message_text(&mut messages[index], &stubbed);
            continue;
        }
        if protected.contains(&index) {
            continue;
        }
        let content = messages[index].text_content();
        let mut pruned = prune_tool_result_content(&content, threshold);
        if pruned != content && !pruned.contains("[Recall via recall_tool_result") {
            pruned.push_str(&recall_hint(
                messages[index].tool_call_id.as_deref().unwrap_or_default(),
            ));
        }
        set_message_text(&mut messages[index], &pruned);
    }
    messages
}

fn keep_complete_tool_pairs(messages: Vec<Message>) -> Vec<Message> {
    let mut sites: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != Role::Assistant {
            continue;
        }
        for call in &message.tool_calls {
            if !call.id.is_empty() {
                sites.entry(call.id.clone()).or_default().push(index);
            }
        }
    }
    let mut owned: BTreeMap<usize, BTreeMap<String, VecDeque<Message>>> = BTreeMap::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != Role::Tool {
            continue;
        }
        let Some(id) = message.tool_call_id.as_deref().filter(|id| !id.is_empty()) else {
            continue;
        };
        let Some(candidates) = sites.get(id) else {
            continue;
        };
        let owner = candidates
            .partition_point(|position| *position < index)
            .checked_sub(1)
            .map(|position| candidates[position]);
        if let Some(owner) = owner {
            owned
                .entry(owner)
                .or_default()
                .entry(id.to_owned())
                .or_default()
                .push_back(message.clone());
        }
    }
    let mut out = Vec::with_capacity(messages.len());
    for (index, message) in messages.into_iter().enumerate() {
        if message.role == Role::Assistant && !message.tool_calls.is_empty() {
            let mut kept = Vec::new();
            let mut results = Vec::new();
            for call in &message.tool_calls {
                let result = owned
                    .get_mut(&index)
                    .and_then(|by_id| by_id.get_mut(&call.id))
                    .and_then(VecDeque::pop_front);
                if let Some(result) = result {
                    kept.push(call.clone());
                    results.push(result);
                }
            }
            if kept.is_empty() {
                if !message.text_content().is_empty() {
                    let mut copy = message;
                    copy.tool_calls.clear();
                    out.push(copy);
                }
                continue;
            }
            let mut copy = message;
            copy.tool_calls = kept;
            out.push(copy);
            out.extend(results);
        } else if message.role != Role::Tool {
            out.push(message);
        }
    }
    out
}

fn post_goal_retain_start(messages: &[Message], last_user: usize, keep: usize) -> usize {
    if keep == 0 {
        return messages.len();
    }
    let mut found = 0;
    for index in (last_user + 1..messages.len()).rev() {
        if messages[index].role == Role::Assistant && !messages[index].tool_calls.is_empty() {
            found += 1;
            if found >= keep {
                return index;
            }
        }
    }
    last_user + 1
}

// Keep tool batches atomic. Measure each block once and drain in a single pass.
fn snip_head(messages: Vec<Message>, budget: u64, keep: usize) -> Vec<Message> {
    let mut total = estimate_turn_tokens(&messages);
    if total <= budget {
        return messages;
    }
    let goal = messages
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(messages.len());
    let retain = if goal < messages.len() {
        post_goal_retain_start(&messages, goal, keep)
    } else {
        messages.len()
    };
    let names = tool_call_names_by_id(&messages);
    let safe_label = |s: &str| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.:".contains(&c))
    };
    let mut out = Vec::with_capacity(messages.len());
    let mut removed = VecDeque::new();
    let mut iter = messages.into_iter().enumerate().peekable();
    while let Some((i, m)) = iter.next() {
        let batch = m.role == Role::Assistant && !m.tool_calls.is_empty();
        let eligible = i < goal || (i > goal && i < retain && batch);
        if total <= budget
            || !eligible
            || matches!(m.role, Role::System | Role::Developer | Role::Tool)
            || assistant_has_pinned_tools(&m, &names)
        {
            out.push(m);
            continue;
        }
        total = total.saturating_sub(estimate_turn_tokens(std::slice::from_ref(&m)));
        for call in &m.tool_calls {
            if iter.peek().is_some_and(|(_, next)| {
                next.role == Role::Tool && next.tool_call_id.as_deref() == Some(&call.id)
            }) {
                let (_, result) = iter.next().unwrap();
                total = total.saturating_sub(estimate_turn_tokens(std::slice::from_ref(&result)));
                if safe_label(&call.id) && safe_label(&call.name) {
                    if removed.len() == 8 {
                        removed.pop_front();
                    }
                    removed.push_back((call.name.clone(), call.id.clone()));
                }
            }
        }
    }
    // Do not stack generated index parts across successive pressure cycles.
    const NOTE: &str = "[Earlier tool calls (name, call_id): ";
    if !removed.is_empty() {
        if let Some(user) = out.iter_mut().rfind(|m| m.role == Role::User) {
            if user.content.len() > 1
                && matches!(user.content.first(), Some(ContentPart::Text{text}) if text.starts_with(NOTE) && text.ends_with("or recall_history.]\n"))
            {
                user.content.remove(0);
                total = estimate_turn_tokens(&out);
            }
        }
    }
    // Metadata only. Never retain arguments or tool output in this index.
    while !removed.is_empty() {
        let note = format!(
            "{NOTE}{}. Use recall_tool_result or recall_history.]\n",
            json!(removed)
        );
        if total + (note.len() as u64).div_ceil(4) <= budget {
            if let Some(user) = out.iter_mut().rfind(|m| m.role == Role::User) {
                user.content.insert(0, ContentPart::text(note));
            }
            break;
        }
        removed.pop_front();
    }
    out
}

fn text_content_len(message: &Message) -> usize {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.len()),
            _ => None,
        })
        .sum()
}

fn role_str(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::Developer => "developer",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn estimate_turn_tokens(messages: &[Message]) -> u64 {
    let mut total: u64 = 0;
    for message in messages {
        let mut tokens = (role_str(&message.role).len()
            + message
                .reasoning
                .as_ref()
                .and_then(|r| r.text.as_ref())
                .map_or(0, String::len)
            + text_content_len(message)
            + message.name.as_deref().unwrap_or("").len()
            + message.tool_call_id.as_deref().unwrap_or("").len()) as u64
            / 4;
        for part in &message.content {
            if let ContentPart::Image { image } = part {
                let has_data = match image {
                    model_types::ImageSource::Base64 { data, .. } => !data.is_empty(),
                    model_types::ImageSource::Url { url } => !url.is_empty(),
                };
                if has_data {
                    tokens += 1600;
                }
            }
        }
        for call in &message.tool_calls {
            let raw = serde_json::to_string(&call.arguments).unwrap_or_default();
            tokens += (call.id.len() + call.name.len() + raw.len()) as u64 / 4;
        }
        total += tokens;
    }
    total
}

fn messages_byte_size(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|message| {
            text_content_len(message)
                + message
                    .content
                    .iter()
                    .filter(|p| matches!(p, ContentPart::Image { .. }))
                    .count()
                    * 6400
                + message
                    .reasoning
                    .as_ref()
                    .and_then(|reasoning| reasoning.text.as_ref())
                    .map_or(0, String::len)
                + message.name.as_deref().unwrap_or("").len()
                + message.tool_call_id.as_deref().unwrap_or("").len()
                + message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        let raw = serde_json::to_string(&call.arguments).unwrap_or_default();
                        call.id.len() + call.name.len() + raw.len()
                    })
                    .sum::<usize>()
        })
        .sum()
}

#[cfg(test)]
mod compaction_tests {
    use super::*;

    #[test]
    fn context_trim_events_include_ui_metrics_and_skip_noops() {
        let stream = Arc::new(crate::trace::TraceEventSink::default());
        let context = TurnContext::minimal("mock/model");
        let before = vec![Message::user("goal"), Message::assistant("old details")];
        let after = vec![Message::user("goal")];
        publish_context_trim(
            stream.as_ref(),
            &context,
            &before,
            &after,
            "context_pressure",
            8,
        )
        .unwrap();
        publish_context_trim(
            stream.as_ref(),
            &context,
            &after,
            &after,
            "context_pressure",
            8,
        )
        .unwrap();
        let events = stream.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "context.trimmed");
        let payload = &events[0]["payload"];
        assert_eq!(payload["status"], "succeeded");
        assert_eq!(payload["operation"], "light_trim");
        assert_eq!(payload["messagesRemoved"], 1);
        assert_eq!(
            payload["tokensBefore"].as_u64(),
            Some(estimate_turn_tokens(&before) + 8)
        );
        assert_eq!(
            payload["tokensAfter"].as_u64(),
            Some(estimate_turn_tokens(&after) + 8)
        );
        assert_eq!(
            payload["tokensFreed"].as_u64(),
            Some(estimate_turn_tokens(&before) - estimate_turn_tokens(&after))
        );
    }

    #[test]
    fn final_budget_preserves_goal_and_accounts_for_schema() {
        let cfg = RunConfig {
            compaction_enabled: true,
            context_window: 600,
            max_output_tokens: 100,
            ..Default::default()
        };
        let mut request = ChatRequest {
            messages: vec![
                Message::user("x".repeat(5000)),
                Message::user("important"),
                Message::user(MAX_STEPS_PROMPT),
            ],
            ..Default::default()
        };
        assert!(fit_request(&mut request, &cfg, &ModelProfile::default(), 10).unwrap() <= 500);
        assert_eq!(request.messages[0].text_content(), "important");
        assert!(fit_request(&mut request, &cfg, &ModelProfile::default(), 501).is_err());
    }

    #[test]
    fn call_time_context_stays_with_the_current_goal() {
        let messages = vec![
            Message::user("previous goal"),
            Message::assistant("previous answer"),
            Message::user("current goal"),
        ];
        let result = append_call_time_context(messages, "workspace=/tmp/film", false);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].text_content(), "previous goal");
        assert_eq!(
            result[2].text_content(),
            "<turn-context>\nworkspace=/tmp/film\n</turn-context>\n\ncurrent goal"
        );
    }

    #[test]
    fn call_time_context_preserves_current_goal_attachments() {
        let mut current = Message::user("current goal");
        current.content.push(ContentPart::Image {
            image: model_types::ImageSource::Base64 {
                media_type: "image/png".into(),
                data: "aGk=".into(),
            },
        });
        let result = append_call_time_context(vec![current], "episode_id=ep1", false);
        assert_eq!(result.len(), 1);
        assert!(result[0].text_content().ends_with("current goal"));
        assert!(matches!(result[0].content[1], ContentPart::Text { .. }));
        assert!(matches!(result[0].content[2], ContentPart::Image { .. }));
    }

    #[test]
    fn read_skill_is_stubbed_even_when_short_and_ask_user_is_pinned() {
        let protected = BTreeSet::new();
        let mut skill = Message::tool("skill-id", "full skill body");
        skill.name = Some("read_skill".into());
        let mut ask = Message::tool("ask-id", "sensitive user answer");
        ask.name = Some("ask_user".into());
        let messages = prune_tool_results(vec![skill, ask], 8192, &protected);
        assert!(messages[0].text_content().contains("recall_tool_result"));
        assert_eq!(messages[1].text_content(), "sensitive user answer");
        let again = prune_tool_results(messages, 8192, &protected);
        assert_eq!(
            again[0]
                .text_content()
                .matches("recall_tool_result")
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod extended_compaction_tests {
    use super::*;

    #[test]
    fn pruning_below_low_water_keeps_earlier_dialogue_and_recent_batch() {
        let cfg = RunConfig {
            context_window: 1100,
            max_output_tokens: 100,
            tool_truncate_chars: 400,
            keep_recent_tool_steps: 1,
            ..Default::default()
        };
        let mut old = Message::assistant("old");
        old.tool_calls = vec![ToolCall::new("same", "read", json!({}))];
        let mut new = Message::assistant("new");
        new.tool_calls = vec![ToolCall::new("same", "read", json!({}))];
        let messages = vec![
            Message::user("first"),
            old,
            tool_message("same", "read", &"x".repeat(4500)),
            Message::user("latest"),
            new,
            tool_message("same", "read", &"y".repeat(700)),
        ];
        let kept = compact_messages(messages, &cfg, 0, 0, &ModelProfile::default(), 50);
        assert_eq!(kept.len(), 6);
        assert!(kept[2].text_content().contains("recall_tool_result"));
        assert_eq!(kept[5].text_content(), "y".repeat(700));
        assert!(estimate_turn_tokens(&kept) + 50 <= 550);
    }

    #[test]
    fn schema_pressure_evicts_whole_batches_with_a_bounded_recall_index() {
        let cfg = RunConfig {
            context_window: 1100,
            max_output_tokens: 100,
            keep_recent_tool_steps: 0,
            ..Default::default()
        };
        let mut old = Message::assistant("");
        old.tool_calls = vec![
            ToolCall::new("c1", "read", json!({"path":"secret-path"})),
            ToolCall::new("c2", "write", json!({})),
        ];
        let messages = vec![
            Message::system("system"),
            Message::user("goal"),
            old,
            tool_message("c1", "read", &"a".repeat(1400)),
            tool_message("c2", "write", &"b".repeat(1400)),
        ];
        let kept = compact_messages(messages.clone(), &cfg, 0, 0, &ModelProfile::default(), 0);
        assert_eq!(kept.len(), 5);
        let light = compact_messages(messages, &cfg, 0, 0, &ModelProfile::default(), 250);
        assert_eq!(light.len(), 5);
        assert!(context_pressure(&light, 0, 0, 250) >= 920);
        let kept = snip_head(light, light_target(&cfg, 1000, 250), 0);
        assert_eq!(kept.len(), 2);
        let note = kept[1].text_content();
        assert!(note.contains("recall_history") && note.contains("c1") && note.contains("c2"));
        assert!(!note.contains("secret-path"));
        assert!(note.ends_with("goal"));
        assert!(estimate_turn_tokens(&kept) + 150 <= 550);
    }

    #[test]
    fn completed_large_write_lowers_pressure_before_summary_and_keeps_other_pairs() {
        let config = RunConfig {
            context_window: 2100,
            max_output_tokens: 100,
            ..Default::default()
        };
        let mut assistant = Message::assistant("editing");
        assistant.entry_id = 42;
        assistant.tool_calls = vec![
            ToolCall::new(
                "w",
                "write",
                json!({"path":"main.rs","content":"payload".repeat(1000)}),
            ),
            ToolCall::new("r", "read_file", json!({"path":"other.rs"})),
        ];
        let goal = Message::user("fix bug");
        let before = vec![
            goal.clone(),
            assistant.clone(),
            tool_message("w", "write", "Wrote main.rs"),
            tool_message("r", "read_file", "data"),
        ];
        let sent = estimate_turn_tokens(&[goal]);
        assert!(context_pressure(&before, sent, sent, 0) >= 1600);
        let after = compact_messages(before, &config, sent, sent, &ModelProfile::default(), 0);
        assert!(context_pressure(&after, sent, sent, 0) < 1000);
        assert_eq!(after[1].tool_calls[0].id, "r");
        assert_eq!(after[2].tool_call_id.as_deref(), Some("r"));
        let preview = after[1].text_content();
        assert!(preview.contains("Wrote main.rs") && preview.contains(r#""entry_id":42"#));
        assert!(!preview.contains("payloadpayload"));

        let pending = preview_file_mutations(vec![assistant.clone()], true);
        assert_eq!(pending, vec![assistant]);
    }

    fn tool_message(id: &str, name: &str, content: &str) -> Message {
        let mut message = Message::tool(id, content);
        message.name = Some(name.into());
        message
    }

    #[test]
    fn keep_complete_tool_pairs_drops_orphans_and_orders_results() {
        let mut assistant = Message::new(Role::Assistant, vec![ContentPart::text("working")]);
        assistant.tool_calls = vec![
            ToolCall::new("c1", "read_file", json!({"path":"a"})),
            ToolCall::new("c2", "read_file", json!({"path":"b"})),
        ];
        let messages = vec![
            Message::user("goal"),
            assistant,
            tool_message("c2", "read_file", "two"),
            tool_message("orphan", "read_file", "orphan"),
            tool_message("c1", "read_file", "one"),
        ];
        let paired = keep_complete_tool_pairs(messages);
        assert_eq!(paired.len(), 4);
        assert_eq!(paired[1].tool_calls.len(), 2);
        assert_eq!(paired[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(paired[3].tool_call_id.as_deref(), Some("c2"));

        let mut missing = Message::new(Role::Assistant, vec![]);
        missing.tool_calls = vec![ToolCall::new("missing", "write", json!({}))];
        let paired = keep_complete_tool_pairs(vec![missing]);
        assert!(paired.is_empty());
    }

    #[test]
    fn keep_complete_tool_pairs_scopes_duplicate_ids_by_assistant() {
        let mut first = Message::assistant("first");
        first.tool_calls = vec![ToolCall::new("shared", "read_file", json!({"path":"a"}))];
        let mut second = Message::assistant("second");
        second.tool_calls = vec![ToolCall::new("shared", "read_file", json!({"path":"b"}))];
        let paired = keep_complete_tool_pairs(vec![
            Message::user("goal"),
            first,
            tool_message("shared", "read_file", "first result"),
            second,
            tool_message("shared", "read_file", "second result"),
        ]);
        assert_eq!(paired.len(), 5);
        assert_eq!(paired[1].text_content(), "first");
        assert_eq!(paired[2].text_content(), "first result");
        assert_eq!(paired[3].text_content(), "second");
        assert_eq!(paired[4].text_content(), "second result");
    }

    #[tokio::test]
    async fn cancellation_closes_each_duplicate_invocation_not_just_each_id() {
        let stream = std::sync::Arc::new(crate::trace::TraceEventSink::default());
        let runner = TurnRunner {
            provider: std::sync::Arc::new(crate::trace::TraceChatProvider::default()),
            stream: stream.clone(),
            log: std::sync::Arc::new(crate::trace::TraceTurnLog::default()),
            registry: ToolRegistry::default(),
            approval: None,
            observer: None,
        };
        let calls = vec![
            ToolCall::new("shared", "read_file", json!({})),
            ToolCall::new("shared", "write", json!({})),
        ];
        let completed = vec![tool_result_message("shared", "read_file", "done", &[])];
        let context = TurnContext::minimal("mock/model");
        let missing = runner
            .close_unfinished_with_messages(&context, &calls, &completed)
            .unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].name.as_deref(), Some("write"));
        let events = stream.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "tool.error")
                .count(),
            1
        );
        assert_eq!(events.last().unwrap()["payload"]["name"], "write");
    }

    #[test]
    fn dedup_skips_pinned_ask_user_and_prune_is_idempotent_utf8_safe() {
        let mut a1 = Message::new(Role::Assistant, vec![]);
        a1.tool_calls = vec![
            ToolCall::new("w1", "write", json!({"path":"a"})),
            ToolCall::new("q1", "ask_user", json!({"question":"x"})),
        ];
        let mut a2 = Message::new(Role::Assistant, vec![]);
        a2.tool_calls = vec![
            ToolCall::new("w2", "write", json!({"path":"a"})),
            ToolCall::new("q2", "ask_user", json!({"question":"x"})),
        ];
        let messages = vec![
            a1,
            tool_message("w1", "write", "old"),
            tool_message("q1", "ask_user", "keep answer"),
            a2,
            tool_message("w2", "write", "new"),
            tool_message("q2", "ask_user", "latest answer"),
        ];
        let names = tool_call_names_by_id(&messages);
        assert_eq!(compaction_tool_name(&messages, 1, &names), "write");
        let mut same = messages.clone();
        for i in [1, 4] {
            set_message_text(&mut same[i], &"x".repeat(500));
        }
        assert!(dedup_tool_results(same, &BTreeSet::new())[1]
            .text_content()
            .starts_with("[dedup]"));
        let deduped = dedup_tool_results(messages, &BTreeSet::new());
        assert_eq!(deduped[1].text_content(), "old");
        assert_eq!(deduped[2].text_content(), "keep answer");
        assert_eq!(deduped[4].text_content(), "new");
        assert_eq!(deduped[5].text_content(), "latest answer");

        let long = format!("{}TAIL", "你".repeat(100));
        let pruned = prune_tool_result_content(&long, 120);
        assert!(is_tool_result_pruned(&pruned));
        assert!(pruned.contains(TOOL_RESULT_PRUNE_MARKER));
        assert!(pruned.ends_with("TAIL"));
        assert_eq!(prune_tool_result_content(&pruned, 120), pruned);
        let small = prune_tool_result_content(&long, 70);
        assert!(small.contains(TOOL_RESULT_PRUNE_MARKER));
    }

    #[test]
    fn audit_snip_after_old_turn_removed() {
        let mut read = Message::new(Role::Assistant, vec![]);
        read.tool_calls = vec![ToolCall::new("r", "read", json!({}))];
        let messages = vec![
            Message::system("system"),
            Message::user("old"),
            Message::assistant("previous"),
            Message::user("goal"),
            read,
            tool_message("r", "read", &"x".repeat(4000)),
            Message::assistant("done"),
        ];
        let result = snip_head(messages, 512, 0);
        assert!(
            messages_byte_size(&result) <= 512,
            "bytes {}",
            messages_byte_size(&result)
        );
    }

    #[test]
    fn snip_head_preserves_system_goal_and_pinned_ask_user_pair() {
        let mut ask = Message::new(Role::Assistant, vec![]);
        ask.tool_calls = vec![ToolCall::new("a1", "ask_user", json!({"question":"q"}))];
        let mut write = Message::new(Role::Assistant, vec![]);
        write.tool_calls = vec![ToolCall::new("w1", "write", json!({"path":"a"}))];
        let messages = vec![
            Message::system("system"),
            Message::user("goal"),
            ask,
            tool_message("a1", "ask_user", "answer"),
            write,
            tool_message("w1", "write", &"x".repeat(2000)),
            Message::assistant("done"),
        ];
        let result = snip_head(messages, 10, 0);
        assert_eq!(result[0].role, Role::System);
        assert_eq!(result[1].text_content(), "goal");
        assert!(result
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("a1")));
        assert!(!result
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("w1")));
        assert!(result
            .iter()
            .any(|message| message.text_content() == "done"));

        let pre_goal = vec![
            Message::system("sys"),
            Message::user("old challenge padding padding padding"),
            Message::assistant("old answer padding padding padding"),
            Message::user("goal"),
            Message::assistant("done"),
        ];
        let budget = estimate_turn_tokens(&[
            Message::system("sys"),
            Message::user("goal"),
            Message::assistant("done"),
        ]);
        let result = snip_head(pre_goal, budget, 3);
        assert_eq!(result.len(), 3);
        assert_eq!(result[1].text_content(), "goal");
        assert_eq!(result[2].text_content(), "done");
    }

    #[test]
    fn limit_tool_output_uses_truncation_marker_and_utf8_boundary() {
        assert_eq!(
            limit_tool_output("abcdefghij", 5),
            "abcde\n...[truncated, 10 total bytes]"
        );
        let cut = limit_tool_output("你好世界", 7);
        assert!(cut.starts_with("你好"));
        assert!(cut.ends_with("\n...[truncated, 12 total bytes]"));
    }

    #[test]
    fn high_water_uses_model_context_limit_with_default_fallback() {
        let config = RunConfig {
            compaction_trigger_ratio: 0.85,
            context_window: 128_000,
            max_output_tokens: 8192,
            ..Default::default()
        };
        let profile = ModelProfile {
            context_window: 1_000_000,
            max_output_tokens: 384_000,
            ..Default::default()
        };
        assert_eq!(
            high_water_tokens(&config, &profile),
            ((1_000_000 - 384_000) as f64 * 0.85) as u64
        );
        assert_eq!(
            high_water_tokens(&config, &ModelProfile::default()),
            ((128_000 - 8192) as f64 * 0.85) as u64
        );
    }

    #[test]
    fn estimate_counts_image_parts_and_tool_args() {
        let plain = estimate_turn_tokens(&[Message::user("hi")]);
        let with_image = estimate_turn_tokens(&[{
            let mut message = Message::user("hi");
            message.content.push(ContentPart::Image {
                image: model_types::ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: "aGk=".into(),
                },
            });
            message
        }]);
        assert_eq!(with_image - plain, 1600);
    }
}

#[cfg(test)]
mod loop_robustness_tests {
    use super::*;
    use crate::trace::{TraceChatProvider, TraceEventSink, TraceTurnLog};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingTool {
        name: String,
        runs: Arc<AtomicUsize>,
        delay_ms: u64,
    }
    #[async_trait]
    impl ToolHandler for CountingTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn schema(&self) -> Tool {
            Tool {
                name: self.name.clone(),
                description: None,
                parameters: json!({"type":"object"}),
            }
        }
        fn classification(&self) -> agent_core::ToolClassification {
            agent_core::ToolClassification {
                kind: agent_core::ToolKind::Utility,
                access: vec![],
                trust: agent_core::ToolTrust::TrustedLocal,
            }
        }
        async fn execute(
            &self,
            _arguments: Value,
            _context: &agent_core::ToolContext,
            cancellation: CancellationToken,
        ) -> Result<ToolResult, RunError> {
            if self.delay_ms > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(self.delay_ms)) => {}
                    _ = cancellation.cancelled() => return Err(RunError::Cancelled),
                }
            }
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult {
                content: format!("{}-ok", self.name),
                ..Default::default()
            })
        }
    }

    #[derive(Default)]
    struct FailingLog {
        fail_kind: String,
        settled: std::sync::Mutex<Vec<String>>,
    }
    impl TurnLog for FailingLog {
        fn append(&self, typ: &str, _data: Value) -> Result<(), RunError> {
            if typ == self.fail_kind {
                return Err(RunError::Persistence("disk full".into()));
            }
            Ok(())
        }
        fn settle(&self, call_id: &str, _: &str, _: &str, _: &str) -> Result<(), RunError> {
            if self.fail_kind == "tool.settled" {
                return Err(RunError::Persistence("disk full".into()));
            }
            self.settled.lock().unwrap().push(call_id.into());
            Ok(())
        }
    }

    fn runner_with(
        responses: Vec<Result<ChatResponse, RunError>>,
        log: Arc<dyn TurnLog>,
        tools: Vec<Arc<dyn ToolHandler>>,
    ) -> (TurnRunner, Arc<TraceChatProvider>) {
        let provider = Arc::new(TraceChatProvider::with_results(responses));
        let mut registry = ToolRegistry::default();
        for tool in tools {
            registry.register(tool);
        }
        (
            TurnRunner {
                provider: provider.clone(),
                stream: Arc::new(TraceEventSink::default()),
                log,
                registry,
                approval: None,
                observer: None,
            },
            provider,
        )
    }

    #[test]
    fn durable_caps_archive_before_adding_a_recall_hint() {
        struct Log;
        impl TurnLog for Log {
            fn append(&self, _: &str, _: Value) -> Result<(), RunError> {
                Ok(())
            }
            fn object(&self, bytes: &[u8]) -> Result<Option<String>, RunError> {
                assert_eq!(bytes, "完整输出".as_bytes());
                Ok(Some("object".into()))
            }
        }
        let (runner, _) = runner_with(vec![], Arc::new(Log), vec![]);
        for error in ["", "failure"] {
            let mut slot = ToolSlot::new(ToolCall::new("same", "read", json!({})));
            slot.err_label = error.into();
            slot.content = "完整输出".into();
            runner.cap_output(&mut slot, 7, "turn-2").unwrap();
            assert_eq!(slot.full_output.as_deref(), Some("object"));
            assert!(slot
                .content
                .starts_with("完整\n...[truncated, 12 total bytes]"));
            assert!(slot.content.contains("recall_tool_result"));
            assert!(slot.content.contains("turn-2") && slot.content.contains("same"));
        }
    }

    struct ScriptedProvider {
        results: std::sync::Mutex<std::collections::VecDeque<Result<ChatResponse, RunError>>>,
        hang_first: bool,
        calls: AtomicUsize,
        prompt_bytes: std::sync::Mutex<Vec<usize>>,
    }
    impl ScriptedProvider {
        fn new(results: Vec<Result<ChatResponse, RunError>>, hang_first: bool) -> Arc<Self> {
            Arc::new(Self {
                results: std::sync::Mutex::new(results.into()),
                hang_first,
                calls: AtomicUsize::new(0),
                prompt_bytes: std::sync::Mutex::new(vec![]),
            })
        }
    }
    #[async_trait]
    impl ChatProvider for ScriptedProvider {
        async fn chat(
            &self,
            request: ChatRequest,
            _cancellation: CancellationToken,
        ) -> Result<ChatResponse, RunError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.prompt_bytes
                .lock()
                .unwrap()
                .push(messages_byte_size(&request.messages));
            if call == 0 && self.hang_first {
                std::future::pending::<()>().await;
            }
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(TraceChatProvider::text("done")))
        }
    }
    fn scripted_runner(provider: Arc<ScriptedProvider>) -> TurnRunner {
        TurnRunner {
            provider,
            stream: Arc::new(TraceEventSink::default()),
            log: Arc::new(TraceTurnLog::default()),
            registry: ToolRegistry::default(),
            approval: None,
            observer: None,
        }
    }

    #[test]
    fn doom_detection_keys_on_arguments_not_just_the_description() {
        let mut doom = DoomState::default();
        for index in 0..5 {
            assert!(!doom.track(
                "edit",
                "edit src/lib.rs",
                &json!({"path":"src/lib.rs","new":format!("v{index}")}),
                3
            ));
        }
        let mut doom = DoomState::default();
        let same = json!({"path":"src/lib.rs","new":"v1"});
        assert!(!doom.track("edit", "edit src/lib.rs", &same, 3));
        assert!(!doom.track("edit", "edit src/lib.rs", &same, 3));
        assert!(doom.track("edit", "edit src/lib.rs", &same, 3));
    }

    #[test]
    fn provider_messages_are_classified_by_what_retrying_can_fix() {
        assert_eq!(
            RunError::from_llm_message("HTTP 401: invalid api key").llm_kind(),
            LlmErrorKind::Fatal
        );
        assert_eq!(
            RunError::from_llm_message("This model's maximum context length is 8192 tokens")
                .llm_kind(),
            LlmErrorKind::ContextOverflow
        );
        assert_eq!(
            RunError::Llm("prompt is too long: 210000 tokens".into()).llm_kind(),
            LlmErrorKind::ContextOverflow
        );
        assert_eq!(
            RunError::from_llm_message("503 overloaded").llm_kind(),
            LlmErrorKind::Retryable
        );
    }

    #[tokio::test]
    async fn fatal_llm_error_fails_the_turn_without_retrying() {
        let provider = ScriptedProvider::new(
            vec![
                Err(RunError::from_llm_message("HTTP 401: invalid api key")),
                Ok(TraceChatProvider::text("never")),
            ],
            false,
        );
        let report = scripted_runner(provider.clone())
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig {
                    max_llm_failures: 3,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.status, "failed");
        assert!(report.summary.contains("cannot be retried"));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn context_overflow_compacts_and_retries_with_a_smaller_prompt() {
        let provider = ScriptedProvider::new(
            vec![
                Err(RunError::ContextOverflow("prompt is too long".into())),
                Ok(TraceChatProvider::text("fits now")),
            ],
            false,
        );
        let mut context = TurnContext::minimal("mock/model");
        for index in 0..8 {
            context
                .messages
                .push(Message::user(format!("{index}{}", "x".repeat(4_000))));
            context.messages.push(Message::new(
                Role::Assistant,
                text_parts(&format!("{index}{}", "y".repeat(4_000))),
            ));
        }
        context.messages.push(Message::user("latest question"));
        let report = scripted_runner(provider.clone())
            .run(context, RunConfig::default(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.status, "done");
        let sizes = provider.prompt_bytes.lock().unwrap().clone();
        assert_eq!(sizes.len(), 2);
        assert!(sizes[1] < sizes[0], "{sizes:?}");
    }

    #[tokio::test]
    async fn hung_llm_call_times_out_and_is_retried() {
        let provider = ScriptedProvider::new(vec![Ok(TraceChatProvider::text("second try"))], true);
        let report = scripted_runner(provider.clone())
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig {
                    max_llm_failures: 3,
                    llm_call_timeout: Some(Duration::from_millis(20)),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.status, "done");
        assert_eq!(report.summary, "second try");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failed_assistant_append_aborts_before_any_tool_side_effect() {
        let runs = Arc::new(AtomicUsize::new(0));
        let tool: Arc<dyn ToolHandler> = Arc::new(CountingTool {
            name: "write".into(),
            runs: runs.clone(),
            delay_ms: 0,
        });
        let log = Arc::new(FailingLog {
            fail_kind: "assistant".into(),
            ..Default::default()
        });
        let (runner, _) = runner_with(
            vec![Ok(TraceChatProvider::tool_call("c1", "write"))],
            log,
            vec![tool],
        );
        let error = runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, RunError::Persistence(_)));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_receipt_stops_unstarted_calls() {
        let runs = Arc::new(AtomicUsize::new(0));
        let tools = ["fast", "late"]
            .into_iter()
            .map(|name| {
                Arc::new(CountingTool {
                    name: name.into(),
                    runs: runs.clone(),
                    delay_ms: 0,
                }) as Arc<dyn ToolHandler>
            })
            .collect();
        let log = Arc::new(FailingLog {
            fail_kind: "tool.settled".into(),
            ..Default::default()
        });
        let (runner, _) = runner_with(
            vec![Ok(TraceChatProvider::parallel_tool_calls(&[
                ("a", "fast"),
                ("b", "late"),
            ]))],
            log,
            tools,
        );
        let result = runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig::default(),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(result, Err(RunError::Persistence(_))));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn every_finished_tool_is_settled_before_the_batch_commits() {
        let runs = Arc::new(AtomicUsize::new(0));
        let tools: Vec<Arc<dyn ToolHandler>> = vec![
            Arc::new(CountingTool {
                name: "fast".into(),
                runs: runs.clone(),
                delay_ms: 0,
            }),
            Arc::new(CountingTool {
                name: "slow".into(),
                runs: runs.clone(),
                delay_ms: 20,
            }),
        ];
        let log = Arc::new(FailingLog::default());
        let (runner, _) = runner_with(
            vec![
                Ok(TraceChatProvider::parallel_tool_calls(&[
                    ("c-slow", "slow"),
                    ("c-fast", "fast"),
                ])),
                Ok(TraceChatProvider::text("done")),
            ],
            log.clone(),
            tools,
        );
        runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            *log.settled.lock().unwrap(),
            vec!["c-fast".to_string(), "c-slow".to_string()]
        );
    }

    #[tokio::test]
    async fn tool_timeout_becomes_a_tool_error_not_a_hang() {
        let runs = Arc::new(AtomicUsize::new(0));
        let tool: Arc<dyn ToolHandler> = Arc::new(CountingTool {
            name: "slow".into(),
            runs: runs.clone(),
            delay_ms: 5_000,
        });
        let log = Arc::new(TraceTurnLog::default());
        let (runner, provider) = runner_with(
            vec![
                Ok(TraceChatProvider::tool_call("c1", "slow")),
                Ok(TraceChatProvider::text("done")),
            ],
            log,
            vec![tool],
        );
        let report = runner
            .run(
                TurnContext::minimal("mock/model"),
                RunConfig {
                    tool_timeout: Some(Duration::from_millis(20)),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(report.status, "done");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        let second = provider.exchanges()[1].request.to_string();
        assert!(second.contains("tool timed out after 20ms"));
    }
}
