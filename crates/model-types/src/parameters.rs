use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterSource {
    Metadata,
    Post2025Default,
    EndpointOverride,
    Request,
    DialectMapped,
    ProviderDefault,
}
