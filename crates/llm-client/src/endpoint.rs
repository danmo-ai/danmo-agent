use crate::{dialect::DialectId, protocol::Protocol};
use http::HeaderName;
use reqwest::Url;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStyle {
    Bearer,
    XApiKey,
    XGoogApiKey,
}

#[derive(Clone)]
pub enum Credential {
    Bearer(SecretString),
    ApiKey {
        header: HeaderName,
        value: SecretString,
    },
}

impl Credential {
    pub fn bearer(value: impl Into<String>) -> Self {
        Self::Bearer(SecretString::from(value.into()))
    }
    pub fn x_api_key(value: impl Into<String>) -> Self {
        Self::ApiKey {
            header: HeaderName::from_static("x-api-key"),
            value: SecretString::from(value.into()),
        }
    }
    pub fn x_goog_api_key(value: impl Into<String>) -> Self {
        Self::ApiKey {
            header: HeaderName::from_static("x-goog-api-key"),
            value: SecretString::from(value.into()),
        }
    }
    pub fn auth_style(&self) -> AuthStyle {
        match self {
            Self::Bearer(_) => AuthStyle::Bearer,
            Self::ApiKey { header, .. } if header == "x-api-key" => AuthStyle::XApiKey,
            Self::ApiKey { .. } => AuthStyle::XGoogApiKey,
        }
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credential([REDACTED])")
    }
}

#[derive(Debug, Clone, Default)]
pub struct EndpointOverride {
    pub base_url: Option<Url>,
    pub path: Option<String>,
    pub protocol: Option<Protocol>,
    pub dialect: Option<DialectId>,
    pub upstream_model_id: Option<String>,
    pub auth_style: Option<AuthStyle>,
}

#[derive(Debug, Clone)]
pub struct EndpointSpec {
    pub base_url: Url,
    pub path: Option<String>,
    pub auth_style: AuthStyle,
}
