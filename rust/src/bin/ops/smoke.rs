//! Disposable GitLab DinD only. Credentials are random per run, not CLI arguments.
use super::*;
use reqwest::blocking::Client as Http;
use sqlx::{Connection, MySqlConnection, mysql::MySqlConnectOptions};
use std::thread;
use uuid::Uuid;
const IMAGE: &str = "wallettracker-ci";
const DB: &str = "wallettracker_ci";
const NET: &str = "wallettracker-ci";
const API: &str = "wallettracker-ci-api";
const SERVER: &str = "wallettracker-ci-db";
const BASE: &str = "http://wallettracker-ci-api:5000/api";
fn random() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        for name in [API, SERVER] {
            let _ = run(&["docker", "rm", "-fv", name]);
        }
        let _ = run(&["docker", "network", "rm", NET]);
    }
}
pub fn smoke() -> Result<()> {
    ensure(var("CI")? == "true" && var("DOCKER_HOST")? == "tcp://docker:2375")?;
    let failure = Command::new("timeout")
        .args(["60", "docker", "run", "--rm", IMAGE])
        .output()
        .map_err(|_| ())?;
    ensure(
        failure.status.code() == Some(1)
            && String::from_utf8_lossy(&failure.stderr).contains("Invalid managed runtime inputs"),
    )?;
    let workspace = var("CI_PROJECT_DIR")?;
    let dir = tempfile::Builder::new()
        .prefix("smoke-")
        .tempdir_in(&workspace)
        .map_err(|_| ())?;
    let path = dir.path().to_str().ok_or(())?;
    let private = format!("{path}/private.pem");
    let public = format!("{path}/public.pem");
    run(&[
        "openssl",
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        &private,
    ])?;
    run(&[
        "openssl", "pkey", "-in", &private, "-pubout", "-out", &public,
    ])?;
    run(&["chmod", "444", &private, &public])?;
    run(&["chmod", "755", path])?;
    run(&["docker", "network", "create", NET])?;
    let _cleanup = Cleanup;
    let password = format!("{}%:@/", random());
    let signing = random();
    execute(
        Command::new("docker")
            .args([
                "run",
                "-d",
                "--name",
                SERVER,
                "--network",
                NET,
                "--network-alias",
                "db",
                "-e",
                "MARIADB_ROOT_PASSWORD",
                "mariadb:11.4.12",
            ])
            .env("MARIADB_ROOT_PASSWORD", &password),
        None,
    )?;
    let container = |args: &[&str], command: &[&str]| {
        execute(
            Command::new("docker")
                .args([
                    "run",
                    "--network",
                    NET,
                    "--read-only",
                    "--tmpfs",
                    "/tmp:rw,noexec,nosuid,size=32m",
                    "--volume",
                    &format!("{path}:/identity:ro"),
                    "-e",
                    "DATABASE_ROOT_PASSWORD",
                    "-e",
                    "WALLET_TRACKER_SECRET",
                    "-e",
                    "DATABASE_NAME=wallettracker_ci",
                    "-e",
                    "WALLET_TRACKER_DB_HOST=db",
                    "-e",
                    "WALLET_TRACKER_PRIVATE_KEY_FILE=/identity/private.pem",
                    "-e",
                    "WALLET_TRACKER_PUBLIC_KEY_FILE=/identity/public.pem",
                ])
                .args(args)
                .arg(IMAGE)
                .args(command)
                .env("DATABASE_ROOT_PASSWORD", &password)
                .env("WALLET_TRACKER_SECRET", &signing),
            None,
        )
    };
    let probe = |mode: &str| {
        container(
            &[
                "--rm",
                "-e",
                "CI=true",
                "--entrypoint",
                "/wallet-ops",
                "-v",
                &format!("{workspace}/wallet-ops:/wallet-ops:ro"),
                "-v",
                &format!("{workspace}/devops/database/sql:/sql:ro"),
            ],
            &["fixture", mode],
        )
    };
    let migrate = || container(&["--rm"], &["/app/wallet-api", "migrate"]);
    migrate()?;
    probe("seed")?;
    migrate()?;
    migrate()?;
    container(&["-d", "--name", API, "-e", "ENABLE_REGISTER=true"], &[])?;
    probe("verify")?;
    migrate()?;
    migrate()?;
    probe("after")?;
    println!("Disposable MariaDB and Rust image checks passed");
    Ok(())
}
fn request(path: &str, body: Option<Value>, access: &str, expected: u16) -> Result<Value> {
    let client = Http::builder()
        .no_proxy()
        .timeout(Duration::from_secs(75))
        .build()
        .map_err(|_| ())?;
    let url = format!("{BASE}/{path}");
    let mut req = if let Some(value) = body {
        client.post(url).json(&value)
    } else {
        client.get(url)
    };
    if !access.is_empty() {
        req = req.bearer_auth(access);
    }
    let res = req.send().map_err(|_| ())?;
    ensure(
        res.headers()
            .get("cache-control")
            .is_some_and(|v| v == "no-store"),
    )?;
    if expected == 0 {
        return Ok(json!(res.status().as_u16()));
    }
    if res.status().as_u16() != expected {
        eprintln!("Synthetic {path} failed: HTTP {}", res.status().as_u16());
        return Err(());
    }
    res.json().map_err(|_| ())
}
fn account(duplicate: bool) -> Result<Value> {
    let credentials = json!({"username":Uuid::new_v4().to_string(),"password":random()});
    ensure(request("v2/register", Some(credentials.clone()), "", 201)?["registered"] == true)?;
    if duplicate {
        request("v2/register", Some(credentials.clone()), "", 409)?;
        let mut wrong = credentials.clone();
        wrong["password"] = json!(random());
        request("v2/login", Some(wrong), "", 401)?;
    }
    request("v2/login", Some(credentials), "", 200)
}
fn op(kind: &str, payload: Value) -> Value {
    json!({"id":Uuid::new_v4().to_string(),"operation_id":Uuid::new_v4().to_string(),"base_version":0,"kind":kind,"payload":payload})
}
fn edit(row: &Value, deleted: bool) -> Value {
    let mut out = row.clone();
    out["operation_id"] = json!(Uuid::new_v4().to_string());
    out["base_version"] = json!(row["base_version"].as_i64().unwrap_or(0) + 1);
    out["deleted"] = json!(deleted);
    out
}
fn push(token: &str, ops: Value, status: u16) -> Result<Value> {
    request("v2/sync", Some(json!({"operations":ops})), token, status)
}
fn http_contract() -> Result<()> {
    let mut ready = false;
    for _ in 0..30 {
        if request("v1/ready", None, "", 200).is_ok_and(|v| v["success"] == true) {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_secs(2));
    }
    ensure(ready)?;
    request("v1/login/", Some(json!({})), "", 410)?;
    request("v2/sync", None, "", 401)?;
    request("v2/properties", None, "", 401)?;
    request("v2/login", Some(json!([])), "", 401)?;
    request("v2/refresh", Some(json!([])), "", 401)?;
    let first = account(false)?;
    let access = field(&first, "access_token")?;
    let public = fs::read("/identity/public.pem").map_err(|_| ())?;
    let mut policy = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    policy.set_issuer(&["wallettracker"]);
    policy.set_audience(&["wallettracker-v2"]);
    let claims = jsonwebtoken::decode::<Value>(
        access,
        &jsonwebtoken::DecodingKey::from_rsa_pem(&public).map_err(|_| ())?,
        &policy,
    )
    .map_err(|_| ())?
    .claims;
    ensure(
        claims["sub"] == first["user_id"]
            && claims["exp"].as_i64().ok_or(())? - claims["iat"].as_i64().ok_or(())? == 300,
    )?;
    let properties = request("v2/properties", None, access, 200)?;
    ensure(properties["currencies"] == json!(["EUR", "USD", "GBP", "CHF"]))?;
    request("v2/sync?limit=201", None, access, 400)?;
    request("v2/sync?cursor=1", None, access, 409)?;
    request("v2/sync", Some(json!([])), access, 400)?;
    let category = op("category", json!({"name":"Café 💰"}));
    let mut other = op("category", json!({"name":"Other"}));
    other["id"] = category["id"].clone();
    let a = category.clone();
    let token = access.to_owned();
    let writer = thread::spawn(move || push(&token, json!([a]), 200));
    let b = push(access, json!([other]), 200)?;
    let a = writer.join().map_err(|_| ())??;
    let mut statuses = [
        field(&a["results"][0], "status")?,
        field(&b["results"][0], "status")?,
    ];
    statuses.sort();
    ensure(statuses == ["applied", "conflict"])?;
    ensure(push(access, json!([category]), 200)? == a && push(access, json!([other]), 200)? == b)?;
    let mut changed = category.clone();
    changed["payload"]["name"] = json!("Changed");
    push(access, json!([changed]), 400)?;
    let expense = op(
        "expense",
        json!({"category_id":category["id"],"date":"2024-02-29","description":"Meal","amount_minor":99999999999_i64}),
    );
    push(
        access,
        json!([expense, op("bill", json!({"amount_minor":1.5}))]),
        400,
    )?;
    ensure(request("v2/sync", None, access, 200)?["cursor"] == 1)?;
    ensure(
        push(access, json!([expense]), 200)?["results"][0]["record"]["payload"]["amount_minor"]
            == 99999999999_i64,
    )?;
    let page = request("v2/sync?limit=1", None, access, 200)?;
    ensure(page["cursor"] == 1 && page["has_more"] == true)?;
    ensure(request("v2/sync?cursor=1", None, access, 200)?["records"][0]["id"] == expense["id"])?;
    push(access, json!([edit(&category, true)]), 400)?;
    let person = op("person", json!({"name":"Alex"}));
    let debt = op(
        "debt",
        json!({"person_id":person["id"],"person":"Alex","amount_minor":1500,"date":"2026-11-05"}),
    );
    push(access, json!([debt]), 400)?;
    push(access, json!([person, debt]), 200)?;
    push(access, json!([edit(&person, true)]), 400)?;
    let mut paid = edit(&debt, false);
    paid["payload"]["paid"] = json!(true);
    paid["payload"]["paid_date"] = json!("2026-11-06");
    ensure(push(access, json!([paid]), 200)?["results"][0]["record"]["payload"]["paid"] == true)?;
    let result = push(
        access,
        json!([
            edit(&paid, true),
            edit(&person, true),
            edit(&expense, true),
            edit(&category, true)
        ]),
        200,
    )?;
    for row in result["results"].as_array().ok_or(())? {
        ensure(row["record"]["deleted"] == true)?;
    }
    ensure(
        push(access, json!([edit(&person, false)]), 200)?["results"][0]["status"] == "conflict",
    )?;
    ensure(push(access, json!([edit(&debt, false)]), 200)?["results"][0]["status"] == "conflict")?;
    let mut missing = op("debt", debt["payload"].clone());
    push(access, json!([missing]), 400)?;
    missing["kind"] = json!("unknown");
    push(access, json!([missing]), 400)?;
    let bill = op(
        "bill",
        json!({"amount_minor":1001,"currency":"CHF","date":"2026-11-05","description":"Dinner","participants":["A","B","C"],"paid_by":"A","extras":[{"amount_minor":100,"participant":"C"}]}),
    );
    let split = push(access, json!([bill]), 200)?;
    ensure(
        split["results"][0]["record"]["payload"]["shares"]
            == json!([{"name":"A","amount_minor":301},{"name":"B","amount_minor":300},{"name":"C","amount_minor":400}])
            && push(access, json!([bill]), 200)? == split,
    )?;
    let second = account(true)?;
    let token = field(&second, "access_token")?;
    ensure(request("v2/sync", None, token, 200)?["records"] == json!([]))?;
    push(token, json!([expense]), 400)?;
    request("v2/logout", Some(json!({})), token, 200)?;
    request("v2/properties", None, token, 401)?;
    let rotate = |body: Value| request("v2/refresh", Some(body), "", 0);
    let body = json!({"refresh_token":first["refresh_token"]});
    let copy = body.clone();
    let t = thread::spawn(move || rotate(copy));
    let mut statuses = [rotate(body)?.as_u64(), t.join().map_err(|_| ())??.as_u64()];
    statuses.sort();
    ensure(statuses == [Some(200), Some(401)])?;
    request("v2/sync", None, access, 401)?;
    request(
        "v2/refresh",
        Some(json!({"refresh_token":second["refresh_token"]})),
        "",
        401,
    )?;
    request("v2/logout", Some(json!({})), "", 401)?;
    let mut throttled = false;
    for _ in 0..4 {
        match request("v2/register", Some(json!({})), "", 0)?.as_u64() {
            Some(429) => {
                throttled = true;
                break;
            }
            Some(400) => (),
            _ => return Err(()),
        }
    }
    ensure(throttled)?;
    // Ten login attempts per window; forwarded addresses on an untrusted
    // connection do not select fresh buckets. Permit one period boundary.
    let mut limited = false;
    let client = Http::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| ())?;
    for i in 1..=21 {
        let res = client
            .post(format!("{BASE}/v2/login"))
            .header("X-Forwarded-For", format!("192.0.2.{i}"))
            .json(&json!({}))
            .send()
            .map_err(|_| ())?;
        if res.status().as_u16() == 429 {
            ensure(res.headers().contains_key("retry-after"))?;
            limited = true;
            break;
        }
        ensure(res.status().as_u16() == 401)?;
    }
    ensure(limited)?;
    Ok(())
}
async fn seed_database(
    conn: &mut MySqlConnection,
    opts: &MySqlConnectOptions,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("UPDATE AppProperty SET `value`=JSON_ARRAY('EUR','USD','GBP','CHF') WHERE `key`='currencies'").execute(&mut *conn).await?;
    sqlx::query("CREATE DATABASE wallettracker_ci_u9999")
        .execute(&mut *conn)
        .await?;
    let mut legacy =
        MySqlConnection::connect_with(&opts.clone().database("wallettracker_ci_u9999")).await?;
    for sql in include_str!("../../migration/c34bd55b3ea7.sql")
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sqlx::query(sql).execute(&mut legacy).await?;
    }
    for sql in [
        "CREATE TABLE alembic_version(version_num VARCHAR(32) PRIMARY KEY)",
        "INSERT INTO alembic_version VALUES ('c34bd55b3ea7')",
        "INSERT INTO ExpenseCategory(name,sortOrder) VALUES ('A',1),('B',2)",
        "INSERT INTO Season(year,month) VALUES (2024,1),(2024,2)",
        "INSERT INTO Expense(price,expenseDate,category,description,seasonId) VALUES (1.005,'2024-01-05',1,'A',1)",
        "INSERT INTO Importe(concept,importeDate,amount,balanceAfter,seasonId) VALUES ('a','2024-01-03',5,10,1),('b','2024-02-02',2,8,2)",
    ] {
        sqlx::query(sql).execute(&mut legacy).await?;
    }
    legacy.close().await?;
    for sql in [
        "CREATE DATABASE wallet_tracker",
        "CREATE TABLE wallet_tracker.User(id INT PRIMARY KEY)",
        "INSERT INTO mysql.global_priv (Host,User,Priv) SELECT '10.2.0.201',User,Priv FROM mysql.global_priv WHERE User='root' AND Host='%'",
    ] {
        sqlx::query(sql).execute(&mut *conn).await?;
    }
    let adopt = fs::read_to_string("/sql/adopt-pod-grant.sql")?;
    let block = adopt
        .split_once("DELIMITER //")
        .and_then(|(_, s)| s.split_once("END//"))
        .ok_or(sqlx::Error::RowNotFound)?
        .0;
    sqlx::raw_sql(&format!("{block}END"))
        .execute(&mut *conn)
        .await?;
    sqlx::query("FLUSH PRIVILEGES").execute(&mut *conn).await?;
    let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM mysql.global_priv WHERE User='root' AND Host='10.42.0.%' AND Priv=(SELECT Priv FROM mysql.global_priv WHERE User='root' AND Host='10.2.0.201')").fetch_one(&mut *conn).await?;
    if count != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

async fn verify_legacy(tenant: &mut MySqlConnection) -> std::result::Result<(), sqlx::Error> {
    let mut tables = sqlx::query_scalar::<_, String>("SHOW TABLES")
        .fetch_all(&mut *tenant)
        .await?;
    tables.sort();
    if tables
        != [
            "Expense",
            "ExpenseCategory",
            "Importe",
            "Season",
            "SyncClock",
            "SyncReceipt",
            "SyncRecord",
            "alembic_version",
        ]
    {
        return Err(sqlx::Error::RowNotFound);
    }
    let amount:String=sqlx::query_scalar("SELECT CAST(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.amount_minor')) AS CHAR) FROM SyncRecord WHERE kind='expense' AND revision=3").fetch_one(&mut *tenant).await?;
    if amount != "101" {
        return Err(sqlx::Error::RowNotFound);
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM Importe WHERE seasonId=1")
        .fetch_one(&mut *tenant)
        .await?;
    if count != 1 {
        return Err(sqlx::Error::RowNotFound);
    }

    Ok(())
}

async fn verify_after_migration(
    conn: &mut MySqlConnection,
    tenant: &mut MySqlConnection,
) -> std::result::Result<(), sqlx::Error> {
    for sql in [
        "UPDATE ExpenseCategory SET name='Edited' WHERE id=1",
        "UPDATE Expense SET description='Updated' WHERE category=1 AND seasonId=1",
        "DELETE FROM Importe WHERE id=2",
        "DELETE FROM Importe WHERE seasonId=1",
        "DELETE FROM Expense WHERE id=1",
        "DELETE FROM ExpenseCategory",
        "DELETE FROM Season",
    ] {
        if sqlx::query(sql)
            .execute(&mut *tenant)
            .await?
            .rows_affected()
            == 0
        {
            return Err(sqlx::Error::RowNotFound);
        }
    }
    let ids: Vec<i64> =
        sqlx::query_scalar("SELECT CAST(id AS SIGNED) FROM `User` WHERE db_username IS NOT NULL")
            .fetch_all(&mut *conn)
            .await?;
    if ids.len() != 2 {
        return Err(sqlx::Error::RowNotFound);
    }
    for id in ids {
        let head: String = sqlx::query_scalar(&format!(
            "SELECT version_num FROM wallettracker_ci_u{id}.alembic_version"
        ))
        .fetch_one(&mut *conn)
        .await?;
        if head != "d2b100000001" {
            return Err(sqlx::Error::RowNotFound);
        }
    }
    Ok(())
}

async fn database(mode: &str) -> std::result::Result<(), sqlx::Error> {
    let password = env::var("DATABASE_ROOT_PASSWORD").map_err(|_| sqlx::Error::RowNotFound)?;
    let opts = MySqlConnectOptions::new()
        .host("db")
        .database(DB)
        .username("root")
        .password(&password);
    let mut conn = MySqlConnection::connect_with(&opts).await?;
    let mut tables = sqlx::query_scalar::<_, String>("SHOW TABLES")
        .fetch_all(&mut conn)
        .await?;
    tables.sort();
    if tables
        != [
            "ApiSession",
            "AppProperty",
            "RateBucket",
            "RefreshGrant",
            "RefreshToken",
            "User",
            "alembic_version",
        ]
    {
        return Err(sqlx::Error::RowNotFound);
    }
    let head: String = sqlx::query_scalar("SELECT version_num FROM alembic_version")
        .fetch_one(&mut conn)
        .await?;
    if head != "d2c100000001" {
        return Err(sqlx::Error::RowNotFound);
    }
    if mode == "seed" {
        seed_database(&mut conn, &opts).await?;
    } else {
        let mut tenant =
            MySqlConnection::connect_with(&opts.clone().database("wallettracker_ci_u9999")).await?;
        verify_legacy(&mut tenant).await?;
        if mode == "after" {
            verify_after_migration(&mut conn, &mut tenant).await?;
        }
    }
    Ok(())
}
pub fn fixture(mode: &str) -> Result<()> {
    ensure(
        var("CI")? == "true"
            && var("DATABASE_NAME")? == DB
            && var("WALLET_TRACKER_DB_HOST")? == "db"
            && matches!(mode, "seed" | "verify" | "after"),
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ())?
        .block_on(database(mode))
        .map_err(|_| ())?;
    if mode == "verify" {
        http_contract()?;
    }
    Ok(())
}
