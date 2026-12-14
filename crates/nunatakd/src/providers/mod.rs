//! Provider adapters. Each turns a provider's records into catalog items.
//! See docs/architecture.md, section 3.

pub mod http;
pub mod huggingface;
pub mod openface;
pub mod pirateface;
pub mod pirateface_account;
pub mod pirateface_index;

use serde::Serialize;
use sqlx::{Row, SqlitePool};

/// Sync status of one provider, for the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderStatus {
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub last_attempt_at: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
    pub listings: i64,
    pub stale_listings: i64,
}

pub async fn statuses(pool: &SqlitePool) -> Result<Vec<ProviderStatus>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT p.name, p.kind, p.enabled, p.last_attempt_at, p.last_sync_at, p.last_error,
                (SELECT count(*) FROM listing l WHERE l.provider_id = p.id AND l.stale_count = 0)
                    AS listings,
                (SELECT count(*) FROM listing l WHERE l.provider_id = p.id AND l.stale_count > 0)
                    AS stale_listings
         FROM provider p ORDER BY p.name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| ProviderStatus {
            name: r.get("name"),
            kind: r.get("kind"),
            enabled: r.get("enabled"),
            last_attempt_at: r.get("last_attempt_at"),
            last_sync_at: r.get("last_sync_at"),
            last_error: r.get("last_error"),
            listings: r.get("listings"),
            stale_listings: r.get("stale_listings"),
        })
        .collect())
}
