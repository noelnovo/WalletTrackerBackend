//! Read-only preservation proof for an authorized coordinator. Only stable
//! digests/counts leave this module; never print SQL payloads or connection errors.
use super::*;
use sqlx::{Connection, MySqlConnection, mysql::MySqlConnectOptions};
fn digest(bytes: &str) -> String {
    hex::encode(ring::digest::digest(&SHA256, bytes.as_bytes()))
}
fn aggregate(mut digests: Vec<String>) -> Value {
    digests.sort_unstable();
    let canonical = digests
        .iter()
        .map(|d| format!("\"{d}\""))
        .collect::<Vec<_>>()
        .join(", ");
    json!({"rows":digests.len(),"digest":digest(&format!("[{canonical}]"))})
}
fn identifier(name: &str) -> Result<String> {
    ensure(!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))?;
    Ok(format!("`{name}`"))
}
async fn rows(conn: &mut MySqlConnection, sql: &str) -> Result<Vec<String>> {
    sqlx::query_scalar(sql)
        .fetch_all(conn)
        .await
        .map_err(|_| ())
}
async fn snapshot_schema(conn: &mut MySqlConnection, schema: &str, out: &mut Value) -> Result<()> {
    let db = identifier(schema)?;
    out["schemas"][schema] = json!({});
    let tables=rows(&mut *conn,&format!("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA='{schema}' AND TABLE_TYPE='BASE TABLE' ORDER BY TABLE_NAME")).await?;
    for table in tables {
        let name = identifier(&table)?;
        let cols=rows(&mut *conn,&format!("SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='{schema}' AND TABLE_NAME='{table}' ORDER BY ORDINAL_POSITION")).await?;
        let mut fields = vec![];
        for col in cols {
            fields.push(format!("'{col}',{}", identifier(&col)?));
        }
        let sql = format!(
            "SELECT CAST(JSON_OBJECT({}) AS CHAR) FROM {db}.{name}",
            fields.join(",")
        );
        let mut digests = vec![];
        for row in rows(&mut *conn, &sql).await? {
            digests.push(digest(&row));
        }
        out["schemas"][schema][&table] = aggregate(digests);
        if schema == "wallet_tracker" && table == "User" {
            let selected = rows(&mut *conn, &format!("{sql} WHERE username='noel'")).await?;
            ensure(selected.len() == 1)?;
            let id = parse(&selected[0])?["id"].as_i64().ok_or(())?;
            out["noel"] = json!({"id":id,"username":"noel","complete_original_record_digest":digest(&selected[0])});
        }
    }
    Ok(())
}

async fn snapshot() -> Result<Value> {
    ensure(var("DATABASE_NAME")? == "wallet_tracker")?;
    let options = MySqlConnectOptions::new()
        .database("wallet_tracker")
        .host(&var("WALLET_TRACKER_DB_HOST")?)
        .username(&var("WALLET_TRACKER_DB_USER")?)
        .password(&var("DATABASE_ROOT_PASSWORD")?);
    let mut conn = MySqlConnection::connect_with(&options)
        .await
        .map_err(|_| ())?;
    sqlx::query("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
        .execute(&mut conn)
        .await
        .map_err(|_| ())?;
    let mut out = json!({"schemas":{},"noel":null,"existing_account_digests":{}});
    for schema in rows(&mut conn, "SHOW DATABASES").await? {
        if schema != "wallet_tracker" && !schema.starts_with("wallet_tracker_u") {
            continue;
        }
        snapshot_schema(&mut conn, &schema, &mut out).await?;
    }
    for account in rows(&mut conn,"SELECT CAST(JSON_OBJECT('Host',Host,'User',User,'Priv',Priv) AS CHAR) FROM mysql.global_priv ORDER BY Host,User").await? {
        let row=parse(&account)?;
        let name=format!("{}@{}",row["User"].as_str().ok_or(())?,field(&row,"Host")?);
        out["existing_account_digests"][name]=json!(digest(&account));
    }
    ensure(!out["noel"].is_null())?;
    conn.close().await.map_err(|_| ())?;
    Ok(out)
}
fn compare(before: &Value, after: &Value) -> Result<Value> {
    let accounts = before["existing_account_digests"].as_object().ok_or(())?;
    ensure(!accounts.is_empty() && before["schemas"].is_object() && before["noel"].is_object())?;
    Ok(
        json!({"all_main_and_tenant_rows_equal":before["schemas"]==after["schemas"],"noel_complete_record_equal":before["noel"]==after["noel"],"all_original_accounts_equal":accounts.iter().all(|(k,v)|after["existing_account_digests"][k]==*v)}),
    )
}
pub fn proof(compare_only: bool) -> Result<()> {
    let current = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ())?
        .block_on(snapshot())?;
    if compare_only {
        let original: Value = serde_json::from_reader(std::io::stdin()).map_err(|_| ())?;
        let flags = compare(&original, &current)?;
        println!("{flags}");
        ensure(flags.as_object().ok_or(())?.values().all(|b| b == true))
    } else {
        use std::io::IsTerminal;
        ensure(!std::io::stdout().is_terminal())?;
        println!("{current}");
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proof_counts_duplicates_and_preserves_every_original_account() {
        assert_eq!(
            aggregate(vec![digest("a"), digest("b")]),
            aggregate(vec![digest("b"), digest("a")])
        );
        assert_ne!(
            aggregate(vec![digest("a")]),
            aggregate(vec![digest("a"), digest("a")])
        );
        let before =
            json!({"schemas":{},"noel":{"id":1},"existing_account_digests":{"a":digest("a")}});
        let mut after = before.clone();
        after["existing_account_digests"]["b"] = json!(digest("b"));
        assert_eq!(
            compare(&before, &after).unwrap()["all_original_accounts_equal"],
            true
        );
        after["existing_account_digests"]["a"] = json!(digest("b"));
        assert_eq!(
            compare(&before, &after).unwrap()["all_original_accounts_equal"],
            false
        );
    }
}
