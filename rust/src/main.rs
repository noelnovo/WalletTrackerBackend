mod auth;
mod finance;
mod migration;
mod sync;

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Request, State},
    http::{HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use ipnet::IpNet;
use serde_json::{Value, json};
use sqlx::{
    MySqlPool,
    mysql::{MySqlConnectOptions, MySqlPoolOptions},
};
use std::{
    env, fs,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug)]
struct Error(StatusCode, &'static str);

fn bad(message: &'static str) -> Error {
    Error(StatusCode::BAD_REQUEST, message)
}

const UNAVAILABLE: Error = Error(
    StatusCode::SERVICE_UNAVAILABLE,
    "Service temporarily unavailable",
);

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        UNAVAILABLE
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

// The legacy silent JSON reader treats absent/malformed JSON as an empty object.
// Preserve each endpoint's own error status without swallowing size violations.
struct Input(Value);

impl FromRequest<App> for Input {
    type Rejection = Error;

    async fn from_request(req: Request, app: &App) -> Result<Self, Error> {
        match Json::<Value>::from_request(req, app).await {
            Ok(Json(data)) => Ok(Self(data)),
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                Err(Error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large"))
            }
            Err(_) => Ok(Self(Value::Null)),
        }
    }
}

struct Config {
    db: MySqlPool,
    host: String,
    database: String,
    keys: auth::Identity,
    register: bool,
    proxies: Vec<IpNet>,
    revision: HeaderValue,
    tenants: tokio::sync::Semaphore,
}
type App = Arc<Config>;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("invalid clock")
        .as_secs() as i64
}

fn required(name: &str) -> Result<String, Error> {
    env::var(name)
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or(UNAVAILABLE)
}

fn pem(name: &str) -> Result<Vec<u8>, Error> {
    let path = required(name)?;
    if fs::metadata(&path).map_err(|_| UNAVAILABLE)?.len() > 65536 {
        return Err(UNAVAILABLE);
    }
    fs::read(path).map_err(|_| UNAVAILABLE)
}

fn config() -> Result<App, Error> {
    required("WALLET_TRACKER_SECRET")?;
    let keys = auth::Identity::load(
        &pem("WALLET_TRACKER_PRIVATE_KEY_FILE")?,
        &pem("WALLET_TRACKER_PUBLIC_KEY_FILE")?,
    )?;
    let host = env::var("WALLET_TRACKER_DB_HOST").unwrap_or_else(|_| "db".into());
    let database = env::var("DATABASE_NAME").unwrap_or_else(|_| "wallet_tracker".into());
    if database.is_empty()
        || !database
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(UNAVAILABLE);
    }
    let options = MySqlConnectOptions::new()
        .host(&host)
        .database(&database)
        .username(&env::var("WALLET_TRACKER_DB_USER").unwrap_or_else(|_| "root".into()))
        .password(&required("DATABASE_ROOT_PASSWORD")?);
    let db = MySqlPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(4))
        .connect_lazy_with(options);
    let register = env::var("ENABLE_REGISTER").is_ok_and(|v| v.eq_ignore_ascii_case("true"));
    let proxies = env::var("WALLET_TRACKER_TRUSTED_PROXIES")
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| UNAVAILABLE)?;
    let revision = env::var("APP_BUILD_REVISION")
        .unwrap_or_else(|_| "unknown".into())
        .parse()
        .map_err(|_| UNAVAILABLE)?;
    Ok(Arc::new(Config {
        db,
        host,
        database,
        keys,
        register,
        proxies,
        revision,
        tenants: tokio::sync::Semaphore::new(8),
    }))
}

fn address(peer: IpAddr, proxies: &[IpNet], forwarded: Option<&str>) -> IpAddr {
    if proxies.iter().any(|net| net.contains(&peer)) {
        forwarded
            .and_then(|s| s.rsplit(',').next()?.trim().parse().ok())
            .unwrap_or(peer)
    } else {
        peer
    }
}

async fn throttle(app: &Config, action: &str, ip: IpAddr) -> Result<Option<i64>, Error> {
    let (limit, period): (i32, i64) = match action {
        "login" => (10, 300),
        "register" => (3, 3600),
        "refresh" => (30, 300),
        _ => return Ok(None),
    };
    let time = now();
    let bucket = time / period;
    let expires = (bucket + 1) * period;
    let id = auth::digest(format!("{action}:{ip}:{bucket}"));
    // Keep the expiry-index delete outside the upsert transaction (gap locks).
    sqlx::query("DELETE FROM RateBucket WHERE expires<?")
        .bind(time - 3600)
        .execute(&app.db)
        .await?;
    let mut tx = app.db.begin().await?;
    sqlx::query(
        "INSERT INTO RateBucket (id,hits,expires) VALUES (?,1,?)
        ON DUPLICATE KEY UPDATE hits=IF(hits<=?,hits+1,hits)",
    )
    .bind(&id)
    .bind(expires)
    .bind(limit)
    .execute(&mut *tx)
    .await?;
    let hits: i32 = sqlx::query_scalar("SELECT hits FROM RateBucket WHERE id=?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((hits > limit).then_some(expires - time))
}

async fn security(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let forwarded = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    let ip = address(peer.ip(), &app.proxies, forwarded);
    let action = req.uri().path().strip_prefix("/api/v2/").unwrap_or("");
    let decision = if req.method() == Method::POST {
        throttle(&app, action, ip).await
    } else {
        Ok(None)
    };
    let mut response = match decision {
        Ok(None) => next.run(req).await,
        Ok(Some(wait)) => {
            let mut response = Error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Try again later.",
            )
            .into_response();
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from(wait));
            response
        }
        Err(_) => Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Authentication temporarily unavailable",
        )
        .into_response(),
    };
    let headers = response.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
    );
    headers.insert("x-wallettracker-revision", app.revision.clone());
    response
}

async fn health() -> Json<Value> {
    Json(json!({"success":true,"message":"Success","data":null}))
}

async fn ready(State(app): State<App>) -> Response {
    if sqlx::query("SELECT 1").execute(&app.db).await.is_ok() {
        health().await.into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"success":false,"message":"Internal server error","data":null})),
        )
            .into_response()
    }
}

fn router(app: App) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/ready", get(ready))
        .route(
            "/api/v1/{*path}",
            any(async || {
                Error(
                    StatusCode::GONE,
                    "Update WalletTracker to version 3 or newer",
                )
            }),
        )
        .route("/api/v2/login", post(auth::login))
        .route("/api/v2/register", post(auth::register))
        .route("/api/v2/refresh", post(auth::refresh))
        .route("/api/v2/logout", post(auth::logout))
        .route("/api/v2/properties", get(sync::properties))
        .route("/api/v2/sync", get(sync::pull).post(sync::push))
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), security))
        .with_state(app)
}

#[tokio::main(worker_threads = 2)]
async fn main() -> std::io::Result<()> {
    let app = config().map_err(|_| std::io::Error::other("Invalid managed runtime inputs"))?;
    match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => (),
        [command] if command == "migrate" => {
            return migration::run(&app).await.map_err(|_| {
                std::io::Error::other(
                    "Migration refused or failed; review checkpoints and database state",
                )
            });
        }
        _ => return Err(std::io::Error::other("Invalid command")),
    }
    let listener = tokio::net::TcpListener::bind("0.0.0.0:5000").await?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    axum::serve(
        listener,
        router(app).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        term.recv().await;
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_trusted_peers_supply_last_hop() {
        let peer = "192.0.2.1".parse().unwrap();
        let nets = ["192.0.2.1/32".parse().unwrap()];
        let forwarded = Some("192.0.2.2, 203.0.113.5");
        assert_eq!(address(peer, &[], forwarded), peer);
        assert_eq!(address(peer, &nets, Some("bad")), peer);
        assert_eq!(address(peer, &nets, forwarded).to_string(), "203.0.113.5");
    }
}
