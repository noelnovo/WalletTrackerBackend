//! Forward-only equivalents of the existing MariaDB Alembic graph.
//! DDL auto-commits. Never mark an incomplete step as applied or stamp unknown data.
use crate::{Config, Error, UNAVAILABLE};
use rust_decimal::{Decimal, RoundingStrategy, prelude::ToPrimitive};
use serde_json::{Value, json};
use sqlx::{Connection, MySqlConnection, mysql::MySqlConnectOptions};
use std::{env, fs, time::Duration};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Error>;
const MAIN: &[(&str, &str)] = &[
    ("f19f76872f76", include_str!("f19f76872f76.sql")),
    ("d2a100000001", include_str!("d2a100000001.sql")),
    ("d2c100000001", include_str!("d2c100000001.sql")),
];
const TENANT: &[(&str, &str)] = &[
    ("c34bd55b3ea7", include_str!("c34bd55b3ea7.sql")),
    ("d2b100000001", include_str!("d2b100000001.sql")),
];

fn require(condition: bool) -> Result<()> {
    condition.then_some(()).ok_or(UNAVAILABLE)
}

fn legacy_id(kind: &str, id: i64) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("wallettracker:{kind}:{id}").as_bytes(),
    )
    .to_string()
}

fn cents(price: &str) -> Result<i64> {
    Decimal::from_str_exact(price)
        .or_else(|_| Decimal::from_scientific(price))
        .map_err(|_| UNAVAILABLE)?
        .checked_mul(Decimal::from(100))
        .and_then(|d| {
            d.round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero)
                .to_i64()
        })
        .ok_or(UNAVAILABLE)
}

type LegacyRow = (i64, String, Option<String>, Option<String>, Option<i64>);

async fn legacy_page(conn: &mut MySqlConnection, kind: &str, last: i64) -> Result<Vec<LegacyRow>> {
    // MariaDB's text representation of FLOAT is the legacy migration input.
    let rows = if kind == "category" {
        sqlx::query_as::<_, (i64, String)>(
            "SELECT CAST(id AS SIGNED),name FROM ExpenseCategory WHERE id>? ORDER BY id LIMIT 500",
        )
        .bind(last)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(id, name)| (id, name, None, None, None))
        .collect()
    } else {
        sqlx::query_as("SELECT CAST(id AS SIGNED),IF(description IS NULL OR OCTET_LENGTH(description)=0,'Expense',description),CAST(price AS CHAR),LEFT(CAST(expenseDate AS CHAR),10),CAST(category AS SIGNED) FROM Expense WHERE id>? ORDER BY id LIMIT 500")
            .bind(last).fetch_all(&mut *conn).await?
    };
    Ok(rows)
}

async fn legacy_payload(
    conn: &mut MySqlConnection,
    name: String,
    price: Option<String>,
    date: Option<String>,
    category: Option<i64>,
) -> Result<Value> {
    let payload = if let Some(price) = price {
        let reference = legacy_id("category", category.ok_or(UNAVAILABLE)?);
        require(
            sqlx::query("SELECT id FROM SyncRecord WHERE id=? AND kind='category'")
                .bind(&reference)
                .fetch_optional(&mut *conn)
                .await?
                .is_some(),
        )?;
        json!({"amount_minor":cents(&price)?,"currency":"EUR","description":name,"date":date,"category_id":reference})
    } else {
        json!({"name":name})
    };
    Ok(payload)
}

async fn copy_legacy(conn: &mut MySqlConnection) -> Result<()> {
    let mut revision = 0_i64;
    for kind in ["category", "expense"] {
        let mut last = i64::MIN;
        loop {
            let rows = legacy_page(conn, kind, last).await?;
            if rows.is_empty() {
                break;
            }
            for (id, name, price, date, category) in rows {
                let payload = legacy_payload(conn, name, price, date, category).await?;
                revision += 1;
                sqlx::query("INSERT INTO SyncRecord (id,kind,version,revision,deleted,payload) VALUES (?,?,1,?,0,?)")
                    .bind(legacy_id(kind,id)).bind(kind).bind(revision).bind(payload.to_string()).execute(&mut *conn).await?;
                last = id;
            }
        }
    }
    sqlx::query("INSERT INTO SyncClock (id,revision) VALUES (1,?)")
        .bind(revision)
        .execute(conn)
        .await?;
    Ok(())
}

fn position(tenant: bool, empty: bool, versions: &[String]) -> Result<usize> {
    if empty && versions.is_empty() {
        return Ok(0);
    }
    let [version] = versions else {
        return Err(UNAVAILABLE);
    };
    let chain = if tenant { TENANT } else { MAIN };
    chain
        .iter()
        .position(|(v, _)| v == version)
        .map(|i| i + 1)
        .ok_or(UNAVAILABLE)
}

async fn current(conn: &mut MySqlConnection, tenant: bool) -> Result<usize> {
    let tables: Vec<String> = sqlx::query_scalar("SHOW TABLES")
        .fetch_all(&mut *conn)
        .await?;
    let versions: Vec<String> = if tables.iter().any(|s| s == "alembic_version") {
        sqlx::query_scalar("SELECT version_num FROM alembic_version")
            .fetch_all(conn)
            .await?
    } else {
        vec![]
    };
    position(tenant, tables.is_empty(), &versions)
}

async fn apply_schema(conn: &mut MySqlConnection, version: &str, sql: &str) -> Result<()> {
    let mut script = sql.to_owned();
    if version == "d2a100000001" {
        let (ty,column):(String,String)=sqlx::query_as("SELECT DATA_TYPE,COLUMN_TYPE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='User' AND COLUMN_NAME='id'").fetch_one(&mut *conn).await?;
        require(matches!(ty.as_str(), "int" | "bigint"))?;
        let suffix = if column.contains("unsigned") {
            " UNSIGNED"
        } else {
            ""
        };
        script = script.replace("USER_ID_TYPE", &format!("{ty}{suffix}"));
    }
    for statement in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        sqlx::query(statement).execute(&mut *conn).await?;
    }
    Ok(())
}

async fn upgrade(conn: &mut MySqlConnection, tenant: bool) -> Result<()> {
    let start = current(conn, tenant).await?;
    let chain = if tenant { TENANT } else { MAIN };
    if start == 0 {
        sqlx::query("CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL PRIMARY KEY)")
            .execute(&mut *conn)
            .await?;
    }
    for (index, &(version, sql)) in chain.iter().enumerate().skip(start) {
        apply_schema(conn, version, sql).await?;
        let mut tx = conn.begin().await?;
        if version == "d2b100000001" {
            copy_legacy(&mut tx).await?;
        }
        let changed = if index == 0 {
            sqlx::query("INSERT INTO alembic_version (version_num) VALUES (?)")
                .bind(version)
                .execute(&mut *tx)
                .await?
        } else {
            sqlx::query("UPDATE alembic_version SET version_num=? WHERE version_num=?")
                .bind(version)
                .bind(chain[index - 1].0)
                .execute(&mut *tx)
                .await?
        };
        require(changed.rows_affected() == 1)?;
        tx.commit().await?;
    }
    Ok(())
}

fn approval(value: &Value, database: &str, namespace: &str, revision: &str) -> bool {
    namespace == "wallettracker-prod"
        && database == "wallet_tracker"
        && revision.len() == 40
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value
            == &json!({"approval_id":"wallettracker-api-v2-schema-only","approved_by":"owner",
    "schema_upgrade_authorized":true,"database_name":"wallet_tracker","namespace":"wallettracker-prod",
    "target_main_head":"d2a100000001","target_tenant_head":"d2b100000001","backup_requested":false,
    "restore_requested":false,"data_reset":false,"source_revision":revision})
}

async fn checkpoints(conn: &mut MySqlConnection, app: &Config, upgraded: bool) -> Result<()> {
    let target = env::var("WALLET_TRACKER_REQUIRED_UPGRADE_CHECKPOINT").unwrap_or_default();
    let restore = env::var("WALLET_TRACKER_REQUIRE_RESTORE_CHECKPOINT")
        .is_ok_and(|v| v.eq_ignore_ascii_case("true"));
    let namespace = env::var("POD_NAMESPACE").unwrap_or_default();
    if namespace == "wallettracker-prod" {
        require(
            !target.is_empty()
                && (restore
                    || env::var_os("WALLET_TRACKER_SCHEMA_UPGRADE_APPROVAL_FILE").is_some()),
        )?;
    }
    if restore {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wallettracker_migration_metadata.restore_checkpoint WHERE id=1",
        )
        .fetch_one(&mut *conn)
        .await?;
        require(count == 1)?;
    }
    if target.is_empty() {
        return Ok(());
    }
    require(target == "wallettracker-api-v2")?;
    if upgraded {
        return Ok(());
    }
    if let Ok(path) = env::var("WALLET_TRACKER_SCHEMA_UPGRADE_APPROVAL_FILE") {
        let bytes = fs::read(path).map_err(|_| UNAVAILABLE)?;
        let value = serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?;
        return require(approval(
            &value,
            &app.database,
            &namespace,
            app.revision.to_str().map_err(|_| UNAVAILABLE)?,
        ));
    }
    let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM wallettracker_migration_metadata.release_checkpoint WHERE name=? AND restore_verified=1 AND write_freeze_verified=1 AND backup_created_at>=CURRENT_TIMESTAMP - INTERVAL 24 HOUR AND approved_at>=backup_created_at").bind(target).fetch_one(conn).await?;
    require(count == 1)
}

async fn admin(app: &Config) -> Result<MySqlConnection> {
    let options = app.db.connect_options().as_ref().clone().database("mysql");
    for attempt in 0..30 {
        if let Ok(Ok(mut c)) = tokio::time::timeout(
            Duration::from_secs(5),
            MySqlConnection::connect_with(&options),
        )
        .await
        {
            if sqlx::query("SELECT 1").execute(&mut c).await.is_ok() {
                return Ok(c);
            }
        }
        if attempt < 29 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(UNAVAILABLE)
}

async fn lock(conn: &mut MySqlConnection, base: &str) -> Result<()> {
    let acquired: Option<i64> = sqlx::query_scalar("SELECT CAST(GET_LOCK(?,30) AS SIGNED)")
        .bind(format!("wallet-migration:{base}"))
        .fetch_one(conn)
        .await?;
    require(acquired == Some(1))
}

fn reviewed_head(tenant: bool, step: usize) -> bool {
    matches!((tenant, step), (false, 2 | 3) | (true, 2))
}

pub async fn run(app: &Config) -> Result<()> {
    let mut conn = admin(app).await?;
    let base = &app.database;
    lock(&mut conn, base).await?;
    let databases: Vec<String> = sqlx::query_scalar("SHOW DATABASES")
        .fetch_all(&mut conn)
        .await?;
    let prefix = format!("{base}_u");
    let mut targets = vec![base.clone()];
    for name in databases.iter().filter(|s| s.starts_with(&prefix)) {
        require(name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))?;
        targets.push(name.clone());
    }
    let exists = databases.contains(base);
    let mut upgraded = exists;
    for name in &targets {
        if name == base && !exists {
            continue;
        }
        let options = app.db.connect_options().as_ref().clone().database(name);
        let mut target = MySqlConnection::connect_with(&options).await?;
        let step = current(&mut target, name != base).await?;
        target.close().await?;
        upgraded &= reviewed_head(name != base, step);
    }
    checkpoints(&mut conn, app, upgraded).await?;
    if !exists {
        sqlx::query(&format!("CREATE DATABASE `{base}`"))
            .execute(&mut conn)
            .await?;
    }
    for name in &targets {
        // Do not reuse cached prepared statements across databases.
        let options = app.db.connect_options().as_ref().clone().database(name);
        let mut target = MySqlConnection::connect_with(&options).await?;
        upgrade(&mut target, name != base).await?;
        target.close().await?;
    }
    conn.close().await?;
    println!(
        "Verified main and {} tenant schema heads",
        targets.len() - 1
    );
    Ok(())
}

pub async fn provision(app: &Config, id: u64, secret: &str) -> Result<()> {
    require(
        app.register
            && id > 0
            && secret.len() == 43
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
    )?;
    let name = format!("{}_u{id}", app.database);
    let username = format!("u{id}");
    let mut conn = MySqlConnection::connect_with(app.db.connect_options().as_ref()).await?;
    lock(&mut conn, &app.database).await?;
    // Never adopt an existing database/account silently. MariaDB grants treat
    // underscores as wildcards even in quoted database names.
    sqlx::query(&format!(
        "CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
    ))
    .execute(&mut conn)
    .await?;
    // CREATE USER has no placeholder for its password, and EXECUTE IMMEDIATE
    // is not itself preparable. Keep the value in a bound session variable on
    // this dedicated, never-pooled connection. The statement text has no secret.
    sqlx::query("SET @wallet_tenant_secret = ?")
        .bind(secret)
        .execute(&mut conn)
        .await?;
    let create = format!(
        "EXECUTE IMMEDIATE CONCAT('CREATE USER ''{username}''@''%'' IDENTIFIED BY ', QUOTE(@wallet_tenant_secret))"
    );
    sqlx::Executor::execute(&mut conn, create.as_str()).await?;
    let escaped = name.replace('_', "\\_");
    sqlx::query(&format!(
        "GRANT ALL PRIVILEGES ON `{escaped}`.* TO '{username}'@'%'"
    ))
    .execute(&mut conn)
    .await?;
    let options = MySqlConnectOptions::new()
        .host(&app.host)
        .database(&name)
        .username(&username)
        .password(secret);
    let mut tenant = MySqlConnection::connect_with(&options).await?;
    upgrade(&mut tenant, true).await?;
    tenant.close().await?;
    let result=sqlx::query("UPDATE `User` SET db_username=?,db_password=? WHERE id=? AND db_username IS NULL AND db_password IS NULL")
        .bind(username).bind(secret).bind(id).execute(&mut conn).await?;
    require(result.rows_affected() == 1)?;
    conn.close().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn successor_and_tenant_heads_are_explicit() {
        assert_eq!(MAIN[1].0, "d2a100000001");
        assert_eq!(MAIN[2].0, "d2c100000001");
        assert_eq!(TENANT[1].0, "d2b100000001");
        for head in 0..=4 {
            assert_eq!(reviewed_head(false, head), matches!(head, 2 | 3));
            assert_eq!(reviewed_head(true, head), head == 2);
        }
    }
    #[test]
    fn migration_vectors() {
        assert_eq!(
            legacy_id("category", 42),
            "b0f8926c-e434-5459-9f9c-305e1bf1493a"
        );
        for (input, expected) in [
            ("0.005", 1),
            ("-1.005", -101),
            ("1.0049", 100),
            ("1.23e4", 1230000),
        ] {
            assert_eq!(cents(input).unwrap(), expected);
        }
        assert!(cents("NaN").is_err());
    }
    #[test]
    fn refuse_unversioned_unknown_multiple_and_wrong_chain() {
        assert_eq!(position(true, true, &[]).unwrap(), 0);
        assert!(position(true, false, &[]).is_err());
        assert!(position(true, false, &["future".into()]).is_err());
        assert!(position(false, false, &[TENANT[1].0.into()]).is_err());
        assert!(position(false, false, &[MAIN[0].0.into(), MAIN[1].0.into()]).is_err());
        for (tenant, chain) in [(true, TENANT), (false, MAIN)] {
            for (i, (id, _)) in chain.iter().enumerate() {
                assert_eq!(position(tenant, false, &[id.to_string()]).unwrap(), i + 1);
            }
        }
    }
    #[test]
    fn approval_is_exact() {
        let sha = "a".repeat(40);
        let mut data = json!({"approval_id":"wallettracker-api-v2-schema-only","approved_by":"owner","schema_upgrade_authorized":true,"database_name":"wallet_tracker","namespace":"wallettracker-prod","target_main_head":"d2a100000001","target_tenant_head":"d2b100000001","backup_requested":false,"restore_requested":false,"data_reset":false,"source_revision":sha});
        let valid = |v: &Value| approval(v, "wallet_tracker", "wallettracker-prod", &sha);
        assert!(valid(&data));
        assert!(!approval(
            &data,
            "wallet_tracker",
            "wallettracker-dev",
            &sha
        ));
        assert!(!approval(
            &data,
            "wallet_tracker",
            "wallettracker-prod",
            &"b".repeat(40)
        ));
        for field in data.as_object().unwrap().keys() {
            let mut wrong = data.clone();
            wrong[field] = json!(1);
            assert!(!valid(&wrong));
        }
        data["extra"] = json!(true);
        assert!(!valid(&data));
    }
}
