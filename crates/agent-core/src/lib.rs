//! Migration trace types and exact differential checks.
//!
//! This is not a replacement Agent Loop. It exists to prevent a simplified
//! state machine from being switched in without behavioral proof.

mod context;
mod history;
mod journal;
mod run;
mod skill;
mod tool_policy;
pub use context::*;
pub use history::*;
pub use journal::*;
pub use run::*;
pub use skill::*;
pub use tool_policy::*;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunTrace {
    #[serde(default, deserialize_with = "null_default")]
    pub exchanges: Vec<TraceExchange>,
    #[serde(default, deserialize_with = "null_default")]
    pub events: Vec<Value>,
    #[serde(default, deserialize_with = "null_default")]
    pub turn_log: Vec<Value>,
    #[serde(default, deserialize_with = "null_default")]
    pub turn_status: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub session_status: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub approvals: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceExchange {
    pub request: Value,
    pub response: Value,
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceDifference {
    pub path: String,
    pub expected: Value,
    pub actual: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TraceReport {
    pub differences: Vec<TraceDifference>,
}
impl TraceReport {
    pub fn is_zero(&self) -> bool {
        self.differences.is_empty()
    }
}

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub fn diff(expected: &RunTrace, actual: &RunTrace) -> TraceReport {
    let mut report = TraceReport::default();
    compare_slice(
        "exchanges",
        &expected.exchanges,
        &actual.exchanges,
        &mut report,
    );
    compare_slice("events", &expected.events, &actual.events, &mut report);
    compare_slice(
        "turn_log",
        &expected.turn_log,
        &actual.turn_log,
        &mut report,
    );
    compare_map(
        "turn_status",
        &expected.turn_status,
        &actual.turn_status,
        &mut report,
    );
    compare_map(
        "session_status",
        &expected.session_status,
        &actual.session_status,
        &mut report,
    );
    compare_map(
        "approvals",
        &expected.approvals,
        &actual.approvals,
        &mut report,
    );
    report
}

fn compare_slice<T: Serialize>(name: &str, expected: &[T], actual: &[T], report: &mut TraceReport) {
    if expected.len() != actual.len() {
        report.differences.push(TraceDifference {
            path: format!("{name}.len"),
            expected: Value::from(expected.len() as u64),
            actual: Value::from(actual.len() as u64),
        });
    }
    for (index, (expected, actual)) in expected.iter().zip(actual.iter()).enumerate() {
        let expected_json = serde_json::to_value(expected).expect("trace serialization");
        let actual_json = serde_json::to_value(actual).expect("trace serialization");
        if expected_json != actual_json {
            report.differences.push(TraceDifference {
                path: format!("{name}[{index}]"),
                expected: expected_json,
                actual: actual_json,
            });
        }
    }
}
fn compare_map(
    name: &str,
    expected: &BTreeMap<String, String>,
    actual: &BTreeMap<String, String>,
    report: &mut TraceReport,
) {
    for (key, expected_value) in expected {
        match actual.get(key) {
            Some(actual_value) if actual_value == expected_value => {}
            Some(actual_value) => report.differences.push(TraceDifference {
                path: format!("{name}.{key}"),
                expected: Value::from(expected_value.clone()),
                actual: Value::from(actual_value.clone()),
            }),
            None => report.differences.push(TraceDifference {
                path: format!("{name}.{key}"),
                expected: Value::from(expected_value.clone()),
                actual: Value::Null,
            }),
        }
    }
    for key in actual.keys().filter(|key| !expected.contains_key(*key)) {
        report.differences.push(TraceDifference {
            path: format!("{name}.{key}"),
            expected: Value::Null,
            actual: Value::from(actual[key].clone()),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_go_trace_fixture_with_zero_self_differences() {
        let trace: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/go-basic-trace.json"))
                .unwrap();
        assert_eq!(trace.exchanges.len(), 1);
        assert_eq!(trace.events.len(), 5);
        assert_eq!(trace.turn_status["turn-1"], "completed");
        assert!(diff(&trace, &trace).is_zero());
    }

    #[test]
    fn go_turn_runner_fixtures_preserve_parallel_commit_and_cancellation() {
        let parallel: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-parallel-tools.json"
        ))
        .unwrap();
        assert!(diff(&parallel, &parallel).is_zero());
        assert_eq!(parallel.events[5]["type"], "tool.completed");
        assert_eq!(parallel.events[6]["type"], "tool.completed");
        assert_eq!(parallel.turn_log[1]["type"], "tool_result");
        assert_eq!(parallel.turn_log[1]["data"]["name"], "tool_a");
        assert_eq!(parallel.turn_log[2]["data"]["name"], "tool_b");

        let cancelled: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/turn-cancel-tool.json"
        ))
        .unwrap();
        assert!(diff(&cancelled, &cancelled).is_zero());
        assert_eq!(cancelled.events.last().unwrap()["type"], "tool.error");
        assert_eq!(cancelled.turn_log.last().unwrap()["type"], "tool_result");
        assert!(cancelled.turn_log.last().unwrap()["data"]["output"]
            .as_str()
            .unwrap()
            .contains("cancelled"));
        assert_eq!(cancelled.turn_status["turn-1"], "cancelled");
    }

    #[test]
    fn go_recovery_fixture_closes_nested_turns_and_expires_approvals() {
        let trace: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/recover-nested-empty-approval.json"
        ))
        .unwrap();
        assert!(diff(&trace, &trace).is_zero());
        assert_eq!(trace.turn_status["turn-nested"], "failed");
        assert_eq!(trace.turn_status["turn-empty"], "failed");
        assert_eq!(trace.session_status["session-1"], "failed");
        assert_eq!(trace.approvals["approval-1"], "expired");
        assert_eq!(trace.events[0]["type"], "permission.decided");
        assert!(trace
            .turn_log
            .iter()
            .any(|entry| entry["type"] == "tool_result"
                && entry["data"]["output"]
                    .as_str()
                    .unwrap()
                    .contains("process restarted")));
    }

    #[test]
    fn go_resume_fixture_recovers_tool_pair_without_duplicating_goal() {
        let trace: RunTrace = serde_json::from_str(include_str!(
            "../../../tests/fixtures/resume-checkpoint-tool-pair.json"
        ))
        .unwrap();
        assert!(diff(&trace, &trace).is_zero());
        assert_eq!(trace.turn_status["turn-1"], "completed");
        assert_eq!(trace.session_status["session-1"], "completed");
        assert_eq!(
            trace
                .turn_log
                .iter()
                .filter(|entry| entry["type"] == "user")
                .count(),
            1
        );
        assert!(trace
            .turn_log
            .iter()
            .any(|entry| entry["type"] == "tool_result"
                && entry["data"]["output"]
                    .as_str()
                    .unwrap()
                    .contains("process restarted")));
        assert_eq!(trace.turn_log.last().unwrap()["data"]["content"], "resumed");
        let system = trace.exchanges[0].request["Messages"][0]["Content"]
            .as_str()
            .unwrap();
        assert!(system.contains("previous summary"));
        assert_eq!(trace.events.last().unwrap()["type"], "session.completed");
    }

    #[test]
    fn go_behavior_fixtures_cover_approval_compaction_doom_and_max_steps() {
        let approval: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-approval.json"))
                .unwrap();
        assert_eq!(approval.approvals["approval-1"], "approved");
        assert!(approval
            .events
            .iter()
            .any(|event| event["type"] == "permission.ask"));

        let compacted: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-compaction.json"))
                .unwrap();
        let final_request = &compacted.exchanges.last().unwrap().request;
        let messages = final_request["Messages"].to_string();
        assert!(!messages.contains("long_tool_one"));
        assert!(messages.contains("long_tool_two"));

        let doom: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-doom-loop.json"))
                .unwrap();
        assert_eq!(doom.turn_status["turn-1"], "failed");
        assert!(doom
            .events
            .iter()
            .any(|event| event["type"] == "error" && event["payload"]["kind"] == "doom_loop"));

        let max_steps: RunTrace =
            serde_json::from_str(include_str!("../../../tests/fixtures/turn-max-steps.json"))
                .unwrap();
        assert_eq!(max_steps.exchanges[0].request["ToolChoice"], "none");
        assert!(max_steps.exchanges[0]
            .request
            .to_string()
            .contains("MAXIMUM STEPS REACHED"));
    }

    #[test]
    fn exact_trace_has_zero_differences() {
        let trace = RunTrace {
            exchanges: vec![TraceExchange {
                request: json!({"model":"deepseek-chat"}),
                response: json!({"content":"ok"}),
                error: String::new(),
            }],
            events: vec![json!({"type":"step.started","payload":{"step":1}})],
            turn_log: vec![json!({"type":"assistant","data":{"content":"ok"}})],
            turn_status: BTreeMap::from([("turn-1".into(), "completed".into())]),
            ..Default::default()
        };
        assert!(diff(&trace, &trace).is_zero());
    }

    #[test]
    fn event_order_payload_and_status_are_all_significant() {
        let expected = RunTrace {
            events: vec![
                json!({"type":"tool.running"}),
                json!({"type":"tool.completed","payload":{"output":"ok"}}),
            ],
            turn_status: BTreeMap::from([("turn-1".into(), "completed".into())]),
            ..Default::default()
        };
        let actual = RunTrace {
            events: vec![
                json!({"type":"tool.completed","payload":{"output":"ok"}}),
                json!({"type":"tool.running"}),
            ],
            turn_status: BTreeMap::from([("turn-1".into(), "failed".into())]),
            ..Default::default()
        };
        let report = diff(&expected, &actual);
        assert!(report
            .differences
            .iter()
            .any(|difference| difference.path == "events[0]"));
        assert!(report
            .differences
            .iter()
            .any(|difference| difference.path == "turn_status.turn-1"));
    }
}
