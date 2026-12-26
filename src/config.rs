use std::env;

#[derive(Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub database_url: String,
    pub app_url: String,
    pub jwt_secret: String,
    pub oidc_enabled: bool,
    pub oidc_issuer_url: Option<String>,
    pub oidc_client_id: Option<String>,
    pub oidc_client_secret: Option<String>,
    pub oidc_redirect_url: Option<String>,
    pub oidc_admin_group: Option<String>,
    pub oidc_user_group: Option<String>,
    pub dev_login_enabled: bool,
    pub base_path: String,
    pub image_cache_dir: String,
    pub tvdb_api_key: Option<String>,
    pub tvdb_pin: Option<String>,
    pub tvdb_base_url: String,
    pub metadata_source: String,
    pub tmdb_api_key: Option<String>,
    pub tmdb_base_url: String,
    pub scrobble_threshold_percent: i64,
    pub backup_dir: String,
    pub trusted_proxies: Vec<String>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database_url", &self.database_url)
            .field("app_url", &self.app_url)
            .field("jwt_secret", &"[REDACTED]")
            .field("oidc_enabled", &self.oidc_enabled)
            .field("oidc_issuer_url", &self.oidc_issuer_url)
            .field("oidc_client_id", &self.oidc_client_id)
            .field("oidc_client_secret", &self.oidc_client_secret.as_ref().map(|_| "[REDACTED]"))
            .field("oidc_redirect_url", &self.oidc_redirect_url)
            .field("oidc_admin_group", &self.oidc_admin_group)
            .field("oidc_user_group", &self.oidc_user_group)
            .field("dev_login_enabled", &self.dev_login_enabled)
            .field("base_path", &self.base_path)
            .field("image_cache_dir", &self.image_cache_dir)
            .field("tvdb_api_key", &self.tvdb_api_key.as_ref().map(|_| "[REDACTED]"))
            .field("tvdb_pin", &self.tvdb_pin.as_ref().map(|_| "[REDACTED]"))
            .field("tvdb_base_url", &self.tvdb_base_url)
            .field("metadata_source", &self.metadata_source)
            .field("tmdb_api_key", &self.tmdb_api_key.as_ref().map(|_| "[REDACTED]"))
            .field("tmdb_base_url", &self.tmdb_base_url)
            .field("scrobble_threshold_percent", &self.scrobble_threshold_percent)
            .field("backup_dir", &self.backup_dir)
            .field("trusted_proxies", &self.trusted_proxies)
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Self {
        dotenvy::dotenv().ok();

        let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        let port = env::var("PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8080);

        let database_url = env::var("DATABASE_URL")
            .unwrap_or_else(|_| "sqlite://bingesync.db?mode=rwc".to_string());

        let app_url = env::var("APP_URL")
            .or_else(|_| env::var("BINGESYNC_BASE_URL"))
            .unwrap_or_else(|_| format!("http://localhost:{}", port));

        let raw_base = env::var("BASE_PATH")
            .or_else(|_| env::var("SUBPATH"))
            .ok()
            .or_else(|| {
                if let Ok(parsed) = url::Url::parse(&app_url) {
                    let p = parsed.path().trim_end_matches('/').to_string();
                    if !p.is_empty() && p != "/" {
                        Some(p)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .unwrap_or_default();

        let base_path = if raw_base.is_empty() || raw_base == "/" {
            String::new()
        } else if !raw_base.starts_with('/') {
            format!("/{}", raw_base.trim_end_matches('/'))
        } else {
            raw_base.trim_end_matches('/').to_string()
        };

        let jwt_secret = match env::var("JWT_SECRET") {
            Ok(s)
                if s.len() >= 32
                    && !s.trim().is_empty()
                    && s != "bingesync-super-secret-key-change-in-production-123456789" =>
            {
                s
            }
            _ => {
                use rand::RngCore;
                use base64::engine::general_purpose::URL_SAFE_NO_PAD;
                use base64::Engine;
                let mut random_bytes = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut random_bytes);
                let generated = URL_SAFE_NO_PAD.encode(random_bytes);
                tracing::warn!("JWT_SECRET environment variable is not configured, shorter than 32 bytes, or uses an insecure default! Generated an ephemeral secret for this session. Please set a secure JWT_SECRET (>= 32 bytes) in production to persist user sessions across restarts.");
                generated
            }
        };

        let oidc_issuer_url = env::var("OIDC_ISSUER_URL").ok().filter(|s| !s.trim().is_empty());
        let oidc_client_id = env::var("OIDC_CLIENT_ID").ok().filter(|s| !s.trim().is_empty());
        let oidc_client_secret = env::var("OIDC_CLIENT_SECRET").ok().filter(|s| !s.trim().is_empty());
        let oidc_redirect_url = env::var("OIDC_REDIRECT_URL").ok().filter(|s| !s.trim().is_empty())
            .or_else(|| Some(format!("{}/api/v1/auth/callback", app_url)));

        let oidc_admin_group = env::var("OIDC_ADMIN_GROUP")
            .or_else(|_| env::var("OIDC_ADMINS_GROUP"))
            .or_else(|_| env::var("OIDC_ADMIN_GROUPS"))
            .ok()
            .filter(|s| !s.trim().is_empty());

        let oidc_user_group = env::var("OIDC_USER_GROUP")
            .or_else(|_| env::var("OIDC_USERS_GROUP"))
            .or_else(|_| env::var("OIDC_USER_GROUPS"))
            .ok()
            .filter(|s| !s.trim().is_empty());

        let oidc_enabled = env::var("OIDC_ENABLED")
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or_else(|_| oidc_issuer_url.is_some() && oidc_client_id.is_some());

        // Dev login is disabled by default; requires explicit DEV_LOGIN_ENABLED=true opt-in
        let dev_login_enabled = env::var("DEV_LOGIN_ENABLED")
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false);

        let tvdb_api_key = env::var("TVDB_API_KEY").ok().filter(|s| !s.trim().is_empty());
        let tvdb_pin = env::var("TVDB_PIN").ok().filter(|s| !s.trim().is_empty());
        let tvdb_base_url = env::var("TVDB_BASE_URL").unwrap_or_else(|_| "https://api4.thetvdb.com/v4".to_string());

        let metadata_source = env::var("METADATA_SOURCE")
            .ok()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| s == "tmdb" || s == "themoviedb" || s == "tvdb" || s == "thetvdb")
            .map(|s| if s == "tmdb" || s == "themoviedb" { "tmdb".to_string() } else { "tvdb".to_string() })
            .unwrap_or_else(|| "tvdb".to_string());

        let tmdb_api_key = env::var("TMDB_API_KEY").ok().filter(|s| !s.trim().is_empty());
        let tmdb_base_url = env::var("TMDB_BASE_URL").unwrap_or_else(|_| "https://api.themoviedb.org/3".to_string());

        let image_cache_dir = env::var("IMAGE_CACHE_DIR").unwrap_or_else(|_| {
            if let Some(path_str) = database_url
                .strip_prefix("sqlite://")
                .or_else(|| database_url.strip_prefix("sqlite:"))
            {
                let clean_path = path_str.split('?').next().unwrap_or(path_str);
                if let Some(parent) = std::path::Path::new(clean_path).parent() {
                    if !parent.as_os_str().is_empty() {
                        return parent.join("images").to_string_lossy().to_string();
                    }
                }
            }
            "./data/images".to_string()
        });

        let scrobble_threshold_percent = env::var("SCROBBLE_THRESHOLD_PERCENT")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(80);

        let backup_dir = env::var("BACKUP_DIR").unwrap_or_else(|_| "/backup".to_string());

        let trusted_proxies: Vec<String> = env::var("TRUSTED_PROXIES")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        Self {
            host,
            port,
            database_url,
            app_url,
            jwt_secret,
            oidc_enabled,
            oidc_issuer_url,
            oidc_client_id,
            oidc_client_secret,
            oidc_redirect_url,
            oidc_admin_group,
            oidc_user_group,
            dev_login_enabled,
            base_path,
            image_cache_dir,
            tvdb_api_key,
            tvdb_pin,
            tvdb_base_url,
            metadata_source,
            tmdb_api_key,
            tmdb_base_url,
            scrobble_threshold_percent,
            backup_dir,
            trusted_proxies,
        }
    }
}
