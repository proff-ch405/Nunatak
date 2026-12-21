use std::io::IsTerminal;
use std::process::ExitCode;

use nunatakd::config::{self, Config};
use nunatakd::{AppState, VERSION, db, refresh_storage, router};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env()?;

    if !config.web_dir.join("index.html").is_file() {
        tracing::warn!(
            web_dir = %config.web_dir.display(),
            "web UI not found; only the API will be served"
        );
    }

    std::fs::create_dir_all(&config.data_dir)
        .map_err(|e| format!("cannot create {}: {e}", config.data_dir.display()))?;
    let pool = db::open(&config.data_dir.join(db::DB_FILE)).await?;

    let file = config::load_file(&config.config_file)?;
    let volumes = file.volumes;
    nunatakd::storage::ledger::sync_volumes(&pool, &volumes).await?;
    if volumes.is_empty() {
        tracing::warn!(
            config_file = %config.config_file.display(),
            "no storage volumes are configured"
        );
    }
    file.planner.validate()?;
    file.backpressure.validate()?;
    let mut state = AppState::new(pool, volumes)
        .with_auth(nunatakd::auth::Auth::new(config.cookie_secure))
        .with_planner(file.planner.clone())
        .with_download_rate(file.downloads.max_rate)
        .with_transfers(nunatakd::settings::Transfers::from_file(
            &file.engine,
            &file.downloads,
        ));
    if file.huggingface.fallback {
        // Only needed for gated repositories whose terms the user accepted
        // on Hugging Face. Never logged.
        let token = std::env::var(nunatakd::providers::huggingface::TOKEN_ENV)
            .ok()
            .filter(|t| !t.is_empty());
        let fallback = nunatakd::jobs::fallback::Fallback::new(&file.huggingface, token)?;
        state = state.with_http_fallback(fallback);
    }
    if let Some(code) = state.auth.prepare(&state.pool).await? {
        tracing::warn!(
            "no admin password is set; open the web UI and enter this setup code with a new password: {code}"
        );
    }
    let engine = if file.engine.enabled {
        let supervisor =
            nunatakd::engine::start(file.engine.clone(), config.data_dir.join("engine"));
        state = state
            .with_engine(supervisor.status())
            .with_torrent_engine(std::sync::Arc::new(supervisor.handle()))
            .with_engine_control(supervisor.port_control());
        Some(supervisor)
    } else {
        tracing::info!("the torrent engine is turned off in the config file");
        None
    };
    if let Some(url) = &file.vpn.gluetun_url {
        let client = nunatakd::vpn::Client::from_env(url)?;
        let (tx, rx) = tokio::sync::watch::channel(nunatakd::vpn::Status {
            configured: true,
            ..Default::default()
        });
        state = state.with_vpn(rx);
        tokio::spawn(nunatakd::vpn::run(
            file.vpn.clone(),
            client,
            tx,
            // Without the engine the hold still pauses the HTTPS fallback.
            Some(engine.as_ref().map_or_else(
                || nunatakd::engine::PortControl::new().0,
                |e| e.port_control(),
            )),
        ));
    }
    if file.openface.enabled {
        tokio::spawn(nunatakd::providers::openface::run(
            state.pool.clone(),
            file.openface.clone(),
        ));
    } else {
        tracing::info!("OpenFace sync is turned off in the config file");
    }
    if file.pirateface.enabled {
        tokio::spawn(nunatakd::providers::pirateface::run(
            state.pool.clone(),
            file.pirateface.clone(),
        ));
    } else {
        tracing::info!("Pirate Face sync is turned off in the config file");
    }
    if file.pirateface.enabled {
        // Optional, from the environment only, and never logged.
        let key = nunatakd::providers::pirateface::Key::from_env();
        match nunatakd::providers::pirateface::Client::new(&file.pirateface.url).and_then(|c| {
            match key {
                Some(k) => c.with_key(k),
                None => Ok(c),
            }
        }) {
            Ok(client) => {
                if client.has_key() {
                    tracing::info!("Pirate Face: using the account key from the environment");
                }
                state = state.with_pirateface(client);
            }
            Err(e) => tracing::error!("Pirate Face: {e}"),
        }
        if file.pirateface.index && engine.is_some() {
            tokio::spawn(nunatakd::providers::pirateface_index::run(
                state.clone(),
                file.pirateface.clone(),
                config.data_dir.clone(),
            ));
        } else if file.pirateface.index {
            tracing::info!("Pirate Face index: needs the torrent engine, which is turned off");
        }
    }
    state = state.with_backpressure(file.backpressure);
    nunatakd::jobs::acquire::spawn_reconciler(&state);
    nunatakd::settings::load_saved(&state)
        .await
        .map_err(|e| format!("cannot read saved settings: {e}"))?;
    nunatakd::jobs::seeding::spawn(&state);
    nunatakd::stats::spawn(&state);
    nunatakd::providers::pirateface_account::spawn(&state);
    nunatakd::providers::openface::spawn_heartbeat(&state, &file.openface);
    nunatakd::storage::pressure::spawn(&state, file.backpressure);
    tokio::spawn(nunatakd::scrub::run(state.clone(), file.verify.clone()));
    nunatakd::planner::load_saved(&state)
        .await
        .map_err(|e| format!("cannot read saved settings: {e}"))?;
    tokio::spawn({
        let state = state.clone();
        async move {
            if let Err(e) = refresh_storage(&state).await {
                tracing::error!("storage check failed: {e}");
            }
            // Jobs need the storage probe to pick volumes.
            match nunatakd::jobs::resume_all(&state).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(jobs = n, "resumed jobs"),
                Err(e) => tracing::error!("cannot resume jobs: {e}"),
            }
            nunatakd::planner::run(state).await;
        }
    });

    let listener = TcpListener::bind(config.bind)
        .await
        .map_err(|e| format!("cannot bind {}: {e}", config.bind))?;
    tracing::info!(
        version = VERSION,
        addr = %listener.local_addr()?,
        web_dir = %config.web_dir.display(),
        data_dir = %config.data_dir.display(),
        "nunatakd listening"
    );

    axum::serve(listener, router(&config.web_dir, state.clone()))
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    if let Some(engine) = engine {
        engine.stop().await;
    }
    // Closing waits for queries in flight. A catalog sync writes in small
    // batches, so this is normally quick; never let it outlast the
    // container's stop timeout. SQLite rolls back anything unfinished.
    if tokio::time::timeout(POOL_CLOSE_WAIT, state.pool.close())
        .await
        .is_err()
    {
        tracing::warn!("database still busy at shutdown; stopping anyway");
    }
    tracing::info!("nunatakd stopped");
    Ok(())
}

/// Longest wait for database work in flight at shutdown.
const POOL_CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Resolves on SIGTERM (container stop) or Ctrl-C.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!("cannot listen for Ctrl-C: {err}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::error!("cannot listen for SIGTERM: {err}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => tracing::info!("received Ctrl-C, shutting down"),
        () = terminate => tracing::info!("received SIGTERM, shutting down"),
    }
}
