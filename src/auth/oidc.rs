use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::Algorithm;
use rand::RngCore;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::api::ssrf::{build_integration_http_client, read_bounded_bytes};

const JWKS_TTL: Duration = Duration::from_secs(3600);
const JWKS_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
const LOGOUT_JTI_TTL: Duration = Duration::from_secs(3600);
const MAX_LOGOUT_JTIS: usize = 5000;
const MAX_OIDC_RESPONSE_BYTES: usize = 256 * 1024;
const LOGOUT_IAT_SKEW_SECS: i64 = 300;

fn is_asymmetric_alg(alg: Algorithm) -> bool {
    matches!(
        alg,
        Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::ES256
            | Algorithm::ES384
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512
            | Algorithm::EdDSA
    )
}

fn is_hmac_alg(alg: Algorithm) -> bool {
    matches!(alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcDiscovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub userinfo_endpoint: Option<String>,
    pub jwks_uri: Option<String>,
    #[serde(default)]
    pub backchannel_logout_supported: Option<bool>,
    #[serde(default)]
    pub backchannel_logout_session_supported: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcTokenResponse {
    pub access_token: String,
    pub token_type: Option<String>,
    pub id_token: Option<String>,
    pub expires_in: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OidcUserInfo {
    pub sub: String,
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
    pub name: Option<String>,
    pub preferred_username: Option<String>,
    pub picture: Option<String>,
    #[serde(default)]
    pub sid: Option<String>,
    #[serde(default, alias = "memberOf", alias = "member_of", alias = "group")]
    pub groups: serde_json::Value,
    #[serde(default)]
    pub roles: serde_json::Value,
}

impl OidcUserInfo {
    pub fn extract_groups(&self) -> Vec<String> {
        let mut extracted: Vec<String> = Vec::new();

        let mut extract = |val: &serde_json::Value| match val {
            serde_json::Value::Array(arr) => {
                for item in arr {
                    match item {
                        serde_json::Value::String(s) => extracted.push(s.clone()),
                        serde_json::Value::Object(map) => {
                            if let Some(serde_json::Value::String(name)) = map.get("name") {
                                extracted.push(name.clone());
                            } else if let Some(serde_json::Value::String(slug)) = map.get("slug") {
                                extracted.push(slug.clone());
                            }
                        }
                        _ => {}
                    }
                }
            }
            serde_json::Value::String(s) => {
                for part in s.split([',', ';']) {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        extracted.push(trimmed.to_string());
                    }
                }
            }
            _ => {}
        };

        extract(&self.groups);
        extract(&self.roles);
        extracted
    }

    pub fn is_admin(&self, custom_admin_group: Option<&str>) -> bool {
        let extracted = self.extract_groups();

        let custom_targets: Vec<String> = custom_admin_group
            .map(|custom| {
                custom
                    .split([',', ';'])
                    .map(|p| p.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        // When a custom admin group is configured with at least one non-empty target,
        // match ONLY those custom targets. Fall back to defaults only when None/empty.
        let admin_targets: Vec<String> = if !custom_targets.is_empty() {
            custom_targets
        } else {
            vec![
                "admin".to_string(),
                "admins".to_string(),
                "administrator".to_string(),
                "administrators".to_string(),
            ]
        };

        let normalize = |s: &str| -> String { s.trim().trim_start_matches('/').to_lowercase() };

        extracted.iter().any(|g| {
            let norm_g = normalize(g);
            admin_targets.iter().any(|target| {
                let norm_t = normalize(target);
                norm_g == norm_t
            })
        })
    }

    pub fn has_group(&self, custom_group: Option<&str>) -> bool {
        let Some(custom) = custom_group else {
            return true;
        };

        let trimmed_custom = custom.trim();
        if trimmed_custom.is_empty() {
            return true;
        }

        let mut targets: Vec<String> = Vec::new();
        for part in trimmed_custom.split([',', ';']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                targets.push(trimmed.to_string());
            }
        }

        if targets.is_empty() {
            return true;
        }

        let extracted = self.extract_groups();
        let normalize = |s: &str| -> String { s.trim().trim_start_matches('/').to_lowercase() };

        extracted.iter().any(|g| {
            let norm_g = normalize(g);
            targets.iter().any(|target| {
                let norm_t = normalize(target);
                norm_g == norm_t
            })
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IdTokenClaims {
    pub iss: String,
    pub sub: String,
    pub aud: serde_json::Value,
    pub exp: i64,
    #[serde(default)]
    pub nonce: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub preferred_username: Option<String>,
    #[serde(default)]
    pub picture: Option<String>,
    #[serde(default)]
    pub sid: Option<String>,
    #[serde(default, alias = "memberOf", alias = "member_of", alias = "group")]
    pub groups: serde_json::Value,
    #[serde(default)]
    pub roles: serde_json::Value,
}

impl From<IdTokenClaims> for OidcUserInfo {
    fn from(c: IdTokenClaims) -> Self {
        Self {
            sub: c.sub,
            email: c.email,
            email_verified: c.email_verified,
            name: c.name,
            preferred_username: c.preferred_username,
            picture: c.picture,
            sid: c.sid,
            groups: c.groups,
            roles: c.roles,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogoutTokenClaims {
    pub iss: String,
    #[serde(default)]
    pub sub: Option<String>,
    pub aud: serde_json::Value,
    #[serde(default)]
    pub iat: Option<i64>,
    #[serde(default)]
    pub jti: Option<String>,
    #[serde(default)]
    pub events: Option<serde_json::Value>,
    #[serde(default)]
    pub sid: Option<String>,
    #[serde(default)]
    pub nonce: Option<serde_json::Value>,
}

pub struct OidcClient {
    http: Client,
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub redirect_uri: String,
    discovery: tokio::sync::RwLock<Option<OidcDiscovery>>,
    jwks: tokio::sync::RwLock<Option<(JwkSet, Instant)>>,
    seen_logout_jtis: std::sync::Mutex<HashMap<String, Instant>>,
}

impl OidcClient {
    pub fn new(
        issuer_url: String,
        client_id: String,
        client_secret: Option<String>,
        redirect_uri: String,
    ) -> Self {
        Self {
            http: build_integration_http_client(Duration::from_secs(15)),
            issuer_url,
            client_id,
            client_secret,
            redirect_uri,
            discovery: tokio::sync::RwLock::new(None),
            jwks: tokio::sync::RwLock::new(None),
            seen_logout_jtis: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub async fn get_discovery(&self) -> Result<OidcDiscovery, String> {
        {
            let read_lock = self.discovery.read().await;
            if let Some(disc) = &*read_lock {
                return Ok(disc.clone());
            }
        }

        let well_known = format!(
            "{}/.well-known/openid-configuration",
            self.issuer_url.trim_end_matches('/')
        );

        let res = self
            .http
            .get(&well_known)
            .send()
            .await
            .map_err(|e| format!("Failed to fetch OIDC discovery from {}: {}", well_known, e))?;

        if !res.status().is_success() {
            return Err(format!(
                "OIDC discovery returned HTTP {}: {}",
                res.status(),
                well_known
            ));
        }

        let bytes = read_bounded_bytes(res, MAX_OIDC_RESPONSE_BYTES).await?;
        let disc: OidcDiscovery = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Failed to parse OIDC discovery JSON: {}", e))?;

        let mut write_lock = self.discovery.write().await;
        *write_lock = Some(disc.clone());
        Ok(disc)
    }

    /// Generates an OIDC authorization URL and persists PKCE state in SQLite.
    /// Returns `(auth_url, state)`.
    pub async fn generate_auth_url(&self, pool: &SqlitePool) -> Result<(String, String), String> {
        let disc = self.get_discovery().await?;

        // Prune expired OIDC states older than 10 minutes
        let _ = sqlx::query(
            "DELETE FROM oidc_states WHERE created_at < datetime('now', '-10 minutes')",
        )
        .execute(pool)
        .await;

        // Generate random bytes for state, nonce, and code_verifier
        let mut rand_bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut rand_bytes);
        let state = URL_SAFE_NO_PAD.encode(rand_bytes);

        rand::thread_rng().fill_bytes(&mut rand_bytes);
        let nonce = URL_SAFE_NO_PAD.encode(rand_bytes);

        rand::thread_rng().fill_bytes(&mut rand_bytes);
        let code_verifier = URL_SAFE_NO_PAD.encode(rand_bytes);

        // PKCE: code_challenge = base64url(sha256(code_verifier))
        let mut hasher = Sha256::new();
        hasher.update(code_verifier.as_bytes());
        let challenge_hash = hasher.finalize();
        let code_challenge = URL_SAFE_NO_PAD.encode(challenge_hash);

        // Store state, nonce, and code_verifier in DB
        sqlx::query(
            "INSERT INTO oidc_states (state, nonce, code_verifier, redirect_uri) VALUES (?, ?, ?, ?)",
        )
        .bind(&state)
        .bind(&nonce)
        .bind(&code_verifier)
        .bind(&self.redirect_uri)
        .execute(pool)
        .await
        .map_err(|e| format!("Database error saving OIDC state: {}", e))?;

        let mut auth_url = url::Url::parse(&disc.authorization_endpoint)
            .map_err(|e| format!("Invalid authorization_endpoint URL: {}", e))?;

        auth_url
            .query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("scope", "openid email profile groups")
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256");

        Ok((auth_url.to_string(), state))
    }

    async fn fetch_jwks_internal(&self, jwks_uri: &str, force_refresh: bool) -> Result<JwkSet, String> {
        {
            let read_lock = self.jwks.read().await;
            if let Some((ref set, fetched_at)) = *read_lock {
                let age = fetched_at.elapsed();
                if !force_refresh && age < JWKS_TTL {
                    return Ok(set.clone());
                }
                if force_refresh && age < JWKS_REFRESH_COOLDOWN {
                    return Ok(set.clone());
                }
            }
        }

        let res = self
            .http
            .get(jwks_uri)
            .send()
            .await
            .map_err(|e| format!("Failed to fetch JWKS from {}: {}", jwks_uri, e))?;

        if !res.status().is_success() {
            return Err(format!("JWKS endpoint returned HTTP {}", res.status()));
        }

        let bytes = read_bounded_bytes(res, MAX_OIDC_RESPONSE_BYTES).await?;
        let set: JwkSet = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Failed to parse JWKS JSON: {}", e))?;

        let mut write_lock = self.jwks.write().await;
        *write_lock = Some((set.clone(), Instant::now()));
        Ok(set)
    }

    pub async fn get_jwks(&self, jwks_uri: &str) -> Result<JwkSet, String> {
        self.fetch_jwks_internal(jwks_uri, false).await
    }

    async fn verify_jwt_with_jwks<T: DeserializeOwned>(
        &self,
        token: &str,
        jwks_uri: &str,
        kid: Option<&str>,
        validation: &jsonwebtoken::Validation,
    ) -> Result<Option<T>, String> {
        let jwks = self.fetch_jwks_internal(jwks_uri, false).await?;

        if let Some(claims) = try_decode_with_jwkset::<T>(token, &jwks, kid, validation) {
            return Ok(Some(claims));
        }

        // If kid was unknown (or verification failed with cached set), refresh once (rate-limited)
        let should_refresh = match kid {
            Some(k) => jwks.find(k).is_none(),
            None => true,
        };
        if should_refresh {
            if let Ok(refreshed) = self.fetch_jwks_internal(jwks_uri, true).await {
                if let Some(claims) =
                    try_decode_with_jwkset::<T>(token, &refreshed, kid, validation)
                {
                    return Ok(Some(claims));
                }
            }
        }

        Ok(None)
    }

    fn record_logout_jti(&self, jti: &str) -> Result<(), String> {
        let now = Instant::now();
        let mut map = self
            .seen_logout_jtis
            .lock()
            .map_err(|_| "Internal lock error checking logout jti".to_string())?;

        // Prune expired entries
        map.retain(|_, seen_at| now.duration_since(*seen_at) < LOGOUT_JTI_TTL);

        if map.contains_key(jti) {
            return Err("Duplicate logout token jti rejected (replay detected)".to_string());
        }

        // Enforce cap by evicting oldest entry
        if map.len() >= MAX_LOGOUT_JTIS {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }

        map.insert(jti.to_string(), now);
        Ok(())
    }

    fn audience_matches(&self, aud: &serde_json::Value) -> bool {
        match aud {
            serde_json::Value::String(s) => s == &self.client_id,
            serde_json::Value::Array(arr) => {
                arr.iter().any(|v| v.as_str() == Some(&self.client_id))
            }
            _ => false,
        }
    }

    pub async fn handle_callback(
        &self,
        pool: &SqlitePool,
        code: &str,
        state: &str,
    ) -> Result<OidcUserInfo, String> {
        let disc = self.get_discovery().await?;

        // Retrieve stored state only if created within the last 10 minutes
        let row: Option<(String, String, String)> = sqlx::query_as(
            "SELECT nonce, code_verifier, redirect_uri FROM oidc_states WHERE state = ? AND created_at >= datetime('now', '-10 minutes')",
        )
        .bind(state)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Database query error on oidc_states: {}", e))?;

        let (stored_nonce, code_verifier, redirect_uri) = match row {
            Some(data) => data,
            None => return Err("Invalid or expired state parameter".to_string()),
        };

        // Clean up consumed state
        let _ = sqlx::query("DELETE FROM oidc_states WHERE state = ?")
            .bind(state)
            .execute(pool)
            .await;

        // Exchange authorization code for token
        let mut form_params = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", redirect_uri),
            ("client_id", self.client_id.clone()),
            ("code_verifier", code_verifier),
        ];

        if let Some(ref secret) = self.client_secret {
            form_params.push(("client_secret", secret.clone()));
        }

        let token_res = self
            .http
            .post(&disc.token_endpoint)
            .form(&form_params)
            .send()
            .await
            .map_err(|e| format!("Failed to request token from OIDC provider: {}", e))?;

        if !token_res.status().is_success() {
            let status = token_res.status();
            let body = token_res.text().await.unwrap_or_default();
            tracing::warn!(status = %status, body = %body, "OIDC token endpoint returned error");
            return Err(format!("Token endpoint returned HTTP {}", status));
        }

        let token_bytes = read_bounded_bytes(token_res, MAX_OIDC_RESPONSE_BYTES).await?;
        let token_payload: OidcTokenResponse = serde_json::from_slice(&token_bytes)
            .map_err(|e| format!("Failed to parse token response JSON: {}", e))?;

        let mut userinfo_opt: Option<OidcUserInfo> = None;

        // If userinfo_endpoint is available, fetch userinfo with access_token
        if let Some(ref userinfo_url) = disc.userinfo_endpoint {
            if let Ok(resp) = self
                .http
                .get(userinfo_url)
                .bearer_auth(&token_payload.access_token)
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(bytes) = read_bounded_bytes(resp, MAX_OIDC_RESPONSE_BYTES).await {
                        if let Ok(info) = serde_json::from_slice::<OidcUserInfo>(&bytes) {
                            userinfo_opt = Some(info);
                        }
                    }
                }
            }
        }

        // Cryptographically verify id_token when present using JWKS
        let mut id_token_info: Option<OidcUserInfo> = None;
        if let Some(ref id_token) = token_payload.id_token {
            let header = jsonwebtoken::decode_header(id_token)
                .map_err(|e| format!("Invalid id_token header: {}", e))?;

            if !is_asymmetric_alg(header.alg) {
                return Err(format!(
                    "Unsupported or insecure id_token algorithm: {:?}",
                    header.alg
                ));
            }

            let jwks_uri = disc
                .jwks_uri
                .as_deref()
                .ok_or_else(|| "OIDC discovery document missing jwks_uri; cannot verify id_token".to_string())?;

            let mut validation = jsonwebtoken::Validation::new(header.alg);
            validation.validate_exp = true;
            validation.validate_aud = false; // Validated manually below to handle string/array cleanly
            validation.required_spec_claims.clear();
            validation.required_spec_claims.insert("exp".to_string());
            validation.required_spec_claims.insert("iss".to_string());
            validation.required_spec_claims.insert("sub".to_string());

            let verified_claims: IdTokenClaims = self
                .verify_jwt_with_jwks::<IdTokenClaims>(
                    id_token,
                    jwks_uri,
                    header.kid.as_deref(),
                    &validation,
                )
                .await?
                .ok_or_else(|| "id_token signature verification failed against IdP JWKS".to_string())?;

            let expected_iss = self.issuer_url.trim_end_matches('/');
            if verified_claims.iss.trim_end_matches('/') != expected_iss {
                return Err("id_token issuer mismatch".to_string());
            }

            if !self.audience_matches(&verified_claims.aud) {
                return Err("id_token audience mismatch".to_string());
            }

            match verified_claims.nonce.as_deref() {
                Some(n) if n == stored_nonce => {}
                _ => return Err("id_token nonce mismatch".to_string()),
            }

            id_token_info = Some(verified_claims.into());
        }

        match (userinfo_opt, id_token_info) {
            (Some(mut u), Some(id)) => {
                if u.sub != id.sub {
                    return Err("OIDC userinfo subject does not match verified id_token subject".to_string());
                }
                if u.email_verified.is_none() && id.email_verified.is_some() {
                    u.email_verified = id.email_verified;
                }
                if u.email.is_none() && id.email.is_some() {
                    u.email = id.email;
                }
                if u.sid.is_none() && id.sid.is_some() {
                    u.sid = id.sid;
                }
                if (u.groups.is_null() || u.groups == serde_json::Value::Array(vec![]))
                    && !id.groups.is_null()
                {
                    u.groups = id.groups;
                }
                if (u.roles.is_null() || u.roles == serde_json::Value::Array(vec![]))
                    && !id.roles.is_null()
                {
                    u.roles = id.roles;
                }
                Ok(u)
            }
            (Some(u), None) => Ok(u),
            (None, Some(id)) => Ok(id),
            (None, None) => Err("Could not retrieve user info from OIDC provider".to_string()),
        }
    }

    pub async fn validate_logout_token(&self, token: &str) -> Result<LogoutTokenClaims, String> {
        let header = jsonwebtoken::decode_header(token)
            .map_err(|e| format!("Invalid logout token header: {}", e))?;

        let disc = self.get_discovery().await.unwrap_or_else(|_| OidcDiscovery {
            issuer: self.issuer_url.clone(),
            authorization_endpoint: String::new(),
            token_endpoint: String::new(),
            userinfo_endpoint: None,
            jwks_uri: None,
            backchannel_logout_supported: Some(true),
            backchannel_logout_session_supported: Some(true),
        });

        let mut verified_claims: Option<LogoutTokenClaims> = None;
        let mut validation = jsonwebtoken::Validation::new(header.alg);
        validation.validate_exp = false; // logout_tokens do not have exp per OIDC Back-Channel Logout spec
        validation.validate_aud = false; // Validated manually below to handle string/array cleanly
        validation.required_spec_claims.clear();

        // 1. Attempt verification with JWKS using explicit asymmetric allowlist
        if is_asymmetric_alg(header.alg) {
            if let Some(ref jwks_uri) = disc.jwks_uri {
                if let Ok(Some(claims)) = self
                    .verify_jwt_with_jwks::<LogoutTokenClaims>(
                        token,
                        jwks_uri,
                        header.kid.as_deref(),
                        &validation,
                    )
                    .await
                {
                    verified_claims = Some(claims);
                }
            }
        } else if is_hmac_alg(header.alg) {
            // 2. Only allow HS256/384/512 fallback with client_secret if header.alg is HS*
            if let Some(ref secret) = self.client_secret {
                if let Ok(decoding_key) = jsonwebtoken::DecodingKey::from_secret(secret.as_bytes()) {
                    if let Ok(token_data) =
                        jsonwebtoken::decode::<LogoutTokenClaims>(token, &decoding_key, &validation)
                    {
                        verified_claims = Some(token_data.claims);
                    }
                }
            }
        } else {
            return Err(format!(
                "Unsupported logout token algorithm: {:?}",
                header.alg
            ));
        }

        // 3. Token signature verification is mandatory
        let claims = verified_claims.ok_or_else(|| {
            "Logout token signature verification failed: token must be signed by IdP JWKS or configured client secret".to_string()
        })?;

        // OpenID Connect Back-Channel Logout 1.0 Specification validations:
        // Rule 1: iss must match OP issuer URL
        let expected_iss = self.issuer_url.trim_end_matches('/');
        if claims.iss.trim_end_matches('/') != expected_iss {
            return Err(format!(
                "Issuer mismatch: expected {}, got {}",
                expected_iss, claims.iss
            ));
        }

        // Rule 2: aud must contain RP's client_id
        if !self.audience_matches(&claims.aud) {
            return Err(format!(
                "Audience mismatch: token audience does not contain {}",
                self.client_id
            ));
        }

        // Rule 3: nonce MUST NOT be present in a logout token
        if claims.nonce.is_some() {
            return Err("Logout token MUST NOT contain a nonce claim".to_string());
        }

        // Rule 4: events claim MUST contain http://schemas.openid.net/event/backchannel-logout
        let has_backchannel_event = claims
            .events
            .as_ref()
            .and_then(|e| e.as_object())
            .is_some_and(|map| {
                map.contains_key("http://schemas.openid.net/event/backchannel-logout")
            });
        if !has_backchannel_event {
            return Err(
                "Logout token missing 'http://schemas.openid.net/event/backchannel-logout' in events claim"
                    .to_string(),
            );
        }

        // Rule 5: sub OR sid MUST be present
        if claims.sub.is_none() && claims.sid.is_none() {
            return Err("Logout token MUST contain either a 'sub' or 'sid' claim".to_string());
        }

        // Rule 6: iat must be present and within ±300s of current time
        let iat = claims
            .iat
            .ok_or_else(|| "Logout token missing required 'iat' claim".to_string())?;
        let now = Utc::now().timestamp();
        if (now - iat).abs() > LOGOUT_IAT_SKEW_SECS {
            return Err("Logout token 'iat' claim is outside the allowed ±300s window".to_string());
        }

        // Rule 7: Reject duplicate jti (replay protection)
        if let Some(ref jti) = claims.jti {
            if !jti.trim().is_empty() {
                self.record_logout_jti(jti)?;
            }
        }

        Ok(claims)
    }
}

fn try_decode_with_jwkset<T: DeserializeOwned>(
    token: &str,
    jwks: &JwkSet,
    kid: Option<&str>,
    validation: &jsonwebtoken::Validation,
) -> Option<T> {
    if let Some(kid_str) = kid {
        if let Some(jwk) = jwks.find(kid_str) {
            if let Ok(decoding_key) = jsonwebtoken::DecodingKey::from_jwk(jwk) {
                if let Ok(token_data) = jsonwebtoken::decode::<T>(token, &decoding_key, validation)
                {
                    return Some(token_data.claims);
                }
            }
        }
        return None;
    }

    for jwk in &jwks.keys {
        if let Ok(decoding_key) = jsonwebtoken::DecodingKey::from_jwk(jwk) {
            if let Ok(token_data) = jsonwebtoken::decode::<T>(token, &decoding_key, validation) {
                return Some(token_data.claims);
            }
        }
    }

    None
}
