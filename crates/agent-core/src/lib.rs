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
