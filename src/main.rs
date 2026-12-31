use std::sync::Arc;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use bingesync::{
    api::{create_api_router, AppState},
    assets,
    auth::OidcClient,
    config::Config,
    db,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. In-memory logging buffer and background task tracker
    let log_buffer = Arc::new(bingesync::api::logs::LogBuffer::new(5000));
    let task_tracker = Arc::new(bingesync::api::jobs::BackgroundTaskTracker::new());

    // 2. Logging setup with in-memory buffer capture
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "bingesync=debug,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(bingesync::api::logs::TracingLogLayer::new(log_buffer.clone()))
        .init();

    // 3. Load config
    let config = Arc::new(Config::from_env());
    tracing::info!(
        app_url = %config.app_url,
        database_url = %config.database_url,
        oidc_enabled = config.oidc_enabled,
        dev_login_enabled = config.dev_login_enabled,
        "Starting BingeSync..."
    );

    // 4. Create SQLite Connection Pool (non-blocking, connects in milliseconds)
    let pool = db::create_pool(&config.database_url).await?;
    tracing::info!("SQLite connection pool established");

    // 5. Initialize OIDC client if enabled
    let oidc_client = if config.oidc_enabled {
        if let (Some(issuer), Some(client_id)) = (&config.oidc_issuer_url, &config.oidc_client_id) {
            let redirect_uri = config
                .oidc_redirect_url
                .clone()
                .unwrap_or_else(|| format!("{}/api/v1/auth/callback", config.app_url.trim_end_matches('/')));

            tracing::info!(
                issuer = %issuer,
                client_id = %client_id,
                redirect_uri = %redirect_uri,
                "Configuring OIDC provider client"
            );

            Some(Arc::new(OidcClient::new(
                issuer.clone(),
                client_id.clone(),
                config.oidc_client_secret.clone(),
                redirect_uri,
            )))
        } else {
            tracing::warn!("OIDC is enabled but OIDC_ISSUER_URL or OIDC_CLIENT_ID is missing");
            None
        }
    } else {
        None
    };

    // 6. Build application state with migration & readiness tracking
    let is_migrating = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let db_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let state = AppState {
        pool: pool.clone(),
        config: config.clone(),
        oidc_client,
        is_migrating: is_migrating.clone(),
        db_ready: db_ready.clone(),
        image_notify: Arc::new(tokio::sync::Notify::new()),
        metadata_notify: Arc::new(tokio::sync::Notify::new()),
        user_sync_notify: Arc::new(tokio::sync::Notify::new()),
        log_buffer,
        task_tracker,
        db_backup_notify: Arc::new(tokio::sync::Notify::new()),
        db_maintenance_notify: Arc::new(tokio::sync::Notify::new()),
        tautulli_sync_notify: Arc::new(tokio::sync::Notify::new()),
        media_sync_notify: Arc::new(tokio::sync::Notify::new()),
        session_reaper_notify: Arc::new(tokio::sync::Notify::new()),
        image_prune_notify: Arc::new(tokio::sync::Notify::new()),
        duplicate_pruner_notify: Arc::new(tokio::sync::Notify::new()),
        metadata_backfill_notify: Arc::new(tokio::sync::Notify::new()),
        version_check_notify: Arc::new(tokio::sync::Notify::new()),
        library_audit_notify: Arc::new(tokio::sync::Notify::new()),
        http_client: bingesync::api::ssrf::build_integration_http_client(
            std::time::Duration::from_secs(15),
        ),
    };

    // 7. Spawn database schema migrations in background task
    // This allows the HTTP server to bind and answer aliveness probes immediately,
    // preventing Kubernetes / Docker from killing the container while migrations run!
    let migration_pool = pool.clone();
    let migration_is_migrating = is_migrating.clone();
    let migration_db_ready = db_ready.clone();
    tokio::spawn(async move {
        tracing::info!("Starting database schema migrations in background...");
        match bingesync::db::migrations::run_migrations(&migration_pool).await {
            Ok(_) => {
                tracing::info!("SQLite database migrations applied successfully");
                migration_is_migrating.store(false, std::sync::atomic::Ordering::SeqCst);
                migration_db_ready.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Err(e) => {
                tracing::error!("Database migration failed: {}", e);
                migration_is_migrating.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
    });

    // 8. Start background workers once database migrations have completed
    let worker_state = state.clone();
    tokio::spawn(async move {
        while !worker_state.db_ready.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tracing::info!("Database ready, starting background workers...");
        let _image_worker = bingesync::api::images::start_image_cache_worker(worker_state.clone());
        let _metadata_worker = bingesync::api::tvdb::start_metadata_worker(worker_state.clone());
        let _user_sync_worker = bingesync::api::user_sync::start_user_cache_worker(worker_state.clone());
        let _db_backup_worker = bingesync::api::backup::start_db_backup_worker(worker_state.clone());
        let _db_maintenance_worker = bingesync::api::db_maintenance::start_db_maintenance_worker(worker_state.clone());
        let _tautulli_sync_worker = bingesync::api::tautulli_sync::start_tautulli_sync_worker(worker_state.clone());
        let _media_sync_worker = bingesync::api::media_writeback::start_media_sync_worker(worker_state.clone());
        let _session_reaper_worker = bingesync::api::maintenance_tasks::start_session_reaper_worker(worker_state.clone());
        let _active_session_progress_worker = bingesync::api::maintenance_tasks::start_active_session_progress_worker(worker_state.clone());
        let _image_prune_worker = bingesync::api::maintenance_tasks::start_image_prune_worker(worker_state.clone());
        let _duplicate_pruner_worker = bingesync::api::maintenance_tasks::start_duplicate_pruner_worker(worker_state.clone());
        let _metadata_backfill_worker = bingesync::api::maintenance_tasks::start_metadata_backfill_worker(worker_state.clone());
        let _version_check_worker = bingesync::api::maintenance_tasks::start_version_check_worker(worker_state.clone());
        let _library_audit_worker = bingesync::api::maintenance_tasks::start_library_audit_worker(worker_state.clone());
    });

    // 9. Router assembly
    let root_probe_state = state.clone();
    let app = create_api_router(state).fallback(assets::static_handler);

    // Support configurable reverse proxy subpath (e.g. /bingesync)
    let app = mount_base_path(app, root_probe_state, &config.base_path);

    // 10. Start server
    let bind_addr = format!("{}:{}", config.host, config.port);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    tracing::info!("BingeSync server running on http://{}", bind_addr);

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;

    Ok(())
}

fn mount_base_path(
    app: axum::Router,
    root_probe_state: bingesync::api::AppState,
    base_path: &str,
) -> axum::Router {
    if !base_path.is_empty() {
        let base = base_path.trim_end_matches('/').to_string();
        let redirect_target = format!("{}/", base);
        tracing::info!(
            base_path = %base,
            "Configuring reverse proxy subpath mount with trailing slash redirect"
        );
        axum::Router::new()
            .route(
                "/healthz",
                axum::routing::get({
                    let s = root_probe_state.clone();
                    move || bingesync::api::healthz_handler(axum::extract::State(s.clone()))
                }),
            )
            .route(
                "/livez",
                axum::routing::get(bingesync::api::livez_handler),
            )
            .route(
                "/readyz",
                axum::routing::get({
                    let s = root_probe_state.clone();
                    move || bingesync::api::readyz_handler(axum::extract::State(s.clone()))
                }),
            )
            .route(
                "/",
                axum::routing::get({
                    let redirect_target = redirect_target.clone();
                    move || async move { axum::response::Redirect::permanent(&redirect_target) }
                }),
            )
            .route(
                &base,
                axum::routing::get({
                    let redirect_target = redirect_target.clone();
                    move || async move { axum::response::Redirect::permanent(&redirect_target) }
                }),
            )
            .route(
                &redirect_target,
                axum::routing::get(assets::static_handler),
            )
            .nest(&base, app)
    } else {
        app
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{header, Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_mount_base_path_serves_trailing_slash_root_and_routes() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite pool");
        let cfg = Config {
            host: "127.0.0.1".to_string(),
            port: 0,
            app_url: "https://dnewsholme.co.uk/bingesync".to_string(),
            base_path: "/bingesync".to_string(),
            database_url: "sqlite::memory:".to_string(),
            jwt_secret: "test-secret".to_string(),
            dev_login_enabled: false,
            oidc_enabled: false,
            oidc_issuer_url: None,
            oidc_client_id: None,
            oidc_client_secret: None,
            oidc_redirect_url: None,
            oidc_admin_group: None,
            oidc_user_group: None,
            metadata_source: "tvdb".to_string(),
            tvdb_api_key: None,
            tvdb_pin: None,
            tvdb_base_url: String::new(),
            tmdb_api_key: None,
            tmdb_base_url: String::new(),
            scrobble_threshold_percent: 80,
            image_cache_dir: "/tmp/bingesync-test-images".to_string(),
            backup_dir: "/tmp/bingesync-test-backups".to_string(),
            trusted_proxies: Vec::new(),
        };
        let state = bingesync::api::AppState::new(pool, Arc::new(cfg), None);
        let inner = create_api_router(state.clone()).fallback(assets::static_handler);
        let router = mount_base_path(inner, state, "/bingesync");

        // 1. /bingesync redirects permanently to /bingesync/
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/bingesync")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            "/bingesync/"
        );

        // 2. /bingesync/ returns 200 OK (HTML), not 404
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/bingesync/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.starts_with("text/html"), "unexpected content-type: {ct}");

        // 3. /bingesync/history returns 200 OK (SPA fallback)
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/bingesync/history")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 4. /bingesync/livez returns 200 OK
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/bingesync/livez")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 5. /livez returns 200 OK
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/livez")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
