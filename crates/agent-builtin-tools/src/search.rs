use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use agent_core::{ToolAccess, ToolContext, ToolKind};
use agent_runtime::{RunError, ToolHandler, ToolResult};
use agent_tool_registry::ToolDescriptor;
use async_trait::async_trait;
use model_types::Tool;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "vendor",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    "target",
    ".next",
];

#[derive(Clone, Copy)]
enum SearchOperation {
    Grep,
    Glob,
}
struct SearchToolHandler {
    operation: SearchOperation,
}
#[async_trait]
impl ToolHandler for SearchToolHandler {
    fn name(&self) -> &str {
        match self.operation {
            SearchOperation::Grep => "grep",
            SearchOperation::Glob => "glob",
        }
    }
    fn describe(&self, arguments: &Value) -> String {
        let pattern = string_arg(arguments, "pattern");
        match self.operation {
            SearchOperation::Grep => format!("\"{pattern}\" in {}", {
                let path = string_arg(arguments, "path");
                if path.is_empty() {
                    ".".into()
                } else {
                    path
                }
            }),
            SearchOperation::Glob => pattern,
        }
    }
    fn schema(&self) -> Tool {
        match self.operation {
            SearchOperation::Grep => Tool {
                name: "grep".into(),
                description: Some("Searches project file contents with regular expressions. Returns paths, line numbers, matching lines and optional context. Respects .gitignore by default.".into()),
                parameters: json!({"type":"object","properties":{
                    "pattern":{"type":"string"},"path":{"type":"string"},"include":{"type":"string"},
                    "context_lines":{"type":"integer","default":0},"case_insensitive":{"type":"boolean","default":false},
                    "max":{"type":"integer","default":100},"respect_gitignore":{"type":"boolean","default":true}
                },"required":["pattern"]}),
            },
            SearchOperation::Glob => Tool {
                name: "glob".into(),
                description: Some("Finds project paths with glob patterns such as **/*.rs or src/**/*.ts. Includes dotfiles.".into()),
                parameters: json!({"type":"object","properties":{
                    "pattern":{"type":"string"},"path":{"type":"string"},"max":{"type":"integer","default":50}
                },"required":["pattern"]}),
            },
        }
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let pattern = string_arg(&arguments, "pattern");
        if pattern.is_empty() {
            return Err(RunError::Tool("pattern is required".into()));
        }
        let workspace = context.require_workspace().map_err(RunError::Tool)?;
        let path = string_arg(&arguments, "path");
        let root = workspace
            .resolve_read_path(if path.is_empty() { "." } else { &path })
            .map_err(RunError::Tool)?;
        match self.operation {
            SearchOperation::Grep => grep(&root, &pattern, &arguments, cancellation).await,
            SearchOperation::Glob => glob(&root, &pattern, &arguments),
        }
    }
}

#[derive(Debug, Clone)]
struct GrepMatch {
    file: String,
    line: usize,
    content: String,
    context: Vec<String>,
}

fn resolve_ripgrep_bin() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("WORK_RIPGREP_BIN") {
        let value = value.trim();
        if !value.is_empty() {
            let path = PathBuf::from(value);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let name = if cfg!(windows) { "rg.exe" } else { "rg" };
    let usable = |path: &Path| -> bool {
        std::fs::metadata(path)
            .map(|meta| meta.is_file() && meta.len() >= 1024 * 1024)
            .unwrap_or(false)
    };
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            let candidate = PathBuf::from(home)
                .join(".danmo-work")
                .join("bin")
                .join(name);
            if usable(&candidate) {
                return Some(candidate);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for relative in [
                PathBuf::from(name),
                PathBuf::from("rg").join(name),
                PathBuf::from("resources").join("rg").join(name),
                PathBuf::from("..").join("Resources").join("rg").join(name),
                PathBuf::from("..").join("resources").join("rg").join(name),
            ] {
                let candidate = dir.join(relative);
                if usable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Debug)]
enum RipgrepFailure {
    Failed,
    Cancelled,
}

struct RipgrepOptions<'a> {
    pattern: &'a str,
    root: &'a Path,
    include_matcher: Option<&'a globset::GlobMatcher>,
    context_lines: usize,
    case_insensitive: bool,
    max_results: usize,
    respect_ignore: bool,
}

fn ripgrep_args(options: &RipgrepOptions<'_>) -> Vec<String> {
    let mut args = vec![
        "--json".into(),
        "--no-heading".into(),
        "--no-messages".into(),
        "-e".into(),
        options.pattern.to_string(),
    ];
    for excluded in EXCLUDED_DIRS {
        args.push("--glob".into());
        args.push(format!("!**/{excluded}/**"));
    }
    if options.context_lines > 0 {
        args.push(format!("-C{}", options.context_lines));
    }
    if options.case_insensitive {
        args.push("-i".into());
    }
    args.push("--hidden".into());
    if options.respect_ignore {
        args.push("--no-require-git".into());
    } else {
        args.push("--no-ignore".into());
    }
    args.push(options.root.to_string_lossy().into_owned());
    args
}

fn parse_ripgrep_line(
    line: &str,
    options: &RipgrepOptions<'_>,
    results: &mut Vec<GrepMatch>,
    last_index: &mut Option<usize>,
    pending: &mut Vec<String>,
) -> Option<usize> {
    let value: Value = serde_json::from_str(line).ok()?;
    match value.get("type").and_then(Value::as_str)? {
        "begin" => {
            *last_index = None;
            pending.clear();
        }
        "match" => {
            let data = value.get("data")?;
            let text = data
                .pointer("/lines/text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if text.is_empty() {
                return None;
            }
            let file = data
                .pointer("/path/text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if options.include_matcher.is_some_and(|matcher| {
                !matcher.is_match(Path::new(&file).file_name().unwrap_or_default())
            }) {
                return None;
            }
            let line_number = data
                .get("line_number")
                .and_then(Value::as_u64)
                .unwrap_or_default() as usize;
            let content = text.trim_end_matches(['\r', '\n']).to_string();
            results.push(GrepMatch {
                file,
                line: line_number,
                content,
                context: std::mem::take(pending),
            });
            *last_index = Some(results.len() - 1);
            return Some(1);
        }
        "context" => {
            if options.context_lines == 0 {
                return None;
            }
            let data = value.get("data")?;
            if let Some(path) = data.pointer("/path/text").and_then(Value::as_str) {
                if options.include_matcher.is_some_and(|matcher| {
                    !matcher.is_match(Path::new(path).file_name().unwrap_or_default())
                }) {
                    return None;
                }
            }
            let text = data
                .pointer("/lines/text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let line = text.trim_end_matches(['\r', '\n']);
            let prefix = if line.trim().is_empty() { "  " } else { "│ " };
            let entry = format!("{prefix}{line}");
            if let Some(index) = *last_index {
                results[index].context.push(entry);
            } else {
                pending.push(entry);
            }
        }
        _ => {}
    }
    None
}

async fn run_ripgrep(
    bin: &Path,
    options: RipgrepOptions<'_>,
    cancellation: CancellationToken,
) -> Result<(Vec<GrepMatch>, usize), RipgrepFailure> {
    let mut command = Command::new(bin);
    command
        .args(ripgrep_args(&options))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    let pattern = options.pattern.to_string();
    let root = options.root.to_path_buf();
    let include_matcher = options.include_matcher.cloned();
    let context_lines = options.context_lines;
    let case_insensitive = options.case_insensitive;
    let max_results = options.max_results;
    let respect_ignore = options.respect_ignore;
    let joined = tokio::task::spawn_blocking(move || {
        let options = RipgrepOptions {
            pattern: &pattern,
            root: &root,
            include_matcher: include_matcher.as_ref(),
            context_lines,
            case_insensitive,
            max_results,
            respect_ignore,
        };
        let mut child = command.spawn().map_err(|_| RipgrepFailure::Failed)?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Err(RipgrepFailure::Failed);
        };
        let reader = BufReader::new(stdout);
        let mut results = vec![];
        let mut count = 0usize;
        let mut last_index = None;
        let mut pending = vec![];
        let mut killed = false;
        for line in reader.lines() {
            if cancellation.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RipgrepFailure::Cancelled);
            }
            let Ok(line) = line else { break };
            if count >= max_results {
                let _ = child.kill();
                killed = true;
                break;
            }
            if let Some(found) =
                parse_ripgrep_line(&line, &options, &mut results, &mut last_index, &mut pending)
            {
                count += found;
            }
        }
        let status = child.wait();
        if !killed && !std::thread::panicking() {
            match status {
                Ok(status) if !status.success() => {
                    return Err(RipgrepFailure::Failed);
                }
                Err(_) => return Err(RipgrepFailure::Failed),
                _ => {}
            }
        }
        Ok((results, count))
    });
    match joined.await {
        Ok(result) => result,
        Err(_) => Err(RipgrepFailure::Failed),
    }
}

fn format_grep_results(
    results: &[GrepMatch],
    context_lines: usize,
    count: usize,
    max_results: usize,
) -> String {
    if results.is_empty() {
        return "No matches found".into();
    }
    let mut output = String::new();
    for (index, item) in results.iter().enumerate() {
        output.push_str(&format!("{}:{}: {}\n", item.file, item.line, item.content));
        if context_lines > 0 && !item.context.is_empty() {
            for line in &item.context {
                output.push_str(line);
                output.push('\n');
            }
        }
        if index + 1 < results.len() {
            output.push('\n');
        }
    }
    if count >= max_results {
        output.push_str(&format!(
            "\n[Truncated: {count} matches shown. Use a more specific pattern or path to narrow results]"
        ));
    }
    output
}

fn grep_result(content: String, meta: Value) -> Result<ToolResult, RunError> {
    Ok(ToolResult {
        content,
        parts: vec![],
        meta,
    })
}

async fn grep(
    root: &Path,
    pattern: &str,
    arguments: &Value,
    cancellation: CancellationToken,
) -> Result<ToolResult, RunError> {
    let case_insensitive = arguments
        .get("case_insensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let regex = regex::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|error| RunError::Tool(format!("invalid regex: {error}")))?;
    let include = string_arg(arguments, "include");
    let context_lines = arguments
        .get("context_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let max_results = arguments
        .get("max")
        .and_then(Value::as_u64)
        .filter(|max| *max > 0)
        .unwrap_or(100) as usize;
    let respect_ignore = arguments
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let include_matcher = if include.is_empty() {
        None
    } else {
        Some(
            globset::GlobBuilder::new(&include)
                .literal_separator(true)
                .build()
                .map_err(|error| RunError::Tool(format!("invalid include glob: {error}")))?
                .compile_matcher(),
        )
    };
    if let Some(bin) = resolve_ripgrep_bin() {
        let rg_pattern = if case_insensitive {
            format!("(?i){pattern}")
        } else {
            pattern.to_string()
        };
        let options = RipgrepOptions {
            pattern: &rg_pattern,
            root,
            include_matcher: include_matcher.as_ref(),
            context_lines,
            case_insensitive,
            max_results,
            respect_ignore,
        };
        match run_ripgrep(&bin, options, cancellation.clone()).await {
            Ok((results, count)) => {
                let content = format_grep_results(&results, context_lines, count, max_results);
                return grep_result(
                    content,
                    json!({
                        "total_matches": count,
                        "truncated": count >= max_results,
                        "engine": "ripgrep",
                    }),
                );
            }
            Err(RipgrepFailure::Cancelled) => return Err(RunError::Cancelled),
            Err(RipgrepFailure::Failed) => {}
        }
    }

    let include = include_matcher;
    let mut walker = ignore::WalkBuilder::new(root);
    walker
        .hidden(false)
        .git_ignore(respect_ignore)
        .git_global(false)
        .git_exclude(respect_ignore)
        .ignore(respect_ignore)
        .parents(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            !entry.file_type().is_some_and(|kind| kind.is_dir())
                || !EXCLUDED_DIRS.contains(&entry.file_name().to_string_lossy().as_ref())
        })
        .sort_by_file_path(|left, right| left.cmp(right));
    let mut results: Vec<GrepMatch> = vec![];
    let mut count = 0usize;
    'files: for entry in walker.build().filter_map(Result::ok) {
        if cancellation.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        let path = entry.path();
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            continue;
        }
        if path
            .strip_prefix(root)
            .unwrap_or(path)
            .components()
            .any(|component| {
                EXCLUDED_DIRS.contains(&component.as_os_str().to_string_lossy().as_ref())
            })
        {
            continue;
        }
        if include
            .as_ref()
            .is_some_and(|include| !include.is_match(path.file_name().unwrap_or_default()))
        {
            continue;
        }
        let Ok(data) = std::fs::read(path) else {
            continue;
        };
        if data.iter().take(4096).any(|byte| *byte == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&data);
        let lines: Vec<&str> = text.split('\n').collect();
        for (index, line) in lines.iter().enumerate() {
            if count >= max_results {
                break 'files;
            }
            if !regex.is_match(line) {
                continue;
            }
            let mut context = vec![];
            if context_lines > 0 {
                let from = index.saturating_sub(context_lines);
                let to = (index + context_lines + 1).min(lines.len());
                for (surrounding, value) in lines.iter().enumerate().take(to).skip(from) {
                    if surrounding == index {
                        continue;
                    }
                    let prefix = if value.trim().is_empty() {
                        "  "
                    } else {
                        "│ "
                    };
                    context.push(format!("{prefix}{value}"));
                }
            }
            results.push(GrepMatch {
                file: path.to_string_lossy().into_owned(),
                line: index + 1,
                content: line.trim().to_string(),
                context,
            });
            count += 1;
        }
    }
    let content = format_grep_results(&results, context_lines, count, max_results);
    grep_result(
        content,
        json!({
            "total_matches": count,
            "truncated": count >= max_results,
            "engine": "go",
        }),
    )
}

fn glob(root: &Path, pattern: &str, arguments: &Value) -> Result<ToolResult, RunError> {
    let relative_pattern = if Path::new(pattern).is_absolute() {
        Path::new(pattern)
            .strip_prefix(root)
            .map_err(|_| RunError::Tool("glob pattern is outside project directory".into()))?
            .to_string_lossy()
            .replace('\\', "/")
    } else {
        if pattern.split(['/', '\\']).any(|part| part == "..") {
            return Err(RunError::Tool(
                "glob pattern is outside project directory".into(),
            ));
        }
        pattern.replace('\\', "/")
    };
    let matcher = globset::GlobBuilder::new(&relative_pattern)
        .literal_separator(false)
        .build()
        .map_err(|error| RunError::Tool(format!("invalid glob: {error}")))?
        .compile_matcher();
    let max = arguments
        .get("max")
        .and_then(Value::as_u64)
        .filter(|max| *max > 0)
        .unwrap_or(50) as usize;
    let mut matches = vec![];
    for entry in WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
    {
        if entry.path() == root {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|error| RunError::Tool(error.to_string()))?;
        if matcher.is_match(relative) {
            matches.push(entry.path().to_string_lossy().into_owned());
        }
    }
    matches.sort();
    let total = matches.len();
    let truncated = total > max;
    matches.truncate(max);
    let mut output = matches.join("\n");
    if truncated {
        output.push_str(&format!(
            "\n\n[Truncated: {max}/{total} results shown. Use a more specific path/pattern]"
        ));
    }
    Ok(result(output))
}

fn result(content: String) -> ToolResult {
    ToolResult {
        content,
        parts: vec![],
        meta: Value::Null,
    }
}
fn string_arg(arguments: &Value, key: &str) -> String {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
}
pub(crate) fn definitions() -> Vec<(ToolDescriptor, Arc<dyn ToolHandler>)> {
    let mut definitions = vec![];
    for operation in [SearchOperation::Grep, SearchOperation::Glob] {
        let handler: Arc<dyn ToolHandler> = Arc::new(SearchToolHandler { operation });
        definitions.push(crate::tool_entry(
            handler,
            "Search workspace file contents and paths",
            "low",
            ToolKind::Read,
            vec![ToolAccess::FilesystemRead],
        ));
    }
    definitions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;

    #[tokio::test]
    async fn grep_and_glob_respect_scope_ignores_context_and_limits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("src/main.rs"), "before\nNeedle one\nafter\n").unwrap();
        std::fs::write(root.join("src/other.txt"), "needle two\n").unwrap();
        std::fs::write(root.join(".hidden.rs"), "needle hidden\n").unwrap();
        std::fs::write(root.join("ignored.rs"), "needle ignored\n").unwrap();
        std::fs::write(root.join("node_modules/skip.rs"), "needle skip\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
        let context = TestWorkspace::tool_context(root, "project-1", "turn-1");
        let grep_handler = SearchToolHandler {
            operation: SearchOperation::Grep,
        };
        let matches = grep_handler
            .execute(
                json!({"pattern":"needle","path":"src","include":"*.rs","case_insensitive":true,"context_lines":1}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches.content.contains("main.rs:2: Needle one"));
        assert!(matches.content.contains("│ before"));
        assert!(matches.content.contains("│ after"));
        assert!(!matches.content.contains("other.txt"));
        let expected_engine = if resolve_ripgrep_bin().is_some() {
            "ripgrep"
        } else {
            "go"
        };
        assert_eq!(matches.meta["engine"], expected_engine);
        assert_eq!(matches.meta["total_matches"], 1);
        let included = grep_handler
            .execute(
                json!({"pattern":"needle","include":"*.rs"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(included.content.contains(".hidden.rs"));
        assert!(!included.content.contains("ignored.rs"));
        assert!(!included.content.contains("node_modules"));
        assert_eq!(included.meta["engine"], expected_engine);
        let ignored = grep_handler
            .execute(
                json!({"pattern":"needle","include":"ignored.rs","respect_gitignore":false}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(ignored.content.contains("ignored.rs"));
        let limited_matches = grep_handler
            .execute(
                json!({"pattern":"needle","include":"*.rs","max":1}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(limited_matches.meta["truncated"], true);
        assert_eq!(limited_matches.meta["total_matches"], 1);
        let glob_handler = SearchToolHandler {
            operation: SearchOperation::Glob,
        };
        let paths = glob_handler
            .execute(
                json!({"pattern":"**/*.rs"}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(paths.content.contains("src/main.rs"));
        assert!(paths.content.contains(".hidden.rs"));
        assert!(paths.content.contains("ignored.rs"));
        assert!(paths.content.contains("node_modules/skip.rs"));
        let limited = glob_handler
            .execute(
                json!({"pattern":"**/*.rs","max":1}),
                &context,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(limited.content.contains("[Truncated: 1/"));
        assert!(glob_handler
            .execute(
                json!({"pattern":"../outside/*.rs"}),
                &context,
                CancellationToken::new()
            )
            .await
            .is_err());
    }
}
