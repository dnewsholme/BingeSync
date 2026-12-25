use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::{api::AppState, auth::AuthUser};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CleanupSeasonInfo {
    pub season_number: i32,
    pub monitored: bool,
    pub episode_file_count: i64,
    pub watched: bool,
    #[serde(default)]
    pub watched_episode_count: i64,
    #[serde(default)]
    pub total_episode_count: i64,
    #[serde(default)]
    pub size_on_disk: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CleanupItem {
    pub id: String,
    pub media_type: String,
    pub service: String,
    pub service_id: i64,
    pub title: String,
    pub year: Option<i32>,
    pub size_on_disk: i64,
    pub size_formatted: String,
    pub has_file: bool,
    pub monitored: bool,
    pub poster_url: Option<String>,
    pub last_watched_at: String,
    pub watch_count: i64,
    pub episode_file_count: Option<i64>,
    pub total_episode_count: Option<i64>,
    pub watched_episodes_count: Option<i64>,
    pub seasons: Vec<CleanupSeasonInfo>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CleanupResponse {
    pub radarr_configured: bool,
    pub sonarr_configured: bool,
    pub radarr_error: Option<String>,
    pub sonarr_error: Option<String>,
    pub total_items: usize,
    pub total_size_bytes: i64,
    pub total_size_formatted: String,
    pub items: Vec<CleanupItem>,
}

pub fn format_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 B".to_string();
    }
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    const TB: f64 = 1024.0 * GB;

    let b = bytes as f64;
    if b >= TB {
        format!("{:.1} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

fn normalize_for_match(s: &str) -> String {
    let lower = s.trim().to_lowercase();
    let cleaned: String = lower
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect();
    let mut words: Vec<&str> = cleaned.split_whitespace().collect();
    if words.first() == Some(&"the") {
        words.remove(0);
    }
    words.join(" ")
}

#[derive(Debug, Deserialize)]
pub struct IntegrationCheckQuery {
    pub title: String,
    pub media_type: String,
    pub year: Option<i32>,
    pub grandparent_title: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RadarrDeleteRequest {
    pub movie_id: i64,
    pub delete_files: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SonarrDeleteRequest {
    pub series_id: i64,
    pub delete_files: Option<bool>,
    pub action: Option<String>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
}

pub async fn get_integrations_status(
    State(state): State<AppState>,
    auth: AuthUser,
) -> impl IntoResponse {
    let radarr_url = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "radarr_url").await;
    let radarr_key = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "radarr_api_key").await;
    let radarr_configured = radarr_url.is_some() && radarr_key.is_some();

    let sonarr_url = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "sonarr_url").await;
    let sonarr_key = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "sonarr_api_key").await;
    let sonarr_configured = sonarr_url.is_some() && sonarr_key.is_some();

    let tvdb_key = state.get_effective_tvdb_api_key().await;
    let tvdb_configured = tvdb_key.is_some() && !tvdb_key.as_deref().unwrap_or("").is_empty();

    let tmdb_key = state.get_effective_tmdb_api_key().await;
    let tmdb_configured = tmdb_key.is_some() && !tmdb_key.as_deref().unwrap_or("").is_empty();

    let metadata_source = state.get_effective_metadata_source().await;
    let metadata_configured = if metadata_source == "tmdb" {
        tmdb_configured
    } else {
        tvdb_configured
    };

    Json(serde_json::json!({
        "radarr_configured": radarr_configured,
        "sonarr_configured": sonarr_configured,
        "tvdb_configured": tvdb_configured,
        "tmdb_configured": tmdb_configured,
        "metadata_source": metadata_source,
        "metadata_configured": metadata_configured,
    }))
}

pub async fn check_media_in_library(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<IntegrationCheckQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let client = &state.http_client;

    if query.media_type == "movie" {
        tracing::debug!(service = "radarr", user_id = %auth.user_id, title = %query.title, year = ?query.year, "Checking if movie exists in Radarr");
        let user_radarr_url = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "radarr_url").await;
        let user_radarr_key = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "radarr_api_key").await;
        if let (Some(ref radarr_url), Some(ref api_key)) = (user_radarr_url, user_radarr_key) {
            if let Ok(safe_url) = crate::api::ssrf::validate_integration_url(radarr_url) {
                let lookup_url = format!("{}/api/v3/movie/lookup", safe_url.as_str().trim_end_matches('/'));
                let mut res = client
                    .get(&lookup_url)
                    .header("X-Api-Key", api_key)
                    .query(&[("term", &query.title)])
                    .send()
                    .await;

                if res.is_err() && safe_url.scheme() == "https" {
                    let mut fallback_url = safe_url.clone();
                    if fallback_url.set_scheme("http").is_ok() {
                        let fallback_req = format!("{}/api/v3/movie/lookup", fallback_url.as_str().trim_end_matches('/'));
                        if let Ok(f_res) = client.get(&fallback_req).header("X-Api-Key", api_key).query(&[("term", &query.title)]).send().await {
                            if f_res.status().is_success() {
                                res = Ok(f_res);
                            }
                        }
                    }
                }

                match res {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(movies) = resp.json::<Vec<serde_json::Value>>().await {
                            for m in movies {
                                let m_id = m.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                let title_match = m.get("title").and_then(|v| v.as_str()).map(|t| t.eq_ignore_ascii_case(&query.title)).unwrap_or(false);
                                let year_match = match (query.year, m.get("year").and_then(|y| y.as_i64())) {
                                    (Some(qy), Some(my)) => (qy as i64 - my).abs() <= 1,
                                    _ => true,
                                };

                                if m_id > 0 && (title_match || year_match) {
                                    let has_file = m.get("hasFile").and_then(|v| v.as_bool()).unwrap_or(false);
                                    let size_on_disk = m.get("sizeOnDisk").and_then(|v| v.as_i64()).unwrap_or(0);
                                    tracing::info!(service = "radarr", user_id = %auth.user_id, title = %query.title, movie_id = m_id, has_file = has_file, "Movie match found in Radarr");
                                    return Ok(Json(serde_json::json!({
                                        "found": true,
                                        "service": "radarr",
                                        "movie_id": m_id,
                                        "title": m.get("title"),
                                        "has_file": has_file,
                                        "size_on_disk": size_on_disk,
                                    })));
                                }
                            }
                        }
                    }
                    Ok(resp) => {
                        tracing::warn!(service = "radarr", status = %resp.status(), title = %query.title, "Radarr movie lookup returned error HTTP status");
                    }
                    Err(e) => {
                        tracing::warn!(service = "radarr", error = %e, title = %query.title, "Failed to connect to Radarr for movie lookup");
                    }
                }
            }
        }

        tracing::debug!(service = "radarr", user_id = %auth.user_id, title = %query.title, "Movie not found in Radarr library");
        return Ok(Json(serde_json::json!({ "found": false, "service": "radarr" })));
    } else {
        // Episode / TV Series -> check Sonarr
        tracing::debug!(service = "sonarr", user_id = %auth.user_id, title = %query.title, "Checking if TV series exists in Sonarr");
        let user_sonarr_url = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "sonarr_url").await;
        let user_sonarr_key = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "sonarr_api_key").await;
        if let (Some(ref sonarr_url), Some(ref api_key)) = (user_sonarr_url, user_sonarr_key) {
            if let Ok(safe_url) = crate::api::ssrf::validate_integration_url(sonarr_url) {
                let search_term = query.grandparent_title.as_deref().unwrap_or(&query.title);
                let lookup_url = format!("{}/api/v3/series/lookup", safe_url.as_str().trim_end_matches('/'));
                let mut res = client
                    .get(&lookup_url)
                    .header("X-Api-Key", api_key)
                    .query(&[("term", search_term)])
                    .send()
                    .await;

                if res.is_err() && safe_url.scheme() == "https" {
                    let mut fallback_url = safe_url.clone();
                    if fallback_url.set_scheme("http").is_ok() {
                        let fallback_req = format!("{}/api/v3/series/lookup", fallback_url.as_str().trim_end_matches('/'));
                        if let Ok(f_res) = client.get(&fallback_req).header("X-Api-Key", api_key).query(&[("term", search_term)]).send().await {
                            if f_res.status().is_success() {
                                res = Ok(f_res);
                            }
                        }
                    }
                }

                match res {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(series_list) = resp.json::<Vec<serde_json::Value>>().await {
                            for s in series_list {
                                let s_id = s.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                if s_id > 0 {
                                    tracing::info!(service = "sonarr", user_id = %auth.user_id, series = %search_term, series_id = s_id, "Series match found in Sonarr");
                                    return Ok(Json(serde_json::json!({
                                        "found": true,
                                        "service": "sonarr",
                                        "series_id": s_id,
                                        "title": s.get("title"),
                                    })));
                                }
                            }
                        }
                    }
                    Ok(resp) => {
                        tracing::warn!(service = "sonarr", status = %resp.status(), series = %search_term, "Sonarr series lookup returned error HTTP status");
                    }
                    Err(e) => {
                        tracing::warn!(service = "sonarr", error = %e, series = %search_term, "Failed to connect to Sonarr for series lookup");
                    }
                }
            }
        }

        tracing::debug!(service = "sonarr", user_id = %auth.user_id, title = %query.title, "Series not found in Sonarr library");
        return Ok(Json(serde_json::json!({ "found": false, "service": "sonarr" })));
    }
}

pub async fn delete_from_radarr(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(payload): Json<RadarrDeleteRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let user_radarr_url = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "radarr_url").await;
    let user_radarr_key = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "radarr_api_key").await;
    let (radarr_url, api_key_val) = match (user_radarr_url, user_radarr_key) {
        (Some(u), Some(k)) => (u, k),
        _ => {
            tracing::warn!(service = "radarr", user_id = %auth.user_id, "Radarr delete failed: not configured in settings");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Radarr is not configured in your settings" })),
            ));
        }
    };
    let api_key = api_key_val.as_str();
    let safe_url = crate::api::ssrf::validate_integration_url(&radarr_url).map_err(|e| {
        tracing::warn!(service = "radarr", error = %e, "Invalid Radarr URL");
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("Invalid Radarr URL: {}", e) })),
        )
    })?;

    let client = &state.http_client;

    let mut base_url = safe_url.as_str().trim_end_matches('/').to_string();
    if safe_url.scheme() == "https" {
        let probe = client.get(format!("{}/api/v3/system/status", base_url)).header("X-Api-Key", api_key).send().await;
        if probe.is_err() {
            let mut fallback = safe_url.clone();
            if fallback.set_scheme("http").is_ok() {
                if let Ok(f_res) = client.get(format!("{}/api/v3/system/status", fallback.as_str().trim_end_matches('/'))).header("X-Api-Key", api_key).send().await {
                    if f_res.status().is_success() || f_res.status() == StatusCode::UNAUTHORIZED {
                        base_url = fallback.as_str().trim_end_matches('/').to_string();
                    }
                }
            }
        }
    }

    let delete_files = payload.delete_files.unwrap_or(true);
    let target_url = format!(
        "{}/api/v3/movie/{}?deleteFiles={}&addImportExclusion=false",
        base_url,
        payload.movie_id,
        delete_files
    );

    tracing::info!(
        service = "radarr",
        user_id = %auth.user_id,
        movie_id = payload.movie_id,
        delete_files = delete_files,
        "Deleting movie from Radarr"
    );

    let res = client
        .delete(&target_url)
        .header("X-Api-Key", api_key)
        .send()
        .await
        .map_err(|e| {
            tracing::warn!(service = "radarr", error = %e, movie_id = payload.movie_id, "Failed to communicate with Radarr during delete");
            let hint = if safe_url.scheme() == "https" {
                " (Tip: If Radarr is running on plain HTTP on port 7878, change your Radarr URL scheme from https:// to http:// in Settings)"
            } else {
                ""
            };
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": format!("Failed to communicate with Radarr: {}{}", e, hint) })),
            )
        })?;

    if !res.status().is_success() {
        tracing::warn!(service = "radarr", status = %res.status(), movie_id = payload.movie_id, "Radarr delete returned non-success status");
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": format!("Radarr returned error status: {}", res.status()) })),
        ));
    }

    tracing::info!(service = "radarr", user_id = %auth.user_id, movie_id = payload.movie_id, "Movie successfully deleted from Radarr");
    Ok(Json(serde_json::json!({
        "status": "deleted",
        "service": "radarr",
        "movie_id": payload.movie_id,
        "message": "Movie successfully removed from Radarr"
    })))
}

pub async fn delete_from_sonarr(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(payload): Json<SonarrDeleteRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let user_sonarr_url = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "sonarr_url").await;
    let user_sonarr_key = crate::api::user_settings::get_user_setting(&state.pool, &auth.user_id, "sonarr_api_key").await;
    let (sonarr_url, api_key_val) = match (user_sonarr_url, user_sonarr_key) {
        (Some(u), Some(k)) => (u, k),
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Sonarr is not configured in your settings" })),
            ));
        }
    };
    let api_key = api_key_val.as_str();
    let safe_url = crate::api::ssrf::validate_integration_url(&sonarr_url).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("Invalid Sonarr URL: {}", e) })),
        )
    })?;

    let client = &state.http_client;

    let mut base_url = safe_url.as_str().trim_end_matches('/').to_string();
    if safe_url.scheme() == "https" {
        let probe = client.get(format!("{}/api/v3/system/status", base_url)).header("X-Api-Key", api_key).send().await;
        if probe.is_err() {
            let mut fallback = safe_url.clone();
            if fallback.set_scheme("http").is_ok() {
                if let Ok(f_res) = client.get(format!("{}/api/v3/system/status", fallback.as_str().trim_end_matches('/'))).header("X-Api-Key", api_key).send().await {
                    if f_res.status().is_success() || f_res.status() == StatusCode::UNAUTHORIZED {
                        base_url = fallback.as_str().trim_end_matches('/').to_string();
                    }
                }
            }
        }
    }
    let base_url = base_url.as_str();
    let action = payload.action.as_deref().unwrap_or("delete_series");

    match action {
        "delete_episode" => {
            let episode = match payload.episode_number {
                Some(e) => e,
                None => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "episode_number is required for delete_episode action" })),
                    ));
                }
            };
            let season_opt = payload.season_number;

            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                season_number = ?season_opt,
                episode_number = episode,
                "Deleting episode file and unmonitoring episode in Sonarr"
            );

            // 1. Fetch episodes for this series
            let ep_url = if let Some(s) = season_opt {
                format!("{}/api/v3/episode?seriesId={}&seasonNumber={}", base_url, payload.series_id, s)
            } else {
                format!("{}/api/v3/episode?seriesId={}", base_url, payload.series_id)
            };

            let ep_res = client
                .get(&ep_url)
                .header("X-Api-Key", api_key)
                .send()
                .await
                .map_err(|e| {
                    tracing::warn!(service = "sonarr", error = %e, series_id = payload.series_id, "Failed to fetch episodes from Sonarr");
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": format!("Failed to fetch episodes from Sonarr: {}", e) })),
                    )
                })?;

            if !ep_res.status().is_success() {
                tracing::warn!(service = "sonarr", status = %ep_res.status(), series_id = payload.series_id, "Sonarr returned error fetching episodes");
                return Err((
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": format!("Sonarr returned error status: {}", ep_res.status()) })),
                ));
            }

            let episodes: Vec<serde_json::Value> = ep_res.json().await.map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("Failed to parse Sonarr episodes response: {}", e) })),
                )
            })?;

            let target_ep = episodes.iter().find(|e| {
                let ep_match = e.get("episodeNumber").and_then(|v| v.as_i64()) == Some(episode as i64);
                let s_match = match season_opt {
                    Some(s) => e.get("seasonNumber").and_then(|v| v.as_i64()) == Some(s as i64),
                    None => true,
                };
                ep_match && s_match
            });

            let target_ep = match target_ep {
                Some(ep) => ep,
                None => {
                    let s_label = season_opt.map(|s| format!("S{:02}", s)).unwrap_or_default();
                    return Err((
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({ "error": format!("Episode {}E{:02} not found in Sonarr for series {}", s_label, episode, payload.series_id) })),
                    ));
                }
            };

            let resolved_season = target_ep.get("seasonNumber").and_then(|v| v.as_i64()).unwrap_or(season_opt.unwrap_or(1) as i64);

            // 2. Delete episode file from disk if it exists
            let mut deleted_file = false;
            let ep_file_id = target_ep.get("episodeFileId").and_then(|v| v.as_i64()).filter(|&id| id > 0);
            if let Some(file_id) = ep_file_id {
                let del_url = format!("{}/api/v3/episodefile/{}", base_url, file_id);
                let del_res = client
                    .delete(&del_url)
                    .header("X-Api-Key", api_key)
                    .send()
                    .await;
                if let Ok(resp) = del_res {
                    if resp.status().is_success() {
                        deleted_file = true;
                    } else {
                        tracing::warn!(service = "sonarr", status = %resp.status(), file_id = file_id, "Sonarr returned error deleting episode file");
                    }
                } else if let Err(ref e) = del_res {
                    tracing::warn!(service = "sonarr", error = %e, file_id = file_id, "Network error deleting episode file from Sonarr");
                }
            }

            // 3. Unmonitor the episode in Sonarr
            if let Some(ep_id) = target_ep.get("id").and_then(|v| v.as_i64()) {
                let mon_url = format!("{}/api/v3/episode/monitor", base_url);
                let _ = client
                    .put(&mon_url)
                    .header("X-Api-Key", api_key)
                    .json(&serde_json::json!({
                        "episodeIds": [ep_id],
                        "monitored": false
                    }))
                    .send()
                    .await;
            }

            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                season_number = resolved_season,
                episode_number = episode,
                deleted_file = deleted_file,
                "Episode file deleted and episode unmonitored in Sonarr"
            );

            Ok(Json(serde_json::json!({
                "status": "deleted",
                "service": "sonarr",
                "series_id": payload.series_id,
                "action": "delete_episode",
                "season_number": resolved_season,
                "episode_number": episode,
                "deleted_file": deleted_file,
                "message": format!("Episode S{:02}E{:02} file deleted and unmonitored in Sonarr", resolved_season, episode)
            })))
        }

        "delete_season" => {
            let season = match payload.season_number {
                Some(s) => s,
                None => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "season_number is required for delete_season action" })),
                    ));
                }
            };

            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                season_number = season,
                "Deleting season files and unmonitoring season in Sonarr"
            );

            // 1. Fetch episode files and delete those belonging to this season
            let ep_files_url = format!("{}/api/v3/episodefile?seriesId={}", base_url, payload.series_id);
            let ep_files_res = client
                .get(&ep_files_url)
                .header("X-Api-Key", api_key)
                .send()
                .await;

            let mut deleted_files_count = 0;
            if let Ok(resp) = ep_files_res {
                if resp.status().is_success() {
                    if let Ok(files) = resp.json::<Vec<serde_json::Value>>().await {
                        for f in files {
                            if f.get("seasonNumber").and_then(|v| v.as_i64()) == Some(season as i64) {
                                if let Some(file_id) = f.get("id").and_then(|v| v.as_i64()) {
                                    let del_url = format!("{}/api/v3/episodefile/{}", base_url, file_id);
                                    let _ = client
                                        .delete(&del_url)
                                        .header("X-Api-Key", api_key)
                                        .send()
                                        .await;
                                    deleted_files_count += 1;
                                }
                            }
                        }
                    }
                } else {
                    tracing::warn!(service = "sonarr", status = %resp.status(), series_id = payload.series_id, "Failed to retrieve episode files from Sonarr");
                }
            } else if let Err(ref e) = ep_files_res {
                tracing::warn!(service = "sonarr", error = %e, series_id = payload.series_id, "Network error fetching episode files from Sonarr");
            }

            // 2. Fetch series, update season monitored to false, and PUT back
            let series_url = format!("{}/api/v3/series/{}", base_url, payload.series_id);
            let series_res = client
                .get(&series_url)
                .header("X-Api-Key", api_key)
                .send()
                .await
                .map_err(|e| {
                    tracing::warn!(service = "sonarr", error = %e, series_id = payload.series_id, "Failed to fetch series from Sonarr");
                    let hint = if safe_url.scheme() == "https" {
                        " (Tip: If Sonarr is running on plain HTTP on port 8989, change your Sonarr URL scheme from https:// to http:// in Settings)"
                    } else {
                        ""
                    };
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": format!("Failed to fetch series from Sonarr: {}{}", e, hint) })),
                    )
                })?;

            if !series_res.status().is_success() {
                tracing::warn!(service = "sonarr", status = %series_res.status(), series_id = payload.series_id, "Sonarr returned error fetching series");
                return Err((
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": format!("Sonarr returned error status: {}", series_res.status()) })),
                ));
            }

            let mut series_json: serde_json::Value = series_res.json().await.map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("Failed to parse Sonarr response: {}", e) })),
                )
            })?;

            if let Some(seasons) = series_json.get_mut("seasons").and_then(|v| v.as_array_mut()) {
                for s in seasons {
                    if s.get("seasonNumber").and_then(|v| v.as_i64()) == Some(season as i64) {
                        s["monitored"] = serde_json::json!(false);
                    }
                }
            }

            let put_res = client
                .put(&series_url)
                .header("X-Api-Key", api_key)
                .json(&series_json)
                .send()
                .await;

            if let Ok(ref pr) = put_res {
                if pr.status() == StatusCode::NOT_FOUND || pr.status() == StatusCode::METHOD_NOT_ALLOWED {
                    let fallback_url = format!("{}/api/v3/series", base_url);
                    let _ = client
                        .put(&fallback_url)
                        .header("X-Api-Key", api_key)
                        .json(&series_json)
                        .send()
                        .await;
                }
            }

            // 3. Unmonitor episodes in this season
            let ep_url = format!("{}/api/v3/episode?seriesId={}&seasonNumber={}", base_url, payload.series_id, season);
            if let Ok(ep_res) = client.get(&ep_url).header("X-Api-Key", api_key).send().await {
                if ep_res.status().is_success() {
                    if let Ok(episodes) = ep_res.json::<Vec<serde_json::Value>>().await {
                        let ep_ids: Vec<i64> = episodes.iter().filter_map(|e| e.get("id").and_then(|v| v.as_i64())).collect();
                        if !ep_ids.is_empty() {
                            let mon_url = format!("{}/api/v3/episode/monitor", base_url);
                            let _ = client
                                .put(&mon_url)
                                .header("X-Api-Key", api_key)
                                .json(&serde_json::json!({
                                    "episodeIds": ep_ids,
                                    "monitored": false
                                }))
                                .send()
                                .await;
                        }
                    }
                }
            }

            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                season_number = season,
                deleted_files_count = deleted_files_count,
                "Season files deleted and season unmonitored in Sonarr"
            );

            Ok(Json(serde_json::json!({
                "status": "deleted",
                "service": "sonarr",
                "series_id": payload.series_id,
                "action": "delete_season",
                "season_number": season,
                "deleted_files_count": deleted_files_count,
                "message": format!("Season {} files deleted and season unmonitored in Sonarr", season)
            })))
        }

        "delete_all_files_unmonitor" => {
            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                "Deleting all series files and unmonitoring all seasons in Sonarr"
            );

            // 1. Fetch all episode files and delete all of them
            let ep_files_url = format!("{}/api/v3/episodefile?seriesId={}", base_url, payload.series_id);
            let ep_files_res = client
                .get(&ep_files_url)
                .header("X-Api-Key", api_key)
                .send()
                .await;

            let mut deleted_files_count = 0;
            if let Ok(resp) = ep_files_res {
                if resp.status().is_success() {
                    if let Ok(files) = resp.json::<Vec<serde_json::Value>>().await {
                        for f in files {
                            if let Some(file_id) = f.get("id").and_then(|v| v.as_i64()) {
                                let del_url = format!("{}/api/v3/episodefile/{}", base_url, file_id);
                                let _ = client
                                    .delete(&del_url)
                                    .header("X-Api-Key", api_key)
                                    .send()
                                    .await;
                                deleted_files_count += 1;
                            }
                        }
                    }
                } else {
                    tracing::warn!(service = "sonarr", status = %resp.status(), series_id = payload.series_id, "Failed to retrieve episode files from Sonarr");
                }
            } else if let Err(ref e) = ep_files_res {
                tracing::warn!(service = "sonarr", error = %e, series_id = payload.series_id, "Network error fetching episode files from Sonarr");
            }

            // 2. Fetch series, update all seasons and series monitored to false, and PUT back
            let series_url = format!("{}/api/v3/series/{}", base_url, payload.series_id);
            let series_res = client
                .get(&series_url)
                .header("X-Api-Key", api_key)
                .send()
                .await
                .map_err(|e| {
                    tracing::warn!(service = "sonarr", error = %e, series_id = payload.series_id, "Failed to fetch series from Sonarr");
                    let hint = if safe_url.scheme() == "https" {
                        " (Tip: If Sonarr is running on plain HTTP on port 8989, change your Sonarr URL scheme from https:// to http:// in Settings)"
                    } else {
                        ""
                    };
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": format!("Failed to fetch series from Sonarr: {}{}", e, hint) })),
                    )
                })?;

            if !series_res.status().is_success() {
                tracing::warn!(service = "sonarr", status = %series_res.status(), series_id = payload.series_id, "Sonarr returned error status for series");
                return Err((
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": format!("Sonarr returned error status: {}", series_res.status()) })),
                ));
            }

            let mut series_json: serde_json::Value = series_res.json().await.map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("Failed to parse Sonarr response: {}", e) })),
                )
            })?;

            series_json["monitored"] = serde_json::json!(false);
            if let Some(seasons) = series_json.get_mut("seasons").and_then(|v| v.as_array_mut()) {
                for s in seasons {
                    s["monitored"] = serde_json::json!(false);
                }
            }

            let put_res = client
                .put(&series_url)
                .header("X-Api-Key", api_key)
                .json(&series_json)
                .send()
                .await;

            if let Ok(ref pr) = put_res {
                if pr.status() == StatusCode::NOT_FOUND || pr.status() == StatusCode::METHOD_NOT_ALLOWED {
                    let fallback_url = format!("{}/api/v3/series", base_url);
                    let _ = client
                        .put(&fallback_url)
                        .header("X-Api-Key", api_key)
                        .json(&series_json)
                        .send()
                        .await;
                }
            }

            // 3. Unmonitor all episodes
            let ep_url = format!("{}/api/v3/episode?seriesId={}", base_url, payload.series_id);
            if let Ok(ep_res) = client.get(&ep_url).header("X-Api-Key", api_key).send().await {
                if ep_res.status().is_success() {
                    if let Ok(episodes) = ep_res.json::<Vec<serde_json::Value>>().await {
                        let ep_ids: Vec<i64> = episodes.iter().filter_map(|e| e.get("id").and_then(|v| v.as_i64())).collect();
                        if !ep_ids.is_empty() {
                            let mon_url = format!("{}/api/v3/episode/monitor", base_url);
                            let _ = client
                                .put(&mon_url)
                                .header("X-Api-Key", api_key)
                                .json(&serde_json::json!({
                                    "episodeIds": ep_ids,
                                    "monitored": false
                                }))
                                .send()
                                .await;
                        }
                    }
                }
            }

            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                deleted_files_count = deleted_files_count,
                "All series files deleted and all seasons unmonitored in Sonarr"
            );

            Ok(Json(serde_json::json!({
                "status": "deleted",
                "service": "sonarr",
                "series_id": payload.series_id,
                "action": "delete_all_files_unmonitor",
                "deleted_files_count": deleted_files_count,
                "message": "All series files deleted and all seasons unmonitored in Sonarr"
            })))
        }

        _ => {
            let delete_files = payload.delete_files.unwrap_or(true);
            let target_url = format!(
                "{}/api/v3/series/{}?deleteFiles={}&addImportListExclusion=false",
                base_url,
                payload.series_id,
                delete_files
            );

            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                delete_files = delete_files,
                "Deleting series from Sonarr"
            );

            let res = client
                .delete(&target_url)
                .header("X-Api-Key", api_key)
                .send()
                .await
                .map_err(|e| {
                    tracing::warn!(service = "sonarr", error = %e, series_id = payload.series_id, "Failed to communicate with Sonarr during series delete");
                    let hint = if safe_url.scheme() == "https" {
                        " (Tip: If Sonarr is running on plain HTTP on port 8989, change your Sonarr URL scheme from https:// to http:// in Settings)"
                    } else {
                        ""
                    };
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({ "error": format!("Failed to communicate with Sonarr: {}{}", e, hint) })),
                    )
                })?;

            if !res.status().is_success() {
                tracing::warn!(service = "sonarr", status = %res.status(), series_id = payload.series_id, "Sonarr returned error status during series delete");
                return Err((
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": format!("Sonarr returned error status: {}", res.status()) })),
                ));
            }

            tracing::info!(
                service = "sonarr",
                user_id = %auth.user_id,
                series_id = payload.series_id,
                "Series and files successfully removed from Sonarr"
            );

            Ok(Json(serde_json::json!({
                "status": "deleted",
                "service": "sonarr",
                "series_id": payload.series_id,
                "action": "delete_series",
                "message": "Series and all files successfully removed from Sonarr"
            })))
        }
    }
}

fn resolve_cleanup_poster_url(
    local_thumb: Option<&str>,
    arr_images: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(t) = local_thumb.map(str::trim).filter(|s| s.starts_with("/api/v1/images/")) {
        return Some(t.to_string());
    }

    if let Some(url) = arr_images
        .and_then(|imgs| imgs.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|img| img.get("coverType").and_then(|c| c.as_str()) == Some("poster"))
        })
        .and_then(|p| p.get("remoteUrl").or_else(|| p.get("url")))
        .and_then(|u| u.as_str())
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    {
        return Some(url.to_string());
    }

    local_thumb
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(|s| s.to_string())
}

pub async fn fetch_cleanup_items_internal(
    state: &AppState,
    user_id: &str,
) -> CleanupResponse {
    let client = &state.http_client;

    // 1. Resolve Radarr config
    let user_radarr_url = crate::api::user_settings::get_user_setting(&state.pool, user_id, "radarr_url").await
        .or_else(|| std::env::var("RADARR_URL").ok());
    let user_radarr_key = crate::api::user_settings::get_user_setting(&state.pool, user_id, "radarr_api_key").await
        .or_else(|| std::env::var("RADARR_API_KEY").ok());
    let radarr_configured = user_radarr_url.is_some() && user_radarr_key.is_some();

    // 2. Resolve Sonarr config
    let user_sonarr_url = crate::api::user_settings::get_user_setting(&state.pool, user_id, "sonarr_url").await
        .or_else(|| std::env::var("SONARR_URL").ok());
    let user_sonarr_key = crate::api::user_settings::get_user_setting(&state.pool, user_id, "sonarr_api_key").await
        .or_else(|| std::env::var("SONARR_API_KEY").ok());
    let sonarr_configured = user_sonarr_url.is_some() && user_sonarr_key.is_some();

    tracing::info!(
        user_id = %user_id,
        radarr_configured = radarr_configured,
        sonarr_configured = sonarr_configured,
        "Scanning library for watched cleanup candidates"
    );

    let mut items: Vec<CleanupItem> = Vec::new();
    let mut radarr_error = None;
    let mut sonarr_error = None;

    // 3. Process Radarr (Movies) if configured
    if let (Some(ref r_url), Some(ref r_key)) = (&user_radarr_url, &user_radarr_key) {
        match crate::api::ssrf::validate_integration_url(r_url) {
            Ok(safe_url) => {
                #[derive(sqlx::FromRow)]
                struct WatchedMovieRow {
                    title: String,
                    year: Option<i32>,
                    last_watched: String,
                    watch_count: i64,
                    thumb_url: Option<String>,
                }

                let watched_movies = sqlx::query_as::<_, WatchedMovieRow>(
                    r#"
                    SELECT title, year, MAX(watched_at) as last_watched, COUNT(*) as watch_count,
                           COALESCE(MAX(CASE WHEN thumb_url LIKE '/api/v1/images/%' THEN thumb_url END), MAX(thumb_url)) as thumb_url
                    FROM scrobbles
                    WHERE user_id = ? AND media_type = 'movie'
                    GROUP BY LOWER(TRIM(title)), year
                    "#
                )
                .bind(user_id)
                .fetch_all(&state.pool)
                .await
                .unwrap_or_default();

                if !watched_movies.is_empty() {
                    let req_url = format!("{}/api/v3/movie", safe_url.as_str().trim_end_matches('/'));
                    let mut res = client.get(&req_url).header("X-Api-Key", r_key.as_str()).send().await;

                    if res.is_err() && safe_url.scheme() == "https" {
                        let mut fallback_url = safe_url.clone();
                        if fallback_url.set_scheme("http").is_ok() {
                            let fallback_req = format!("{}/api/v3/movie", fallback_url.as_str().trim_end_matches('/'));
                            if let Ok(fallback_res) = client.get(&fallback_req).header("X-Api-Key", r_key.as_str()).send().await {
                                if fallback_res.status().is_success() {
                                    res = Ok(fallback_res);
                                }
                            }
                        }
                    }

                    match res {
                        Ok(resp) if resp.status().is_success() => {
                            if let Ok(radarr_movies) = resp.json::<Vec<serde_json::Value>>().await {
                                let total_radarr_count = radarr_movies.len();
                                for rm in radarr_movies {
                                    let rm_id = rm.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                    if rm_id <= 0 { continue; }
                                    let rm_title = rm.get("title").and_then(|v| v.as_str()).unwrap_or("");
                                    let rm_year = rm.get("year").and_then(|v| v.as_i64());
                                    let has_file = rm.get("hasFile").and_then(|v| v.as_bool()).unwrap_or(false);
                                    let size_on_disk = rm.get("sizeOnDisk").and_then(|v| v.as_i64()).unwrap_or(0);
                                    let monitored = rm.get("monitored").and_then(|v| v.as_bool()).unwrap_or(true);

                                    let norm_rm = normalize_for_match(rm_title);
                                    let matched = watched_movies.iter().find(|wm| {
                                        let norm_wm = normalize_for_match(&wm.title);
                                        if norm_rm == norm_wm {
                                            match (rm_year, wm.year) {
                                                (Some(ry), Some(wy)) => (ry - wy as i64).abs() <= 1,
                                                _ => true,
                                            }
                                        } else {
                                            false
                                        }
                                    });

                                    if let Some(wm) = matched {
                                        let poster_url = resolve_cleanup_poster_url(
                                            wm.thumb_url.as_deref(),
                                            rm.get("images"),
                                        );

                                        items.push(CleanupItem {
                                            id: format!("radarr:{}", rm_id),
                                            media_type: "movie".to_string(),
                                            service: "radarr".to_string(),
                                            service_id: rm_id,
                                            title: rm_title.to_string(),
                                            year: rm_year.map(|y| y as i32),
                                            size_on_disk,
                                            size_formatted: format_bytes(size_on_disk),
                                            has_file,
                                            monitored,
                                            poster_url,
                                            last_watched_at: wm.last_watched.clone(),
                                            watch_count: wm.watch_count,
                                            episode_file_count: None,
                                            total_episode_count: None,
                                            watched_episodes_count: None,
                                            seasons: Vec::new(),
                                        });
                                    }
                                }
                                tracing::info!(
                                    service = "radarr",
                                    user_id = %user_id,
                                    fetched_movies = total_radarr_count,
                                    "Successfully scanned Radarr movies for cleanup"
                                );
                            }
                        }
                        Ok(resp) => {
                            let err_msg = format!("Radarr returned HTTP status {}", resp.status());
                            tracing::warn!(service = "radarr", status = %resp.status(), "Radarr returned error during cleanup scan");
                            radarr_error = Some(err_msg);
                        }
                        Err(e) => {
                            let hint = if safe_url.scheme() == "https" {
                                " (Tip: if Radarr is running without SSL on this port, use http:// instead of https://)"
                            } else {
                                ""
                            };
                            let err_msg = format!("Failed to connect to Radarr: {}{}", e, hint);
                            tracing::warn!(service = "radarr", error = %e, "Failed to connect to Radarr during cleanup scan");
                            radarr_error = Some(err_msg);
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(service = "radarr", error = %e, "Invalid Radarr URL configured");
                radarr_error = Some(format!("Invalid Radarr URL: {}", e));
            }
        }
    }

    // 4. Process Sonarr (TV Shows) if configured
    if let (Some(ref s_url), Some(ref s_key)) = (&user_sonarr_url, &user_sonarr_key) {
        match crate::api::ssrf::validate_integration_url(s_url) {
            Ok(safe_url) => {
                #[derive(sqlx::FromRow)]
                struct WatchedEpisodeRow {
                    show_title: String,
                    season_number: Option<i32>,
                    episode_number: Option<i32>,
                    last_watched: String,
                    thumb_url: Option<String>,
                }

                let watched_episodes = sqlx::query_as::<_, WatchedEpisodeRow>(
                    r#"
                    SELECT COALESCE(grandparent_title, title) as show_title, season_number, episode_number, watched_at as last_watched, thumb_url
                    FROM scrobbles
                    WHERE user_id = ? AND media_type = 'episode'
                      AND (watch_status = 'completed' OR (watch_status != 'in_progress' AND (progress_percent IS NULL OR progress_percent >= 80)))
                    ORDER BY watched_at DESC
                    "#
                )
                .bind(user_id)
                .fetch_all(&state.pool)
                .await
                .unwrap_or_default();

                if !watched_episodes.is_empty() {
                    let mut show_map: std::collections::HashMap<
                        String,
                        (
                            String,
                            Option<String>,
                            i64,
                            std::collections::HashMap<i32, std::collections::HashSet<i32>>,
                        ),
                    > = std::collections::HashMap::new();
                    for ep in watched_episodes {
                        let norm = normalize_for_match(&ep.show_title);
                        let entry = show_map.entry(norm).or_insert_with(|| {
                            (
                                ep.last_watched.clone(),
                                ep.thumb_url.clone(),
                                0,
                                std::collections::HashMap::new(),
                            )
                        });
                        if let Some(ref ep_thumb) = ep.thumb_url {
                            let cur_is_cached = entry
                                .1
                                .as_deref()
                                .is_some_and(|t| t.starts_with("/api/v1/images/"));
                            if ep_thumb.starts_with("/api/v1/images/") && !cur_is_cached {
                                entry.1 = Some(ep_thumb.clone());
                            } else if entry.1.is_none() && !ep_thumb.trim().is_empty() {
                                entry.1 = Some(ep_thumb.clone());
                            }
                        }
                        entry.2 += 1;
                        if let (Some(sn), Some(en)) = (ep.season_number, ep.episode_number) {
                            if sn > 0 && en > 0 {
                                entry.3.entry(sn).or_default().insert(en);
                            }
                        }
                    }

                    let req_url = format!("{}/api/v3/series", safe_url.as_str().trim_end_matches('/'));
                    let mut res = client.get(&req_url).header("X-Api-Key", s_key.as_str()).send().await;

                    if res.is_err() && safe_url.scheme() == "https" {
                        let mut fallback_url = safe_url.clone();
                        if fallback_url.set_scheme("http").is_ok() {
                            let fallback_req = format!("{}/api/v3/series", fallback_url.as_str().trim_end_matches('/'));
                            if let Ok(fallback_res) = client.get(&fallback_req).header("X-Api-Key", s_key.as_str()).send().await {
                                if fallback_res.status().is_success() {
                                    res = Ok(fallback_res);
                                }
                            }
                        }
                    }

                    match res {
                        Ok(resp) if resp.status().is_success() => {
                            if let Ok(sonarr_series) = resp.json::<Vec<serde_json::Value>>().await {
                                let total_sonarr_count = sonarr_series.len();
                                for ss in sonarr_series {
                                    let ss_id = ss.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                    if ss_id <= 0 { continue; }
                                    let ss_title = ss.get("title").and_then(|v| v.as_str()).unwrap_or("");
                                    let ss_year = ss.get("year").and_then(|v| v.as_i64());
                                    let monitored = ss.get("monitored").and_then(|v| v.as_bool()).unwrap_or(true);

                                    let stats = ss.get("statistics");
                                    let size_on_disk = stats.and_then(|st| st.get("sizeOnDisk")).and_then(|v| v.as_i64()).unwrap_or(0);
                                    let total_ep_count = stats.and_then(|st| st.get("totalEpisodeCount")).and_then(|v| v.as_i64()).unwrap_or(0);

                                    let norm_ss = normalize_for_match(ss_title);
                                    if let Some((last_watched, thumb_url, watched_count, watched_by_season)) = show_map.get(&norm_ss) {
                                        let mut seasons_info = Vec::new();
                                        if let Some(seasons_arr) = ss.get("seasons").and_then(|s| s.as_array()) {
                                            for s in seasons_arr {
                                                let season_num = s.get("seasonNumber").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                                                if season_num <= 0 {
                                                    continue;
                                                }
                                                let s_monitored = s.get("monitored").and_then(|v| v.as_bool()).unwrap_or(true);
                                                let s_stats = s.get("statistics");
                                                let s_file_count = s_stats
                                                    .and_then(|st| st.get("episodeFileCount"))
                                                    .and_then(|v| v.as_i64())
                                                    .unwrap_or(0);
                                                let s_episode_count = s_stats
                                                    .and_then(|st| st.get("episodeCount"))
                                                    .and_then(|v| v.as_i64())
                                                    .unwrap_or(0);
                                                let s_total_ep_count = s_stats
                                                    .and_then(|st| st.get("totalEpisodeCount"))
                                                    .and_then(|v| v.as_i64())
                                                    .unwrap_or(0);
                                                let s_size_on_disk = s_stats
                                                    .and_then(|st| st.get("sizeOnDisk"))
                                                    .and_then(|v| v.as_i64())
                                                    .unwrap_or(0);

                                                let expected_episodes = s_total_ep_count
                                                    .max(s_episode_count)
                                                    .max(s_file_count);
                                                let watched_in_season = watched_by_season
                                                    .get(&season_num)
                                                    .map(|set| set.len() as i64)
                                                    .unwrap_or(0);

                                                if s_file_count > 0
                                                    && expected_episodes > 0
                                                    && watched_in_season >= expected_episodes
                                                {
                                                    seasons_info.push(CleanupSeasonInfo {
                                                        season_number: season_num,
                                                        monitored: s_monitored,
                                                        episode_file_count: s_file_count,
                                                        watched: true,
                                                        watched_episode_count: watched_in_season,
                                                        total_episode_count: expected_episodes,
                                                        size_on_disk: s_size_on_disk,
                                                    });
                                                }
                                            }
                                        }

                                        if seasons_info.is_empty() {
                                            continue;
                                        }

                                        let cleanable_size: i64 = seasons_info
                                            .iter()
                                            .map(|s| s.size_on_disk)
                                            .sum::<i64>();
                                        let effective_size = if cleanable_size > 0 {
                                            cleanable_size
                                        } else {
                                            size_on_disk
                                        };
                                        let cleanable_ep_files: i64 = seasons_info
                                            .iter()
                                            .map(|s| s.episode_file_count)
                                            .sum();

                                        let poster_url = resolve_cleanup_poster_url(
                                            thumb_url.as_deref(),
                                            ss.get("images"),
                                        );

                                        items.push(CleanupItem {
                                            id: format!("sonarr:{}", ss_id),
                                            media_type: "series".to_string(),
                                            service: "sonarr".to_string(),
                                            service_id: ss_id,
                                            title: ss_title.to_string(),
                                            year: ss_year.map(|y| y as i32),
                                            size_on_disk: effective_size,
                                            size_formatted: format_bytes(effective_size),
                                            has_file: cleanable_ep_files > 0 || effective_size > 0,
                                            monitored,
                                            poster_url,
                                            last_watched_at: last_watched.clone(),
                                            watch_count: *watched_count,
                                            episode_file_count: Some(cleanable_ep_files),
                                            total_episode_count: Some(total_ep_count),
                                            watched_episodes_count: Some(*watched_count),
                                            seasons: seasons_info,
                                        });
                                    }
                                }
                                tracing::info!(
                                    service = "sonarr",
                                    user_id = %user_id,
                                    fetched_series = total_sonarr_count,
                                    "Successfully scanned Sonarr series for cleanup"
                                );
                            }
                        }
                        Ok(resp) => {
                            let err_msg = format!("Sonarr returned HTTP status {}", resp.status());
                            tracing::warn!(service = "sonarr", status = %resp.status(), "Sonarr returned error during cleanup scan");
                            sonarr_error = Some(err_msg);
                        }
                        Err(e) => {
                            let hint = if safe_url.scheme() == "https" {
                                " (Tip: if Sonarr is running without SSL on this port, use http:// instead of https://)"
                            } else {
                                ""
                            };
                            let err_msg = format!("Failed to connect to Sonarr: {}{}", e, hint);
                            tracing::warn!(service = "sonarr", error = %e, "Failed to connect to Sonarr during cleanup scan");
                            sonarr_error = Some(err_msg);
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(service = "sonarr", error = %e, "Invalid Sonarr URL configured");
                sonarr_error = Some(format!("Invalid Sonarr URL: {}", e));
            }
        }
    }

    // Sort items by last_watched_at DESC
    items.sort_by(|a, b| b.last_watched_at.cmp(&a.last_watched_at));

    let total_size_bytes: i64 = items.iter().map(|it| it.size_on_disk).sum();
    let total_items = items.len();

    tracing::info!(
        user_id = %user_id,
        cleanup_items_count = total_items,
        reclaimable_bytes = total_size_bytes,
        "Completed library cleanup scan"
    );

    CleanupResponse {
        radarr_configured,
        sonarr_configured,
        radarr_error,
        sonarr_error,
        total_items,
        total_size_bytes,
        total_size_formatted: format_bytes(total_size_bytes),
        items,
    }
}

pub async fn get_cleanup_items(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let resp = fetch_cleanup_items_internal(&state, &auth.user_id).await;
    Ok(Json(serde_json::to_value(resp).unwrap_or_default()))
}

pub async fn perform_library_audit_for_user(state: &AppState, user_id: &str) -> Result<(usize, u64), String> {
    let resp = fetch_cleanup_items_internal(state, user_id).await;
    if !resp.radarr_configured && !resp.sonarr_configured {
        return Ok((0, 0));
    }
    Ok((resp.total_items, resp.total_size_bytes as u64))
}
