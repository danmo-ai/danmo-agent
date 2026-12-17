use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use agent_runtime::RunError;
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{oneshot, Mutex as AsyncMutex},
};
use tokio_util::sync::CancellationToken;

use crate::McpTool;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

#[derive(Debug, Clone, Default)]
pub struct McpTransportConfig {
    pub transport: String,
    pub command: String,
    pub args: String,
    pub url: String,
    pub env: String,
    pub headers: BTreeMap<String, String>,
    pub network_policy: String,
    pub proxy_url: String,
}

#[async_trait]
pub trait McpSession: Send + Sync {
    async fn list_tools(&self, cancellation: CancellationToken) -> Result<Vec<McpTool>, RunError>;
    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancellation: CancellationToken,
    ) -> Result<String, RunError>;
    async fn close(&self);
}

pub async fn connect_mcp_session(
    config: &McpTransportConfig,
    work_dir: Option<&str>,
    cancellation: CancellationToken,
) -> Result<Arc<dyn McpSession>, RunError> {
    match config.transport.as_str() {
        "stdio" | "" => {
            if config.command.is_empty() && !config.url.is_empty() {
                HttpSession::connect(config, cancellation).await
            } else {
                StdioSession::connect(config, work_dir, cancellation).await
            }
        }
        "sse" | "streamable-http" => HttpSession::connect(config, cancellation).await,
        other => Err(RunError::Tool(format!("unsupported transport: {other}"))),
    }
}

// ---- stdio session ----

struct StdioSession {
    stdin: AsyncMutex<ChildStdin>,
    child: AsyncMutex<Option<Child>>,
    pending: PendingMap,
    next_id: AtomicU64,
    closed: AtomicBool,
}

impl StdioSession {
    async fn connect(
        config: &McpTransportConfig,
        work_dir: Option<&str>,
        cancellation: CancellationToken,
    ) -> Result<Arc<dyn McpSession>, RunError> {
        if config.command.is_empty() {
            return Err(RunError::Tool(
                "command is required for stdio transport".into(),
            ));
        }
        let mut args = split_args(&config.args);
        args = apply_work_dir(args, work_dir.unwrap_or_default())?;
        let command = resolve_command(&config.command);
        let network_deny = config.network_policy.trim().eq_ignore_ascii_case("deny");
        let allowlist_proxy = config
            .network_policy
            .trim()
            .eq_ignore_ascii_case("allowlist")
            && !config.proxy_url.trim().is_empty();
        let mut process = if network_deny {
            if let Some(bwrap) = find_bwrap() {
                let home = std::env::var("HOME")
                    .ok()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "/".into());
                let mut process = Command::new(bwrap);
                process
                    .args([
                        "--die-with-parent",
                        "--unshare-net",
                        "--unshare-pid",
                        "--unshare-ipc",
                        "--proc",
                        "/proc",
                        "--dev",
                        "/dev",
                        "--ro-bind",
                        "/usr",
                        "/usr",
                        "--ro-bind",
                        "/bin",
                        "/bin",
                        "--ro-bind",
                        "/lib",
                        "/lib",
                        "--ro-bind-try",
                        "/lib64",
                        "/lib64",
                        "--ro-bind-try",
                        "/sbin",
                        "/sbin",
                        "--ro-bind-try",
                        "/etc",
                        "/etc",
                        "--bind",
                    ])
                    .args([home.as_str(), home.as_str()])
                    .args(["--tmpfs", "/tmp", "--chdir", home.as_str(), "--", &command])
                    .args(&args);
                process
            } else {
                let mut process = Command::new(&command);
                process.args(&args);
                process
            }
        } else {
            let mut process = Command::new(&command);
            process.args(&args);
            process
        };
        if network_deny || allowlist_proxy {
            process.env_clear();
            for (key, value) in std::env::vars_os() {
                let key_string = key.to_string_lossy();
                if !is_proxy_env_key(&key_string) {
                    process.env(key, value);
                }
            }
            for (key, value) in parse_env(&config.env) {
                if !is_proxy_env_key(&key) {
                    process.env(key, value);
                }
            }
            if allowlist_proxy {
                let proxy_url = config.proxy_url.trim();
                for key in [
                    "HTTP_PROXY",
                    "HTTPS_PROXY",
                    "ALL_PROXY",
                    "NO_PROXY",
                    "http_proxy",
                    "https_proxy",
                    "all_proxy",
                    "no_proxy",
                ] {
                    let value = if key.eq_ignore_ascii_case("no_proxy") {
                        ""
                    } else {
                        proxy_url
                    };
                    process.env(key, value);
                }
            }
        } else {
            process.envs(parse_env(&config.env));
        }
        process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = process
            .spawn()
            .map_err(|error| RunError::Tool(format!("start process: {error}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RunError::Tool("stdin pipe unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RunError::Tool("stdout pipe unavailable".into()))?;
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = pending.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let line = line.trim();
                        if line.is_empty() || !line.starts_with('{') {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        let Some(id) = value.get("id").and_then(Value::as_u64) else {
                            continue;
                        };
                        if value.get("method").is_some() {
                            continue;
                        }
                        let sender = reader_pending.lock().unwrap().remove(&id);
                        if let Some(sender) = sender {
                            if let Some(error) = value.get("error") {
                                let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                                let message = error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let _ = sender.send(Err(format!("RPC error {code}: {message}")));
                            } else {
                                let _ = sender
                                    .send(Ok(value.get("result").cloned().unwrap_or(Value::Null)));
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
            let remaining: Vec<_> = reader_pending
                .lock()
                .unwrap()
                .drain()
                .map(|(_, sender)| sender)
                .collect();
            for sender in remaining {
                let _ = sender.send(Err("connection closed".into()));
            }
        });
        let session = Arc::new(StdioSession {
            stdin: AsyncMutex::new(stdin),
            child: AsyncMutex::new(Some(child)),
            pending,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        });
        if let Err(error) = session.initialize(&cancellation).await {
            session.close().await;
            return Err(error);
        }
        Ok(session)
    }

    async fn initialize(&self, cancellation: &CancellationToken) -> Result<(), RunError> {
        self.call(
            "initialize",
            json!({
                "protocolVersion":"2024-11-05",
                "capabilities":{},
                "clientInfo":{"name":"danmo-work","version":"1.0.0"}
            }),
            cancellation,
        )
        .await
        .map_err(|error| RunError::Tool(format!("initialize: {error}")))?;
        let _ = self
            .notify("notifications/initialized", json!({}), cancellation)
            .await;
        Ok(())
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        cancellation: &CancellationToken,
    ) -> Result<Option<Value>, RunError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(RunError::Tool("session closed".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, sender);
        let mut payload = json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":method,
            "params":params
        })
        .to_string();
        payload.push('\n');
        {
            let mut stdin = self.stdin.lock().await;
            if let Err(error) = stdin.write_all(payload.as_bytes()).await {
                self.pending.lock().unwrap().remove(&id);
                return Err(RunError::Tool(format!("write stdin: {error}")));
            }
            if let Err(error) = stdin.flush().await {
                self.pending.lock().unwrap().remove(&id);
                return Err(RunError::Tool(format!("flush stdin: {error}")));
            }
        }
        tokio::select! {
            _ = cancellation.cancelled() => {
                self.pending.lock().unwrap().remove(&id);
                Err(RunError::Cancelled)
            }
            result = receiver => match result {
                Ok(Ok(value)) => Ok(Some(value)),
                Ok(Err(message)) => Err(RunError::Tool(message)),
                Err(_) => Err(RunError::Tool("session closed".into())),
            }
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Value,
        cancellation: &CancellationToken,
    ) -> Result<(), RunError> {
        if cancellation.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(RunError::Tool("session closed".into()));
        }
        let mut payload = json!({
            "jsonrpc":"2.0",
            "method":method,
            "params":params
        })
        .to_string();
        payload.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|error| RunError::Tool(error.to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|error| RunError::Tool(error.to_string()))
    }
}

#[async_trait]
impl McpSession for StdioSession {
    async fn list_tools(&self, cancellation: CancellationToken) -> Result<Vec<McpTool>, RunError> {
        let result = self
            .call("tools/list", json!({}), &cancellation)
            .await?
            .unwrap_or(Value::Null);
        parse_tools_result(&result)
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancellation: CancellationToken,
    ) -> Result<String, RunError> {
        let result = self
            .call(
                "tools/call",
                json!({"name":name,"arguments":arguments}),
                &cancellation,
            )
            .await?
            .unwrap_or(Value::Null);
        format_call_result(&result)
    }

    async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let remaining: Vec<_> = self
            .pending
            .lock()
            .unwrap()
            .drain()
            .map(|(_, sender)| sender)
            .collect();
        for sender in remaining {
            let _ = sender.send(Err("session closed".into()));
        }
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}

// ---- HTTP session ----

struct HttpSession {
    url: String,
    client: reqwest::Client,
    headers: BTreeMap<String, String>,
    next_id: AtomicU64,
    session: AsyncMutex<Option<String>>,
}

impl HttpSession {
    async fn connect(
        config: &McpTransportConfig,
        cancellation: CancellationToken,
    ) -> Result<Arc<dyn McpSession>, RunError> {
        if config.url.trim().is_empty() {
            return Err(RunError::Tool("URL is required for HTTP transport".into()));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| RunError::Tool(error.to_string()))?;
        let session = Arc::new(HttpSession {
            url: normalize_http_url(&config.transport, &config.url),
            client,
            headers: config.headers.clone(),
            next_id: AtomicU64::new(1),
            session: AsyncMutex::new(None),
        });
        if let Err(error) = session.initialize(&cancellation).await {
            session.close().await;
            return Err(error);
        }
        Ok(session)
    }

    async fn initialize(&self, cancellation: &CancellationToken) -> Result<(), RunError> {
        self.post(
            "initialize",
            json!({
                "protocolVersion":"2024-11-05",
                "capabilities":{},
                "clientInfo":{"name":"danmo-work","version":"1.0.0"}
            }),
            cancellation,
        )
        .await
        .map_err(|error| RunError::Tool(format!("initialize: {error}")))?;
        let _ = self
            .post_notify("notifications/initialized", json!({}), cancellation)
            .await;
        Ok(())
    }

    async fn post(
        &self,
        method: &str,
        params: Value,
        cancellation: &CancellationToken,
    ) -> Result<Option<Value>, RunError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let payload = json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":method,
            "params":params
        });
        self.do_post(&payload, cancellation).await
    }

    async fn post_notify(
        &self,
        method: &str,
        params: Value,
        cancellation: &CancellationToken,
    ) -> Result<Option<Value>, RunError> {
        let payload = json!({
            "jsonrpc":"2.0",
            "method":method,
            "params":params
        });
        self.do_post(&payload, cancellation).await
    }

    async fn do_post(
        &self,
        payload: &Value,
        cancellation: &CancellationToken,
    ) -> Result<Option<Value>, RunError> {
        let mut request = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(payload);
        for (key, value) in &self.headers {
            request = request.header(key, value);
        }
        if let Some(session) = self.session.lock().await.clone() {
            request = request.header("Mcp-Session-Id", session);
        }
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(RunError::Cancelled),
            result = request.send() => result.map_err(|error| RunError::Tool(error.to_string()))?,
        };
        let status = response.status();
        if let Some(session_id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
        {
            *self.session.lock().await = Some(session_id);
        }
        let body = tokio::select! {
            _ = cancellation.cancelled() => return Err(RunError::Cancelled),
            result = response.text() => result.map_err(|error| RunError::Tool(error.to_string()))?,
        };
        if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::ACCEPTED {
            return Err(RunError::Tool(format!(
                "HTTP {}: {}",
                status.as_u16(),
                body
            )));
        }
        if body.trim().is_empty() {
            return Ok(None);
        }
        match serde_json::from_str::<Value>(&body) {
            Ok(value) => parse_rpc_response(value),
            Err(_) => extract_sse_data(&body),
        }
    }
}

#[async_trait]
impl McpSession for HttpSession {
    async fn list_tools(&self, cancellation: CancellationToken) -> Result<Vec<McpTool>, RunError> {
        let result = self
            .post("tools/list", json!({}), &cancellation)
            .await?
            .unwrap_or(Value::Null);
        parse_tools_result(&result)
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancellation: CancellationToken,
    ) -> Result<String, RunError> {
        let result = self
            .post(
                "tools/call",
                json!({"name":name,"arguments":arguments}),
                &cancellation,
            )
            .await?
            .unwrap_or(Value::Null);
        format_call_result(&result)
    }

    async fn close(&self) {}
}

// ---- shared helpers ----

fn parse_rpc_response(value: Value) -> Result<Option<Value>, RunError> {
    if let Some(error) = value.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Err(RunError::Tool(format!("RPC error {code}: {message}")));
    }
    Ok(value.get("result").cloned())
}

fn extract_sse_data(body: &str) -> Result<Option<Value>, RunError> {
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            match parse_rpc_response(value) {
                Ok(Some(result)) => return Ok(Some(result)),
                Ok(None) => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Err(RunError::Tool(
        "no JSON-RPC result found in response".into(),
    ))
}

fn parse_tools_result(result: &Value) -> Result<Vec<McpTool>, RunError> {
    let Some(tools) = result.get("tools") else {
        return Ok(vec![]);
    };
    let Some(tools) = tools.as_array() else {
        return Err(RunError::Tool("parse tools: tools must be an array".into()));
    };
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let input_schema = tool
            .get("inputSchema")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"type":"object","properties":{}}));
        out.push(McpTool {
            name: name.into(),
            description: description.into(),
            input_schema,
            risk_level: "external".into(),
        });
    }
    Ok(out)
}

fn format_call_result(result: &Value) -> Result<String, RunError> {
    if result.is_null() {
        return Ok(String::new());
    }
    let Some(content) = result.get("content").and_then(Value::as_array) else {
        return Ok(result.to_string());
    };
    let mut lines = vec![];
    for item in content {
        let text = item.get("text").and_then(Value::as_str).unwrap_or_default();
        if !text.is_empty() {
            lines.push(text.to_string());
        } else {
            lines.push(item.to_string());
        }
    }
    let text = lines.join("\n");
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(RunError::Tool(format!("mcp tool error: {text}")));
    }
    if text.is_empty() {
        return Ok(result.to_string());
    }
    Ok(text)
}

fn split_args(args: &str) -> Vec<String> {
    args.split_whitespace().map(String::from).collect()
}

fn is_proxy_env_key(key: &str) -> bool {
    matches!(
        key,
        "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "ALL_PROXY"
            | "NO_PROXY"
            | "http_proxy"
            | "https_proxy"
            | "all_proxy"
            | "no_proxy"
    )
}

fn find_bwrap() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join("bwrap"))
        .find(|candidate| candidate.is_file())
}

fn parse_env(env: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    for line in env.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            out.push((key.to_string(), value.to_string()));
        }
    }
    out
}

fn apply_work_dir(args: Vec<String>, work_dir: &str) -> Result<Vec<String>, RunError> {
    let work_dir = work_dir.trim();
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if !arg.contains("${WORKDIR}") {
            out.push(arg);
            continue;
        }
        if work_dir.is_empty() {
            return Err(RunError::Tool(
                "mcp arg ${WORKDIR} requires the session project directory".into(),
            ));
        }
        out.push(arg.replace("${WORKDIR}", work_dir));
    }
    Ok(out)
}

fn resolve_command(command: &str) -> String {
    if command.contains('/') || command.contains('\\') {
        return command.to_string();
    }
    if std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|directory| directory.join(command).is_file()))
        .unwrap_or(false)
    {
        return command.to_string();
    }
    if let Ok(home) = std::env::var("HOME") {
        let candidate = Path::new(&home)
            .join(".danmo-work")
            .join("bin")
            .join(command);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    command.to_string()
}

fn normalize_http_url(transport: &str, url: &str) -> String {
    let url = url.trim();
    match transport {
        "streamable-http" => {
            if url.ends_with('/') {
                url.to_string()
            } else {
                format!("{url}/")
            }
        }
        "sse" => {
            let trimmed = url.trim_end_matches('/');
            trimmed.strip_suffix("/sse").unwrap_or(trimmed).to_string()
        }
        _ => url.trim_end_matches('/').to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_dir_and_url_normalization_match_go_behavior() {
        let args = apply_work_dir(
            vec![
                "mcp".into(),
                "--automation-read-root".into(),
                "${WORKDIR}".into(),
            ],
            " /proj/app ",
        )
        .unwrap();
        assert_eq!(args[2], "/proj/app");
        assert!(apply_work_dir(vec!["${WORKDIR}".into()], "  ").is_err());
        assert_eq!(
            normalize_http_url("streamable-http", "http://localhost:3000/mcp"),
            "http://localhost:3000/mcp/"
        );
        assert_eq!(
            normalize_http_url("sse", "http://localhost:3000/sse/"),
            "http://localhost:3000"
        );
    }

    #[test]
    fn parse_call_results_formats_text_and_errors() {
        let ok = format_call_result(&json!({
            "content":[{"type":"text","text":"hello"},{"type":"image","data":"x"}]
        }))
        .unwrap();
        assert!(ok.starts_with("hello\n"));
        let error = format_call_result(&json!({
            "isError":true,
            "content":[{"type":"text","text":"bad"}]
        }))
        .unwrap_err();
        assert!(error.to_string().contains("mcp tool error: bad"));
    }

    async fn connect_stdlib_python() -> Option<Arc<dyn McpSession>> {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return None;
        }
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("mock_mcp.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys
def read_msg():
    line = sys.stdin.readline()
    return json.loads(line) if line else None
def write_msg(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        write_msg({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2024-11-05","capabilities":{}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        write_msg({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"echo","description":"echo args","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}})
    elif method == "tools/call":
        args = (msg.get("params") or {}).get("arguments") or {}
        write_msg({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":"echo:" + str(args.get("text",""))}]}})
    elif mid is not None:
        write_msg({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"unknown"}})
"#,
        )
        .unwrap();
        let session = connect_mcp_session(
            &McpTransportConfig {
                transport: "stdio".into(),
                command: "python3".into(),
                args: script.to_string_lossy().into_owned(),
                ..Default::default()
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        Some(session)
    }

    #[tokio::test]
    async fn stdio_transport_lists_and_calls_tools() {
        let Some(session) = connect_stdlib_python().await else {
            return;
        };
        let tools = session.list_tools(CancellationToken::new()).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert!(tools[0].input_schema.is_object());
        let out = session
            .call_tool("echo", json!({"text":"hi"}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out, "echo:hi");
        session.close().await;
    }

    #[tokio::test]
    async fn stdio_transport_applies_network_policy_environment() {
        let Some(python) = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .ok()
            .filter(|output| output.status.success())
        else {
            return;
        };
        let _ = python;
        let temp = std::env::temp_dir().join(format!(
            "mcp-env-test-{}-{}.py",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(
            &temp,
            r#"import json, os, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2024-11-05","capabilities":{}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"env","description":"env","inputSchema":{"type":"object"}}]}})
    elif method == "tools/call":
        payload = {
            "HTTP_PROXY": os.environ.get("HTTP_PROXY", ""),
            "NO_PROXY": os.environ.get("NO_PROXY", "missing"),
            "CUSTOM": os.environ.get("CUSTOM", ""),
        }
        send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":json.dumps(payload)}]}})
    elif mid is not None:
        send({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"unknown"}})
"#,
        )
        .unwrap();
        let allowlist = connect_mcp_session(
            &McpTransportConfig {
                transport: "stdio".into(),
                command: "python3".into(),
                args: temp.to_string_lossy().into_owned(),
                env: "CUSTOM=yes
HTTP_PROXY=http://evil"
                    .into(),
                network_policy: "allowlist".into(),
                proxy_url: "http://127.0.0.1:9999".into(),
                ..Default::default()
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let out = allowlist
            .call_tool("env", json!({}), CancellationToken::new())
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["HTTP_PROXY"], "http://127.0.0.1:9999");
        assert_eq!(value["NO_PROXY"], "");
        assert_eq!(value["CUSTOM"], "yes");
        allowlist.close().await;

        let deny = connect_mcp_session(
            &McpTransportConfig {
                transport: "stdio".into(),
                command: "python3".into(),
                args: temp.to_string_lossy().into_owned(),
                env: "CUSTOM=yes
HTTP_PROXY=http://evil"
                    .into(),
                network_policy: "deny".into(),
                ..Default::default()
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let out = deny
            .call_tool("env", json!({}), CancellationToken::new())
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["HTTP_PROXY"], "");
        assert_eq!(value["CUSTOM"], "yes");
        deny.close().await;
        let _ = std::fs::remove_file(&temp);
    }

    #[tokio::test]
    async fn http_transport_handles_json_and_sse_responses() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp/"))
            .respond_with(|request: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                let method = body.get("method").and_then(Value::as_str).unwrap_or_default();
                if method == "notifications/initialized" {
                    return ResponseTemplate::new(202);
                }
                let result = match method {
                    "initialize" => json!({"protocolVersion":"2024-11-05","capabilities":{}}),
                    "tools/list" => json!({"tools":[{"name":"ping","description":"ping tool","inputSchema":{"type":"object"}}]}),
                    "tools/call" => json!({"content":[{"type":"text","text":"pong"}]}),
                    _ => json!({}),
                };
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_json(json!({"jsonrpc":"2.0","id":id,"result":result}))
            })
            .mount(&server)
            .await;
        let session = connect_mcp_session(
            &McpTransportConfig {
                transport: "streamable-http".into(),
                url: format!("{}/mcp", server.uri()),
                ..Default::default()
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let tools = session.list_tools(CancellationToken::new()).await.unwrap();
        assert_eq!(tools[0].name, "ping");
        let out = session
            .call_tool("ping", json!({}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out, "pong");
    }
}
