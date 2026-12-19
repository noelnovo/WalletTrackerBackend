use crate::{
    App, Config, Error, Input, UNAVAILABLE,
    auth::{Session, digest},
    bad,
    finance::{identifier, payload},
};
use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{
    Connection, MySqlConnection, Row,
    mysql::{MySqlConnectOptions, MySqlRow},
};
use std::{fmt::Write, time::Duration};

async fn settings(app: &Config) -> Value {
    let mut values = json!({"currencies":["EUR","USD","GBP"],
        "record_kinds":["category","expense","bill","debt","person"]});
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT `key`,CAST(`value` AS CHAR) FROM AppProperty",
    )
    .fetch_all(&app.db)
    .await
    .unwrap_or_default();
    for (key, text) in rows {
        if let Ok(Value::Array(items)) = serde_json::from_str(&text) {
            if !items.is_empty() {
                values[key] = Value::Array(items);
            }
        }
    }
    values
}

pub async fn properties(State(app): State<App>, _: Session) -> Json<Value> {
    Json(settings(&app).await)
}

// Never USE a tenant schema on a shared admin connection. Each request gets
// its own connection using only that user's stored tenant credentials.
async fn connect(app: &Config, session: &Session) -> Result<MySqlConnection, Error> {
    let (username, password): (String, String) =
        sqlx::query_as("SELECT db_username,db_password FROM `User` WHERE id=?")
            .bind(session.user)
            .fetch_one(&app.db)
            .await?;
    if username.is_empty() || password.is_empty() {
        return Err(UNAVAILABLE);
    }
    let options = MySqlConnectOptions::new()
        .host(&app.host)
        .database(&format!("{}_u{}", app.database, session.user))
        .username(&username)
        .password(&password);
    Ok(tokio::time::timeout(
        Duration::from_secs(10),
        MySqlConnection::connect_with(&options),
    )
    .await
    .map_err(|_| UNAVAILABLE)??)
}

fn record(row: MySqlRow) -> Result<Value, Error> {
    let text: String = row.try_get("body")?;
    let body: Value = serde_json::from_str(&text).map_err(|_| UNAVAILABLE)?;
    Ok(
        json!({"id":row.try_get::<String,_>("id")?,"kind":row.try_get::<String,_>("kind")?,
        "version":row.try_get::<i32,_>("version")?,"revision":row.try_get::<i64,_>("revision")?,
        "deleted":row.try_get::<bool,_>("deleted")?,"payload":body}),
    )
}

#[derive(Deserialize)]
pub struct Page {
    cursor: Option<i64>,
    limit: Option<i64>,
}

pub async fn pull(
    State(app): State<App>,
    session: Session,
    query: Result<Query<Page>, QueryRejection>,
) -> Result<Json<Value>, Error> {
    const INVALID: Error = Error(StatusCode::BAD_REQUEST, "Invalid cursor or limit (1–200)");
    let Query(page) = query.map_err(|_| INVALID)?;
    let cursor = page.cursor.unwrap_or(0);
    let limit = page.limit.unwrap_or(100);
    if cursor < 0 || !(1..=200).contains(&limit) {
        return Err(INVALID);
    }
    let _permit = app.tenants.acquire().await.map_err(|_| UNAVAILABLE)?;
    let mut conn = connect(&app, &session).await?;
    let mut tx = conn.begin().await?;
    let upper: i64 = sqlx::query_scalar("SELECT revision FROM SyncClock WHERE id=1")
        .fetch_one(&mut *tx)
        .await?;
    if cursor > upper {
        return Err(Error(
            StatusCode::CONFLICT,
            "Cursor ahead of server; resync required",
        ));
    }
    let rows = sqlx::query(
        "SELECT id,kind,version,revision,deleted,CAST(payload AS CHAR) AS body
        FROM SyncRecord WHERE revision>? AND revision<=? ORDER BY revision LIMIT ?",
    )
    .bind(cursor)
    .bind(upper)
    .bind(limit + 1)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let more = rows.len() > limit as usize;
    let records = rows
        .into_iter()
        .take(limit as usize)
        .map(record)
        .collect::<Result<Vec<_>, _>>()?;
    let next = if more {
        records[limit as usize - 1]["revision"]
            .as_i64()
            .ok_or(UNAVAILABLE)?
    } else {
        upper
    };
    Ok(Json(
        json!({"records":records,"cursor":next,"has_more":more}),
    ))
}

// Existing receipts use Python json.dumps(sort_keys=True, separators=(',', ':'))
// with ensure_ascii. Sort explicitly even if serde_json's preserve_order is enabled.
fn fingerprint(operation: &Value) -> String {
    let mut sorted = operation.clone();
    sorted.sort_all_objects();
    let mut ascii = String::new();
    for unit in sorted.to_string().encode_utf16() {
        if unit < 127 {
            ascii.push(unit as u8 as char);
        } else {
            write!(ascii, "\\u{unit:04x}").unwrap();
        }
    }
    digest(ascii)
}

async fn validate_reference(
    conn: &mut MySqlConnection,
    kind: &str,
    body: &Value,
) -> Result<(), Error> {
    let (target, field, message) = match kind {
        "expense" => ("category", "category_id", "Choose an active category"),
        "debt" => ("person", "person_id", "Choose an active person"),
        _ => return Ok(()),
    };
    if sqlx::query("SELECT id FROM SyncRecord WHERE id=? AND kind=? AND deleted=0")
        .bind(identifier(&body[field])?)
        .bind(target)
        .fetch_optional(conn)
        .await?
        .is_none()
    {
        return Err(bad(message));
    }
    Ok(())
}

async fn ensure_empty(conn: &mut MySqlConnection, kind: &str, id: &str) -> Result<(), Error> {
    let (child, path, message) = match kind {
        "category" => (
            "expense",
            "$.category_id",
            "Move or delete category expenses first",
        ),
        "person" => (
            "debt",
            "$.person_id",
            "Move or delete the person's debts first",
        ),
        _ => return Ok(()),
    };
    if sqlx::query(
        "SELECT id FROM SyncRecord WHERE kind=? AND deleted=0
        AND JSON_UNQUOTE(JSON_EXTRACT(payload,?))=? LIMIT 1",
    )
    .bind(child)
    .bind(path)
    .bind(id)
    .fetch_optional(conn)
    .await?
    .is_some()
    {
        return Err(bad(message));
    }
    Ok(())
}

async fn apply(
    conn: &mut MySqlConnection,
    revision: &mut i64,
    op: &Value,
    currencies: &[Value],
) -> Result<Value, Error> {
    let operation = identifier(&op["operation_id"])?;
    let id = identifier(&op["id"])?;
    let base = op["base_version"]
        .as_i64()
        .filter(|n| (0..=i32::MAX as i64).contains(n))
        .ok_or(bad("Integer outside allowed range"))?;
    let kind = op["kind"]
        .as_str()
        .filter(|k| matches!(*k, "category" | "expense" | "person" | "debt" | "bill"))
        .ok_or(bad("Invalid kind or deleted flag"))?;
    let deleted = op
        .get("deleted")
        .map_or(Some(false), Value::as_bool)
        .ok_or(bad("Invalid kind or deleted flag"))?;
    let hash = fingerprint(op);
    let receipt: Option<(String, String)> =
        sqlx::query_as("SELECT digest,CAST(result AS CHAR) FROM SyncReceipt WHERE id=?")
            .bind(operation)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some((stored, result)) = receipt {
        if hash != stored {
            return Err(bad("Operation id reused with different content"));
        }
        return serde_json::from_str(&result).map_err(|_| UNAVAILABLE);
    }
    let remote = sqlx::query(
        "SELECT id,kind,version,revision,deleted,CAST(payload AS CHAR) AS body
        FROM SyncRecord WHERE id=?",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .map(record)
    .transpose()?;
    let conflict = match &remote {
        Some(row) => row["version"] != base || row["kind"] != kind,
        None => base != 0,
    };
    let result = if conflict {
        json!({"operation_id":operation,"status":"conflict","remote":remote})
    } else {
        let body = if deleted {
            ensure_empty(conn, kind, id).await?;
            remote
                .map(|mut r| r["payload"].take())
                .unwrap_or_else(|| json!({}))
        } else {
            let body = payload(kind, &op["payload"], currencies)?;
            validate_reference(conn, kind, &body).await?;
            body
        };
        *revision = revision.checked_add(1).ok_or(UNAVAILABLE)?;
        let version = i32::try_from(base + 1).map_err(|_| bad("Version exhausted"))?;
        if base == 0 {
            sqlx::query("INSERT INTO SyncRecord (id,kind,version,revision,deleted,payload) VALUES (?,?,?,?,?,?)")
                .bind(id).bind(kind).bind(version).bind(*revision).bind(deleted).bind(body.to_string()).execute(&mut *conn).await?;
        } else {
            sqlx::query(
                "UPDATE SyncRecord SET version=?,revision=?,deleted=?,payload=? WHERE id=?",
            )
            .bind(version)
            .bind(*revision)
            .bind(deleted)
            .bind(body.to_string())
            .bind(id)
            .execute(&mut *conn)
            .await?;
        }
        json!({"operation_id":operation,"status":"applied","record":{"id":id,"kind":kind,
            "version":version,"revision":*revision,"deleted":deleted,"payload":body}})
    };
    sqlx::query("INSERT INTO SyncReceipt (id,digest,result) VALUES (?,?,?)")
        .bind(operation)
        .bind(hash)
        .bind(result.to_string())
        .execute(conn)
        .await?;
    Ok(result)
}

pub async fn push(
    State(app): State<App>,
    session: Session,
    Input(data): Input,
) -> Result<Json<Value>, Error> {
    let operations = data["operations"]
        .as_array()
        .filter(|v| (1..=100).contains(&v.len()))
        .ok_or(bad("Provide 1–100 operations"))?;
    let values = settings(&app).await;
    let currencies = values["currencies"].as_array().ok_or(UNAVAILABLE)?;
    let _permit = app.tenants.acquire().await.map_err(|_| UNAVAILABLE)?;
    let mut conn = connect(&app, &session).await?;
    let mut tx = conn.begin().await?;
    // The first read locks this tenant's clock. Receipts, records and clock
    // become visible together; any validation or SQL error rolls back the batch.
    let mut revision: i64 =
        sqlx::query_scalar("SELECT revision FROM SyncClock WHERE id=1 FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
    let mut results = Vec::with_capacity(operations.len());
    for operation in operations {
        results.push(apply(&mut tx, &mut revision, operation, currencies).await?);
    }
    sqlx::query("UPDATE SyncClock SET revision=? WHERE id=1")
        .bind(revision)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({"results":results})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_receipt_with_unicode_and_nested_keys() {
        let op = json!({"z":"é💰\u{7f}","a":[true,{"b":123}]});
        assert_eq!(
            fingerprint(&op),
            "7683a8ca3c96f441816bc149ee5e15d063a49e10723c4964ec0785ffc57d5e4d"
        );
    }
}
