use axum::{
    extract::{FromRequestParts, Request, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::{
    api::{
        settings::{get_db_setting, set_db_setting},
        ssrf::{build_integration_http_client, read_bounded_bytes, validate_integration_url},
        AppState,
    },
    auth::AuthUser,
};

#[derive(Debug, Serialize)]
pub struct SetupStatusResponse {
    pub needs_setup: bool,
    pub completed: bool,
    pub user_count: i64,
    pub oidc_configured: bool,
    pub app_url: String,
    pub redirect_url: String,
    pub backchannel_logout_url: String,
    pub oidc_issuer_url: Option<String>,
    pub oidc_client_id: Option<String>,
    pub oidc_admin_group: Option<String>,
    pub oidc_user_group: Option<String>,
    pub dev_login_enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct TestOidcRequest {
    pub issuer_url: String,
}

#[derive(Debug, Serialize)]
pub struct TestOidcResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub userinfo_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jwks_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backchannel_logout_supported: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SaveSetupRequest {
    pub oidc_issuer_url: String,
    pub oidc_client_id: String,
    pub oidc_client_secret: Option<String>,
    pub oidc_redirect_url: Option<String>,
    pub oidc_admin_group: Option<String>,
    pub oidc_user_group: Option<String>,
}

pub async fn get_setup_status_handler(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);

    let setup_completed = get_db_setting(&state.pool, "setup_completed")
        .await
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    let oidc_client = state.get_effective_oidc_client().await;
    let oidc_configured = oidc_client.is_some();

    // If there are users in the database, setup is already completed
    let needs_setup = user_count == 0 && (!setup_completed || !oidc_configured);

    if !needs_setup {
        return Ok(Json(serde_json::json!({
            "needs_setup": false,
            "completed": true,
        })));
    }

    let base_app = state.config.app_url.trim_end_matches('/');
    let redirect_url = format!("{}/api/v1/auth/callback", base_app);
    let backchannel_logout_url = format!("{}/api/v1/auth/backchannel-logout", base_app);

    let oidc_issuer_url = match get_db_setting(&state.pool, "oidc_issuer_url").await {
        Some(v) if !v.trim().is_empty() => Some(v),
        _ => state.config.oidc_issuer_url.clone(),
    };

    let oidc_client_id = match get_db_setting(&state.pool, "oidc_client_id").await {
        Some(v) if !v.trim().is_empty() => Some(v),
        _ => state.config.oidc_client_id.clone(),
    };

    let oidc_admin_group = match get_db_setting(&state.pool, "oidc_admin_group").await {
        Some(v) if !v.trim().is_empty() => Some(v),
        _ => state.config.oidc_admin_group.clone(),
    };

    let oidc_user_group = match get_db_setting(&state.pool, "oidc_user_group").await {
        Some(v) if !v.trim().is_empty() => Some(v),
        _ => state.config.oidc_user_group.clone(),
    };

    let resp = SetupStatusResponse {
        needs_setup,
        completed: false,
        user_count,
        oidc_configured,
        app_url: state.config.app_url.clone(),
        redirect_url,
        backchannel_logout_url,
        oidc_issuer_url,
        oidc_client_id,
        oidc_admin_group,
        oidc_user_group,
        dev_login_enabled: state.config.dev_login_enabled,
    };

    Ok(Json(serde_json::to_value(resp).unwrap_or_default()))
}

static SETUP_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

fn get_setup_client() -> &'static reqwest::Client {
    SETUP_CLIENT.get_or_init(|| build_integration_http_client(Duration::from_secs(8)))
}

const MAX_DISCOVERY_BYTES: usize = 256 * 1024;

pub async fn test_oidc_discovery_handler(
    State(state): State<AppState>,
    req: Request,
) -> impl IntoResponse {
    let (mut parts, body) = req.into_parts();

    // Check whether setup is already complete
    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);

    let setup_completed = get_db_setting(&state.pool, "setup_completed")
        .await
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    let oidc_configured = state.get_effective_oidc_client().await.is_some();

    if user_count > 0 || setup_completed || oidc_configured {
        let auth_user = AuthUser::from_request_parts(&mut parts, &state).await.ok();
        let is_admin = auth_user
            .as_ref()
            .map(|u| u.role.eq_ignore_ascii_case("admin"))
            .unwrap_or(false);
        if !is_admin {
            return (
                StatusCode::FORBIDDEN,
                Json(TestOidcResponse {
                    success: false,
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    jwks_uri: None,
                    backchannel_logout_supported: None,
                    error: Some("Initial setup has already been completed. Admin authentication is required.".to_string()),
                }),
            );
        }
    }

    let body_bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(TestOidcResponse {
                    success: false,
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    jwks_uri: None,
                    backchannel_logout_supported: None,
                    error: Some("Invalid or oversized request body".to_string()),
                }),
            );
        }
    };

    let payload: TestOidcRequest = match serde_json::from_slice(&body_bytes) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(TestOidcResponse {
                    success: false,
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    jwks_uri: None,
                    backchannel_logout_supported: None,
                    error: Some(format!("Invalid JSON payload: {}", e)),
                }),
            );
        }
    };

    let trimmed = payload.issuer_url.trim();
    if trimmed.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(TestOidcResponse {
                success: false,
                issuer: None,
                authorization_endpoint: None,
                token_endpoint: None,
                userinfo_endpoint: None,
                jwks_uri: None,
                backchannel_logout_supported: None,
                error: Some("Issuer URL cannot be empty".to_string()),
            }),
        );
    }

    if let Err(e) = validate_integration_url(trimmed) {
        return (
            StatusCode::BAD_REQUEST,
            Json(TestOidcResponse {
                success: false,
                issuer: None,
                authorization_endpoint: None,
                token_endpoint: None,
                userinfo_endpoint: None,
                jwks_uri: None,
                backchannel_logout_supported: None,
                error: Some(format!("Invalid Issuer URL: {}", e)),
            }),
        );
    }

    let well_known = format!(
        "{}/.well-known/openid-configuration",
        trimmed.trim_end_matches('/')
    );
    let client = get_setup_client();

    let res = match client.get(&well_known).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, url = %well_known, "OIDC discovery test failed");
            return (
                StatusCode::BAD_GATEWAY,
                Json(TestOidcResponse {
                    success: false,
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    jwks_uri: None,
                    backchannel_logout_supported: None,
                    error: Some("Failed to connect to OIDC discovery endpoint".to_string()),
                }),
            );
        }
    };

    if !res.status().is_success() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(TestOidcResponse {
                success: false,
                issuer: None,
                authorization_endpoint: None,
                token_endpoint: None,
                userinfo_endpoint: None,
                jwks_uri: None,
                backchannel_logout_supported: None,
                error: Some(format!(
                    "Discovery endpoint returned HTTP status {}",
                    res.status()
                )),
            }),
        );
    }

    let bytes = match read_bounded_bytes(res, MAX_DISCOVERY_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(TestOidcResponse {
                    success: false,
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    jwks_uri: None,
                    backchannel_logout_supported: None,
                    error: Some(e),
                }),
            );
        }
    };

    let disc_value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, url = %well_known, "Failed to parse OIDC discovery JSON");
            return (
                StatusCode::BAD_GATEWAY,
                Json(TestOidcResponse {
                    success: false,
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    jwks_uri: None,
                    backchannel_logout_supported: None,
                    error: Some("Failed to parse discovery JSON response".to_string()),
                }),
            );
        }
    };

    let issuer = disc_value
        .get("issuer")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let authorization_endpoint = disc_value
        .get("authorization_endpoint")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let token_endpoint = disc_value
        .get("token_endpoint")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let userinfo_endpoint = disc_value
        .get("userinfo_endpoint")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let jwks_uri = disc_value
        .get("jwks_uri")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let backchannel_logout_supported = disc_value
        .get("backchannel_logout_supported")
        .and_then(|v| v.as_bool());

    if authorization_endpoint.is_none() || token_endpoint.is_none() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(TestOidcResponse {
                success: false,
                issuer,
                authorization_endpoint,
                token_endpoint,
                userinfo_endpoint,
                jwks_uri,
                backchannel_logout_supported,
                error: Some(
                    "Discovery document missing authorization_endpoint or token_endpoint"
                        .to_string(),
                ),
            }),
        );
    }

    (
        StatusCode::OK,
        Json(TestOidcResponse {
            success: true,
            issuer,
            authorization_endpoint,
            token_endpoint,
            userinfo_endpoint,
            jwks_uri,
            backchannel_logout_supported,
            error: None,
        }),
    )
}

pub async fn save_setup_handler(
    State(state): State<AppState>,
    Json(payload): Json<SaveSetupRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let issuer = payload.oidc_issuer_url.trim();
    if issuer.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "OIDC Issuer URL is required" })),
        ));
    }

    let client_id = payload.oidc_client_id.trim();
    if client_id.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "OIDC Client ID is required" })),
        ));
    }

    if let Err(e) = validate_integration_url(issuer) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("Invalid OIDC Issuer URL: {}", e) })),
        ));
    }

    let env_oidc_configured = state.get_effective_oidc_client().await.is_some();

    // Acquire a dedicated connection and execute guard + writes atomically inside BEGIN IMMEDIATE
    let mut conn = state.pool.acquire().await.map_err(|e| {
        tracing::error!(error = %e, "Failed to acquire DB connection for setup");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Database error during setup" })),
        )
    })?;

    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to begin immediate transaction for setup");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Database error during setup" })),
            )
        })?;

    let result: Result<(), (StatusCode, Json<serde_json::Value>)> = async {
        let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&mut *conn)
            .await
            .unwrap_or(0);

        let setup_completed: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'setup_completed'")
                .fetch_optional(&mut *conn)
                .await
                .unwrap_or(None);
        let setup_completed = setup_completed
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        let db_oidc_enabled: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'oidc_enabled'")
                .fetch_optional(&mut *conn)
                .await
                .unwrap_or(None);
        let db_oidc_issuer: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'oidc_issuer_url'")
                .fetch_optional(&mut *conn)
                .await
                .unwrap_or(None);
        let db_oidc_client_id: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'oidc_client_id'")
                .fetch_optional(&mut *conn)
                .await
                .unwrap_or(None);
        let db_oidc_configured = db_oidc_enabled
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false)
            && db_oidc_issuer.map(|v| !v.trim().is_empty()).unwrap_or(false)
            && db_oidc_client_id.map(|v| !v.trim().is_empty()).unwrap_or(false);

        if user_count > 0 || setup_completed || env_oidc_configured || db_oidc_configured {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "Initial setup has already been completed. Further changes must be made in Admin Settings."
                })),
            ));
        }

        let upsert = |key: &str, value: &str| {
            let key = key.to_string();
            let value = value.to_string();
            (key, value)
        };

        let mut pairs = vec![
            upsert("oidc_enabled", "true"),
            upsert("oidc_issuer_url", issuer),
            upsert("oidc_client_id", client_id),
        ];

        if let Some(secret) = &payload.oidc_client_secret {
            let trimmed = secret.trim();
            if !trimmed.is_empty() {
                pairs.push(upsert("oidc_client_secret", trimmed));
            }
        }
        if let Some(redirect) = &payload.oidc_redirect_url {
            let trimmed = redirect.trim();
            if !trimmed.is_empty() {
                pairs.push(upsert("oidc_redirect_url", trimmed));
            }
        }
        if let Some(group) = &payload.oidc_admin_group {
            let trimmed = group.trim();
            if !trimmed.is_empty() {
                pairs.push(upsert("oidc_admin_group", trimmed));
            }
        }
        if let Some(group) = &payload.oidc_user_group {
            let trimmed = group.trim();
            if !trimmed.is_empty() {
                pairs.push(upsert("oidc_user_group", trimmed));
            }
        }
        pairs.push(upsert("setup_completed", "true"));

        for (k, v) in pairs {
            sqlx::query(
                "INSERT INTO system_settings (key, value, updated_at) VALUES (?, ?, datetime('now'))
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
            )
            .bind(&k)
            .bind(&v)
            .execute(&mut *conn)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, key = %k, "Failed to persist setup setting");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "Database error saving setup settings" })),
                )
            })?;
        }

        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            sqlx::query("COMMIT").execute(&mut *conn).await.map_err(|e| {
                tracing::error!(error = %e, "Failed to commit setup transaction");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "Database error committing setup" })),
                )
            })?;
            // Ensure helper imports remain used if needed elsewhere in future
            let _ = set_db_setting;
            Ok(Json(serde_json::json!({
                "success": true,
                "message": "Initial OIDC setup completed successfully! You can now log in.",
                "login_url": "/api/v1/auth/login"
            })))
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(err)
        }
    }
}
