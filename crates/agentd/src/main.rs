use agent_catalog::Catalog;
use agent_settings::FileModelSettingsStore;
use agentd::{serve, AppState};
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let data_dir = std::env::var("AGENT_DATA_DIR").unwrap_or_else(|_| "./data".into());
    let data_dir = std::path::PathBuf::from(data_dir);
    let catalog_dir = data_dir.join("catalog");
    let bundled = std::env::var("AGENT_BUNDLED_CATALOG")
        .ok()
        .map(std::path::PathBuf::from);
    let catalog = match std::env::var("MODELS_DEV_BASE_URL") {
        Ok(base) => Catalog::with_base_url(catalog_dir, bundled, &base)?,
        Err(_) => Catalog::new(catalog_dir, bundled)?,
    };
    let address = std::env::var("AGENT_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:50051".into())
        .parse()?;
    let settings_store = FileModelSettingsStore::new(data_dir.join("settings"))?;
    let state = AppState::with_settings_store(catalog, Arc::new(settings_store));
    let background_catalog = state.catalog.clone();
    tokio::spawn(async move {
        if let Err(error) = background_catalog.update_metadata(false).await {
            tracing::warn!(%error, "background catalog update failed");
        }
    });
    tracing::info!(%address, "agentd listening");
    serve(state, address).await
}
