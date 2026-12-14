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
    session.view_offset_ms = live_offset;
    if live_duration > 0 {
        session.duration_ms = live_duration;
    }
    session.state = live_state.to_string();
    session.updated_at = now_str.to_string();

    let _ = sqlx::query(
        "UPDATE active_sessions SET view_offset_ms = ?, duration_ms = ?, state = ?, updated_at = ? WHERE id = ?",
    )
    .bind(session.view_offset_ms)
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
) -> bool {
    let Some(plex_url) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, "plex_url").await else {
        return false;
    };
    let Some(plex_token) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, "plex_api_key").await else {
        return false;
    };
    if plex_url.trim().is_empty() || plex_token.trim().is_empty() {
        return false;
    }
    if crate::api::ssrf::validate_integration_url(&plex_url).is_err() {
        return false;
    }

    let base_url = plex_url.trim().trim_end_matches('/');
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
    else {
        return false;
    };

    let Ok(resp) = client
        .get(format!("{}/status/sessions", base_url))
        .header("Accept", "application/json")
        .header("X-Plex-Token", plex_token.trim())
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }

    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return false;
    };
    let Some(entries) = json
        .get("MediaContainer")
        .and_then(|mc| mc.get("Metadata"))
        .and_then(|m| m.as_array())
    else {
        return false;
    };

    let Some(matched) = entries.iter().find(|e| entry_matches_session(e, session)) else {
        return false;
    };

    let Some(live_offset) = json_value_to_pos_i64(matched.get("viewOffset")) else {
        return false;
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
    true
}

async fn refresh_jellyfin_emby_session_from_server(
    state: &AppState,
    session: &mut ActiveSession,
    now_str: &str,
    source: &str,
) -> bool {
    let (url_key, token_key) = if source == "emby" {
        ("emby_url", "emby_api_key")
    } else {
        ("jellyfin_url", "jellyfin_api_key")
    };
    let Some(server_url) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, url_key).await else {
        return false;
    };
    let Some(api_key) = crate::api::user_settings::get_user_setting(&state.pool, &session.user_id, token_key).await else {
        return false;
    };
    if server_url.trim().is_empty() || api_key.trim().is_empty() {
        return false;
    }
    if crate::api::ssrf::validate_integration_url(&server_url).is_err() {
        return false;
    }

    let base_url = server_url.trim().trim_end_matches('/');
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()
    else {
        return false;
    };

    let Ok(resp) = client
        .get(format!("{}/Sessions", base_url))
        .header("Accept", "application/json")
        .header("X-Emby-Token", api_key.trim())
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }

    let Ok(entries) = resp.json::<Vec<serde_json::Value>>().await else {
        return false;
    };
    let Some(matched) = entries.iter().find(|e| entry_matches_jellyfin_session(e, session)) else {
        return false;
    };

    let Some(pos_ticks) = json_value_to_pos_i64(
        matched.get("PlayState").and_then(|ps| ps.get("PositionTicks")),
    ) else {
        return false;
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
    true
}

/// Refreshes an active session from its configured media server (Plex, Jellyfin, or Emby).
pub(crate) async fn refresh_active_session_from_server(
    state: &AppState,
    session: &mut ActiveSession,
    now_str: &str,
) -> bool {
    match session.source.as_deref() {
        Some("jellyfin") => refresh_jellyfin_emby_session_from_server(state, session, now_str, "jellyfin").await,
        Some("emby") => refresh_jellyfin_emby_session_from_server(state, session, now_str, "emby").await,
        Some("plex") | None => refresh_plex_session_from_server(state, session, now_str).await,
        _ => false,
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

/// Create or update an `in_progress` (or `completed`) scrobble from a live active session
/// once playback has reached the minimum watch threshold (>= 1 minute for normal items).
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
        let _ = sqlx::query(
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
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Database error: {}", e) })),
        )
    })?;

    if let Some(ref mut sess) = session {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let stale_for_poll = chrono::DateTime::parse_from_rfc3339(&sess.updated_at)
            .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds() >= 8)
            .unwrap_or(true);

        let refreshed = if stale_for_poll {
            refresh_active_session_from_server(&state, sess, &now_str).await
        } else {
            false
        };

        if refreshed {
            sync_active_session_scrobble(&state, sess).await;
        } else {
            interpolate_playing_offset(sess, now);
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
}
