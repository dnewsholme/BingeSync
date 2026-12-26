use axum::{
    extract::State,
    http::StatusCode,
    Json,
};
use chrono::Utc;

use crate::{
    api::AppState,
    auth::AuthUser,
    models::ActiveSession,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionRefreshResult {
    Updated,
    NotFoundOnServer,
    Unavailable,
}

fn json_value_to_pos_i64(v: Option<&serde_json::Value>) -> Option<i64> {
    v.and_then(|val| {
        val.as_i64()
            .or_else(|| val.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
    .filter(|&n| n >= 0)
}

fn entry_matches_session(entry: &serde_json::Value, session: &ActiveSession) -> bool {
    let title_matches = entry
        .get("title")
        .and_then(|v| v.as_str())
        .map(|t| t.trim().eq_ignore_ascii_case(session.title.trim()))
        .unwrap_or(false);
    if !title_matches {
        return false;
    }

    if let Some(ref gp) = session.grandparent_title {
        let entry_gp = entry
            .get("grandparentTitle")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !entry_gp.eq_ignore_ascii_case(gp.trim()) {
            return false;
        }
    }

    if let Some(ref src_user) = session.source_user {
        let user_title = entry
            .get("User")
            .and_then(|u| u.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let user_id = entry
            .get("User")
            .and_then(|u| u.get("id"))
            .and_then(|v| {
                v.as_str()
                    .map(|s| s.to_string())
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        if !user_title.eq_ignore_ascii_case(src_user.trim())
            && !user_id.eq_ignore_ascii_case(src_user.trim())
        {
            return false;
        }
    }

    true
}

fn entry_matches_jellyfin_session(entry: &serde_json::Value, session: &ActiveSession) -> bool {
    let Some(item) = entry.get("NowPlayingItem") else {
        return false;
    };
    let title_matches = item
        .get("Name")
        .and_then(|v| v.as_str())
        .map(|t| t.trim().eq_ignore_ascii_case(session.title.trim()))
        .unwrap_or(false);
    if !title_matches {
        return false;
    }

    if let Some(ref gp) = session.grandparent_title {
        let entry_gp = item
            .get("SeriesName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !entry_gp.eq_ignore_ascii_case(gp.trim()) {
            return false;
        }
    }

    if let Some(ref src_user) = session.source_user {
        let user_name = entry
            .get("UserName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let user_id = entry
            .get("UserId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !user_name.eq_ignore_ascii_case(src_user.trim())
            && !user_id.eq_ignore_ascii_case(src_user.trim())
        {
            return false;
        }
    }

    true
}

async fn update_session_snapshot(
    state: &AppState,
    session: &mut ActiveSession,
    live_offset: i64,
    live_duration: i64,
    live_state: &str,
    now_str: &str,
) {
    let prev_offset = session.view_offset_ms;
    let elapsed_ms = match (
        chrono::DateTime::parse_from_rfc3339(now_str),
        chrono::DateTime::parse_from_rfc3339(&session.updated_at),
    ) {
        (Ok(now_dt), Ok(prev_dt)) => {
            (now_dt.with_timezone(&Utc) - prev_dt.with_timezone(&Utc))
                .num_milliseconds()
                .max(0)
        }
        _ => 0,
    };

    if session.initial_view_offset_ms.unwrap_or(0) == 0
        && prev_offset == 0
        && live_offset > 0
        && (live_state == "paused" || live_offset > elapsed_ms.saturating_add(60_000))
    {
        session.initial_view_offset_ms = Some(live_offset);
    }

    session.view_offset_ms = live_offset;
    if live_duration > 0 {
        session.duration_ms = live_duration;
    }
    session.state = live_state.to_string();
    session.updated_at = now_str.to_string();

    let _ = sqlx::query(
        "UPDATE active_sessions SET view_offset_ms = ?, initial_view_offset_ms = ?, duration_ms = ?, state = ?, updated_at = ? WHERE id = ?",
    )
    .bind(session.view_offset_ms)
    .bind(session.initial_view_offset_ms)
    .bind(session.duration_ms)
    .bind(&session.state)
    .bind(&session.updated_at)
    .bind(&session.id)
    .execute(&state.pool)
    .await;
}

pub(crate) async fn refresh_plex_session_from_server(
    state: &AppState,
    session: &mut ActiveSession,
    now_str: &str,
) -> SessionRefreshResult {
    let Some(plex_url) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, "plex_url").await else {
        return SessionRefreshResult::Unavailable;
    };
    let Some(plex_token) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, "plex_api_key").await else {
        return SessionRefreshResult::Unavailable;
    };
    if plex_url.trim().is_empty() || plex_token.trim().is_empty() {
        return SessionRefreshResult::Unavailable;
    }
    if crate::api::ssrf::validate_integration_url(&plex_url).is_err() {
        return SessionRefreshResult::Unavailable;
    }

    let base_url = plex_url.trim().trim_end_matches('/');
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
    else {
        return SessionRefreshResult::Unavailable;
    };

    let Ok(resp) = client
        .get(format!("{}/status/sessions", base_url))
        .header("Accept", "application/json")
        .header("X-Plex-Token", plex_token.trim())
        .send()
        .await
    else {
        return SessionRefreshResult::Unavailable;
    };
    if !resp.status().is_success() {
        return SessionRefreshResult::Unavailable;
    }

    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return SessionRefreshResult::Unavailable;
    };
    let Some(mc) = json.get("MediaContainer") else {
        return SessionRefreshResult::Unavailable;
    };
    let entries = mc
        .get("Metadata")
        .and_then(|m| m.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    let Some(matched) = entries.iter().find(|e| entry_matches_session(e, session)) else {
        return SessionRefreshResult::NotFoundOnServer;
    };

    let Some(live_offset) = json_value_to_pos_i64(matched.get("viewOffset")) else {
        return SessionRefreshResult::Updated;
    };
    let live_duration = json_value_to_pos_i64(matched.get("duration")).unwrap_or(session.duration_ms);
    let live_state = match matched
        .get("Player")
        .and_then(|p| p.get("state"))
        .and_then(|s| s.as_str())
    {
        Some("paused") => "paused".to_string(),
        Some("playing") | Some("buffering") => "playing".to_string(),
        _ => session.state.clone(),
    };

    update_session_snapshot(state, session, live_offset, live_duration, &live_state, now_str).await;
    SessionRefreshResult::Updated
}

async fn refresh_jellyfin_emby_session_from_server(
    state: &AppState,
    session: &mut ActiveSession,
    now_str: &str,
    source: &str,
) -> SessionRefreshResult {
    let (url_key, token_key) = if source == "emby" {
        ("emby_url", "emby_api_key")
    } else {
        ("jellyfin_url", "jellyfin_api_key")
    };
    let Some(server_url) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, url_key).await else {
        return SessionRefreshResult::Unavailable;
    };
    let Some(api_key) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, token_key).await else {
        return SessionRefreshResult::Unavailable;
    };
    if server_url.trim().is_empty() || api_key.trim().is_empty() {
        return SessionRefreshResult::Unavailable;
    }
    if crate::api::ssrf::validate_integration_url(&server_url).is_err() {
        return SessionRefreshResult::Unavailable;
    }

    let base_url = server_url.trim().trim_end_matches('/');
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
    else {
        return SessionRefreshResult::Unavailable;
    };

    let Ok(resp) = client
        .get(format!("{}/Sessions", base_url))
        .header("Accept", "application/json")
        .header("X-Emby-Token", api_key.trim())
        .send()
        .await
    else {
        return SessionRefreshResult::Unavailable;
    };
    if !resp.status().is_success() {
        return SessionRefreshResult::Unavailable;
    }

    let Ok(entries) = resp.json::<Vec<serde_json::Value>>().await else {
        return SessionRefreshResult::Unavailable;
    };
    let Some(matched) = entries.iter().find(|e| entry_matches_jellyfin_session(e, session)) else {
        return SessionRefreshResult::NotFoundOnServer;
    };

    let Some(pos_ticks) = json_value_to_pos_i64(
        matched.get("PlayState").and_then(|ps| ps.get("PositionTicks")),
    ) else {
        return SessionRefreshResult::Updated;
    };
    let live_offset = pos_ticks / 10_000;
    let live_duration = json_value_to_pos_i64(
        matched.get("NowPlayingItem").and_then(|item| item.get("RunTimeTicks")),
    )
    .map(|t| t / 10_000)
    .unwrap_or(session.duration_ms);
    let live_state = match matched
        .get("PlayState")
        .and_then(|ps| ps.get("IsPaused"))
        .and_then(|v| v.as_bool())
    {
        Some(true) => "paused".to_string(),
        Some(false) => "playing".to_string(),
        None => session.state.clone(),
    };

    update_session_snapshot(state, session, live_offset, live_duration, &live_state, now_str).await;
    SessionRefreshResult::Updated
}

/// Refreshes an active session from its configured media server (Plex, Jellyfin, or Emby).
pub(crate) async fn refresh_active_session_from_server(
    state: &AppState,
    session: &mut ActiveSession,
    now_str: &str,
) -> SessionRefreshResult {
    match session.source.as_deref() {
        Some("jellyfin") => refresh_jellyfin_emby_session_from_server(state, session, now_str, "jellyfin").await,
        Some("emby") => refresh_jellyfin_emby_session_from_server(state, session, now_str, "emby").await,
        Some("plex") | None => refresh_plex_session_from_server(state, session, now_str).await,
        _ => SessionRefreshResult::Unavailable,
    }
}

fn username_allowed(configured: Option<&str>, user_title: Option<&str>, user_id: Option<&str>) -> bool {
    let Some(cfg) = configured.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let allowed: Vec<&str> = cfg.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if allowed.is_empty() {
        return true;
    }
    let title_match = user_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|t| allowed.iter().any(|a| a.eq_ignore_ascii_case(t)))
        .unwrap_or(false);
    let id_match = user_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| allowed.iter().any(|a| a.eq_ignore_ascii_case(id)))
        .unwrap_or(false);
    title_match || id_match
}

async fn insert_discovered_session(
    state: &AppState,
    sess: &ActiveSession,
) {
    let _ = sqlx::query(
        r#"
        INSERT INTO active_sessions (
            id, user_id, player_title, title, media_type, grandparent_title,
            season_number, episode_number, year, thumb_url, state,
            source, source_user,
            player_name, device_name, platform, is_local,
            resolution, hdr_format, audio_codec, audio_channels, video_codec, content_rating,
            view_offset_ms, initial_view_offset_ms, duration_ms, updated_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&sess.id)
    .bind(&sess.user_id)
    .bind(&sess.player_title)
    .bind(&sess.title)
    .bind(&sess.media_type)
    .bind(&sess.grandparent_title)
    .bind(sess.season_number)
    .bind(sess.episode_number)
    .bind(sess.year)
    .bind(&sess.thumb_url)
    .bind(&sess.state)
    .bind(&sess.source)
    .bind(&sess.source_user)
    .bind(&sess.player_name)
    .bind(&sess.device_name)
    .bind(&sess.platform)
    .bind(sess.is_local)
    .bind(&sess.resolution)
    .bind(&sess.hdr_format)
    .bind(&sess.audio_codec)
    .bind(&sess.audio_channels)
    .bind(&sess.video_codec)
    .bind(&sess.content_rating)
    .bind(sess.view_offset_ms)
    .bind(sess.initial_view_offset_ms)
    .bind(sess.duration_ms)
    .bind(&sess.updated_at)
    .execute(&state.pool)
    .await;
}

async fn discover_plex_session_for_user(
    state: &AppState,
    user_id: &str,
    now_str: &str,
) -> Option<ActiveSession> {
    let plex_url = crate::api::user_settings::get_user_setting(&state.pool, user_id, "plex_url").await?;
    let plex_token = crate::api::user_settings::get_user_setting(&state.pool, user_id, "plex_api_key").await?;
    if plex_url.trim().is_empty() || plex_token.trim().is_empty() {
        return None;
    }
    if crate::api::ssrf::validate_integration_url(&plex_url).is_err() {
        return None;
    }
    let configured_user = crate::api::user_settings::get_user_setting(&state.pool, user_id, "plex_username").await;

    let base_url = plex_url.trim().trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
        .ok()?;
    let resp = client
        .get(format!("{}/status/sessions", base_url))
        .header("Accept", "application/json")
        .header("X-Plex-Token", plex_token.trim())
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json = resp.json::<serde_json::Value>().await.ok()?;
    let entries = json
        .get("MediaContainer")
        .and_then(|mc| mc.get("Metadata"))
        .and_then(|m| m.as_array())?;

    for entry in entries {
        let u_title = entry.get("User").and_then(|u| u.get("title")).and_then(|v| v.as_str());
        let u_id_str = entry.get("User").and_then(|u| u.get("id")).and_then(|v| {
            v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string()))
        });
        if !username_allowed(configured_user.as_deref(), u_title, u_id_str.as_deref()) {
            continue;
        }
        let player_state = entry
            .get("Player")
            .and_then(|p| p.get("state"))
            .and_then(|v| v.as_str())
            .unwrap_or("playing");
        if player_state == "stopped" {
            continue;
        }
        let title = entry.get("title").and_then(|v| v.as_str())?.trim().to_string();
        if title.is_empty() {
            continue;
        }
        let media_type = match entry.get("type").and_then(|v| v.as_str()) {
            Some("episode") => "episode".to_string(),
            _ => "movie".to_string(),
        };
        let state_str = if player_state == "paused" { "paused" } else { "playing" }.to_string();
        let player_title = entry
            .get("Player")
            .and_then(|p| p.get("title"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let player_name = entry
            .get("Player")
            .and_then(|p| p.get("product"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| player_title.clone());
        let device_name = entry
            .get("Player")
            .and_then(|p| p.get("device"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| player_title.clone());
        let platform = entry
            .get("Player")
            .and_then(|p| p.get("platform"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let is_local = entry.get("Player").and_then(|p| p.get("local")).and_then(|v| v.as_bool());

        let view_offset_ms = json_value_to_pos_i64(entry.get("viewOffset")).unwrap_or(0);
        return Some(ActiveSession {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            player_title,
            title,
            media_type,
            grandparent_title: entry.get("grandparentTitle").and_then(|v| v.as_str()).map(|s| s.to_string()),
            season_number: entry.get("parentIndex").and_then(|v| v.as_i64()).map(|n| n as i32),
            episode_number: entry.get("index").and_then(|v| v.as_i64()).map(|n| n as i32),
            year: entry.get("year").and_then(|v| v.as_i64()).map(|n| n as i32),
            thumb_url: None,
            state: state_str,
            source: Some("plex".to_string()),
            source_user: u_title.map(|s| s.to_string()),
            player_name,
            device_name,
            platform,
            is_local,
            resolution: None,
            hdr_format: None,
            audio_codec: None,
            audio_channels: None,
            video_codec: None,
            content_rating: entry.get("contentRating").and_then(|v| v.as_str()).map(|s| s.to_string()),
            view_offset_ms,
            initial_view_offset_ms: Some(view_offset_ms),
            duration_ms: json_value_to_pos_i64(entry.get("duration")).unwrap_or(0),
            updated_at: now_str.to_string(),
        });
    }
    None
}

async fn discover_jellyfin_emby_session_for_user(
    state: &AppState,
    user_id: &str,
    now_str: &str,
    source: &str,
) -> Option<ActiveSession> {
    let (url_key, token_key, user_key) = if source == "emby" {
        ("emby_url", "emby_api_key", "emby_username")
    } else {
        ("jellyfin_url", "jellyfin_api_key", "jellyfin_username")
    };
    let server_url = crate::api::user_settings::get_user_setting(&state.pool, user_id, url_key).await?;
    let api_key = crate::api::user_settings::get_user_setting(&state.pool, user_id, token_key).await?;
    if server_url.trim().is_empty() || api_key.trim().is_empty() {
        return None;
    }
    if crate::api::ssrf::validate_integration_url(&server_url).is_err() {
        return None;
    }
    let configured_user = crate::api::user_settings::get_user_setting(&state.pool, user_id, user_key).await;

    let base_url = server_url.trim().trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
        .ok()?;
    let resp = client
        .get(format!("{}/Sessions", base_url))
        .header("Accept", "application/json")
        .header("X-Emby-Token", api_key.trim())
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let entries = resp.json::<Vec<serde_json::Value>>().await.ok()?;

    for entry in entries {
        let Some(item) = entry.get("NowPlayingItem") else {
            continue;
        };
        let u_name = entry.get("UserName").and_then(|v| v.as_str());
        let u_id = entry.get("UserId").and_then(|v| v.as_str());
        if !username_allowed(configured_user.as_deref(), u_name, u_id) {
            continue;
        }
        let title = item.get("Name").and_then(|v| v.as_str())?.trim().to_string();
        if title.is_empty() {
            continue;
        }
        let media_type = match item.get("Type").and_then(|v| v.as_str()) {
            Some("Episode") => "episode".to_string(),
            _ => "movie".to_string(),
        };
        let is_paused = entry
            .get("PlayState")
            .and_then(|ps| ps.get("IsPaused"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let state_str = if is_paused { "paused" } else { "playing" }.to_string();
        let view_offset_ms = json_value_to_pos_i64(
            entry.get("PlayState").and_then(|ps| ps.get("PositionTicks")),
        )
        .map(|t| t / 10_000)
        .unwrap_or(0);
        let duration_ms = json_value_to_pos_i64(item.get("RunTimeTicks"))
            .map(|t| t / 10_000)
            .unwrap_or(0);
        let device_name = entry.get("DeviceName").and_then(|v| v.as_str()).map(|s| s.to_string());
        let client_name = entry.get("Client").and_then(|v| v.as_str()).map(|s| s.to_string());

        return Some(ActiveSession {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            player_title: device_name.clone().or_else(|| client_name.clone()),
            title,
            media_type,
            grandparent_title: item.get("SeriesName").and_then(|v| v.as_str()).map(|s| s.to_string()),
            season_number: item.get("ParentIndexNumber").and_then(|v| v.as_i64()).map(|n| n as i32),
            episode_number: item.get("IndexNumber").and_then(|v| v.as_i64()).map(|n| n as i32),
            year: item.get("ProductionYear").and_then(|v| v.as_i64()).map(|n| n as i32),
            thumb_url: None,
            state: state_str,
            source: Some(source.to_string()),
            source_user: u_name.map(|s| s.to_string()),
            player_name: client_name,
            device_name,
            platform: None,
            is_local: None,
            resolution: None,
            hdr_format: None,
            audio_codec: None,
            audio_channels: None,
            video_codec: None,
            content_rating: item.get("OfficialRating").and_then(|v| v.as_str()).map(|s| s.to_string()),
            view_offset_ms,
            initial_view_offset_ms: Some(view_offset_ms),
            duration_ms,
            updated_at: now_str.to_string(),
        });
    }
    None
}

/// Discovers active playback sessions from Plex/Jellyfin/Emby for users that currently
/// have no row in `active_sessions` (e.g. after a BingeSync restart mid-playback).
pub(crate) async fn discover_active_sessions_from_servers(state: &AppState) {
    let Ok(user_ids) = sqlx::query_scalar::<_, String>(
        r#"
        SELECT DISTINCT us.user_id
        FROM user_settings us
        WHERE us.key IN ('plex_url', 'jellyfin_url', 'emby_url')
          AND TRIM(us.value) != ''
          AND NOT EXISTS (
              SELECT 1 FROM active_sessions a WHERE a.user_id = us.user_id
          )
        "#,
    )
    .fetch_all(&state.pool)
    .await
    else {
        return;
    };

    if user_ids.is_empty() {
        return;
    }

    let now_str = Utc::now().to_rfc3339();
    for uid in user_ids {
        let discovered = if let Some(s) = discover_plex_session_for_user(state, &uid, &now_str).await {
            Some(s)
        } else if let Some(s) = discover_jellyfin_emby_session_for_user(state, &uid, &now_str, "jellyfin").await {
            Some(s)
        } else {
            discover_jellyfin_emby_session_for_user(state, &uid, &now_str, "emby").await
        };

        if let Some(sess) = discovered {
            insert_discovered_session(state, &sess).await;
        }
    }
}

pub(crate) fn interpolate_playing_offset(session: &mut ActiveSession, now: chrono::DateTime<Utc>) {
    if session.state != "playing" {
        return;
    }
    let Ok(prev_dt) = chrono::DateTime::parse_from_rfc3339(&session.updated_at) else {
        return;
    };
    let elapsed_ms = (now - prev_dt.with_timezone(&Utc)).num_milliseconds();
    if elapsed_ms <= 0 {
        return;
    }
    let mut estimated = session.view_offset_ms.saturating_add(elapsed_ms);
    if session.duration_ms > 0 {
        estimated = estimated.min(session.duration_ms);
    }
    session.view_offset_ms = estimated;
}

/// Gate active-session scrobble syncing so a paused or newly discovered session carrying an
/// old offset from days ago never records a duplicate watch without actual playback progression.
pub(crate) fn should_sync_active_session_scrobble(
    state: &str,
    view_offset_ms: i64,
    duration_ms: i64,
    initial_view_offset_ms: Option<i64>,
    has_existing_today: bool,
    last_historical_offset_ms: i64,
) -> bool {
    let min_watch_ms = if duration_ms > 0 && duration_ms < 60_000 {
        1_000
    } else {
        60_000
    };
    if view_offset_ms < min_watch_ms {
        return false;
    }
    if let Some(init_off) = initial_view_offset_ms {
        if init_off > 0 && (view_offset_ms - init_off).abs() < min_watch_ms {
            return false;
        }
    }
    if state != "playing"
        && (initial_view_offset_ms.is_none()
            || (view_offset_ms - initial_view_offset_ms.unwrap_or(0)).abs() < min_watch_ms)
    {
        return false;
    }
    if !has_existing_today
        && last_historical_offset_ms > 0
        && (view_offset_ms - last_historical_offset_ms).abs() < min_watch_ms
    {
        return false;
    }
    true
}

/// Create or update an `in_progress` (or `completed`) scrobble from a live active session
/// once playback has genuinely advanced past the minimum watch threshold (>= 1 minute for normal items).
pub(crate) async fn sync_active_session_scrobble(state: &AppState, session: &ActiveSession) {
    let min_watch_ms = if session.duration_ms > 0 && session.duration_ms < 60_000 {
        1_000
    } else {
        60_000
    };
    if session.view_offset_ms < min_watch_ms {
        return;
    }

    let threshold = state.get_effective_scrobble_threshold().await;
    let progress_percent = if session.duration_ms > 0 {
        ((session.view_offset_ms as f64 / session.duration_ms as f64) * 100.0).round() as i64
    } else {
        0
    }
    .clamp(0, 100);
    let is_completed = session.duration_ms > 0 && progress_percent >= threshold;
    let watch_status = if is_completed { "completed" } else { "in_progress" };

    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let today_prefix = if now_str.len() >= 10 { &now_str[..10] } else { "" };
    let six_hours_ago_str = (now - chrono::Duration::hours(6)).to_rfc3339();

    let existing = crate::api::webhooks::find_existing_webhook_scrobble(
        &state.pool,
        &session.user_id,
        &session.media_type,
        &session.title,
        session.grandparent_title.as_deref(),
        session.season_number,
        session.episode_number,
        None,
        None,
        today_prefix,
        &six_hours_ago_str,
    )
    .await;

    let last_historical_offset_ms = if existing.is_none() {
        crate::api::webhooks::fetch_last_paused_offset_ms(
            &state.pool,
            &session.user_id,
            &session.media_type,
            &session.title,
            session.grandparent_title.as_deref(),
            session.season_number,
            session.episode_number,
            None,
            None,
            None,
            None,
        )
        .await
    } else {
        0
    };

    if !should_sync_active_session_scrobble(
        &session.state,
        session.view_offset_ms,
        session.duration_ms,
        session.initial_view_offset_ms,
        existing.is_some(),
        last_historical_offset_ms,
    ) {
        return;
    }

    if let Some(existing) = existing {
        let (final_status, final_progress, final_offset, effective_duration) =
            crate::api::webhooks::compute_existing_scrobble_progress(
                &existing,
                session.duration_ms,
                session.view_offset_ms,
                progress_percent,
                is_completed,
                false,
                threshold,
            );

        let _ = sqlx::query(
            r#"
            UPDATE scrobbles
            SET watch_status = ?,
                progress_percent = ?,
                view_offset_ms = ?,
                duration_ms = COALESCE(NULLIF(?, 0), duration_ms),
                watched_at = ?
            WHERE id = ?
            "#,
        )
        .bind(final_status)
        .bind(final_progress)
        .bind(final_offset)
        .bind(effective_duration)
        .bind(&now_str)
        .bind(&existing.id)
        .execute(&state.pool)
        .await;
    } else {
        let new_id = uuid::Uuid::new_v4().to_string();
        let duration_to_insert = if session.duration_ms > 0 {
            Some(session.duration_ms)
        } else {
            None
        };
        let res = sqlx::query(
            r#"
            INSERT INTO scrobbles (
                id, user_id, title, media_type, grandparent_title,
                season_number, episode_number, year, thumb_url, duration_ms,
                watch_status, progress_percent, view_offset_ms,
                source, source_user, player_name, device_name, platform, is_local,
                resolution, hdr_format, audio_codec, audio_channels, video_codec, content_rating,
                watched_at, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&new_id)
        .bind(&session.user_id)
        .bind(&session.title)
        .bind(&session.media_type)
        .bind(&session.grandparent_title)
        .bind(session.season_number)
        .bind(session.episode_number)
        .bind(session.year)
        .bind(&session.thumb_url)
        .bind(duration_to_insert)
        .bind(watch_status)
        .bind(progress_percent)
        .bind(session.view_offset_ms)
        .bind(&session.source)
        .bind(&session.source_user)
        .bind(&session.player_name)
        .bind(&session.device_name)
        .bind(&session.platform)
        .bind(session.is_local)
        .bind(&session.resolution)
        .bind(&session.hdr_format)
        .bind(&session.audio_codec)
        .bind(&session.audio_channels)
        .bind(&session.video_codec)
        .bind(&session.content_rating)
        .bind(&now_str)
        .bind(&now_str)
        .execute(&state.pool)
        .await;
        if res.is_ok() {
            state.image_notify.notify_one();
            state.metadata_notify.notify_one();
        }
    }
}

pub async fn get_now_playing(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut session = sqlx::query_as::<_, ActiveSession>(
        "SELECT * FROM active_sessions WHERE user_id = ? ORDER BY updated_at DESC LIMIT 1"
    )
    .bind(&auth.user_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "Database error fetching now playing session");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Internal database error" })),
        )
    })?;

    if let Some(ref mut sess) = session {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let stale_for_poll = chrono::DateTime::parse_from_rfc3339(&sess.updated_at)
            .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds() >= 8)
            .unwrap_or(true);

        let refresh_res = if stale_for_poll {
            refresh_active_session_from_server(&state, sess, &now_str).await
        } else {
            SessionRefreshResult::Unavailable
        };

        match refresh_res {
            SessionRefreshResult::Updated => {
                sync_active_session_scrobble(&state, sess).await;
            }
            SessionRefreshResult::NotFoundOnServer => {
                let _ = sqlx::query("DELETE FROM active_sessions WHERE id = ?")
                    .bind(&sess.id)
                    .execute(&state.pool)
                    .await;
                session = None;
            }
            SessionRefreshResult::Unavailable => {
                interpolate_playing_offset(sess, now);
            }
        }
    }

    Ok(Json(serde_json::json!({
        "now_playing": session
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(state: &str, view_offset_ms: i64, duration_ms: i64, updated_at: &str) -> ActiveSession {
        ActiveSession {
            id: "sess-1".to_string(),
            user_id: "user-1".to_string(),
            player_title: Some("Apple TV".to_string()),
            title: "Elf".to_string(),
            media_type: "movie".to_string(),
            grandparent_title: None,
            season_number: None,
            episode_number: None,
            year: Some(2003),
            thumb_url: None,
            state: state.to_string(),
            source: Some("plex".to_string()),
            source_user: Some("alice".to_string()),
            player_name: None,
            device_name: None,
            platform: None,
            is_local: None,
            resolution: None,
            hdr_format: None,
            audio_codec: None,
            audio_channels: None,
            video_codec: None,
            content_rating: None,
            view_offset_ms,
            initial_view_offset_ms: Some(view_offset_ms),
            duration_ms,
            updated_at: updated_at.to_string(),
        }
    }

    #[test]
    fn test_entry_matches_session_respects_source_user() {
        let sess = sample_session("playing", 11_000, 5_820_000, "2026-12-11T21:25:01Z");
        let other_user = serde_json::json!({
            "title": "Elf",
            "User": { "id": "10002", "title": "bob" }
        });
        let right_user = serde_json::json!({
            "title": "Elf",
            "User": { "id": "10001", "title": "alice" }
        });
        assert!(!entry_matches_session(&other_user, &sess));
        assert!(entry_matches_session(&right_user, &sess));
    }

    #[test]
    fn test_entry_matches_jellyfin_session_respects_source_user_and_show() {
        let mut sess = sample_session("playing", 120_000, 1_500_000, "2026-12-11T21:25:01Z");
        sess.source = Some("jellyfin".to_string());
        sess.title = "Pilot".to_string();
        sess.media_type = "episode".to_string();
        sess.grandparent_title = Some("Example Show".to_string());

        let other_user = serde_json::json!({
            "UserName": "bob",
            "UserId": "jf-2",
            "NowPlayingItem": { "Name": "Pilot", "SeriesName": "Example Show" }
        });
        let wrong_show = serde_json::json!({
            "UserName": "alice",
            "UserId": "jf-1",
            "NowPlayingItem": { "Name": "Pilot", "SeriesName": "Other Show" }
        });
        let right_session = serde_json::json!({
            "UserName": "alice",
            "UserId": "jf-1",
            "NowPlayingItem": { "Name": "Pilot", "SeriesName": "Example Show" }
        });
        assert!(!entry_matches_jellyfin_session(&other_user, &sess));
        assert!(!entry_matches_jellyfin_session(&wrong_show, &sess));
        assert!(entry_matches_jellyfin_session(&right_session, &sess));
    }

    #[test]
    fn test_interpolate_playing_offset_advances_and_clamps() {
        let mut playing = sample_session("playing", 10_000, 60_000, "2026-12-11T22:00:00Z");
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-11T22:00:30Z")
            .unwrap()
            .with_timezone(&Utc);
        interpolate_playing_offset(&mut playing, now);
        assert_eq!(playing.view_offset_ms, 40_000);

        let far_future = chrono::DateTime::parse_from_rfc3339("2026-12-11T22:10:00Z")
            .unwrap()
            .with_timezone(&Utc);
        interpolate_playing_offset(&mut playing, far_future);
        assert_eq!(playing.view_offset_ms, 60_000);

        let mut paused = sample_session("paused", 10_000, 60_000, "2026-12-11T22:00:00Z");
        interpolate_playing_offset(&mut paused, now);
        assert_eq!(paused.view_offset_ms, 10_000);
    }

    #[test]
    fn test_username_allowed_filtering() {
        assert!(username_allowed(None, Some("anyone"), None));
        assert!(username_allowed(Some(""), Some("anyone"), None));
        assert!(username_allowed(Some("alice, bob"), Some("ALICE"), None));
        assert!(username_allowed(Some("alice, 10001"), None, Some("10001")));
        assert!(!username_allowed(Some("alice, bob"), Some("charlie"), Some("10003")));
    }

    #[test]
    fn test_should_sync_active_session_scrobble_guards_stale_paused_sessions() {
        // Paused session discovered days later carrying old offset (no advancement)
        assert!(!should_sync_active_session_scrobble(
            "paused",
            2_280_000,
            5_640_000,
            Some(2_280_000),
            false,
            2_280_000,
        ));
        // Paused session with no initial baseline offset
        assert!(!should_sync_active_session_scrobble(
            "paused",
            2_280_000,
            5_640_000,
            None,
            false,
            0,
        ));
        // Resumed playing session with < 60s advancement
        assert!(!should_sync_active_session_scrobble(
            "playing",
            2_310_000,
            5_640_000,
            Some(2_280_000),
            false,
            2_280_000,
        ));
        // Resumed playing session with >= 60s advancement
        assert!(should_sync_active_session_scrobble(
            "playing",
            2_340_000,
            5_640_000,
            Some(2_280_000),
            false,
            2_280_000,
        ));
        // Session with initial_view_offset_ms = 0 whose offset matches historical paused offset
        assert!(!should_sync_active_session_scrobble(
            "playing",
            2_280_000,
            5_640_000,
            Some(0),
            false,
            2_280_000,
        ));
    }
}
