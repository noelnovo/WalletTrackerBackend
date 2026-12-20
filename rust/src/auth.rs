use crate::{App, Error, Input, UNAVAILABLE, now};
use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::{StatusCode, request::Parts},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use ring::{
    digest, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{MySqlConnection, Row};
use std::{num::NonZeroU32, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;

const AUTH: Error = Error(StatusCode::UNAUTHORIZED, "Authentication required");
const INVALID: Error = Error(StatusCode::UNAUTHORIZED, "Invalid credentials");
const REFRESH: Error = Error(StatusCode::UNAUTHORIZED, "Invalid refresh token");
const ISSUER: &str = "wallettracker";
const AUDIENCE: &str = "wallettracker-v2";
const MODERN: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
const LEGACY: NonZeroU32 = NonZeroU32::new(100_000).unwrap();
static PASSWORD_WORK: Semaphore = Semaphore::const_new(2);
static PROVISIONING: Semaphore = Semaphore::const_new(1);

pub fn digest(data: impl AsRef<[u8]>) -> String {
    hex::encode(digest::digest(&digest::SHA256, data.as_ref()))
}

fn random<const N: usize>() -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| UNAVAILABLE)?;
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
struct Claims {
    sub: String,
    sid: String,
    iat: i64,
    exp: i64,
    iss: String,
    aud: String,
    token_use: String,
}

pub struct Identity(EncodingKey, DecodingKey);

impl Identity {
    pub fn load(private: &[u8], public: &[u8]) -> Result<Self, Error> {
        let keys = Self(
            EncodingKey::from_rsa_pem(private).map_err(|_| UNAVAILABLE)?,
            DecodingKey::from_rsa_pem(public).map_err(|_| UNAVAILABLE)?,
        );
        // Validate the actual signing algorithm and key pair before accepting requests.
        keys.verify(&keys.access(0, "startup")?)?;
        Ok(keys)
    }

    fn access(&self, id: i64, sid: &str) -> Result<String, Error> {
        let iat = now();
        let claims = Claims {
            sub: id.to_string(),
            sid: sid.into(),
            iat,
            exp: iat + 300,
            iss: ISSUER.into(),
            aud: AUDIENCE.into(),
            token_use: "access".into(),
        };
        encode(&Header::new(Algorithm::RS256), &claims, &self.0).map_err(|_| UNAVAILABLE)
    }

    fn verify(&self, token: &str) -> Result<Claims, Error> {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[AUDIENCE]);
        let claims = decode::<Claims>(token, &self.1, &validation)
            .map_err(|_| AUTH)?
            .claims;
        let time = now();
        if claims.token_use != "access" || claims.iat > time || claims.exp <= time {
            return Err(AUTH);
        }
        Ok(claims)
    }
}

pub struct Session {
    pub user: i64,
    sid: String,
}

impl FromRequestParts<App> for Session {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let token = parts
            .headers
            .get("authorization")
            .and_then(|s| s.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .ok_or(AUTH)?;
        let claims = app.keys.verify(token)?;
        let user: i64 = sqlx::query_scalar(
            "SELECT CAST(s.user_id AS SIGNED) FROM ApiSession s
            JOIN `User` u ON u.id=s.user_id WHERE s.id=? AND NOT s.revoked AND s.expires>?",
        )
        .bind(&claims.sid)
        .bind(now())
        .fetch_optional(&app.db)
        .await?
        .ok_or(AUTH)?;
        if user.to_string() != claims.sub {
            return Err(AUTH);
        }
        Ok(Self {
            user,
            sid: claims.sid,
        })
    }
}

async fn tokens(
    conn: &mut MySqlConnection,
    app: &App,
    sid: &str,
    id: i64,
) -> Result<Json<Value>, Error> {
    let refresh = URL_SAFE_NO_PAD.encode(random::<32>()?);
    sqlx::query("INSERT INTO RefreshGrant (digest,session_id,used) VALUES (?,?,0)")
        .bind(digest(&refresh))
        .bind(sid)
        .execute(conn)
        .await?;
    Ok(Json(
        json!({"access_token":app.keys.access(id, sid)?,"refresh_token":refresh,
        "expires_in":300,"user_id":id.to_string()}),
    ))
}

fn derive(password: &str, salt: &[u8]) -> (String, String) {
    let mut output = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        MODERN,
        salt,
        password.as_bytes(),
        &mut output,
    );
    (format!("v2:{}", hex::encode(salt)), hex::encode(output))
}

// None as input means registration or comparable work for an unknown user.
// None as output means a verified hash already using the current format.
async fn password_work(
    password: String,
    stored: Option<(String, String)>,
) -> Result<Option<(String, String)>, Error> {
    let permit = PASSWORD_WORK.acquire().await.map_err(|_| UNAVAILABLE)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if let Some((salt, hash)) = stored {
            let modern = salt.strip_prefix("v2:");
            let bytes = hex::decode(modern.unwrap_or(&salt)).map_err(|_| INVALID)?;
            let expected = hex::decode(hash).map_err(|_| INVALID)?;
            if expected.len() != 32 {
                return Err(INVALID);
            }
            pbkdf2::verify(
                pbkdf2::PBKDF2_HMAC_SHA256,
                if modern.is_some() { MODERN } else { LEGACY },
                &bytes,
                password.as_bytes(),
                &expected,
            )
            .map_err(|_| INVALID)?;
            if modern.is_some() {
                return Ok(None);
            }
        }
        Ok(Some(derive(&password, &random::<16>()?)))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

pub async fn login(State(app): State<App>, Input(data): Input) -> Result<Json<Value>, Error> {
    let name = data["username"]
        .as_str()
        .filter(|s| (1..=128).contains(&s.chars().count()))
        .ok_or(INVALID)?;
    let password = data["password"]
        .as_str()
        .filter(|s| (1..=1024).contains(&s.chars().count()))
        .ok_or(INVALID)?;
    let row: Option<(i64, String, String)> =
        sqlx::query_as("SELECT CAST(id AS SIGNED),salt,password FROM `User` WHERE username=?")
            .bind(name)
            .fetch_optional(&app.db)
            .await?;
    let Some((id, salt, hash)) = row else {
        password_work(password.into(), None).await?;
        return Err(INVALID);
    };
    let upgrade = password_work(password.into(), Some((salt.clone(), hash.clone()))).await?;
    let mut tx = app.db.begin().await?;
    if let Some((new_salt, new_hash)) = upgrade {
        sqlx::query("UPDATE `User` SET salt=?,password=? WHERE id=? AND salt=? AND password=?")
            .bind(new_salt)
            .bind(new_hash)
            .bind(id)
            .bind(salt)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
    }
    let sid = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO ApiSession (id,user_id,expires,revoked) VALUES (?,?,?,0)")
        .bind(&sid)
        .bind(id)
        .bind(now() + 30 * 86400)
        .execute(&mut *tx)
        .await?;
    let result = tokens(&mut tx, &app, &sid, id).await?;
    tx.commit().await?;
    Ok(result)
}

pub async fn register(
    State(app): State<App>,
    Input(data): Input,
) -> Result<(StatusCode, Json<Value>), Error> {
    if !app.register {
        return Err(Error(StatusCode::FORBIDDEN, "Registration disabled"));
    }
    const RULES: Error = Error(
        StatusCode::BAD_REQUEST,
        "Use a username of 3–128 characters and a password of 12–1024 characters",
    );
    let name = data["username"]
        .as_str()
        .filter(|s| s.trim() == *s && (3..=128).contains(&s.chars().count()))
        .ok_or(RULES)?;
    let password = data["password"]
        .as_str()
        .filter(|s| (12..=1024).contains(&s.chars().count()))
        .ok_or(RULES)?;
    let (salt, hash) = password_work(password.into(), None)
        .await?
        .ok_or(UNAVAILABLE)?;
    let _guard = PROVISIONING.acquire().await.map_err(|_| UNAVAILABLE)?;
    let id = sqlx::query(
        "INSERT INTO `User` (username,password,salt,private_key,public_key,client_public_key)
        VALUES (?,?,?,'','','')",
    )
    .bind(name)
    .bind(hash)
    .bind(salt)
    .execute(&app.db)
    .await
    .map_err(|e| {
        if e.as_database_error()
            .is_some_and(|d| d.is_unique_violation())
        {
            Error(StatusCode::CONFLICT, "Unable to register this account")
        } else {
            UNAVAILABLE
        }
    })?
    .last_insert_id();
    let secret = URL_SAFE_NO_PAD.encode(random::<32>()?);
    if !matches!(
        tokio::time::timeout(
            Duration::from_secs(60),
            crate::migration::provision(&app, id, &secret)
        )
        .await,
        Ok(Ok(()))
    ) {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Account provisioning failed; contact the administrator",
        ));
    }
    Ok((StatusCode::CREATED, Json(json!({"registered":true}))))
}

pub async fn refresh(State(app): State<App>, Input(data): Input) -> Result<Json<Value>, Error> {
    let raw = data["refresh_token"]
        .as_str()
        .filter(|s| (32..=256).contains(&s.chars().count()))
        .ok_or(REFRESH)?;
    let key = digest(raw);
    let sid: String = sqlx::query_scalar("SELECT session_id FROM RefreshGrant WHERE digest=?")
        .bind(&key)
        .fetch_optional(&app.db)
        .await?
        .ok_or(REFRESH)?;
    let mut tx = app.db.begin().await?;
    // Always lock session before grant, including concurrent rotations of different grants.
    let row = sqlx::query("SELECT CAST(user_id AS SIGNED) AS uid,expires,revoked FROM ApiSession WHERE id=? FOR UPDATE")
        .bind(&sid).fetch_optional(&mut *tx).await?.ok_or(REFRESH)?;
    let used: bool = sqlx::query_scalar(
        "SELECT used FROM RefreshGrant WHERE digest=? AND session_id=? FOR UPDATE",
    )
    .bind(&key)
    .bind(&sid)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(REFRESH)?;
    if used {
        sqlx::query("UPDATE ApiSession SET revoked=1 WHERE id=?")
            .bind(sid)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Err(Error(
            StatusCode::UNAUTHORIZED,
            "Refresh token reused; sign in again",
        ));
    }
    if row.try_get::<bool, _>("revoked")? || row.try_get::<i64, _>("expires")? <= now() {
        return Err(Error(StatusCode::UNAUTHORIZED, "Session expired"));
    }
    sqlx::query("UPDATE RefreshGrant SET used=1 WHERE digest=?")
        .bind(key)
        .execute(&mut *tx)
        .await?;
    let result = tokens(&mut tx, &app, &sid, row.try_get("uid")?).await?;
    tx.commit().await?;
    Ok(result)
}

pub async fn logout(State(app): State<App>, session: Session) -> Result<Json<Value>, Error> {
    sqlx::query("UPDATE ApiSession SET revoked=1 WHERE id=?")
        .bind(session.sid)
        .execute(&app.db)
        .await?;
    Ok(Json(json!({"logged_out":true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn managed_rsa_formats_and_http_guards() {
        use axum::{body::Body, extract::ConnectInfo, http::Request};
        use rsa::{
            RsaPrivateKey,
            pkcs1::EncodeRsaPrivateKey,
            pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding},
        };
        use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
        use std::{net::SocketAddr, sync::Arc};
        use tower::ServiceExt;

        let key = RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
        let public = key
            .to_public_key()
            .to_public_key_pem(LineEnding::LF)
            .unwrap();
        let legacy = key.to_pkcs1_pem(LineEnding::LF).unwrap();
        let modern = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let first = Identity::load(legacy.as_bytes(), public.as_bytes()).unwrap();
        let keys = Identity::load(modern.as_bytes(), public.as_bytes()).unwrap();
        let token = first.access(42, "synthetic").unwrap();
        assert_eq!(keys.verify(&token).unwrap().sub, "42");
        assert!(Identity::load(modern.as_bytes(), &[]).is_err());
        let config = Arc::new(crate::Config {
            db: MySqlPoolOptions::new().connect_lazy_with(MySqlConnectOptions::new()),
            host: String::new(),
            database: String::new(),
            keys,
            register: false,
            proxies: vec![],
            revision: "test".parse().unwrap(),
            tenants: Semaphore::new(1),
        });
        let denied = register(State(config.clone()), Input(json!({})))
            .await
            .unwrap_err();
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        let mut config = config;
        Arc::get_mut(&mut config).unwrap().register = true;
        for data in [
            json!({}),
            json!({"username":"abc"}),
            json!({"username":" a ","password":Uuid::new_v4().to_string()}),
            json!({"password":Uuid::new_v4().to_string()}),
        ] {
            assert_eq!(
                register(State(config.clone()), Input(data))
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST
            );
        }
        let app = crate::router(config);
        for (path, status) in [
            ("/api/v1/health", 200),
            ("/api/v1/login/", 410),
            ("/api/v2/properties", 401),
            ("/api/v2/sync", 401),
        ] {
            let req = Request::builder()
                .uri(path)
                .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.headers()["x-wallettracker-revision"], "test");
        }
    }

    #[tokio::test]
    async fn verifies_both_formats_and_only_upgrades_legacy() {
        let sample = Uuid::new_v4().to_string();
        let salt = random::<16>().unwrap();
        let mut hash = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            LEGACY,
            &salt,
            sample.as_bytes(),
            &mut hash,
        );
        let old = (hex::encode(salt), hex::encode(hash));
        let modern = password_work(sample.clone(), Some(old))
            .await
            .unwrap()
            .unwrap();
        assert!(modern.0.starts_with("v2:"));
        assert!(
            password_work(sample, Some(modern.clone()))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            password_work(Uuid::new_v4().to_string(), Some(modern))
                .await
                .is_err()
        );
    }
}
