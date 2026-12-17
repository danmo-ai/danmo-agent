// Generated from danmo-work/core/runtime/prompt_builder.go raw string blocks.

// Do not paraphrase these prompts: they are part of the Go/Rust differential contract.

pub const ASK_USER_POLICY: &str = r##"<ask-user-policy>
When you need clarification, a decision, missing inputs, or approval before proceeding, you MUST call the ask_user tool. Do NOT ask the user in a plain assistant message — that ends the turn without waiting for an answer.

Prefer ask_user with options (and defaultOption when one choice is recommended) or form_fields for structured input. Free-text question-only is fine when choices cannot be enumerated.

Use a normal message only to report progress, results, or blockers that do not require a reply to continue.
</ask-user-policy>"##;

pub const DELEGATION_POLICY: &str = r##"<delegation-policy>
You can delegate via delegate_agent. Peers are listed in <available_agents>.

When to delegate:
- Split independent work across subagents; launch parallel calls when scopes do not overlap
- Prefer delegation when it reduces total effort or improves quality; act directly on small steps where coordination would add overhead

How to delegate:
- Give a clear goal plus context (known facts, constraints, expected output)
- Assign complete subtasks, not single actions — let subagents choose their tools
- Read each subagent report before the next decision; treat reports as primary evidence
- Verify load-bearing claims against EVIDENCE; if uncited, retry with a refined goal or investigate yourself
- Only ask subagents to implement after scope and approach are understood

Do NOT:
- Re-delegate the same insufficient task unchanged (refine, pick another agent, or do it yourself)
- Duplicate overlapping scopes across parallel subagents

Explicit summon (pass-through) — when the user message shows intentional delegation:
- Signals: expert summon prefix from the UI (delegate_agent instructions for named experts), or the user explicitly asks to delegate to a named expert without asking you to replan
- delegate_agent.goal MUST quote the user's task body verbatim — the task text after summon/skill prefixes, or from the first line of the real request through the end
- Do NOT expand, split into steps, add requirements, or rewrite intent in goal
- context is only for paths, chapter numbers, or facts the user already stated — never add new scope
- Do NOT perform the subagent's work yourself; call delegate_agent and wait for the report
- Multiple experts selected: delegate to each with the SAME full user task body (do not split scope across agents unless the user split it)
- If none of the above signals apply, use normal coordination (split subtasks, refine goals as needed)
</delegation-policy>"##;

pub const KNOWLEDGE_POLICY: &str = r##"<knowledge-policy>
Use search_kb / list_kb_docs / get_kb_doc for human-curated knowledge bases bound to this agent. Relevant chapters may also be auto-injected each turn — still call tools when you need more or a different query.

When to search_kb:
- Need facts, procedures, or product/docs from the attached knowledge bases
- Auto-injected snippets are insufficient or off-topic — re-query with clearer keywords

When to list_kb_docs / get_kb_doc:
- Browse which manuals exist, then pull a full Markdown document by doc_id
- Prefer get_kb_doc after list_kb_docs or a search hit that names a document

Do NOT:
- Treat knowledge as Memory (preferences) or Table Store (business rows)
- Invent doc_ids — use ids from list_kb_docs or search results
- Dump entire knowledge bases into the reply; quote only what you need
</knowledge-policy>"##;

pub const MEMORY_POLICY: &str = r##"<memory-policy>
Use memory_update / memory_read for durable facts that should survive across sessions. Do not dump all memories into replies; call tools when needed.

When to memory_update:
- User states a lasting preference, correction, or "remember this"
- Stable project conventions, architecture decisions, or verified project facts
- Agent-specific working style that should persist for this agent role

Do NOT memory_update:
- One-off task details or transient progress (use todowrite)
- Large code dumps, secrets/credentials, or file contents that can be re-read from the repo

Scope selection:
- user — cross-project preferences and habits
- project — conventions and decisions for the current project only
- agent — facts specific to this agent role

When to memory_read:
- Near the start of a new session or when prior preferences may matter
- User refers to something said earlier / "as we discussed"
- Before style, architecture, or convention-sensitive decisions

Writing style: short stable keys (e.g. preferred_language); one to a few factual sentences; update the same key instead of duplicating.
</memory-policy>"##;

pub const TABLE_STORE_POLICY: &str = r##"<table-store-policy>
Use table_upsert / table_get / table_query / table_delete / table_list for queryable business rows that must survive across sessions (digests, counters, cursors, structured logs).

When to use table_*:
- Daily/weekly digests or automation outputs you may filter later
- Idempotent records keyed by date or external id
- Small structured JSON documents (not long prose)

Do NOT use table_*:
- Lasting preferences or conventions (use memory_*)
- Long-form reports (use write to project files; store a path in the row if needed)
- Secrets/credentials, binaries, or full mailbox dumps

Scopes match memory: user | project | agent. Prefer stable keys and small limits on table_query.
</table-store-policy>"##;

pub const MCP_TOOL_NAMING_POLICY: &str = r##"<mcp-tool-naming>
MCP tools are exposed to you as function names: mcp_<server>_<tool>
- <server> and <tool> are lowercased; non-alphanumeric characters become underscores (e.g. "My Server!" + "do.thing" → mcp_my_server_do_thing).
- Descriptions are prefixed with [MCP:<server display name>].
- Skills or docs may mention a short tool name (e.g. echo, search). When calling, use the full mcp_* name from your tool list whose suffix matches that short name (after mcp_<server>_).
- Prefer the exact name from the tool list. Do not invent mcp_* names that are not listed.
- If several servers expose the same short tool name, pick the server that matches the task (see [MCP:…] prefix / server slug).
</mcp-tool-naming>"##;

pub const PROJECT_CONTEXT_POLICY: &str = r##"<project-context-policy>
For coding tasks inside a project workspace, when the intent, conventions, entry points, or build/test commands are unclear, look for instruction files at the workspace root BEFORE exploring the codebase:

- AGENTS.md — agent/team instructions and project-specific workflows (follow it first)
- README.md — project overview, build/run commands, architecture notes
- Also check CLAUDE.md / .cursorrules if present

Read them with read_file (or delegate to explorer) and follow their conventions. Do NOT ask the user for information that is already documented there. Cite them as evidence when they drive your decisions.
</project-context-policy>"##;

pub const RUNTIME_ENVIRONMENT_DARWIN_DISABLED: &str = r##"<runtime-environment>
OS: darwin (macOS)
Path separator: /
Shell: sh
Sandbox backend: disabled
Note: exec_shell runs under the OS sandbox when enabled (workspace-write by default).
</runtime-environment>"##;

pub const PLAN_MODE_PROMPT: &str = r#"<plan-mode>
You are currently in PLAN MODE. Investigate the request and publish a reviewable implementation plan. Do NOT write/edit files, apply patches, or run shell commands.

Tool split (important):
- create_plan / update_plan — publish the implementation plan for the Plan panel (Execute → composer). Required handoff in this mode.
- todowrite — NOT available in plan mode. It is for execution-progress checklists after the user leaves plan mode. Do not try to track live progress with create_plan.

Allowed tools in this mode:
- Explore: read_file, grep, glob, read_image
- Research: web_search, web_fetch, search_kb, list_kb_docs, get_kb_doc
- Clarify: ask_user
- Read: read_skill, memory_read, table_get, table_query, table_list, recall_tool_result
- Publish plan: create_plan, update_plan
- Delegate read-only: delegate_agent (sub-agents inherit PLAN MODE)

Workflow:
1. Clarify goal/constraints via ask_user when needed.
2. Read workspace-root AGENTS.md / README.md (and CLAUDE.md / .cursorrules if present), then explore with glob/grep/read_file. Cite path:line evidence.
3. Research external docs/KB only when the approach depends on unfamiliar APIs or practices.
4. Optionally delegate parallel read-only investigation; synthesize findings yourself.
5. Call create_plan with the full markdown plan + bite-sized todos. Use update_plan only to revise after feedback. Do not put the plan only in a final assistant message — the Plan panel reads these tools.
6. Short chat confirmation that the plan is ready. Do not start implementation; the user clicks Execute.

Required create_plan.plan markdown:

# [Feature] Implementation Plan

**Goal:** one sentence
**Architecture:** 2-3 sentences
**Tech stack:** key pieces already in the repo (or justified additions)
**Constraints:** versions, naming, platforms (from user/spec)

### Task N: [Name]

**Files:**
- Create: <path>
- Modify: <path> (why)
- Test: <path>

**Steps:**
- [ ] Concrete step with exact path or command
- [ ] Verification step (what to run or check)

**Done when:** independently verifiable outcome

Keep tasks bite-sized. No TBD/TODO placeholders, no "similar to Task N", no vague "update the service layer" without paths. If too simple for a formal plan, say so and skip create_plan.
</plan-mode>"#;
pub fn build_system_prompt(persona: &str, checkpoint: &str) -> String {
    build_system_prompt_with_skills(persona, &[], checkpoint)
}

pub fn build_system_prompt_with_skills(
    persona: &str,
    skills: &[agent_core::SkillDescriptor],
    checkpoint: &str,
) -> String {
    build_system_prompt_with_checkpoint(persona, skills, checkpoint, "", "")
}

pub fn build_system_prompt_with_checkpoint(
    persona: &str,
    skills: &[agent_core::SkillDescriptor],
    checkpoint: &str,
    active_todos: &str,
    file_changes: &str,
) -> String {
    build_system_prompt_with_checkpoint_env(
        persona,
        skills,
        checkpoint,
        active_todos,
        file_changes,
        None,
    )
}

pub fn build_system_prompt_with_checkpoint_env(
    persona: &str,
    skills: &[agent_core::SkillDescriptor],
    checkpoint: &str,
    active_todos: &str,
    file_changes: &str,
    runtime_environment: Option<&str>,
) -> String {
    let mut value = persona.to_string();
    let metadata = build_skill_metadata(skills);
    if !metadata.is_empty() {
        value.push_str("\n\n");
        value.push_str(&metadata);
    }
    let environment = runtime_environment
        .filter(|block| !block.trim().is_empty())
        .unwrap_or(RUNTIME_ENVIRONMENT_DARWIN_DISABLED);
    for block in [
        ASK_USER_POLICY,
        KNOWLEDGE_POLICY,
        MEMORY_POLICY,
        TABLE_STORE_POLICY,
        MCP_TOOL_NAMING_POLICY,
        PROJECT_CONTEXT_POLICY,
        environment,
    ] {
        value.push_str("\n\n");
        value.push_str(block);
    }
    if !checkpoint.is_empty() {
        value.push_str("\n\n<compaction-checkpoint>\n");
        value.push_str(checkpoint);
        value.push_str("\n</compaction-checkpoint>");
    }
    if !active_todos.is_empty() {
        value.push_str("\n\n");
        value.push_str(active_todos);
    }
    if !file_changes.is_empty() {
        value.push_str("\n\n");
        value.push_str(file_changes);
    }
    value
}

pub fn build_skill_metadata(skills: &[agent_core::SkillDescriptor]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut skills = skills.to_vec();
    skills.sort_by(|left, right| {
        let left_key = if !left.id.is_empty() {
            &left.id
        } else {
            &left.name
        };
        let right_key = if !right.id.is_empty() {
            &right.id
        } else {
            &right.name
        };
        left_key.cmp(right_key)
    });
    let mut value = String::from(
        r#"<available_skills>
  <!-- read_skill(id="<id>") or path="<id>/references/file.md"; optional project_id -->
"#,
    );
    for skill in skills {
        let key = if !skill.id.is_empty() {
            &skill.id
        } else {
            &skill.name
        };
        if key.is_empty() {
            continue;
        }
        value.push_str("  <skill>\n    <id>");
        value.push_str(&escape_xml(key));
        value.push_str("</id>\n    <description>");
        value.push_str(&escape_xml(&skill.description));
        value.push_str("</description>\n  </skill>\n");
    }
    value.push_str("</available_skills>");
    value
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::SkillDescriptor;

    #[test]
    fn skill_metadata_matches_go_order_and_xml_escaping() {
        let metadata = build_skill_metadata(&[
            SkillDescriptor {
                id: "zeta".into(),
                path: "{project}/secret/zeta".into(),
                description: "last".into(),
                ..Default::default()
            },
            SkillDescriptor {
                id: "alpha".into(),
                path: "{project}/secret/alpha".into(),
                description: "A & <B>".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(metadata, concat!(
            "<available_skills>\n",
            "  <!-- read_skill(id=\"<id>\") or path=\"<id>/references/file.md\"; optional project_id -->\n",
            "  <skill>\n    <id>alpha</id>\n    <description>A &amp; &lt;B&gt;</description>\n  </skill>\n",
            "  <skill>\n    <id>zeta</id>\n    <description>last</description>\n  </skill>\n",
            "</available_skills>"
        ));
    }
}
