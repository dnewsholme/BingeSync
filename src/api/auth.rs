use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Redirect},
    Json,
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use chrono::Utc;
use serde::Deserialize;
use url::form_urlencoded;
use uuid::Uuid;

use crate::{
    api::{settings::get_db_setting, AppState},
    auth::{create_jwt_with_min_iat, verify_jwt, AuthUser},
    models::User,
};

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DevLoginRequest {
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub role: Option<String>,
}

pub fn is_https_request(headers: &HeaderMap, app_url: &str, scheme: Option<&str>) -> bool {
    if app_url.trim().to_ascii_lowercase().starts_with("https://") {
        return true;
    }
    if scheme
        .map(|s| s.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
    {
        return true;
    }
    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or(s).trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
    {
        return true;
    }
    if headers
        .get("x-forwarded-ssl")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().eq_ignore_ascii_case("on"))
        .unwrap_or(false)
    {
        return true;
    }
    if headers
        .get("cf-visitor")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("\"scheme\":\"https\""))
        .unwrap_or(false)
    {
        return true;
    }
    false
}

fn cookie_base_path(base_path: &str) -> String {
    if !base_path.is_empty() {
        format!("{}/", base_path.trim_end_matches('/'))
    } else {
        "/".to_string()
    }
}

pub async fn get_auth_status(State(state): State<AppState>) -> impl IntoResponse {
    let base_app = state.config.app_url.trim_end_matches('/');
    let backchannel_logout_url = format!("{}/api/v1/auth/backchannel-logout", base_app);

    // If database schema migrations are running, respond immediately with HTTP 200 OK
    // so Kubernetes/Docker aliveness probes never fail or timeout during migrations!
    if state.is_migrating.load(std::sync::atomic::Ordering::Relaxed)
        || !state.db_ready.load(std::sync::atomic::Ordering::Relaxed)
    {
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "migrating",
                "db_ready": false,
                "message": "Database migrations in progress",
                "oidc_enabled": state.config.oidc_enabled,
                "oidc_configured": state.oidc_client.is_some(),
                "dev_login_enabled": state.config.dev_login_enabled,
                "app_url": state.config.app_url,
                "backchannel_logout_url": backchannel_logout_url,
                "needs_setup": false,
                "user_count": 0,
            })),
        )
            .into_response();
    }

    let oidc_enabled = state.is_oidc_enabled().await;

    // Wrap database lookups with a 2-second timeout to guarantee aliveness checks
    // never block on SQLite locks and never exceed Kubernetes probe timeoutSeconds!
    let db_lookup = async {
        let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);

        let setup_completed = get_db_setting(&state.pool, "setup_completed")
            .await
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        (user_count, setup_completed)
    };

    let (user_count, setup_completed) =
        match tokio::time::timeout(std::time::Duration::from_millis(2000), db_lookup).await {
            Ok(res) => res,
            Err(_) => {
                tracing::warn!(
                    "get_auth_status database query timed out, returning fallback status for aliveness check"
                );
                (1, true)
            }
        };

    let oidc_client = state.get_effective_oidc_client().await;
    let oidc_configured = oidc_client.is_some();

    let needs_setup = user_count == 0 && (!setup_completed || !oidc_configured);

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "db_ready": true,
            "oidc_enabled": oidc_enabled,
            "oidc_configured": oidc_configured,
            "dev_login_enabled": state.config.dev_login_enabled,
            "app_url": state.config.app_url,
            "backchannel_logout_url": backchannel_logout_url,
            "needs_setup": needs_setup,
            "user_count": user_count,
        })),
    )
        .into_response()
}

pub async fn login_handler(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Result<(CookieJar, Redirect), (StatusCode, Json<serde_json::Value>)> {
    let oidc = state.get_effective_oidc_client().await.ok_or_else(|| {
        tracing::warn!("OIDC login attempted but OpenID Connect is not enabled or configured");
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "OpenID Connect is not enabled or configured on this instance. Please complete the setup flow." })),
        )
    })?;

    let (auth_url, state_token) = oidc.generate_auth_url(&state.pool).await.map_err(|e| {
        tracing::error!(error = %e, "Failed to generate OIDC authorization URL");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Failed to initiate OIDC login" })),
        )
    })?;

    let is_https = is_https_request(&headers, &state.config.app_url, None);
    let cookie_path = cookie_base_path(&state.config.base_path);
    let mut state_cookie_builder = Cookie::build(("oidc_state", state_token))
        .path(cookie_path)
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(time::Duration::seconds(600));
    if is_https {
        state_cookie_builder = state_cookie_builder.secure(true);
    }

    tracing::info!("Redirecting user to OIDC identity provider authorization endpoint");
    Ok((
        jar.add(state_cookie_builder.build()),
        Redirect::temporary(&auth_url),
    ))
}

pub async fn callback_handler(
    State(state): State<AppState>,
    Query(query): Query<CallbackQuery>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Result<(CookieJar, Redirect), (StatusCode, Json<serde_json::Value>)> {
    let is_https = is_https_request(&headers, &state.config.app_url, None);
    let cookie_path = cookie_base_path(&state.config.base_path);

    let clear_state_cookie = |jar: CookieJar| -> CookieJar {
        let mut b = Cookie::build(("oidc_state", ""))
            .path(cookie_path.clone())
            .http_only(true)
            .same_site(SameSite::Lax)
            .max_age(time::Duration::seconds(0));
        if is_https {
            b = b.secure(true);
        }
        jar.add(b.build())
    };

    if let Some(err) = query.error {
        let desc = query.error_description.unwrap_or_default();
        tracing::warn!(error = %err, description = %desc, "OIDC login callback received error from provider");
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "OIDC provider returned an authentication error" })),
        ));
    }

    let code = query.code.ok_or_else(|| {
        tracing::warn!("OIDC login callback missing authorization code");
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Missing 'code' query parameter" })),
        )
    })?;

    let state_param = query.state.ok_or_else(|| {
        tracing::warn!("OIDC login callback missing state parameter");
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Missing 'state' query parameter" })),
        )
    })?;

    // Verify oidc_state cookie matches query state (CSRF / login fixation protection)
    match jar.get("oidc_state").map(|c| c.value()) {
        Some(cookie_state) if cookie_state == state_param => {}
        _ => {
            tracing::warn!("OIDC callback state cookie missing or does not match state parameter");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Invalid or missing OIDC state cookie" })),
            ));
        }
    }

    let oidc = state.get_effective_oidc_client().await.ok_or_else(|| {
        tracing::error!("OIDC login callback invoked but client is not initialized");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "OIDC client is not initialized or configured" })),
        )
    })?;

    let user_info = oidc
        .handle_callback(&state.pool, &code, &state_param)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "OIDC authentication code exchange failed");
            (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "OIDC authentication failed" })),
            )
        })?;

    let email = user_info
        .email
        .clone()
        .unwrap_or_else(|| format!("{}@oidc.local", user_info.sub));

    let email_verified = user_info.email_verified == Some(true);

    let custom_admin_group = state.get_effective_oidc_admin_group().await;
    let is_admin = user_info.is_admin(custom_admin_group.as_deref());

    let custom_user_group = state.get_effective_oidc_user_group().await;
    if !is_admin {
        if let Some(ref req_group) = custom_user_group.filter(|g| !g.trim().is_empty()) {
            if !user_info.has_group(Some(req_group)) {
                tracing::warn!(
                    email = %email,
                    oidc_sub = %user_info.sub,
                    required_group = %req_group,
                    user_groups = ?user_info.groups,
                    "OIDC login rejected: user is not in required group"
                );
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": format!("Access denied: user is not a member of the required group '{}'", req_group)
                    })),
                ));
            }
        }
    }

    let display_name = user_info
        .name
        .clone()
        .or_else(|| user_info.preferred_username.clone())
        .unwrap_or_else(|| email.clone());

    let user = get_or_create_user_with_sid_inner(
        &state.pool,
        &email,
        &display_name,
        Some(&user_info.sub),
        user_info.sid.as_deref(),
        user_info.picture.as_deref(),
        user_info.preferred_username.as_deref(),
        is_admin,
        email_verified,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, email = %email, "Database error saving or linking OIDC user");
        if e.contains("account already linked") || e.contains("email_verified") {
            (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "Account linking denied. Please contact an administrator." })),
            )
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Internal authentication error" })),
            )
        }
    })?;

    tracing::info!(
        user_id = %user.id,
        email = %user.email,
        display_name = %user.display_name,
        role = %user.role,
        oidc_sub = %user_info.sub,
        preferred_username = ?user_info.preferred_username,
        "User logged in via OpenID Connect"
    );

    let min_iat = user.sessions_revoked_at.map(|r| r + 1);
    let token = create_jwt_with_min_iat(&user.id, &user.email, &state.config.jwt_secret, min_iat)
        .map_err(|e| {
            tracing::error!(error = %e, "Token creation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Token creation failed" })),
            )
        })?;

    let mut cookie_builder = Cookie::build(("bingesync_token", token))
        .path(cookie_path.clone())
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(time::Duration::days(30));
    if is_https {
        cookie_builder = cookie_builder.secure(true);
    }
    let cookie = cookie_builder.build();

    let jar = clear_state_cookie(jar).add(cookie);
    let redirect_url = cookie_path;

    Ok((jar, Redirect::temporary(&redirect_url)))
}

pub async fn dev_login_handler(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    body: Option<Json<DevLoginRequest>>,
) -> Result<(CookieJar, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let setup_completed = get_db_setting(&state.pool, "setup_completed")
        .await
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    if !state.config.dev_login_enabled || state.is_oidc_enabled().await || setup_completed {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "Dev login is disabled" })),
        ));
    }

    let req = body.map(|b| b.0).unwrap_or(DevLoginRequest {
        email: None,
        display_name: None,
        role: None,
    });

    let email = req
        .email
        .unwrap_or_else(|| "admin@bingesync.local".to_string());
    let display_name = req.display_name.unwrap_or_else(|| "Demo User".to_string());

    let is_admin = if let Some(ref r) = req.role {
        r.to_lowercase() == "admin"
    } else {
        email.to_lowercase().contains("admin")
    };

    let user = get_or_create_user(&state.pool, &email, &display_name, None, None, is_admin)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Database error during dev login");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Internal authentication error" })),
            )
        })?;

    tracing::info!(
        user_id = %user.id,
        email = %user.email,
        display_name = %user.display_name,
        role = %user.role,
        "User logged in via dev login"
    );

    let min_iat = user.sessions_revoked_at.map(|r| r + 1);
    let token = create_jwt_with_min_iat(&user.id, &user.email, &state.config.jwt_secret, min_iat)
        .map_err(|e| {
            tracing::error!(error = %e, "Token creation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Token creation failed" })),
            )
        })?;

    let is_https = is_https_request(&headers, &state.config.app_url, None);
    let cookie_path = cookie_base_path(&state.config.base_path);
    let mut cookie_builder = Cookie::build(("bingesync_token", token.clone()))
        .path(cookie_path)
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(time::Duration::days(30));
    if is_https {
        cookie_builder = cookie_builder.secure(true);
    }
    let cookie = cookie_builder.build();

    let user_resp = user.to_response(&state.config.app_url);

    Ok((
        jar.add(cookie),
        Json(serde_json::json!({
            "token": token,
            "user": user_resp,
        })),
    ))
}

pub async fn get_me_handler(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<crate::models::UserResponse>, (StatusCode, Json<serde_json::Value>)> {
    let user: User = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?")
        .bind(&auth.user_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Database error fetching user profile");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Internal database error" })),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "User not found" })),
            )
        })?;

    Ok(Json(user.to_response(&state.config.app_url)))
}

pub async fn logout_handler(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> (CookieJar, Json<serde_json::Value>) {
    // If caller has a valid session JWT (cookie or Bearer), revoke all prior sessions for that user
    let mut token: Option<String> = None;
    if let Some(auth_str) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = auth_str.strip_prefix("Bearer ") {
            let trimmed = bearer.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("bs_") {
                token = Some(trimmed.to_string());
            }
        }
    }
    if token.is_none() {
        if let Some(cookie) = jar.get("bingesync_token") {
            let val = cookie.value().trim();
            if !val.is_empty() {
                token = Some(val.to_string());
            }
        }
    }
    if let Some(tok) = token {
        if let Ok(claims) = verify_jwt(&tok, &state.config.jwt_secret) {
            let now = Utc::now().timestamp();
            let _ = sqlx::query(
                "UPDATE users SET sessions_revoked_at = ?, updated_at = datetime('now') WHERE id = ?",
            )
            .bind(now)
            .bind(&claims.sub)
            .execute(&state.pool)
            .await;
        }
    }

    let is_https = is_https_request(&headers, &state.config.app_url, None);
    let cookie_path = cookie_base_path(&state.config.base_path);
    let mut removal_builder = Cookie::build(("bingesync_token", ""))
        .path(cookie_path)
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(time::Duration::seconds(0));
    if is_https {
        removal_builder = removal_builder.secure(true);
    }
    let removal_cookie = removal_builder.build();

    // Also clear root path cookie if previously set
    let mut root_removal_builder = Cookie::build(("bingesync_token", ""))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(time::Duration::seconds(0));
    if is_https {
        root_removal_builder = root_removal_builder.secure(true);
    }
    let root_removal_cookie = root_removal_builder.build();

    tracing::info!("User logged out successfully");

    (
        jar.add(removal_cookie).add(root_removal_cookie),
        Json(serde_json::json!({ "status": "logged_out" })),
    )
}

pub async fn get_or_create_user(
    pool: &sqlx::SqlitePool,
    email: &str,
    display_name: &str,
    oidc_sub: Option<&str>,
    avatar_url: Option<&str>,
    is_admin: bool,
) -> Result<User, sqlx::Error> {
    let pref = email.split('@').next();
    get_or_create_user_with_sid(
        pool,
        email,
        display_name,
        oidc_sub,
        None,
        avatar_url,
        pref,
        is_admin,
    )
    .await
}

pub async fn get_or_create_user_with_sid(
    pool: &sqlx::SqlitePool,
    email: &str,
    display_name: &str,
    oidc_sub: Option<&str>,
    oidc_sid: Option<&str>,
    avatar_url: Option<&str>,
    preferred_username: Option<&str>,
    is_admin: bool,
) -> Result<User, sqlx::Error> {
    get_or_create_user_with_sid_inner(
        pool,
        email,
        display_name,
        oidc_sub,
        oidc_sid,
        avatar_url,
        preferred_username,
        is_admin,
        true,
    )
    .await
    .map_err(|e| sqlx::Error::Protocol(e))
}

#[allow(clippy::too_many_arguments)]
async fn get_or_create_user_with_sid_inner(
    pool: &sqlx::SqlitePool,
    email: &str,
    display_name: &str,
    oidc_sub: Option<&str>,
    oidc_sid: Option<&str>,
    avatar_url: Option<&str>,
    preferred_username: Option<&str>,
    is_admin: bool,
    email_verified: bool,
) -> Result<User, String> {
    let existing_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap_or(0);

    let is_admin = is_admin || existing_count == 0;
    let desired_role = if is_admin { "admin" } else { "user" };

    // 1. Try finding by oidc_sub if provided
    if let Some(sub) = oidc_sub {
        if let Some(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE oidc_sub = ?")
            .bind(sub)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?
        {
            // Preserve sessions_revoked_at; new JWTs will be minted with iat > sessions_revoked_at
            sqlx::query(
                "UPDATE users SET role = ?, oidc_sid = COALESCE(?, oidc_sid), preferred_username = COALESCE(?, preferred_username), updated_at = datetime('now') WHERE id = ?",
            )
            .bind(desired_role)
            .bind(oidc_sid)
            .bind(preferred_username)
            .bind(&user.id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;

            return sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?")
                .bind(&user.id)
                .fetch_one(pool)
                .await
                .map_err(|e| e.to_string());
        }
    }

    // 2. Try finding by email
    if let Some(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE email = ?")
        .bind(email)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?
    {
        if oidc_sub.is_some() {
            // Reject login if matched user already has a different oidc_sub
            if user.oidc_sub.is_some() {
                return Err(
                    "Refusing to link OIDC login: account already linked to a different subject"
                        .to_string(),
                );
            }
            // Require email_verified == true before linking an unlinked account by email
            if !email_verified {
                return Err(
                    "Refusing to link OIDC login by email without email_verified=true".to_string(),
                );
            }
        }

        let role_to_set = if is_admin { "admin" } else { &user.role };
        // Preserve sessions_revoked_at; only link oidc_sub when currently NULL
        sqlx::query(
            "UPDATE users SET oidc_sub = COALESCE(oidc_sub, ?), oidc_sid = COALESCE(?, oidc_sid), preferred_username = COALESCE(?, preferred_username), role = ?, updated_at = datetime('now') WHERE id = ?",
        )
        .bind(oidc_sub)
        .bind(oidc_sid)
        .bind(preferred_username)
        .bind(role_to_set)
        .bind(&user.id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

        return sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?")
            .bind(&user.id)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string());
    }

    // 3. Create new user with unique webhook_token, preferred_username, and role
    let user_id = Uuid::new_v4().to_string();
    let webhook_token = Uuid::new_v4().to_string().replace('-', "");
    let now = Utc::now().to_rfc3339();

    sqlx::query(
        r#"
        INSERT INTO users (id, email, display_name, role, oidc_sub, oidc_sid, preferred_username, webhook_token, avatar_url, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&user_id)
    .bind(email)
    .bind(display_name)
    .bind(desired_role)
    .bind(oidc_sub)
    .bind(oidc_sid)
    .bind(preferred_username)
    .bind(&webhook_token)
    .bind(avatar_url)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;

    let user: User = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(user)
}

pub async fn backchannel_logout_handler(
    State(state): State<AppState>,
    _headers: HeaderMap,
    body: axum::body::Bytes,
) -> (
    StatusCode,
    [(header::HeaderName, &'static str); 2],
    Json<serde_json::Value>,
) {
    let response_headers = [
        (header::CACHE_CONTROL, "no-cache, no-store"),
        (header::PRAGMA, "no-cache"),
    ];

    let oidc = match state.get_effective_oidc_client().await {
        Some(client) => client,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                response_headers,
                Json(serde_json::json!({
                    "error": "invalid_request",
                    "error_description": "OIDC is disabled or not configured on this instance"
                })),
            );
        }
    };

    // Extract logout_token parameter
    let mut logout_token: Option<String> = None;

    // Check application/x-www-form-urlencoded
    for (k, v) in form_urlencoded::parse(&body) {
        if k == "logout_token" {
            logout_token = Some(v.into_owned());
            break;
        }
    }

    // Check application/json
    if logout_token.is_none() {
        if let Ok(json_body) = serde_json::from_slice::<serde_json::Value>(&body) {
            if let Some(tok) = json_body.get("logout_token").and_then(|v| v.as_str()) {
                logout_token = Some(tok.to_string());
            }
        }
    }

    // Fallback: raw token in body
    if logout_token.is_none() {
        let text = String::from_utf8_lossy(&body).trim().to_string();
        if text.starts_with("eyJ") {
            logout_token = Some(text);
        }
    }

    let token = match logout_token {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                response_headers,
                Json(serde_json::json!({
                    "error": "invalid_request",
                    "error_description": "Missing 'logout_token' parameter in request"
                })),
            );
        }
    };

    let claims = match oidc.validate_logout_token(&token).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "Invalid OIDC backchannel logout token received");
            return (
                StatusCode::BAD_REQUEST,
                response_headers,
                Json(serde_json::json!({
                    "error": "invalid_request",
                    "error_description": e
                })),
            );
        }
    };

    let now = Utc::now().timestamp();
    let mut revoked_count = 0;

    // Invalidate sessions matching sub
    if let Some(ref sub) = claims.sub {
        let users: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, email FROM users WHERE oidc_sub = ? OR email = ? OR id = ?",
        )
        .bind(sub)
        .bind(sub)
        .bind(sub)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();

        for (user_id, email) in users {
            revoked_count += 1;
            let _ = sqlx::query("DELETE FROM active_sessions WHERE user_id = ?")
                .bind(&user_id)
                .execute(&state.pool)
                .await;

            let _ = sqlx::query(
                "UPDATE users SET sessions_revoked_at = ?, updated_at = datetime('now') WHERE id = ?",
            )
            .bind(now)
            .bind(&user_id)
            .execute(&state.pool)
            .await;

            tracing::info!(user_id = %user_id, email = %email, oidc_sub = %sub, "OIDC backchannel logout: user access revoked and sessions terminated");
        }
    }

    // Invalidate sessions matching sid
    if let Some(ref sid) = claims.sid {
        let users: Vec<(String, String)> =
            sqlx::query_as("SELECT id, email FROM users WHERE oidc_sid = ?")
                .bind(sid)
                .fetch_all(&state.pool)
                .await
                .unwrap_or_default();

        for (user_id, email) in users {
            revoked_count += 1;
            let _ = sqlx::query("DELETE FROM active_sessions WHERE user_id = ?")
                .bind(&user_id)
                .execute(&state.pool)
                .await;

            let _ = sqlx::query(
                "UPDATE users SET sessions_revoked_at = ?, updated_at = datetime('now') WHERE id = ?",
            )
            .bind(now)
            .bind(&user_id)
            .execute(&state.pool)
            .await;

            tracing::info!(user_id = %user_id, email = %email, oidc_sid = %sid, "OIDC backchannel logout: session terminated by sid");
        }
    }

    // Per OIDC Back-Channel Logout 1.0 section 2.7:
    // "If the Logout Token is valid, the RP MUST respond with HTTP 200 OK and Cache-Control: no-cache, no-store, Pragma: no-cache."
    (
        StatusCode::OK,
        response_headers,
        Json(serde_json::json!({
            "status": "ok",
            "revoked": revoked_count > 0,
            "revoked_count": revoked_count
        })),
    )
}
