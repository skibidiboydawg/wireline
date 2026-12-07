use crate::{db, hub, AppState};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use dashmap::DashMap;
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use skypeline_shared::{
    AddGroupMemberRequest, AuthResponse, ChannelInfo, CreateGroupRequest, EditMessageRequest,
    LoginRequest, MessageDto, RegisterRequest, RegisterResponse, ResendCodeRequest, StatusResponse,
    VerifyCodeRequest, WsServerMsg,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

pub(crate) type ApiError = (StatusCode, String);

const DEFAULT_NEON_AUTH_ORIGIN: &str = "https://skypeline-co.onrender.com";

/// Per-IP and per-(IP, email) sliding-window brute-force protector.
pub struct IpGuard {
    attempts: DashMap<String, Vec<Instant>>,
}

impl IpGuard {
    pub fn new() -> Self {
        Self {
            attempts: DashMap::new(),
        }
    }

    pub fn check(&self, key: &str, max_attempts: usize, window_secs: u64) -> Result<(), ApiError> {
        let now = Instant::now();
        let window = Duration::from_secs(window_secs);
        if let Some(mut entry) = self.attempts.get_mut(key) {
            entry.retain(|t| now.duration_since(*t) < window);
            if entry.len() >= max_attempts {
                let oldest = entry.first().copied().unwrap_or(now);
                let retry_secs = window
                    .saturating_sub(now.duration_since(oldest))
                    .as_secs()
                    .max(1);
                let mins = (retry_secs + 59) / 60;
                return Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    format!(
                        "too many attempts from this IP — try again in {mins} minute{}",
                        if mins == 1 { "" } else { "s" }
                    ),
                ));
            }
        }
        Ok(())
    }

    pub fn record(&self, key: &str, window_secs: u64) {
        let now = Instant::now();
        let window = Duration::from_secs(window_secs);
        {
            let mut entry = self.attempts.entry(key.to_string()).or_default();
            entry.retain(|t| now.duration_since(*t) < window);
            entry.push(now);
        }
        // Cap map size defensively against memory exhaustion (after releasing shard lock).
        if self.attempts.len() > 20_000 {
            self.attempts.clear();
        }
    }

    pub fn clear(&self, key: &str) {
        self.attempts.remove(key);
    }
}

fn is_trusted_proxy_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                // RFC 6598 carrier-grade / Render internal proxy hops (100.64.0.0/10)
                || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

/// Extracts the client IP from reverse-proxy headers only when `peer` is a
/// trusted internal proxy hop (or `None` in unit tests). `X-Forwarded-For` is
/// parsed right-to-left so client-injected leftmost entries are ignored, and
/// arbitrary `CF-Connecting-IP` headers are ignored unless `TRUST_CF_HEADER=1`.
pub fn extract_forwarded_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<String> {
    if let Some(addr) = peer {
        if !is_trusted_proxy_ip(addr.ip()) {
            return None;
        }
    }
    if std::env::var("TRUST_CF_HEADER")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        if let Some(val) = headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok()) {
            let trimmed = val.trim();
            if trimmed.parse::<IpAddr>().is_ok() {
                return Some(trimmed.to_string());
            }
        }
    }
    if let Some(val) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        let mut rightmost_valid: Option<IpAddr> = None;
        for part in val.split(',').rev() {
            if let Ok(ip) = part.trim().parse::<IpAddr>() {
                rightmost_valid.get_or_insert(ip);
                if !is_trusted_proxy_ip(ip) {
                    return Some(ip.to_string());
                }
            }
        }
        if let Some(ip) = rightmost_valid {
            return Some(ip.to_string());
        }
    }
    if let Some(val) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let trimmed = val.trim();
        if trimmed.parse::<IpAddr>().is_ok() {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub fn extract_client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    extract_forwarded_ip(headers, peer)
        .or_else(|| peer.map(|p| p.ip().to_string()))
        .unwrap_or_else(|| "unknown".to_string())
}

fn ip_subnet_prefix(ip: &str) -> String {
    match ip.parse::<IpAddr>() {
        Ok(addr) if addr.is_loopback() => "loopback".to_string(),
        Ok(IpAddr::V4(v4)) => {
            let [a, b, c, _] = v4.octets();
            format!("v4:{a}.{b}.{c}")
        }
        Ok(IpAddr::V6(v6)) => {
            let seg = v6.segments();
            format!("v6:{:x}:{:x}:{:x}", seg[0], seg[1], seg[2])
        }
        Err(_) => format!("raw:{ip}"),
    }
}

/// Computes a cryptographic HMAC-SHA256 IP subnet fingerprint (IPv4 /24, IPv6 /48)
/// so stolen JWTs cannot be replayed from another network while tolerating minor ISP hops.
pub fn ip_fingerprint(secret: &str, ip: &str) -> String {
    let prefix = ip_subnet_prefix(ip);
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts any secret length");
    mac.update(b"ip:");
    mac.update(prefix.as_bytes());
    let digest = mac.finalize().into_bytes();
    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: i64,
    pub username: String,
    pub email: String,
    pub exp: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_fp: Option<String>,
}

#[derive(Debug)]
struct NeonAuthUser {
    id: String,
    name: String,
}

#[allow(dead_code)]
pub fn issue_jwt(
    secret: &str,
    user_id: i64,
    username: &str,
    email: &str,
) -> Result<String, jsonwebtoken::errors::Error> {
    issue_jwt_with_ip(secret, user_id, username, email, None)
}

pub fn issue_jwt_with_ip(
    secret: &str,
    user_id: i64,
    username: &str,
    email: &str,
    client_ip: Option<&str>,
) -> Result<String, jsonwebtoken::errors::Error> {
    let exp = unix_now() as usize + 60 * 60 * 24 * 14; // 14 days
    let ip_fp = client_ip
        .filter(|ip| *ip != "unknown" && !ip.is_empty())
        .map(|ip| ip_fingerprint(secret, ip));
    let claims = Claims {
        sub: user_id,
        username: username.to_string(),
        email: email.to_string(),
        exp,
        ip_fp,
    };
    let key = EncodingKey::from_secret(secret.as_bytes())?;
    encode(&Header::default(), &claims, &key)
}

pub fn verify_jwt(secret: &str, token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    let key = DecodingKey::from_secret(secret.as_bytes())?;
    decode::<Claims>(token, &key, &Validation::default()).map(|d| d.claims)
}

#[derive(Clone, Debug)]
pub struct WsTicket {
    pub claims: Claims,
    pub expires_at: i64,
}

#[derive(Serialize)]
pub struct WsTicketResponse {
    pub ticket: String,
}

/// Validates that an IP-bound JWT matches the incoming request's client IP subnet.
pub fn verify_ip_binding(
    claims: &Claims,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    secret: &str,
) -> Result<(), ApiError> {
    if let Some(expected_fp) = claims.ip_fp.as_deref() {
        let req_ip = extract_client_ip(headers, peer);
        if req_ip != "unknown" && ip_fingerprint(secret, &req_ip) != expected_fp {
            return Err((
                StatusCode::UNAUTHORIZED,
                "session bound to a different IP address — please sign in again".to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn bearer(headers: &HeaderMap, secret: &str) -> Result<Claims, ApiError> {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or((StatusCode::UNAUTHORIZED, "missing bearer token".to_string()))?;
    let claims = verify_jwt(secret, raw).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            "invalid or expired token".to_string(),
        )
    })?;
    verify_ip_binding(&claims, headers, None, secret)?;
    Ok(claims)
}

/// Verifies bearer JWT + in-memory revocation list (for deleted accounts).
pub(crate) fn bearer_active(state: &AppState, headers: &HeaderMap) -> Result<Claims, ApiError> {
    let claims = bearer(headers, &state.jwt_secret)?;
    if state.revoked_users.contains_key(&claims.sub) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "account no longer exists".to_string(),
        ));
    }
    Ok(claims)
}

/// Full verification with optional TCP peer IP binding + DB existence check.
pub(crate) async fn require_existing_user(
    state: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<Claims, ApiError> {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or((StatusCode::UNAUTHORIZED, "missing bearer token".to_string()))?;
    let claims = verify_jwt(&state.jwt_secret, raw).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            "invalid or expired token".to_string(),
        )
    })?;
    verify_ip_binding(&claims, headers, peer, &state.jwt_secret)?;
    if state.revoked_users.contains_key(&claims.sub) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "account no longer exists".to_string(),
        ));
    }
    if !db::user_exists(&state.db, claims.sub)
        .await
        .map_err(internal)?
    {
        state.revoked_users.insert(claims.sub, unix_now());
        return Err((
            StatusCode::UNAUTHORIZED,
            "account no longer exists".to_string(),
        ));
    }
    Ok(claims)
}

pub(crate) fn internal<E: std::fmt::Display>(e: E) -> ApiError {
    tracing::warn!("internal error: {e}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal server error".to_string(),
    )
}

fn status_from_code(code: u16) -> StatusCode {
    match code {
        400 => StatusCode::BAD_REQUEST,
        401 => StatusCode::UNAUTHORIZED,
        403 => StatusCode::FORBIDDEN,
        404 => StatusCode::NOT_FOUND,
        409 => StatusCode::CONFLICT,
        429 => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn auth_error_message(body: &str, status: u16) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        for key in ["message", "error", "description", "code"] {
            if let Some(message) = value.get(key).and_then(Value::as_str) {
                if !message.trim().is_empty() {
                    return message.to_string();
                }
            }
        }
    }
    trim_error(body, status)
}

fn trim_error(body: &str, status: u16) -> String {
    let body = body.trim();
    if body.is_empty() {
        format!("auth service returned HTTP {status}")
    } else if body.len() > 300 {
        format!("auth service: {}...", &body[..300])
    } else {
        format!("auth service: {body}")
    }
}

/// Calls a Managed Better Auth REST endpoint. Skypeline sends a trusted Origin
/// because Neon Auth requires one when no absolute callback URL is supplied.
async fn neon_post(state: &AppState, path: &str, body: Value) -> Result<Value, ApiError> {
    let url = format!("{}{}", state.neon_auth_base_url.trim_end_matches('/'), path);
    let origin = if state.neon_auth_origin.trim().is_empty() {
        DEFAULT_NEON_AUTH_ORIGIN
    } else {
        state.neon_auth_origin.as_str()
    };
    let response = state
        .auth_http
        .post(url)
        .header(axum::http::header::ORIGIN, origin)
        .header(axum::http::header::ACCEPT, "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| internal(format!("auth service unavailable: {e}")))?;

    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let message = auth_error_message(&text, status);
        let lower = message.to_ascii_lowercase();
        let mapped = if status == 409
            || lower.contains("already exists")
            || lower.contains("already registered")
        {
            409
        } else {
            status
        };
        return Err((status_from_code(mapped), message));
    }
    if text.trim().is_empty() {
        Ok(Value::Null)
    } else {
        serde_json::from_str(&text).map_err(internal)
    }
}

fn parse_neon_user(value: &Value) -> Result<NeonAuthUser, ApiError> {
    let user = value.get("user").and_then(Value::as_object).ok_or((
        StatusCode::BAD_GATEWAY,
        "auth service returned an invalid user".to_string(),
    ))?;

    let get_str = |key: &str| {
        user.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let id = get_str("id");
    let email = get_str("email");
    if id.is_empty() || email.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            "auth service returned an incomplete user".to_string(),
        ));
    }

    Ok(NeonAuthUser {
        id,
        name: get_str("name"),
    })
}

fn validate_identity(email: &str, username: &str, password: &str) -> Result<(), ApiError> {
    if email.len() < 3 || !email.contains('@') {
        return Err((StatusCode::BAD_REQUEST, "valid email required".to_string()));
    }
    let username_len = username.chars().count();
    if username_len < 2 || username_len > 32 {
        return Err((
            StatusCode::BAD_REQUEST,
            "username must be 2-32 characters".to_string(),
        ));
    }
    if password.len() < 8 {
        return Err((
            StatusCode::BAD_REQUEST,
            "password must be at least 8 characters".to_string(),
        ));
    }
    Ok(())
}

fn db_error(e: sqlx::Error) -> ApiError {
    let unique_violation = e
        .as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "23505");
    if unique_violation {
        (
            StatusCode::CONFLICT,
            "an account with this email already exists".to_string(),
        )
    } else {
        internal(e)
    }
}

/// `POST /api/register` — IP rate-limited account registration via Neon Auth.
pub async fn register(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, ApiError> {
    let client_ip = extract_client_ip(&headers, Some(peer));
    let reg_key = format!("reg:{client_ip}");
    state.ip_guard.check(&reg_key, 6, 3600)?;

    let email = req.email.trim().to_ascii_lowercase();
    let username = req.username.trim().to_string();
    validate_identity(&email, &username, &req.password)?;

    if db::username_taken(&state.db, &username)
        .await
        .map_err(internal)?
    {
        return Err((
            StatusCode::CONFLICT,
            "that username is already taken".to_string(),
        ));
    }

    state.ip_guard.record(&reg_key, 3600);
    let response = neon_post(
        &state,
        "/sign-up/email",
        json!({
            "email": email,
            "password": req.password,
            "name": username,
        }),
    )
    .await?;
    let user = parse_neon_user(&response)?;

    let created = db::create_neon_user(&state.db, &user.id, &email, &username)
        .await
        .map_err(db_error)?;
    let fp = ip_fingerprint(&state.jwt_secret, &client_ip);
    let _ = db::record_trusted_ip(&state.db, created.id, &fp).await;

    Ok(Json(RegisterResponse {
        email,
        verification_required: false,
        message: "Account created! You can sign in now.".to_string(),
    }))
}

/// `POST /api/verify-code` — verifies Neon Auth's emailed code and signs in with IP-bound JWT.
pub async fn verify_code(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<VerifyCodeRequest>,
) -> Result<Json<AuthResponse>, ApiError> {
    let client_ip = extract_client_ip(&headers, Some(peer));
    let ver_key = format!("ver:{client_ip}");
    state.ip_guard.check(&ver_key, 10, 900)?;

    let email = req.email.trim().to_ascii_lowercase();
    let code = req.code.trim();
    if email.len() < 3 || !email.contains('@') {
        return Err((StatusCode::BAD_REQUEST, "valid email required".to_string()));
    }
    if code.len() < 4 || code.len() > 16 {
        return Err((
            StatusCode::BAD_REQUEST,
            "enter the code from your email".to_string(),
        ));
    }

    if let Err(err) = neon_post(
        &state,
        "/email-otp/verify-email",
        json!({ "email": email, "otp": code }),
    )
    .await
    {
        state.ip_guard.record(&ver_key, 900);
        return Err(err);
    }

    let user = db::find_user_by_email(&state.db, &email)
        .await
        .map_err(internal)?
        .ok_or((
            StatusCode::FORBIDDEN,
            "no Wireline account exists for this email".to_string(),
        ))?;
    state.ip_guard.clear(&ver_key);
    let fp = ip_fingerprint(&state.jwt_secret, &client_ip);
    let _ = db::record_trusted_ip(&state.db, user.id, &fp).await;

    let token = issue_jwt_with_ip(
        &state.jwt_secret,
        user.id,
        &user.username,
        &user.email,
        Some(&client_ip),
    )
    .map_err(internal)?;
    let avatar_hash = db::avatar_hash_for_user(&state.db, user.id)
        .await
        .map_err(internal)?;
    Ok(Json(AuthResponse {
        token,
        user_id: user.id,
        username: user.username,
        email: user.email,
        avatar_hash,
    }))
}

/// `POST /api/resend-code` — asks Neon Auth to email a fresh confirmation code.
pub async fn resend_code(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<ResendCodeRequest>,
) -> Result<Json<StatusResponse>, ApiError> {
    let client_ip = extract_client_ip(&headers, Some(peer));
    let resend_key = format!("resend:{client_ip}");
    state.ip_guard.check(&resend_key, 6, 1800)?;
    state.ip_guard.record(&resend_key, 1800);

    let email = req.email.trim().to_ascii_lowercase();
    if email.len() < 3 || !email.contains('@') {
        return Err((StatusCode::BAD_REQUEST, "valid email required".to_string()));
    }
    neon_post(
        &state,
        "/email-otp/send-verification-otp",
        json!({ "email": email, "type": "email-verification" }),
    )
    .await?;
    Ok(Json(StatusResponse {
        ok: true,
        message: "A new confirmation code is on its way.".to_string(),
    }))
}

/// `POST /api/login` — IP rate-limited login with IP-bound JWT sessions and new-IP alerts.
pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Result<Json<AuthResponse>, ApiError> {
    let client_ip = extract_client_ip(&headers, Some(peer));
    let ip_key = format!("login-ip:{client_ip}");
    state.ip_guard.check(&ip_key, 10, 900)?;

    let email = req.email.trim().to_ascii_lowercase();
    if email.len() < 3 || !email.contains('@') {
        state.ip_guard.record(&ip_key, 900);
        return Err((StatusCode::UNAUTHORIZED, "invalid credentials".to_string()));
    }
    let pair_key = format!("login-pair:{client_ip}:{email}");
    state.ip_guard.check(&pair_key, 5, 900)?;

    let response = match neon_post(
        &state,
        "/sign-in/email",
        json!({ "email": email, "password": req.password }),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            state.ip_guard.record(&ip_key, 900);
            state.ip_guard.record(&pair_key, 900);
            return Err(err);
        }
    };
    let neon_user = parse_neon_user(&response)?;

    let user = match db::find_user_by_neon_id(&state.db, &neon_user.id)
        .await
        .map_err(internal)?
    {
        Some(user) => user,
        None => match db::find_user_by_email(&state.db, &email)
            .await
            .map_err(internal)?
        {
            Some(existing) => db::link_neon_user(&state.db, existing.id, &neon_user.id)
                .await
                .map_err(db_error)?
                .ok_or_else(|| {
                    (
                        StatusCode::CONFLICT,
                        "this email is linked to a different account".to_string(),
                    )
                })?,
            None => {
                let username = if neon_user.name.trim().is_empty() {
                    email.split('@').next().unwrap_or("User")
                } else {
                    neon_user.name.trim()
                };
                db::create_neon_user(&state.db, &neon_user.id, &email, username)
                    .await
                    .map_err(db_error)?
            }
        },
    };

    state.ip_guard.clear(&pair_key);
    let fp = ip_fingerprint(&state.jwt_secret, &client_ip);
    if let Ok(is_new_ip) = db::record_trusted_ip(&state.db, user.id, &fp).await {
        if is_new_ip {
            tracing::info!("new IP login recorded for user_id={}", user.id);
            state.hub.send(
                hub::Scope::Users(vec![user.id]),
                None,
                &WsServerMsg::Error {
                    message: "Security alert: your account was just signed into from a new IP address."
                        .to_string(),
                },
            );
        }
    }

    let token = issue_jwt_with_ip(
        &state.jwt_secret,
        user.id,
        &user.username,
        &user.email,
        Some(&client_ip),
    )
    .map_err(internal)?;
    let avatar_hash = db::avatar_hash_for_user(&state.db, user.id)
        .await
        .map_err(internal)?;
    Ok(Json(AuthResponse {
        token,
        user_id: user.id,
        username: user.username,
        email: user.email,
        avatar_hash,
    }))
}

/// `POST /api/ws-ticket` — issues a short-lived single-use random ticket for
/// `/ws?ticket=...` so long-lived JWTs never appear in WebSocket URLs or proxy logs.
pub async fn ws_ticket(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<WsTicketResponse>, ApiError> {
    let claims = require_existing_user(&state, &headers, Some(peer)).await?;
    let rate_key = format!("ws-ticket:{}", claims.sub);
    state.ip_guard.check(&rate_key, 30, 60)?;
    state.ip_guard.record(&rate_key, 60);

    let now = unix_now();
    if state.ws_tickets.len() > 20_000 {
        state.ws_tickets.retain(|_, t| t.expires_at >= now);
    }
    let ticket = format!(
        "{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );
    state.ws_tickets.insert(
        ticket.clone(),
        WsTicket {
            claims,
            expires_at: now + 45,
        },
    );
    Ok(Json(WsTicketResponse { ticket }))
}

pub async fn list_channels(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ChannelInfo>>, ApiError> {
    let claims = bearer_active(&state, &headers)?;
    let channels = db::list_channels_for_user(&state.db, claims.sub)
        .await
        .map_err(internal)?;
    Ok(Json(channels))
}

/// Returns `Ok(true)` if `user_id` may read/write `channel_id`.
pub async fn can_access_channel(
    state: &AppState,
    user_id: i64,
    channel_id: i64,
) -> Result<bool, sqlx::Error> {
    let Some(ch) = db::get_channel(&state.db, channel_id).await? else {
        return Ok(false);
    };
    if ch.kind == "dm" {
        let Some((a, b)) = db::dm_members(&ch.name) else {
            return Ok(false);
        };
        return Ok((a == user_id || b == user_id) && db::are_friends(&state.db, a, b).await?);
    }
    if ch.kind == "group" {
        return db::is_channel_member(&state.db, channel_id, user_id).await;
    }
    Ok(false)
}

#[derive(Deserialize)]
pub struct MessagesQuery {
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

pub async fn list_messages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(channel_id): Path<i64>,
    Query(query): Query<MessagesQuery>,
) -> Result<Json<Vec<MessageDto>>, ApiError> {
    let claims = bearer_active(&state, &headers)?;
    if !can_access_channel(&state, claims.sub, channel_id)
        .await
        .map_err(internal)?
    {
        return Err((StatusCode::FORBIDDEN, "no access to channel".to_string()));
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let messages = db::list_messages(&state.db, channel_id, query.before, limit)
        .await
        .map_err(internal)?;
    Ok(Json(messages))
}

pub async fn edit_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(message_id): Path<i64>,
    Json(req): Json<EditMessageRequest>,
) -> Result<Json<StatusResponse>, ApiError> {
    let claims = bearer_active(&state, &headers)?;
    let trimmed = req.content.trim();
    if trimmed.is_empty() || trimmed.len() > 4000 {
        return Err((
            StatusCode::BAD_REQUEST,
            "message must be 1-4000 characters".to_string(),
        ));
    }
    let Some((channel_id, edited_at)) =
        db::edit_message(&state.db, message_id, claims.sub, trimmed)
            .await
            .map_err(internal)?
    else {
        return Err((
            StatusCode::NOT_FOUND,
            "message not found or not owned by you".to_string(),
        ));
    };

    if let Some(scope) = hub::channel_scope(&state, claims.sub, channel_id).await {
        state.hub.send(
            scope,
            None,
            &WsServerMsg::MessageEdited {
                channel_id,
                message_id,
                content: trimmed.to_string(),
                edited_at,
            },
        );
    }

    Ok(Json(StatusResponse {
        ok: true,
        message: "Message updated.".to_string(),
    }))
}

pub async fn delete_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(message_id): Path<i64>,
) -> Result<Json<StatusResponse>, ApiError> {
    let claims = bearer_active(&state, &headers)?;
    let Some(channel_id) = db::delete_message(&state.db, message_id, claims.sub)
        .await
        .map_err(internal)?
    else {
        return Err((
            StatusCode::NOT_FOUND,
            "message not found or not owned by you".to_string(),
        ));
    };

    if let Some(scope) = hub::channel_scope(&state, claims.sub, channel_id).await {
        state.hub.send(
            scope,
            None,
            &WsServerMsg::MessageDeleted {
                channel_id,
                message_id,
            },
        );
    }

    Ok(Json(StatusResponse {
        ok: true,
        message: "Message deleted.".to_string(),
    }))
}

/// `POST /api/dm/{user_id}` — open (or create) a direct-message channel with another user.
pub async fn open_dm(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(peer_id): Path<i64>,
) -> Result<Json<ChannelInfo>, ApiError> {
    let claims = require_existing_user(&state, &headers, None).await?;
    if peer_id == claims.sub {
        return Err((StatusCode::BAD_REQUEST, "cannot DM yourself".to_string()));
    }
    if !db::are_friends(&state.db, claims.sub, peer_id)
        .await
        .map_err(internal)?
    {
        return Err((
            StatusCode::FORBIDDEN,
            "you must be friends before messaging".to_string(),
        ));
    }
    let peer_name = db::find_username(&state.db, peer_id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "user not found".to_string()))?;
    let id = db::get_or_create_dm(&state.db, claims.sub, peer_id)
        .await
        .map_err(internal)?;
    state.hub.send(
        hub::Scope::Users(vec![peer_id]),
        None,
        &WsServerMsg::ChannelsUpdated,
    );
    let members = db::channel_members(&state.db, id).await.map_err(internal)?;
    Ok(Json(ChannelInfo {
        id,
        name: peer_name,
        kind: "dm".to_string(),
        peer_user_id: Some(peer_id),
        members,
    }))
}

pub async fn create_group(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateGroupRequest>,
) -> Result<Json<ChannelInfo>, ApiError> {
    let claims = require_existing_user(&state, &headers, None).await?;
    let group_key = format!("group:{}", claims.sub);
    state.ip_guard.check(&group_key, 10, 600)?;
    state.ip_guard.record(&group_key, 600);
    let name = req.name.trim();
    if name.len() < 2 || name.len() > 64 {
        return Err((
            StatusCode::BAD_REQUEST,
            "group name must be 2-64 characters".to_string(),
        ));
    }
    let mut member_ids = req.member_ids;
    member_ids.retain(|id| *id != claims.sub);
    member_ids.sort_unstable();
    member_ids.dedup();
    for id in &member_ids {
        if !db::are_friends(&state.db, claims.sub, *id)
            .await
            .map_err(internal)?
        {
            return Err((
                StatusCode::FORBIDDEN,
                "you can only add friends to a group".to_string(),
            ));
        }
    }
    let id = db::create_group(&state.db, claims.sub, name, &member_ids)
        .await
        .map_err(internal)?;
    if !member_ids.is_empty() {
        state.hub.send(
            hub::Scope::Users(member_ids),
            None,
            &WsServerMsg::ChannelsUpdated,
        );
    }
    let members = db::channel_members(&state.db, id).await.map_err(internal)?;
    Ok(Json(ChannelInfo {
        id,
        name: name.to_string(),
        kind: "group".to_string(),
        peer_user_id: None,
        members,
    }))
}

pub async fn add_group_member(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(channel_id): Path<i64>,
    Json(req): Json<AddGroupMemberRequest>,
) -> Result<Json<ChannelInfo>, ApiError> {
    let claims = require_existing_user(&state, &headers, None).await?;
    let add_key = format!("group-add:{}", claims.sub);
    state.ip_guard.check(&add_key, 30, 300)?;
    state.ip_guard.record(&add_key, 300);
    let Some(ch) = db::get_channel(&state.db, channel_id)
        .await
        .map_err(internal)?
    else {
        return Err((StatusCode::NOT_FOUND, "group not found".to_string()));
    };
    if ch.kind != "group" {
        return Err((StatusCode::BAD_REQUEST, "not a group chat".to_string()));
    }
    if !db::is_channel_member(&state.db, channel_id, claims.sub)
        .await
        .map_err(internal)?
    {
        return Err((StatusCode::FORBIDDEN, "no access to group".to_string()));
    }
    if !db::are_friends(&state.db, claims.sub, req.user_id)
        .await
        .map_err(internal)?
    {
        return Err((
            StatusCode::FORBIDDEN,
            "you can only add friends to a group".to_string(),
        ));
    }
    db::add_group_member(&state.db, channel_id, req.user_id)
        .await
        .map_err(internal)?;
    state.hub.send(
        hub::Scope::Users(vec![req.user_id]),
        None,
        &WsServerMsg::ChannelsUpdated,
    );
    let members = db::channel_members(&state.db, channel_id)
        .await
        .map_err(internal)?;
    Ok(Json(ChannelInfo {
        id: channel_id,
        name: ch.name,
        kind: "group".to_string(),
        peer_user_id: None,
        members,
    }))
}

/// `DELETE /api/account` — permanently deletes the authenticated user's account and personal data.
pub async fn delete_account(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<StatusResponse>, ApiError> {
    let claims = bearer_active(&state, &headers)?;
    state.revoked_users.insert(claims.sub, unix_now());
    let _ = state.hub.leave_voice(claims.sub);
    state.hub.online_users.remove(&claims.sub);
    state.hub.friend_cache.remove(&claims.sub);
    state.hub.send(
        hub::Scope::Users(vec![claims.sub]),
        None,
        &WsServerMsg::Error {
            message: "Account permanently deleted.".to_string(),
        },
    );

    let former_friends = db::delete_user_account(&state.db, claims.sub)
        .await
        .map_err(internal)?;
    if !former_friends.is_empty() {
        state.hub.send(
            hub::Scope::Users(former_friends.clone()),
            None,
            &WsServerMsg::FriendsUpdated,
        );
        state.hub.send(
            hub::Scope::Users(former_friends),
            None,
            &WsServerMsg::ChannelsUpdated,
        );
    }
    state.hub.broadcast_presence();

    Ok(Json(StatusResponse {
        ok: true,
        message: "Account and personal data deleted.".to_string(),
    }))
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_issue_and_verify_round_trip() {
        let secret = "super_secret_test_key_123456";
        let token = issue_jwt(secret, 7, "lukas", "lukas@example.com").expect("issue jwt");
        let claims = verify_jwt(secret, &token).expect("verify jwt");
        assert_eq!(claims.sub, 7);
        assert_eq!(claims.username, "lukas");
        assert_eq!(claims.email, "lukas@example.com");
        assert!(verify_jwt("wrong_secret_1234567890", &token).is_err());
    }

    #[test]
    fn ip_guard_record_and_rate_limit_never_deadlocks() {
        let guard = IpGuard::new();
        assert!(guard.check("login:1.2.3.4", 2, 900).is_ok());
        guard.record("login:1.2.3.4", 900);
        assert!(guard.check("login:1.2.3.4", 2, 900).is_ok());
        guard.record("login:1.2.3.4", 900);
        assert!(guard.check("login:1.2.3.4", 2, 900).is_err());
        guard.clear("login:1.2.3.4");
        assert!(guard.check("login:1.2.3.4", 2, 900).is_ok());
    }

    #[test]
    fn forwarded_ip_ignores_spoofed_headers_and_leftmost_xff() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", "9.9.9.9".parse().unwrap());
        headers.insert("x-forwarded-for", "8.8.8.8, 203.0.113.42".parse().unwrap());
        // Direct public TCP peer must ignore proxy headers completely.
        let public_peer: SocketAddr = "198.51.100.7:12345".parse().unwrap();
        assert_eq!(
            extract_client_ip(&headers, Some(public_peer)),
            "198.51.100.7"
        );
        // Behind trusted internal Render/Nginx proxy hop, pick rightmost non-internal XFF IP.
        let proxy_peer: SocketAddr = "10.0.1.5:8080".parse().unwrap();
        assert_eq!(
            extract_client_ip(&headers, Some(proxy_peer)),
            "203.0.113.42"
        );
    }

    #[test]
    fn ip_fingerprint_binds_subnet_and_treats_loopback_uniformly() {
        let secret = "super_secret_test_key_123456";
        assert_eq!(ip_fingerprint(secret, "127.0.0.1"), ip_fingerprint(secret, "::1"));
        assert_eq!(
            ip_fingerprint(secret, "203.0.113.10"),
            ip_fingerprint(secret, "203.0.113.99")
        );
        assert_ne!(
            ip_fingerprint(secret, "203.0.113.10"),
            ip_fingerprint(secret, "198.51.100.10")
        );
        assert_ne!(
            ip_fingerprint("other_secret_1234567890", "203.0.113.10"),
            ip_fingerprint(secret, "203.0.113.10")
        );
    }
}
