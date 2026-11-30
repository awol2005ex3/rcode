//! Authentication: signed cookie sessions, admin password, CAS / LDAP / OAuth2 clients.
//!
//! Auth is opt-in via the `auth_enabled` config key. When off, every request is
//! treated as an implicit admin and no ownership filtering happens — existing
//! installs keep their exact behaviour. When on:
//!   * the admin signs in with the configured username + password;
//!   * regular users sign in through the configured mode: `cas`, `ldap` or
//!     `oauth2` (mutually exclusive — see `user_mode`);
//!   * every session carries an owner and is visible only to that user,
//!     including the admin (see `session_owner` in the global DB).

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;

pub const AUTH_COOKIE: &str = "rcode_auth";
pub const REDIRECT_COOKIE: &str = "rcode_cas_rd";
pub const DEFAULT_SESSION_TTL: u64 = 12 * 3600;

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Everything needed to run auth, resolved from the config KV table. Every
/// field is safe to keep in memory; only `AuthView` is ever sent to the browser.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuthConfig {
    pub enabled: bool,
    pub admin_user: String,
    /// hex random salt; empty until the admin password is first set
    pub admin_salt: String,
    /// hex HMAC-SHA256(salt, password); empty until first set
    pub admin_hash: String,
    /// hex random HMAC key for session tickets; generated on first enable
    pub secret: String,
    /// regular-user login mode: "cas" or "ldap" (mutually exclusive)
    pub user_mode: String,
    pub session_ttl_secs: u64,
    pub cas_server_url: String,
    pub cas_login_path: String,
    pub cas_validate_path: String,
    pub cas_logout_path: String,
    pub cas_service_path: String,
    /// optional extra query param appended to the CAS /login URL
    pub cas_srcsys: String,
    /// false accepts self-signed CAS certificates (private SSO appliances)
    pub cas_tls_reject: bool,
    // --- LDAP (only used when user_mode == "ldap") ---
    /// e.g. "ldap://ad.corp.com:389" or "ldaps://ad.corp.com:636"
    pub ldap_server_url: String,
    /// DN template; `{}` is replaced by the username.
    /// e.g. "cn={},ou=Users,dc=corp,dc=com" or "{}@corp.com" (AD UPN bind)
    pub ldap_bind_dn_template: String,
    /// Upgrade the connection to TLS via StartTLS after connecting.
    pub ldap_use_starttls: bool,
    /// false accepts self-signed LDAP certificates.
    pub ldap_tls_reject: bool,
    /// Connect + bind timeout in seconds.
    pub ldap_timeout_secs: u64,
    // --- OAuth2 (only used when user_mode == "oauth2") ---
    /// OAuth2 / OpenID Connect authorization-code flow. Any RFC 6749 provider
    /// works: GitHub, Google, Keycloak, Authentik, Authelia, ...
    pub oauth2_client_id: String,
    /// Kept in the config KV so a restart keeps OAuth2 working; only ever used
    /// server-side to authenticate the token request, never sent to the browser.
    pub oauth2_client_secret: String,
    /// e.g. "https://github.com/login/oauth/authorize"
    pub oauth2_authorize_url: String,
    /// e.g. "https://github.com/login/oauth/access_token"
    pub oauth2_token_url: String,
    /// e.g. "https://openidconnect.googleapis.com/v1/userinfo". Must return a
    /// JSON object; `oauth2_userinfo_username_field` picks the identity field.
    pub oauth2_userinfo_url: String,
    /// JSON field of the userinfo response used as the canonical username.
    /// e.g. "login" (GitHub), "email" (Google), "preferred_username" (OIDC).
    pub oauth2_userinfo_username_field: String,
    /// Optional extra scopes appended after the implicit "openid" scope.
    pub oauth2_scope: String,
    /// false accepts self-signed OAuth2 / OIDC certificates.
    pub oauth2_tls_reject: bool,
    /// Token-exchange + userinfo timeout in seconds.
    pub oauth2_timeout_secs: u64,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            admin_user: "admin".into(),
            admin_salt: String::new(),
            admin_hash: String::new(),
            secret: String::new(),
            user_mode: "cas".into(),
            session_ttl_secs: DEFAULT_SESSION_TTL,
            cas_server_url: String::new(),
            cas_login_path: "/login".into(),
            cas_validate_path: "/validate".into(),
            cas_logout_path: "/logout".into(),
            cas_service_path: "/api/auth/cas/callback".into(),
            cas_srcsys: String::new(),
            cas_tls_reject: true,
            ldap_server_url: String::new(),
            ldap_bind_dn_template: "{}@corp.com".into(),
            ldap_use_starttls: false,
            ldap_tls_reject: true,
            ldap_timeout_secs: 5,
            oauth2_client_id: String::new(),
            oauth2_client_secret: String::new(),
            oauth2_authorize_url: String::new(),
            oauth2_token_url: String::new(),
            oauth2_userinfo_url: String::new(),
            oauth2_userinfo_username_field: "preferred_username".into(),
            oauth2_scope: String::new(),
            oauth2_tls_reject: true,
            oauth2_timeout_secs: 10,
        }
    }
}

impl AuthConfig {
    pub fn admin_configured(&self) -> bool {
        !self.admin_hash.is_empty() && !self.admin_salt.is_empty()
    }
    pub fn cas_configured(&self) -> bool {
        !self.cas_server_url.trim().is_empty()
    }
    pub fn ldap_configured(&self) -> bool {
        !self.ldap_server_url.trim().is_empty()
            && !self.ldap_bind_dn_template.trim().is_empty()
    }
    pub fn oauth2_configured(&self) -> bool {
        !self.oauth2_client_id.trim().is_empty()
            && !self.oauth2_client_secret.trim().is_empty()
            && !self.oauth2_authorize_url.trim().is_empty()
            && !self.oauth2_token_url.trim().is_empty()
            && !self.oauth2_userinfo_url.trim().is_empty()
    }
    /// The OAuth2 callback path registered at the provider. Kept in one place
    /// because it has to match the value sent as `redirect_uri` on both the
    /// authorize redirect and the token exchange (RFC 6749 §3.1.2).
    pub fn oauth2_service_path(&self) -> &'static str {
        "/api/auth/oauth2/callback"
    }
    /// RFC 6749 §4.1.1 authorization redirect. `state` is a one-shot CSRF
    /// token the callback verifies before exchanging the code.
    pub fn oauth2_authorize_url(&self, redirect_uri: &str, state: &str) -> String {
        let mut url = self.oauth2_authorize_url.trim().to_string();
        let sep = if url.contains('?') { '&' } else { '?' };
        let mut params = vec![
            format!("response_type=code"),
            format!("client_id={}", urlencoding(&self.oauth2_client_id.trim())),
            format!("redirect_uri={}", urlencoding(redirect_uri)),
            format!("state={}", urlencoding(state)),
        ];
        // "openid" is always requested so an OIDC provider returns an id_token;
        // any configured extra scopes are appended after it.
        let mut scope = String::from("openid");
        for s in self.oauth2_scope.split(&[',', ' ']) {
            let s = s.trim();
            if !s.is_empty() && !scope.split(' ').any(|x| x == s) {
                scope.push(' ');
                scope.push_str(s);
            }
        }
        params.push(format!("scope={}", urlencoding(&scope)));
        url.push(sep);
        url.push_str(&params.join("&"));
        url
    }
    /// RFC 6749 §4.1.3 token-exchange request body (POST, form-urlencoded).
    pub fn oauth2_token_body(&self, redirect_uri: &str, code: &str) -> String {
        [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", self.oauth2_client_id.trim()),
            ("client_secret", self.oauth2_client_secret.trim()),
        ]
        .into_iter()
        .map(|(k, v)| format!("{k}={}", urlencoding(v)))
        .collect::<Vec<_>>()
        .join("&")
    }
    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.cas_server_url.trim_end_matches('/'), path)
    }
    /// CAS 2.0 login redirect. `service` must match the callback exactly.
    pub fn cas_login_url(&self, service: &str) -> String {
        let mut url = self.endpoint(&self.cas_login_path);
        let sep = if url.contains('?') { '&' } else { '?' };
        let mut params = vec![format!("service={}", urlencoding(service))];
        if !self.cas_srcsys.trim().is_empty() {
            params.push(format!("srcsys={}", urlencoding(&self.cas_srcsys)));
        }
        url.push(sep);
        url.push_str(&params.join("&"));
        url
    }
    /// CAS 2.0 `/validate` (plain text `yes\n<user>\n`), not XML serviceValidate.
    pub fn cas_validate_url(&self, service: &str, ticket: &str) -> String {
        let mut url = self.endpoint(&self.cas_validate_path);
        let sep = if url.contains('?') { '&' } else { '?' };
        url.push_str(&format!(
            "{}service={}&ticket={}&renew=false",
            sep,
            urlencoding(service),
            urlencoding(ticket)
        ));
        url
    }
    /// Reserved for CAS single-logout (redirect the browser to CAS /logout).
    #[allow(dead_code)]
    pub fn cas_logout_url(&self, service: &str) -> String {
        let mut url = self.endpoint(&self.cas_logout_path);
        let sep = if url.contains('?') { '&' } else { '?' };
        url.push_str(&format!("{}service={}", sep, urlencoding(service)));
        url
    }
}

/// Reconstruct the `service` value from the incoming request's Host header.
/// The same function is used on /login and /callback so they always agree.
/// Scheme is fixed to http, matching dsh-cas (behind TLS reverse proxy the
/// public URL should still be http at the proxy boundary).
pub fn service_url(headers: &HeaderMap, cfg: &AuthConfig) -> String {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1:7878");
    format!("http://{}{}", host, cfg.cas_service_path)
}

/// Minimal percent-encoding for query values (RFC 3986 unreserved set kept).
pub fn urlencoding(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The signed identity carried in the cookie. Deliberately tiny and flat so
/// it round-trips through JSON without rpi internal types.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Principal {
    pub username: String,
    /// "admin" or "user"
    pub role: String,
    /// "admin" (local password), "cas", "ldap" or "oauth2"
    pub source: String,
    pub exp: i64,
    pub jti: String,
}

impl Principal {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
    pub fn new(username: impl Into<String>, role: &str, source: &str, ttl: u64) -> Self {
        Self {
            username: username.into(),
            role: role.into(),
            source: source.into(),
            exp: now_secs() + ttl as i64,
            jti: uuid::Uuid::new_v4().simple().to_string(),
        }
    }
}

/// Browser-facing auth state — never contains the secret, password hash or salt.
#[derive(Debug, Clone, Serialize)]
pub struct AuthView {
    pub enabled: bool,
    pub authenticated: bool,
    pub role: Option<String>,
    pub username: Option<String>,
    pub user_mode: String,
    pub admin_user: String,
    pub admin_configured: bool,
    pub cas_configured: bool,
    pub ldap_configured: bool,
    pub oauth2_configured: bool,
    pub cas: CasView,
    pub ldap: LdapView,
    pub oauth2: OAuth2View,
}

/// Browser-facing OAuth2 config. The client secret is deliberately omitted —
/// it is only ever used server-side to authenticate the token request.
#[derive(Debug, Clone, Serialize)]
pub struct OAuth2View {
    pub client_id: String,
    pub authorize_url: String,
    pub token_url: String,
    pub userinfo_url: String,
    pub userinfo_username_field: String,
    pub scope: String,
    pub service_path: String,
    pub tls_reject: bool,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CasView {
    pub server_url: String,
    pub login_path: String,
    pub validate_path: String,
    pub logout_path: String,
    pub service_path: String,
    pub srcsys: String,
    pub tls_reject: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LdapView {
    pub server_url: String,
    pub bind_dn_template: String,
    pub use_starttls: bool,
    pub tls_reject: bool,
    pub timeout_secs: u64,
}

impl AuthView {
    pub fn from_config(cfg: &AuthConfig, principal: Option<&Principal>) -> Self {
        Self {
            enabled: cfg.enabled,
            authenticated: principal.is_some(),
            role: principal.map(|p| p.role.clone()),
            username: principal.map(|p| p.username.clone()),
            user_mode: cfg.user_mode.clone(),
            admin_user: cfg.admin_user.clone(),
            admin_configured: cfg.admin_configured(),
            cas_configured: cfg.cas_configured(),
            ldap_configured: cfg.ldap_configured(),
            oauth2_configured: cfg.oauth2_configured(),
            cas: CasView {
                server_url: cfg.cas_server_url.clone(),
                login_path: cfg.cas_login_path.clone(),
                validate_path: cfg.cas_validate_path.clone(),
                logout_path: cfg.cas_logout_path.clone(),
                service_path: cfg.cas_service_path.clone(),
                srcsys: cfg.cas_srcsys.clone(),
                tls_reject: cfg.cas_tls_reject,
            },
            ldap: LdapView {
                server_url: cfg.ldap_server_url.clone(),
                bind_dn_template: cfg.ldap_bind_dn_template.clone(),
                use_starttls: cfg.ldap_use_starttls,
                tls_reject: cfg.ldap_tls_reject,
                timeout_secs: cfg.ldap_timeout_secs,
            },
            oauth2: OAuth2View {
                client_id: cfg.oauth2_client_id.clone(),
                authorize_url: cfg.oauth2_authorize_url.clone(),
                token_url: cfg.oauth2_token_url.clone(),
                userinfo_url: cfg.oauth2_userinfo_url.clone(),
                userinfo_username_field: cfg.oauth2_userinfo_username_field.clone(),
                scope: cfg.oauth2_scope.clone(),
                service_path: cfg.oauth2_service_path().to_string(),
                tls_reject: cfg.oauth2_tls_reject,
                timeout_secs: cfg.oauth2_timeout_secs,
            },
        }
    }
}

/// In-memory only: revoked ticket ids and a short-lived CAS ticket cache that
/// prevents a CAS ticket being validated twice (CAS rejects replays itself).
/// A restart drops both — consistent with cookies signed by a persisted key.
#[derive(Default)]
pub struct AuthRuntime {
    pub revocations: HashMap<String, i64>,
    ticket_cache: HashMap<String, (String, i64)>,
}

impl AuthRuntime {
    pub fn revoke(&mut self, jti: &str) {
        self.revocations.insert(jti.to_string(), now_secs());
    }
    /// Reserved: revoke every ticket of a user (e.g. on forced password reset).
    #[allow(dead_code)]
    pub fn revoke_user(&mut self, username: &str, tickets: &[Principal]) {
        for p in tickets.iter().filter(|p| p.username == username) {
            self.revocations.insert(p.jti.clone(), now_secs());
        }
    }
    /// Reserved: periodic cleanup of expired revocations and ticket cache.
    #[allow(dead_code)]
    pub fn sweep(&mut self) {
        let now = now_secs();
        self.revocations.retain(|_, ts| now - *ts < DEFAULT_SESSION_TTL as i64 * 2);
        self.ticket_cache.retain(|_, (_, ts)| now - *ts < 60);
    }
    pub fn cached_ticket(&self, ticket: &str) -> Option<String> {
        let (user, ts) = self.ticket_cache.get(ticket)?;
        (now_secs() - *ts < 60).then(|| user.clone())
    }
    pub fn cache_ticket(&mut self, ticket: &str, user: &str) {
        self.ticket_cache
            .insert(ticket.to_string(), (user.to_string(), now_secs()));
    }
}

fn mac(secret: &str) -> HmacSha256 {
    HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length")
}

fn sign(secret: &str, body: &str) -> String {
    let mut m = mac(secret);
    m.update(body.as_bytes());
    B64.encode(m.finalize().into_bytes())
}

/// `base64url(json).base64url(hmac)` — stateless, like dsh-cas.
pub fn issue_token(cfg: &AuthConfig, principal: &Principal) -> String {
    let body = B64.encode(serde_json::to_vec(principal).unwrap_or_default());
    format!("{}.{}", body, sign(&cfg.secret, &body))
}

pub fn verify_token(cfg: &AuthConfig, runtime: &AuthRuntime, token: &str) -> Option<Principal> {
    let (body, sig) = token.split_once('.')?;
    let expected = sign(&cfg.secret, body);
    if !bool::from(sig.as_bytes().ct_eq(expected.as_bytes())) {
        return None;
    }
    let bytes = B64.decode(body).ok()?;
    let principal: Principal = serde_json::from_slice(&bytes).ok()?;
    if principal.exp <= now_secs() {
        return None;
    }
    if runtime.revocations.contains_key(&principal.jti) {
        return None;
    }
    Some(principal)
}

/// HMAC-SHA256(salt, password), hex encoded. Salted so stored values cannot be
/// reversed with a rainbow table; a per-install HMAC key is not needed here.
/// (Not a full KDF — acceptable for a loopback coding tool, not for the public
/// internet.)
pub fn hash_password(salt_hex: &str, password: &str) -> String {
    let salt = hex::decode(salt_hex).unwrap_or_default();
    let mut m = HmacSha256::new_from_slice(&salt).expect("HMAC accepts any key length");
    m.update(password.as_bytes());
    hex::encode(m.finalize().into_bytes())
}

pub fn verify_password(cfg: &AuthConfig, password: &str) -> bool {
    if !cfg.admin_configured() {
        return false;
    }
    let got = hash_password(&cfg.admin_salt, password);
    bool::from(got.as_bytes().ct_eq(cfg.admin_hash.as_bytes()))
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut buf);
    } else {
        // /dev/urandom is absent on Windows; UUID v4 is CSPRNG-backed.
        for chunk in buf.chunks_mut(16) {
            let id = uuid::Uuid::new_v4();
            chunk.copy_from_slice(&id.as_bytes()[..chunk.len()]);
        }
    }
    hex::encode(buf)
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(axum::http::header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim_matches('"').to_string())
}

pub fn set_cookie(cfg: &AuthConfig, token: &str) -> String {
    format!(
        "{name}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl}",
        name = AUTH_COOKIE,
        ttl = cfg.session_ttl_secs
    )
}

pub fn clear_cookie() -> String {
    format!("{AUTH_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

pub fn set_redirect_cookie(path: &str) -> String {
    // Only same-origin absolute paths are remembered; http://... values are
    // ignored on read so this cannot become an open redirect.
    format!(
        "{REDIRECT_COOKIE}={}; Path={}; HttpOnly; SameSite=Lax; Max-Age=300",
        urlencoding(path),
        cfg_service_path()
    )
}

fn cfg_service_path() -> &'static str {
    "/api/auth/cas/callback"
}

pub fn safe_redirect(value: Option<String>) -> String {
    match value {
        Some(p) if p.starts_with('/') && !p.starts_with("//") => p,
        _ => "/".into(),
    }
}

/// Call CAS `/validate`. Returns the CAS username on `yes\n<user>\n`.
pub async fn cas_validate(cfg: &AuthConfig, service: &str, ticket: &str) -> Result<String, String> {
    let url = cfg.cas_validate_url(service, ticket);
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(!cfg.cas_tls_reject)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("创建 CAS 客户端失败：{e}"))?;
    let text = client
        .get(&url)
        .header("accept", "text/plain")
        .send()
        .await
        .map_err(|e| format!("连接 CAS 失败：{e}"))?
        .text()
        .await
        .map_err(|e| format!("读取 CAS 响应失败：{e}"))?;
    // Bound the response so a broken CAS cannot stream unbounded data.
    let text = if text.len() > 64 * 1024 {
        return Err("CAS 响应过大".into());
    } else {
        text
    };
    let mut lines = text.trim().split('\n');
    match lines.next().map(str::trim) {
        Some("yes") => {
            let user = lines.next().unwrap_or("").trim();
            if user.is_empty() {
                Err("CAS 验证成功但未返回用户名".into())
            } else {
                Ok(user.to_string())
            }
        }
        _ => Err("CAS 票据验证失败（返回 no）".into()),
    }
}

/// Perform an LDAP simple bind. Returns the username on success.
///
/// The `ldap3` sync client (`LdapConn`) does blocking network I/O, so the caller
/// MUST wrap this in `tokio::task::spawn_blocking` (see `ldap_verify`). `bind_dn`
/// is the template with `{}` already replaced by the username — both AD
/// (`user@corp.com`) and OpenLDAP (`cn=user,ou=Users,dc=corp,dc=com`) bind
/// forms are supported this way.
///
/// StartTLS is expressed as a connection setting (`set_starttls`), which the
/// library applies during `LdapConn::with_settings` for a plain `ldap://` URL;
/// `ldaps://` is already encrypted at the transport layer and ignores it.
/// `set_no_tls_verify(!tls_reject)` mirrors the CAS `cas_tls_reject` knob.
fn ldap_bind_blocking(cfg: &AuthConfig, bind_dn: &str, password: &str) -> Result<(), String> {
    let url = cfg.ldap_server_url.trim();
    if url.is_empty() {
        return Err("未配置 LDAP 服务器地址".into());
    }
    let timeout_secs = if cfg.ldap_timeout_secs > 0 {
        cfg.ldap_timeout_secs
    } else {
        5
    };
    let settings = ldap3::LdapConnSettings::new()
        .set_conn_timeout(std::time::Duration::from_secs(timeout_secs))
        .set_starttls(cfg.ldap_use_starttls)
        .set_no_tls_verify(!cfg.ldap_tls_reject);
    let mut ldap = ldap3::LdapConn::with_settings(settings, url)
        .map_err(|e| format!("连接 LDAP 失败：{e}"))?;
    let res = ldap
        .simple_bind(bind_dn, password)
        .map_err(|e| format!("LDAP 绑定失败：{e}"))?;
    let _ = ldap.unbind();
    // rc != 0 means invalid credentials / bad DN; surface a uniform message so
    // the browser cannot distinguish "no such user" from "wrong password".
    res.success()
        .map_err(|_| "用户名或密码错误".to_string())?;
    Ok(())
}

/// Async wrapper: validate `username` + `password` against LDAP. Returns
/// `Ok(username)` on a successful bind (the canonical username is the one the
/// user typed; directory lookup to resolve a canonical DN/UPN is not needed for
/// ownership, which keys off this string).
pub async fn ldap_verify(cfg: &AuthConfig, username: &str, password: &str) -> Result<String, String> {
    let username = username.trim();
    if username.is_empty() || password.is_empty() {
        return Err("用户名或密码为空".into());
    }
    if !cfg.ldap_configured() {
        return Err("未配置 LDAP 登录".into());
    }
    let bind_dn = cfg.ldap_bind_dn_template.replace("{}", username);
    let cfg = cfg.clone();
    let username = username.to_string();
    let password = password.to_string();
    tokio::task::spawn_blocking(move || {
        ldap_bind_blocking(&cfg, &bind_dn, &password)?;
        Ok(username)
    })
    .await
    .map_err(|e| format!("LDAP 任务失败：{e}"))?
}

/// RFC 6749 §4.1.3 token exchange: POST the authorization code plus the
/// client credentials to the token endpoint, then GET the userinfo endpoint
/// with the resulting access token. Returns the canonical username.
///
/// The client secret is only ever held in the config KV and used here — it is
/// never sent to the browser (see `OAuth2View`). `redirect_uri` must be the
/// exact value already sent on the authorize redirect.
pub async fn oauth2_exchange(
    cfg: &AuthConfig,
    redirect_uri: &str,
    code: &str,
) -> Result<String, String> {
    if !cfg.oauth2_configured() {
        return Err("未配置 OAuth2 登录".into());
    }
    let timeout_secs = if cfg.oauth2_timeout_secs > 0 {
        cfg.oauth2_timeout_secs
    } else {
        10
    };
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(!cfg.oauth2_tls_reject)
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| format!("创建 OAuth2 客户端失败：{e}"))?;

    let token_url = cfg.oauth2_token_url.trim().to_string();
    let userinfo_url = cfg.oauth2_userinfo_url.trim().to_string();
    let field = cfg.oauth2_userinfo_username_field.trim().to_string();
    let body = cfg.oauth2_token_body(redirect_uri, code);

    let resp: Value = client
        .post(&token_url)
        .header("accept", "application/json")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| format!("连接 OAuth2 令牌端点失败：{e}"))?
        .error_for_status()
        .map_err(|e| format!("OAuth2 令牌请求失败：{e}"))?
        .json()
        .await
        .map_err(|e| format!("解析 OAuth2 令牌响应失败：{e}"))?;

    // RFC 6749 §5.2: an error response carries `error` instead of a token.
    if let Some(err) = resp.get("error").and_then(Value::as_str) {
        let desc = resp
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(if desc.is_empty() {
            format!("OAuth2 授权失败：{err}")
        } else {
            format!("OAuth2 授权失败：{err}（{desc}）")
        });
    }
    let access_token = resp
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "OAuth2 令牌端点未返回 access_token".to_string())?
        .to_string();

    let profile: Value = client
        .get(&userinfo_url)
        .header("accept", "application/json")
        .bearer_auth(&access_token)
        .send()
        .await
        .map_err(|e| format!("连接 OAuth2 用户信息端点失败：{e}"))?
        .error_for_status()
        .map_err(|e| format!("读取 OAuth2 用户信息失败：{e}"))?
        .json()
        .await
        .map_err(|e| format!("解析 OAuth2 用户信息失败：{e}"))?;

    // Dotted `field` (e.g. "email") walks nested objects too. Bound the lookup
    // to 4 levels so a malicious provider cannot make us recurse unboundedly.
    let pick = |root: &Value, path: &str| -> Option<String> {
        let mut cur = root;
        let mut depth = 0;
        for seg in path.split('.').filter(|s| !s.is_empty()) {
            depth += 1;
            if depth > 4 {
                return None;
            }
            cur = cur.get(seg)?;
        }
        cur.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    };
    let username = pick(&profile, &field)
        .ok_or_else(|| format!("OAuth2 用户信息缺少字段 {field}（无法确定用户名）"))?;
    Ok(username)
}
