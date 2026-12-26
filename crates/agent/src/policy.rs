use super::*;
use serde_json::Value;
#[derive(Debug, Clone)]
pub struct SessionCompactionConfig {
    pub enabled: bool,
    pub model: String,
    pub trigger_ratio: f64,
    pub cut_tokens: usize,
    pub after_turn_ratio: f64,
    pub target_ratio: f64,
    pub max_summary_tokens: u64,
    pub tool_truncate: usize,
    pub context_window: u64,
    pub max_output_tokens: u64,
}
impl Default for SessionCompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: String::new(),
            trigger_ratio: 0.80,
            cut_tokens: 20_000,
            after_turn_ratio: 0.65,
            target_ratio: 0.30,
            max_summary_tokens: 6000,
            tool_truncate: 4096,
            context_window: 128_000,
            max_output_tokens: 8192,
        }
    }
}

pub(crate) fn estimate_message_tokens(message: &agent_core::AgentMessage) -> usize {
    let mut tokens = message.role.len() / 4
        + message.content.len() / 4
        + message.name.len() / 4
        + message.tool_call_id.len() / 4;
    for attachment in &message.attachments {
        if attachment.kind == "image" && !attachment.data.is_empty() {
            tokens += 1600;
        }
    }
    for call in &message.tool_calls {
        tokens += call.id.len() / 4;
        tokens += call.name.len() / 4;
        tokens += agent_core::file_mutation_preview(
            message.entry_id,
            &call.id,
            &call.name,
            &call.arguments,
        )
        .map_or_else(
            || estimate_args_bytes(&call.arguments),
            |preview| preview.len(),
        ) / 4;
    }
    tokens
}

fn estimate_args_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 0,
        Value::String(text) => text.len(),
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(key, value)| key.len() + 2 + estimate_args_bytes(value))
                .sum::<usize>()
        }
        Value::Array(items) => {
            2 + items
                .iter()
                .map(|value| estimate_args_bytes(value) + 1)
                .sum::<usize>()
        }
        Value::Bool(_) | Value::Number(_) => 8,
    }
}

fn usable_context_tokens(
    config: &SessionCompactionConfig,
    profile: &model_types::ModelProfile,
) -> u64 {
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
    if window == 0 {
        return 0;
    }
    let usable = window.saturating_sub(max_out);
    if usable == 0 {
        window
    } else {
        usable
    }
}

#[derive(Clone, Copy)]
struct MessageBlock {
    start: usize,
    end: usize,
}

fn build_blocks(messages: &[agent_core::AgentMessage]) -> Vec<MessageBlock> {
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        if message.role == "assistant" && !message.tool_calls.is_empty() {
            let ids: std::collections::BTreeSet<&str> = message
                .tool_calls
                .iter()
                .map(|call| call.id.as_str())
                .collect();
            let start = index;
            index += 1;
            while index < messages.len()
                && messages[index].role == "tool"
                && ids.contains(messages[index].tool_call_id.as_str())
            {
                index += 1;
            }
            blocks.push(MessageBlock { start, end: index });
            continue;
        }
        blocks.push(MessageBlock {
            start: index,
            end: index + 1,
        });
        index += 1;
    }
    blocks
}

fn tail_boundary(messages: &[agent_core::AgentMessage], cut_tokens: usize) -> usize {
    if messages.is_empty() || cut_tokens == 0 {
        return 0;
    }
    let blocks = build_blocks(messages);
    if blocks.is_empty() {
        return 0;
    }
    let mut acc = 0usize;
    let mut keep_start = messages.len();
    for block in blocks.iter().rev() {
        let block_tokens: usize = messages[block.start..block.end]
            .iter()
            .map(estimate_message_tokens)
            .sum();
        if acc > 0 && acc + block_tokens > cut_tokens {
            break;
        }
        acc += block_tokens;
        keep_start = block.start;
        if acc >= cut_tokens {
            break;
        }
    }
    if keep_start >= messages.len() {
        keep_start = blocks[blocks.len() - 1].start;
    }
    keep_start
}
fn find_keep_start(messages: &[agent_core::AgentMessage], cut_tokens: usize) -> usize {
    let mut keep_start = tail_boundary(messages, cut_tokens);
    let blocks = build_blocks(messages);
    let has_user = messages[keep_start..]
        .iter()
        .any(|message| message.role == "user");
    if !has_user {
        for index in (0..keep_start).rev() {
            if messages[index].role != "user" {
                continue;
            }
            for block in &blocks {
                if index >= block.start && index < block.end {
                    keep_start = block.start;
                    break;
                }
            }
            break;
        }
    }
    keep_start
}

type Finalizer = Arc<dyn Fn(&mut AgentCheckpoint) -> Result<(), AgentError> + Send + Sync>;
#[derive(Default)]
pub(super) struct Summaries {
    settings: RwLock<Option<(SessionCompactionConfig, Finalizer)>>,
    locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
}
impl EmbeddedAgent {
    pub(super) async fn session_gate(&self, session: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let gate = self
            .inner
            .summaries
            .locks
            .entry(session.into())
            .or_default()
            .clone();
        gate.lock_owned().await
    }
    pub fn configure_compaction(
        &self,
        config: SessionCompactionConfig,
        finalize: impl Fn(&mut AgentCheckpoint) -> Result<(), AgentError> + Send + Sync + 'static,
    ) {
        *self.inner.summaries.settings.write().unwrap() = Some((config, Arc::new(finalize)));
    }
    pub(super) fn summary_limit(&self, record: &RunRecord) -> u64 {
        let settings = self.inner.summaries.settings.read().unwrap();
        let cfg = settings.as_ref().map(|s| s.0.clone()).unwrap_or_default();
        cfg.max_summary_tokens
            .min((usable_context_tokens(&cfg, &record.model_profile) / 10).max(1))
    }
    pub async fn compact_after_turn(
        &self,
        session: &str,
        run: &str,
        cfg: &SessionCompactionConfig,
    ) -> Result<(), AgentError> {
        let _guard = self.session_gate(session).await;
        self.evaluate_summary(session, run, cfg, false, 0, false)
            .await?;
        Ok(())
    }
    pub(super) async fn summary_boundary(
        &self,
        context: &TurnContext,
        emergency: bool,
        pressure: u64,
    ) -> Result<SummaryUpdate, RunError> {
        let Some((config, _)) = self.inner.summaries.settings.read().unwrap().clone() else {
            return Ok(SummaryUpdate::Skipped);
        };
        if !config.enabled || context.tool_context.agent_mode == "subagent" {
            return Ok(SummaryUpdate::Skipped);
        }
        match self
            .evaluate_summary(
                &context.session_id,
                &context.turn_id,
                &config,
                true,
                pressure,
                emergency,
            )
            .await
        {
            Ok(Some(cp)) => {
                let record = self
                    .inner
                    .store
                    .get(&context.turn_id)
                    .map_err(|e| RunError::Persistence(e.to_string()))?;
                let mut messages = checkpoint_prompt(&record, &context.active_skills, Some(&cp));
                messages.extend(
                    retained_resume_history(&self.inner.store, &record, Some(&cp))
                        .map_err(|e| RunError::Persistence(e.to_string()))?,
                );
                Ok(SummaryUpdate::Applied(messages))
            }
            Ok(None) => Ok(SummaryUpdate::Skipped),
            Err(AgentError::Store(e)) => Err(RunError::Persistence(e.to_string())),
            Err(e) => {
                tracing::warn!(error=%e,"inline summary skipped");
                Ok(SummaryUpdate::Failed)
            }
        }
    }
    async fn evaluate_summary(
        &self,
        session: &str,
        run_id: &str,
        cfg: &SessionCompactionConfig,
        active: bool,
        pressure: u64,
        emergency: bool,
    ) -> Result<Option<AgentCheckpoint>, AgentError> {
        let store = &self.inner.store;
        let base = store.checkpoint(session)?;
        let (count, runs) =
            store.summary_window(session, base.as_ref(), active.then_some(run_id))?;
        let Some(last) = runs.last().filter(|r| r.id == run_id) else {
            return Ok(None);
        };
        let available = usable_context_tokens(cfg, &last.model_profile) as usize;
        if available == 0 || !cfg.enabled {
            return Ok(None);
        }
        let mut history = Vec::new();
        let mut media_tokens = 0;
        let mut cursors = Vec::new();
        for (idx, run) in runs.iter().enumerate() {
            let ordinal = base
                .as_ref()
                .filter(|cp| idx == 0 && !cp.retain_from_turn_id.is_empty())
                .map_or(0, |cp| cp.retain_from_ordinal);
            let entries = store.model_history_from(&run.id, ordinal)?;
            for (position, mut message) in indexed_model_history(&entries) {
                if message.role == "tool"
                    && entries
                        .binary_search_by_key(&position, |e| e.ordinal)
                        .ok()
                        .is_some_and(|idx| entries[idx].data["mediaRef"].is_string())
                {
                    message.content.push_str(" [Image in archived tool result]");
                    media_tokens += 1600;
                }
                cursors.push((&run.request.external_turn_id, position));
                history.push(message);
            }
        }
        let tokens = history.iter().map(estimate_message_tokens).sum::<usize>();
        let total =
            tokens + media_tokens + base.as_ref().map_or(0, |c| c.summary.len().div_ceil(4));
        let trigger = if active {
            cfg.trigger_ratio
        } else {
            cfg.after_turn_ratio
        };
        if !emergency && total.max(pressure as usize) < (available as f64 * trigger) as usize {
            return Ok(None);
        }
        let target = (available as f64 * cfg.target_ratio) as usize;
        let keep = cfg.cut_tokens.min(
            target
                .saturating_sub(self.summary_limit(last) as usize)
                .max(1),
        );
        let mut cut = find_keep_start(&history, keep);
        // A long single user request can span many complete tool batches.
        // Preserve its explicit goal on replay and summarize only complete blocks.
        if history[cut..].iter().any(|m| !m.tool_calls.is_empty())
            && history[cut..]
                .iter()
                .map(estimate_message_tokens)
                .sum::<usize>()
                > keep.saturating_mul(2)
        {
            cut = tail_boundary(&history, keep);
        }
        if active && cut == 1 && runs.len() == 1 && history[0].role == "user" {
            return Ok(None);
        }
        if cut == 0 || cut >= history.len() {
            return Ok(None);
        }
        let saved = history[..cut]
            .iter()
            .map(estimate_message_tokens)
            .sum::<usize>();
        if base.is_some() && !emergency && saved < available * 15 / 100 {
            return Ok(None);
        }
        let (turn, ordinal) = cursors[cut];
        let request = CompactHistoryRequest {
            run_id: run_id.into(),
            messages: history[..cut].to_vec(),
            todo_source: history,
            turn_count: count,
            token_estimate: total as u64,
            retain_from_turn_id: turn.clone(),
            retain_from_ordinal: ordinal,
            tool_truncate: cfg.tool_truncate,
            summary_model: Some(cfg.model.clone()),
        };
        let finalize = self
            .inner
            .summaries
            .settings
            .read()
            .unwrap()
            .as_ref()
            .map(|s| s.1.clone());
        self.compact_history_with(request, base.as_ref(), move |cp| {
            if let Some(f) = finalize {
                f(cp)?;
            }
            Ok(())
        })
        .await
        .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn find_keep_start_respects_tool_pairs_and_splits_oversized_turn() {
        let message = |role: &str, content: &str| agent_core::AgentMessage {
            role: role.into(),
            content: content.into(),
            ..Default::default()
        };
        let tool_pair = vec![
            message("user", "goal"),
            agent_core::AgentMessage {
                role: "assistant".into(),
                content: "reading".into(),
                tool_calls: vec![
                    agent_core::AgentToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: json!({"path":"a"}),
                    },
                    agent_core::AgentToolCall {
                        id: "c2".into(),
                        name: "read_file".into(),
                        arguments: json!({"path":"b"}),
                    },
                ],
                ..Default::default()
            },
            agent_core::AgentMessage {
                role: "tool".into(),
                tool_call_id: "c1".into(),
                name: "read_file".into(),
                content: "A".repeat(400),
                ..Default::default()
            },
            agent_core::AgentMessage {
                role: "tool".into(),
                tool_call_id: "c2".into(),
                name: "read_file".into(),
                content: "B".repeat(400),
                ..Default::default()
            },
            message("user", "continue"),
            message("assistant", "done"),
        ];
        let blocks = build_blocks(&tool_pair);
        assert_eq!(blocks.len(), 4);
        assert_eq!((blocks[1].start, blocks[1].end), (1, 4));
        let keep = find_keep_start(&tool_pair, 20);
        assert!(keep <= 4);
        assert!(keep <= 1 || keep >= 4);

        let oversized = vec![
            message("user", "start"),
            agent_core::AgentMessage {
                role: "assistant".into(),
                tool_calls: vec![agent_core::AgentToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: json!({"p":"x"}),
                }],
                ..Default::default()
            },
            agent_core::AgentMessage {
                role: "tool".into(),
                tool_call_id: "c1".into(),
                name: "read_file".into(),
                content: "X".repeat(800),
                ..Default::default()
            },
            message("user", "continue"),
            agent_core::AgentMessage {
                role: "assistant".into(),
                tool_calls: vec![agent_core::AgentToolCall {
                    id: "c2".into(),
                    name: "read_file".into(),
                    arguments: json!({"p":"y"}),
                }],
                ..Default::default()
            },
            agent_core::AgentMessage {
                role: "tool".into(),
                tool_call_id: "c2".into(),
                name: "read_file".into(),
                content: "Y".repeat(80),
                ..Default::default()
            },
        ];
        assert_eq!(find_keep_start(&oversized, 50), 3);
    }
}
