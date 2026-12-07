mod auth;
mod avatar;
mod db;
mod friends;
mod hub;
mod images;

use axum::extract::{DefaultBodyLimit, Request};
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::{Html, Response};
use axum::routing::{get, post};
use axum::Router;
use dashmap::DashMap;
use sqlx::PgPool;
use std::env;
use std::net::SocketAddr;
use std::sync::Arc;

/// Baseline browser hardening. The web client is served same-origin, so a
/// strict CSP is possible; `unsafe-inline` remains because the app is a single
/// inline HTML document with inline event handlers.
async fn security_headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    let mut set = |name: &'static str, value: &'static str| {
        headers.insert(HeaderName::from_static(name), HeaderValue::from_static(value));
    };
    set("x-content-type-options", "nosniff");
    set("x-frame-options", "DENY");
    set("referrer-policy", "no-referrer");
    set(
        "permissions-policy",
        "camera=(), microphone=(self), display-capture=(self), geolocation=()",
    );
    set(
        "content-security-policy",
        "default-src 'self'; \
         script-src 'self' 'unsafe-inline'; \
         style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob: https://i.ibb.co; \
         media-src 'self' blob:; \
         connect-src 'self' ws: wss:; \
         font-src 'self' data:; \
         frame-ancestors 'none'; \
         base-uri 'none'; \
         form-action 'self'",
    );
    set(
        "strict-transport-security",
        "max-age=31536000; includeSubDomains",
    );
    response
}

pub struct AppState {
    pub db: PgPool,
    pub jwt_secret: String,
    pub hub: hub::RelayHub,
    pub ip_guard: auth::IpGuard,
    pub revoked_users: DashMap<i64, i64>,
    pub ws_tickets: DashMap<String, auth::WsTicket>,
    pub auth_http: reqwest::Client,
    pub http: reqwest::Client,
    pub neon_auth_base_url: String,
    pub neon_auth_origin: String,
    /// ImgBB API key. When absent, images fall back to in-database avatars and
    /// chat image uploads return 503.
    pub imgbb_key: Option<String>,
}

const DEFAULT_NEON_AUTH_BASE_URL: &str =
    "https://ep-lively-haze-baehoxza.neonauth.c-8.eu-central-1.aws.neon.tech/neondb/auth";
const DEFAULT_NEON_AUTH_ORIGIN: &str = "https://skypeline-co.onrender.com";

#[tokio::main]
async fn main() {
    // Local dev: load .env, then Neon's .env.local (both git-ignored).
    // Production (Render/HF): real environment variables take precedence.
    let _ = dotenvy::dotenv();
    let _ = dotenvy::from_path(".env.local");
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "skypeline_server=info,tower_http=info".into()),
        )
        .init();

    let database_url = env::var("DATABASE_URL")
        .expect("DATABASE_URL must be set (run `neon env pull` or see README)");
    // Neon writes the direct/non-pooled URL too. Use it for DDL migrations;
    // pooled connections are for application traffic only.
    let migration_url = env::var("DATABASE_URL_UNPOOLED").ok();
    let jwt_secret = env::var("JWT_SECRET").expect("JWT_SECRET must be set (see README)");
    if jwt_secret.len() < 16 || jwt_secret == "change_me_to_random_secret" {
        panic!("JWT_SECRET is too weak; set a long random secret");
    }
    let port: u16 = env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(7860);
    let neon_auth_base_url =
        env::var("NEON_AUTH_BASE_URL").unwrap_or_else(|_| DEFAULT_NEON_AUTH_BASE_URL.to_string());
    let neon_auth_origin =
        env::var("NEON_AUTH_ORIGIN").unwrap_or_else(|_| DEFAULT_NEON_AUTH_ORIGIN.to_string());
    let imgbb_key = env::var("IMGBB_API_KEY")
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    if imgbb_key.is_some() {
        tracing::info!("external image hosting enabled (ImgBB)");
    } else {
        tracing::warn!("IMGBB_API_KEY is not set; chat images are disabled and avatars stay in Postgres");
    }

    tracing::info!("connecting to PostgreSQL and running migrations...");
    let pool = db::connect_and_migrate(&database_url, migration_url.as_deref())
        .await
        .expect("failed to connect to PostgreSQL");

    let auth_http = reqwest::Client::builder()
        .use_rustls_tls()
        .build()
        .expect("failed to build auth HTTP client");
    let http = auth_http.clone();

    let state = Arc::new(AppState {
        db: pool,
        jwt_secret,
        hub: hub::RelayHub::new(),
        ip_guard: auth::IpGuard::new(),
        revoked_users: DashMap::new(),
        ws_tickets: DashMap::new(),
        auth_http,
        http,
        neon_auth_base_url,
        neon_auth_origin,
        imgbb_key,
    });

    // Periodic Neon Postgres storage pruning so free-tier storage stays lean.
    {
        let db_pool = state.db.clone();
        let max_per_channel: i64 = env::var("MAX_MESSAGES_PER_CHANNEL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(500);
        let retention_days: i64 = env::var("MESSAGE_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
            loop {
                interval.tick().await;
                match db::prune_storage(&db_pool, max_per_channel, retention_days).await {
                    Ok((msgs, auth)) if msgs > 0 || auth > 0 => {
                        tracing::info!(
                            "storage prune: removed {msgs} old message(s), {auth} expired auth row(s)"
                        );
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("storage prune skipped: {e}"),
                }
            }
        });
    }

    // Upload endpoints need a 14 MB limit for base64 photos/avatars, while every
    // other JSON endpoint stays capped at 2 MB to prevent memory exhaustion.
    let upload_routes = Router::new()
        .route("/api/avatar", post(avatar::upload))
        .route("/api/images", post(images::upload))
        .layer(DefaultBodyLimit::max(14 * 1024 * 1024));

    let app = Router::new()
        .route("/", get(|| async { Html(include_str!("../web/index.html")) }))
        .route("/health", get(|| async { "ok" }))
        .route("/api/register", post(auth::register))
        .route("/api/verify-code", post(auth::verify_code))
        .route("/api/resend-code", post(auth::resend_code))
        .route("/api/login", post(auth::login))
        .route("/api/ws-ticket", post(auth::ws_ticket))
        .route("/api/channels", get(auth::list_channels))
        .route(
            "/api/messages/{id}",
            get(auth::list_messages)
                .patch(auth::edit_message)
                .delete(auth::delete_message),
        )
        .route("/api/dm/{user_id}", post(auth::open_dm))
        .route("/api/groups", post(auth::create_group))
        .route(
            "/api/groups/{channel_id}/members",
            post(auth::add_group_member),
        )
        .route("/api/friends/request", post(friends::request))
        .route("/api/friends/respond", post(friends::respond))
        .route("/api/friends", get(friends::list))
        .route("/api/avatar/{user_id}", get(avatar::get))
        .route("/api/images/{id}", get(images::get))
        .merge(upload_routes)
        .route("/api/account", axum::routing::delete(auth::delete_account))
        .route("/ws", get(hub::ws_handler))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        // No CORS layer: the web client is same-origin and the desktop client
        // is not a browser, so cross-origin reads are never required.
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("Wireline relay server listening on http://{addr}");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind port");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("server exited unexpectedly");
}
