use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

use agent_runtime::{RunError, ToolHandler, ToolResult};
use async_trait::async_trait;
use model_types::Tool;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{ToolCatalog, ToolDescriptor};

type PendingResult =
    Arc<Mutex<HashMap<String, oneshot::Sender<Result<agent_proto::ToolExecutionResult, String>>>>>;

/// Runs one ToolBridge bidi stream. The returned receiver is the agent -> host
/// stream; the caller owns the host -> agent stream passed as inbound.
pub fn spawn_tool_bridge(
    catalog: Arc<ToolCatalog>,
    inbound: impl futures_util::Stream<Item = Result<agent_proto::ToolBridgeHostMessage, tonic::Status>>
        + Send
        + 'static,
) -> mpsc::Receiver<agent_proto::ToolBridgeAgentMessage> {
    let (outbound, receiver) = mpsc::channel(64);
    let connection_id = uuid::Uuid::new_v4().to_string();
    let marker = format!("bridge://{connection_id}");
    tokio::spawn(async move {
        BridgeSession {
            catalog,
            outbound,
            pending: Arc::new(Mutex::new(HashMap::new())),
            marker,
            registered: BTreeSet::new(),
        }
        .run(inbound)
        .await;
    });
    receiver
}

struct BridgeSession {
    catalog: Arc<ToolCatalog>,
    outbound: mpsc::Sender<agent_proto::ToolBridgeAgentMessage>,
    pending: PendingResult,
    marker: String,
    registered: BTreeSet<String>,
}

impl BridgeSession {
    async fn run(
        mut self,
        inbound: impl futures_util::Stream<Item = Result<agent_proto::ToolBridgeHostMessage, tonic::Status>>
            + Send
            + 'static,
    ) {
        let mut inbound = Box::pin(inbound);
        while let Some(item) = inbound.next().await {
            let Ok(message) = item else { break };
            match message.kind {
                Some(agent_proto::tool_bridge_host_message::Kind::Register(register)) => {
                    self.register(register.descriptor).await;
                }
                Some(agent_proto::tool_bridge_host_message::Kind::Unregister(unregister)) => {
                    self.unregister(&unregister.tool_id).await;
                }
                Some(agent_proto::tool_bridge_host_message::Kind::Result(result)) => {
                    if let Some(sender) = self.pending.lock().unwrap().remove(&result.call_id) {
                        let result = result.result.unwrap_or_default();
                        let _ = sender.send(Ok(result));
                    }
                }
                Some(agent_proto::tool_bridge_host_message::Kind::Cancel(cancel)) => {
                    if let Some(sender) = self.pending.lock().unwrap().remove(&cancel.call_id) {
                        let reason = cancel.reason.trim();
                        let message = if reason.is_empty() {
                            "cancelled by host".to_string()
                        } else {
                            format!("cancelled: {reason}")
                        };
                        let _ = sender.send(Err(message));
                    }
                }
                None => {}
            }
        }
        self.cleanup();
    }

    async fn register(&mut self, descriptor: Option<agent_proto::ToolDescriptor>) {
        let tool_id = descriptor
            .as_ref()
            .map(|descriptor| descriptor.id.clone())
            .unwrap_or_default();
        let built = match descriptor {
            Some(descriptor) => build_descriptor(descriptor, &self.marker),
            None => Err("descriptor is required".to_string()),
        };
        let descriptor = match built {
            Ok(descriptor) => descriptor,
            Err(message) => {
                let _ = self
                    .send(agent_proto::tool_bridge_agent_message::Kind::Error(
                        agent_proto::ToolBridgeError {
                            message,
                            tool_id,
                            call_id: String::new(),
                        },
                    ))
                    .await;
                return;
            }
        };
        let descriptor_id = descriptor.id.clone();
        let handler = Arc::new(BridgeToolHandler {
            descriptor: descriptor.clone(),
            outbound: self.outbound.clone(),
            pending: self.pending.clone(),
        });
        match self.catalog.register_handler(descriptor, handler) {
            Ok(registered) => {
                self.registered.insert(registered.id.clone());
                let descriptor_json = serde_json::to_string(&registered).unwrap_or_default();
                let _ = self
                    .send(agent_proto::tool_bridge_agent_message::Kind::Registered(
                        agent_proto::ToolBridgeRegistered {
                            tool_id: registered.id,
                            descriptor_json,
                        },
                    ))
                    .await;
            }
            Err(error) => {
                let _ = self
                    .send(agent_proto::tool_bridge_agent_message::Kind::Error(
                        agent_proto::ToolBridgeError {
                            message: error.to_string(),
                            tool_id: descriptor_id,
                            call_id: String::new(),
                        },
                    ))
                    .await;
            }
        }
    }

    async fn unregister(&mut self, tool_id: &str) {
        let removed = self
            .catalog
            .get(tool_id)
            .ok()
            .filter(|descriptor| descriptor.executor_url.starts_with(&self.marker))
            .is_some_and(|_| self.catalog.unregister(tool_id).unwrap_or(false));
        if removed {
            self.registered.remove(tool_id);
        }
        let _ = self
            .send(agent_proto::tool_bridge_agent_message::Kind::Unregistered(
                agent_proto::ToolBridgeUnregistered {
                    tool_id: tool_id.to_string(),
                    removed,
                },
            ))
            .await;
    }

    async fn send(&self, kind: agent_proto::tool_bridge_agent_message::Kind) -> bool {
        self.outbound
            .send(agent_proto::ToolBridgeAgentMessage { kind: Some(kind) })
            .await
            .is_ok()
    }

    fn cleanup(&mut self) {
        let marker = self.marker.clone();
        for tool_id in std::mem::take(&mut self.registered) {
            if self
                .catalog
                .get(&tool_id)
                .ok()
                .filter(|descriptor| descriptor.executor_url.starts_with(&marker))
                .is_some()
            {
                let _ = self.catalog.unregister(&tool_id);
            }
        }
        let pending: Vec<_> = self.pending.lock().unwrap().drain().collect();
        for (_, sender) in pending {
            let _ = sender.send(Err("tool bridge disconnected".into()));
        }
    }
}

fn build_descriptor(
    descriptor: agent_proto::ToolDescriptor,
    marker: &str,
) -> Result<ToolDescriptor, String> {
    let id = descriptor.id.trim().to_string();
    if id.is_empty() {
        return Err("tool descriptor id is required".into());
    }
    let name = if descriptor.name.trim().is_empty() {
        id.clone()
    } else {
        descriptor.name.trim().to_string()
    };
    let parameters: Value = if descriptor.parameters_json.trim().is_empty() {
        json!({"type": "object", "properties": {}})
    } else {
        serde_json::from_str(&descriptor.parameters_json).map_err(|error| error.to_string())?
    };
    if !parameters.is_object() {
        return Err("tool descriptor parameters must be a JSON object".into());
    }
    let trust = agent_core::ToolTrust::parse(&descriptor.trust);
    if trust == agent_core::ToolTrust::TrustedLocal {
        return Err("tool bridge cannot register trusted_local tools".into());
    }
    Ok(ToolDescriptor {
        id: id.clone(),
        name,
        description: descriptor.description,
        parameters,
        risk_level: descriptor.risk_level,
        kind: agent_core::ToolKind::parse(&descriptor.kind),
        access: descriptor
            .access
            .iter()
            .filter_map(|value| agent_core::ToolAccess::parse(value))
            .collect(),
        trust,
        executor_url: format!("{marker}/{id}"),
        scope: descriptor.scope,
        version: descriptor.version,
        enabled: descriptor.enabled,
        source: "tool_bridge".into(),
    })
}

struct BridgeToolHandler {
    descriptor: ToolDescriptor,
    outbound: mpsc::Sender<agent_proto::ToolBridgeAgentMessage>,
    pending: PendingResult,
}

#[async_trait]
impl ToolHandler for BridgeToolHandler {
    fn name(&self) -> &str {
        &self.descriptor.name
    }
    fn describe(&self, _arguments: &Value) -> String {
        self.descriptor.description.clone()
    }
    fn schema(&self) -> Tool {
        Tool {
            name: self.descriptor.name.clone(),
            description: Some(self.descriptor.description.clone()),
            parameters: self.descriptor.parameters.clone(),
        }
    }
    fn risk_high(&self) -> bool {
        self.descriptor.risk_level == "high" || self.descriptor.risk_level == "external"
    }
    fn classification(&self) -> agent_core::ToolClassification {
        self.descriptor.classification()
    }
    async fn execute(
        &self,
        arguments: Value,
        context: &agent_core::ToolContext,
        cancellation: CancellationToken,
    ) -> Result<ToolResult, RunError> {
        let call_id = if context.call_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            context.call_id.clone()
        };
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(call_id.clone(), sender);
        let message = agent_proto::ToolBridgeAgentMessage {
            kind: Some(agent_proto::tool_bridge_agent_message::Kind::ToolCall(
                agent_proto::ToolExecutionRequest {
                    call_id: call_id.clone(),
                    tool_id: self.descriptor.id.clone(),
                    arguments_json: arguments.to_string(),
                    context_json: context.bridge_context().to_string(),
                    idempotency_key: call_id.clone(),
                },
            )),
        };
        if self.outbound.send(message).await.is_err() {
            self.pending.lock().unwrap().remove(&call_id);
            return Err(RunError::Tool("tool bridge disconnected".into()));
        }
        let result = tokio::select! {
            _ = cancellation.cancelled() => {
                self.pending.lock().unwrap().remove(&call_id);
                let _ = self.outbound.send(agent_proto::ToolBridgeAgentMessage {
                    kind: Some(agent_proto::tool_bridge_agent_message::Kind::Cancel(
                        agent_proto::ToolBridgeCancel {
                            call_id,
                            reason: "cancelled".into(),
                        },
                    )),
                }).await;
                return Err(RunError::Cancelled);
            }
            result = receiver => result,
        };
        let result = match result {
            Ok(Ok(result)) => result,
            Ok(Err(message)) => {
                if message.starts_with("cancelled") {
                    return Err(RunError::Cancelled);
                }
                return Err(RunError::Tool(message));
            }
            Err(_) => return Err(RunError::Tool("tool bridge disconnected".into())),
        };
        if !result.error.is_empty() {
            return Err(RunError::Tool(result.error));
        }
        let parts = if result.parts_json.trim().is_empty() {
            vec![]
        } else {
            serde_json::from_str(&result.parts_json)
                .map_err(|error| RunError::Tool(error.to_string()))?
        };
        let meta = if result.meta_json.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&result.meta_json)
                .map_err(|error| RunError::Tool(error.to_string()))?
        };
        Ok(ToolResult {
            content: result.content,
            parts,
            meta,
        })
    }
}

use futures_util::StreamExt;

#[cfg(test)]
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;
    use agent_proto::{
        tool_bridge_agent_message::Kind as AgentKind, tool_bridge_host_message::Kind as HostKind,
        ToolBridgeCancel, ToolBridgeHostMessage, ToolBridgeRegister, ToolBridgeResult,
        ToolBridgeUnregister, ToolDescriptor as ProtoDescriptor, ToolExecutionResult,
    };
    use futures_util::StreamExt;
    use tokio_stream::wrappers::ReceiverStream;

    fn proto_descriptor(id: &str, trust: &str) -> ProtoDescriptor {
        ProtoDescriptor {
            id: id.into(),
            name: id.into(),
            description: "Bridge tool".into(),
            parameters_json: "{\"type\":\"object\"}".into(),
            risk_level: "medium".into(),
            executor_url: "ignored".into(),
            scope: "project".into(),
            version: 1,
            enabled: true,
            source: "external".into(),
            kind: "write".into(),
            access: vec!["external_state".into()],
            trust: trust.into(),
        }
    }

    #[tokio::test]
    async fn bridge_registers_executes_cancels_and_cleans_up() {
        let catalog = Arc::new(ToolCatalog::default());
        let (host_tx, host_rx) = mpsc::channel(16);
        let mut outbound = spawn_tool_bridge(
            catalog.clone(),
            ReceiverStream::new(host_rx).map(Ok::<_, tonic::Status>),
        );
        host_tx
            .send(ToolBridgeHostMessage {
                kind: Some(HostKind::Register(ToolBridgeRegister {
                    descriptor: Some(proto_descriptor("bridge_tool", "verified_remote")),
                })),
            })
            .await
            .unwrap();
        let registered = outbound.recv().await.unwrap();
        match registered.kind.unwrap() {
            AgentKind::Registered(registered) => {
                assert_eq!(registered.tool_id, "bridge_tool");
                assert!(registered.descriptor_json.contains("bridge://"));
                assert!(registered.descriptor_json.contains("verified_remote"));
                assert!(registered
                    .descriptor_json
                    .contains("\"source\":\"tool_bridge\""));
            }
            other => panic!("unexpected message: {other:?}"),
        }
        let handler = catalog.handler("bridge_tool").unwrap();
        let tool_context = agent_core::ToolContext {
            session_id: "s1".into(),
            agent_id: "a1".into(),
            ..Default::default()
        };
        let executor = tokio::spawn(async move {
            handler
                .execute(json!({"value": 7}), &tool_context, CancellationToken::new())
                .await
        });
        let call = outbound.recv().await.unwrap();
        let call_id = match call.kind.unwrap() {
            AgentKind::ToolCall(call) => {
                assert_eq!(call.tool_id, "bridge_tool");
                assert!(call.arguments_json.contains("\"value\":7"));
                let context: Value = serde_json::from_str(&call.context_json).unwrap();
                assert_eq!(context["__session_id"], "s1");
                assert_eq!(context["__agent_id"], "a1");
                call.call_id
            }
            other => panic!("unexpected message: {other:?}"),
        };
        host_tx
            .send(ToolBridgeHostMessage {
                kind: Some(HostKind::Result(ToolBridgeResult {
                    call_id: call_id.clone(),
                    result: Some(ToolExecutionResult {
                        content: "bridge-ok".into(),
                        parts_json: String::new(),
                        error: String::new(),
                        meta_json: "{\"changed\":true}".into(),
                    }),
                })),
            })
            .await
            .unwrap();
        let result = executor.await.unwrap().unwrap();
        assert_eq!(result.content, "bridge-ok");
        assert_eq!(result.meta["changed"], true);

        // Host-side cancel fails the pending tool call as cancelled.
        let handler = catalog.handler("bridge_tool").unwrap();
        let executor = tokio::spawn(async move {
            handler
                .execute(
                    json!({}),
                    &agent_core::ToolContext::default(),
                    CancellationToken::new(),
                )
                .await
        });
        let call = outbound.recv().await.unwrap();
        let call_id = match call.kind.unwrap() {
            AgentKind::ToolCall(call) => call.call_id,
            other => panic!("unexpected message: {other:?}"),
        };
        host_tx
            .send(ToolBridgeHostMessage {
                kind: Some(HostKind::Cancel(ToolBridgeCancel {
                    call_id,
                    reason: "host cancelled".into(),
                })),
            })
            .await
            .unwrap();
        assert!(matches!(executor.await.unwrap(), Err(RunError::Cancelled)));

        // Agent-side cancellation emits cancel to host.
        let handler = catalog.handler("bridge_tool").unwrap();
        let token = CancellationToken::new();
        let token_for_call = token.clone();
        let executor = tokio::spawn(async move {
            handler
                .execute(
                    json!({}),
                    &agent_core::ToolContext::default(),
                    token_for_call,
                )
                .await
        });
        let call = outbound.recv().await.unwrap();
        assert!(matches!(call.kind, Some(AgentKind::ToolCall(_))));
        token.cancel();
        let cancelled = outbound.recv().await.unwrap();
        match cancelled.kind.unwrap() {
            AgentKind::Cancel(cancel) => assert_eq!(cancel.reason, "cancelled"),
            other => panic!("unexpected message: {other:?}"),
        }
        assert!(matches!(executor.await.unwrap(), Err(RunError::Cancelled)));

        // Unregister acknowledges and removes the tool.
        host_tx
            .send(ToolBridgeHostMessage {
                kind: Some(HostKind::Unregister(ToolBridgeUnregister {
                    tool_id: "bridge_tool".into(),
                })),
            })
            .await
            .unwrap();
        match outbound.recv().await.unwrap().kind.unwrap() {
            AgentKind::Unregistered(unregistered) => {
                assert!(unregistered.removed);
                assert_eq!(unregistered.tool_id, "bridge_tool");
            }
            other => panic!("unexpected message: {other:?}"),
        }
        assert!(catalog.get("bridge_tool").is_err());

        // Disconnect cleans up all tools registered by this bridge session.
        host_tx
            .send(ToolBridgeHostMessage {
                kind: Some(HostKind::Register(ToolBridgeRegister {
                    descriptor: Some(proto_descriptor("cleanup_tool", "untrusted")),
                })),
            })
            .await
            .unwrap();
        let _ = outbound.recv().await.unwrap();
        assert!(catalog.get("cleanup_tool").is_ok());
        drop(host_tx);
        for _ in 0..100 {
            if catalog.get("cleanup_tool").is_err() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(catalog.get("cleanup_tool").is_err());
    }

    #[tokio::test]
    async fn bridge_rejects_trusted_local_descriptors_and_errors_are_reported() {
        let catalog = Arc::new(ToolCatalog::default());
        let (host_tx, host_rx) = mpsc::channel(8);
        let mut outbound = spawn_tool_bridge(
            catalog.clone(),
            ReceiverStream::new(host_rx).map(Ok::<_, tonic::Status>),
        );
        host_tx
            .send(ToolBridgeHostMessage {
                kind: Some(HostKind::Register(ToolBridgeRegister {
                    descriptor: Some(proto_descriptor("bad", "trusted_local")),
                })),
            })
            .await
            .unwrap();
        match outbound.recv().await.unwrap().kind.unwrap() {
            AgentKind::Error(error) => {
                assert!(error.message.contains("cannot register trusted_local"));
                assert_eq!(error.tool_id, "bad");
            }
            other => panic!("unexpected message: {other:?}"),
        }
        assert!(catalog.get("bad").is_err());
    }
}
