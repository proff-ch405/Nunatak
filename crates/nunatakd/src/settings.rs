//! Transfer settings the admin can change from the web UI while Nunatak
//! runs: the engine's download and upload rates, how many finished
//! torrents seed at once, and the cap on client downloads.
//!
//! The config file gives the starting values. Values saved from the web UI
//! are kept in the `setting` table and replace them until reset, the same
//! way as the planner's settings.
//!
//! - `GET /settings/transfers`: the values in use, the config file's, and
//!   whether the values in use were saved.
//! - `PUT /settings/transfers`: saves and applies new values at once.
//!   Sizes may be numbers of bytes or text such as `"30 MB"`.
//! - `DELETE /settings/transfers`: goes back to the config file's.

use std::sync::RwLock;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::error;

const SETTING_KEY: &str = "transfers";
/// The most torrents the active set may hold; more is a typo.
const MAX_SEEDS: u32 = 100_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Transfers {
    /// The engine's download rate, bytes per second; 0 for none.
    #[serde(deserialize_with = "crate::storage::size::deserialize")]
    pub download_rate_limit: u64,
    /// The engine's upload rate, bytes per second; 0 for none.
    #[serde(deserialize_with = "crate::storage::size::deserialize")]
    pub upload_rate_limit: u64,
    /// Finished torrents seeding at once; 0 for all.
    pub max_active_seeds: u32,
    /// All client downloads together, bytes per second; 0 for none.
    #[serde(deserialize_with = "crate::storage::size::deserialize")]
    pub client_max_rate: u64,
}

impl Transfers {
    /// The config file's `[engine]` and `[downloads]` values.
    pub fn from_file(
        engine: &crate::engine::Settings,
        downloads: &crate::downloads::Settings,
    ) -> Self {
        Self {
            download_rate_limit: engine.download_rate_limit,
            upload_rate_limit: engine.upload_rate_limit,
            max_active_seeds: engine.max_active_seeds,
            client_max_rate: downloads.max_rate,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self.max_active_seeds > MAX_SEEDS {
            return Err(format!("max_active_seeds is at most {MAX_SEEDS}"));
        }
        Ok(())
    }
}

/// The values in use and the config file's.
#[derive(Debug, Default)]
pub struct TransferSettings {
    file: Transfers,
    current: RwLock<(Transfers, bool)>,
}

impl TransferSettings {
    pub fn new(file: Transfers) -> Self {
        Self {
            current: RwLock::new((file.clone(), false)),
            file,
        }
    }

    pub fn get(&self) -> Transfers {
        self.read().0.clone()
    }

    pub fn is_saved(&self) -> bool {
        self.read().1
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, (Transfers, bool)> {
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn put(&self, t: Transfers, saved: bool) {
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (t, saved);
    }
}

/// Sends the values in use to the engine and the download throttle. The
/// active seeding set reads them on its next round.
fn apply(state: &AppState) {
    let t = state.transfers.get();
    state.download_throttle.set_rate(t.client_max_rate);
    if let Some(control) = &state.engine_control {
        control.set_rates(
            state
                .transfers
                .is_saved()
                .then_some((t.download_rate_limit, t.upload_rate_limit)),
        );
    }
}

/// Applies values saved from the web UI, if any.
pub async fn load_saved(state: &AppState) -> Result<(), sqlx::Error> {
    let text: Option<String> = sqlx::query_scalar("SELECT value_json FROM setting WHERE key = ?1")
        .bind(SETTING_KEY)
        .fetch_optional(&state.pool)
        .await?;
    if let Some(text) = text {
        match serde_json::from_str::<Transfers>(&text)
            .map_err(|e| e.to_string())
            .and_then(|t| t.validate().map(|()| t))
        {
            Ok(t) => {
                tracing::info!("transfer settings saved in the web UI replace the config file's");
                state.transfers.put(t, true);
            }
            Err(e) => tracing::warn!("ignoring saved transfer settings: {e}"),
        }
    }
    apply(state);
    Ok(())
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/settings/transfers", get(view).put(save).delete(reset))
}

#[derive(Debug, Serialize)]
struct View {
    settings: Transfers,
    file: Transfers,
    saved: bool,
}

fn view_of(state: &AppState) -> Json<View> {
    Json(View {
        settings: state.transfers.get(),
        file: state.transfers.file.clone(),
        saved: state.transfers.is_saved(),
    })
}

async fn view(State(state): State<AppState>) -> Json<View> {
    view_of(&state)
}

async fn save(State(state): State<AppState>, Json(t): Json<Transfers>) -> Response {
    if let Err(m) = t.validate() {
        return error(StatusCode::BAD_REQUEST, m);
    }
    let json = serde_json::to_string(&t).expect("settings serialize");
    let stored = sqlx::query(
        "INSERT INTO setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(SETTING_KEY)
    .bind(&json)
    .execute(&state.pool)
    .await;
    if let Err(e) = stored {
        tracing::error!("cannot save transfer settings: {e}");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot save settings");
    }
    let _ = crate::jobs::audit_as(
        &state.pool,
        "admin",
        "settings.transfers",
        SETTING_KEY,
        serde_json::to_value(&t).unwrap_or_default(),
    )
    .await;
    state.transfers.put(t, true);
    apply(&state);
    view_of(&state).into_response()
}

async fn reset(State(state): State<AppState>) -> Response {
    if let Err(e) = sqlx::query("DELETE FROM setting WHERE key = ?1")
        .bind(SETTING_KEY)
        .execute(&state.pool)
        .await
    {
        tracing::error!("cannot reset transfer settings: {e}");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot reset settings");
    }
    let _ = crate::jobs::audit_as(
        &state.pool,
        "admin",
        "settings.transfers.reset",
        SETTING_KEY,
        serde_json::Value::Null,
    )
    .await;
    state.transfers.put(state.transfers.file.clone(), false);
    apply(&state);
    view_of(&state).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_can_be_written_as_text() {
        let t: Transfers = serde_json::from_value(serde_json::json!({
            "download_rate_limit": "30 MB",
            "upload_rate_limit": 1000,
            "max_active_seeds": 5,
        }))
        .unwrap();
        assert_eq!(t.download_rate_limit, 30_000_000);
        assert_eq!(t.upload_rate_limit, 1000);
        assert_eq!(t.client_max_rate, 0);
        assert!(
            Transfers {
                max_active_seeds: MAX_SEEDS + 1,
                ..t
            }
            .validate()
            .is_err()
        );
    }
}
