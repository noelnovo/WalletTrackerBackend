//! CI/operator utilities. Errors and subprocess output never include raw responses.
mod contracts;
mod preservation;
mod proof;
mod publish;
mod security;
mod smoke;
use reqwest::blocking::Client;
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{Read, Write},
    process::{Command, Stdio},
    time::Duration,
};

type Result<T> = std::result::Result<T, ()>;
#[track_caller]
fn ensure(ok: bool) -> Result<()> {
    if !ok {
        let site = std::panic::Location::caller();
        eprintln!("Contract failed at {}:{}", site.file(), site.line());
    }
    ok.then_some(()).ok_or(())
}
fn var(key: &str) -> Result<String> {
    env::var(key).ok().filter(|v| !v.is_empty()).ok_or(())
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().filter(|s| !s.is_empty()).ok_or(())
}
fn read(path: &str) -> Result<String> {
    fs::read_to_string(path).map_err(|_| ())
}
fn parse(data: &str) -> Result<Value> {
    serde_json::from_str(data).map_err(|_| ())
}
fn file(path: &str) -> Result<Value> {
    parse(&read(path)?)
}
fn write(path: &str, data: &Value) -> Result<()> {
    fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(data).map_err(|_| ())?),
    )
    .map_err(|_| ())
}
fn sha(path: &str) -> Result<String> {
    let mut input = fs::File::open(path).map_err(|_| ())?;
    let mut ctx = Context::new(&SHA256);
    let mut buf = [0; 65536];
    loop {
        let n = input.read(&mut buf).map_err(|_| ())?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex::encode(ctx.finish()))
}
fn execute(cmd: &mut Command, stdin: Option<&str>) -> Result<String> {
    let mut child = cmd
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ())?;
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .ok_or(())?
            .write_all(input.as_bytes())
            .map_err(|_| ())?;
    }
    let output = child.wait_with_output().map_err(|_| ())?;
    ensure(output.status.success())?;
    Ok(String::from_utf8(output.stdout)
        .map_err(|_| ())?
        .trim()
        .into())
}
fn run(args: &[&str]) -> Result<String> {
    execute(Command::new(args[0]).args(&args[1..]), None)
}
fn identity() -> Result<()> {
    for (name, value) in [
        ("GITLAB_CI", "true"),
        ("CI_PROJECT_ID", "1"),
        ("CI_PROJECT_PATH", "downops/wallet-tracker-backend"),
    ] {
        ensure(var(name)? == value)?;
    }
    ensure(var("CI_PIPELINE_SOURCE")? != "merge_request_event")
}
fn https() -> Result<Client> {
    let mut builder = Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent("Mozilla/5.0 WalletTracker-Delivery");
    for host in [
        "vault.int.downops.win",
        "argocd.int.downops.win",
        "wallettracker-dev.int.downops.win",
    ] {
        builder = builder.resolve(host, "10.2.0.10:443".parse().map_err(|_| ())?);
    }
    builder.build().map_err(|_| ())
}
fn response(request: reqwest::blocking::RequestBuilder) -> Result<Value> {
    let res = request.send().map_err(|_| ())?;
    ensure(res.status().is_success())?;
    res.json().map_err(|_| ())
}
const VAULT: &str = "https://vault.int.downops.win/v1/";
const HARBOR: &str = "downops/data/services/harbor/ci/instance-004";
const MIRROR: &str = "downops/data/apps/wallettracker/delivery/github-mirror";
const SONAR: &str = "downops/data/services/sonarqube/clients/instance-001";
const TRACK: &str = "downops/data/services/dependency-track/clients/instance-001";
fn login(client: &Client, role: &str) -> Result<String> {
    identity()?;
    ensure(var("CI_COMMIT_REF_PROTECTED")? == "true" && matches!(role, "scan" | "dev" | "prod"))?;
    let data =
        response(client.post(format!("{VAULT}auth/gitlab-ci/login")).json(
            &json!({"role":format!("wallettracker-ci-{role}"),"jwt":var("VAULT_ID_TOKEN")?}),
        ))?;
    Ok(field(&data["auth"], "client_token")?.into())
}
fn vault(client: &Client, token: &str, path: &str) -> Result<Value> {
    let mut value = response(
        client
            .get(format!("{VAULT}{path}"))
            .header("X-Vault-Token", token),
    )?;
    ensure(value["data"]["data"].is_object())?;
    Ok(value["data"]["data"].take())
}
fn source() -> Result<(String, String)> {
    identity()?;
    let revision = var("CI_COMMIT_SHA")?;
    let version = read("VERSION")?.trim().to_owned();
    ensure(valid_source(&revision, &version) && run(&["git", "rev-parse", "HEAD"])? == revision)?;
    Ok((revision, version))
}
fn valid_source(sha: &str, version: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && version.split('.').count() == 3
        && version
            .split('.')
            .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}
const TAR: &str = "devops/artifacts/backend-image.tar";
const RECEIPT: &str = "devops/artifacts/image-stage-receipt.json";
fn package(create: bool) -> Result<Value> {
    let (revision, version) = source()?;
    let tree = run(&["git", "rev-parse", "HEAD:rust"])?;
    let app = run(&["git", "rev-parse", "HEAD:app"])?;
    if create {
        let labels = parse(&run(&[
            "docker",
            "image",
            "inspect",
            "--format",
            "{{json .Config.Labels}}",
            "wallettracker-ci",
        ])?)?;
        ensure(
            labels["org.opencontainers.image.revision"] == revision
                && labels["org.opencontainers.image.version"] == version,
        )?;
        fs::create_dir_all("devops/artifacts").map_err(|_| ())?;
        run(&["docker", "save", "wallettracker-ci", "-o", TAR])?;
        write(
            RECEIPT,
            &json!({"source_revision":revision,"version":version,"app_tree":app,"rust_tree":tree,
            "image_id":run(&["docker","image","inspect","--format","{{.Id}}","wallettracker-ci"])?,
            "archive_sha256":sha(TAR)?,"production_deployed":false,"requires_security_and_recovery_proof_before_promotion":true}),
        )?;
    }
    let receipt = file(RECEIPT)?;
    ensure(
        receipt["source_revision"] == revision
            && receipt["version"] == version
            && receipt["app_tree"] == app
            && receipt["rust_tree"] == tree
            && receipt["archive_sha256"] == sha(TAR)?,
    )?;
    Ok(receipt)
}
fn dispatch() -> Result<()> {
    match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [arg] if arg == "package" => package(true).map(drop),
        [arg] if arg == "verify" => package(false).map(drop),
        [arg] if arg == "scan" => security::scan(false),
        [arg] if arg == "diagnostics" => security::scan(true),
        [arg] if arg == "proof" => {
            if proof::proof().is_err() {
                println!("{}", json!({"gate":"PROOF_ERROR","retirement_ready":false}));
                std::process::exit(2);
            }
            Ok(())
        }
        [arg, target] if arg == "publish" => publish::publish(target),
        [arg] if arg == "smoke" => smoke::smoke(),
        [arg, mode] if arg == "fixture" => smoke::fixture(mode),
        [arg] if arg == "check" => contracts::check(false),
        [arg] if arg == "render" => contracts::check(true),
        [arg] if arg == "plan" => contracts::plan(),
        [arg] if arg == "database-proof" => preservation::proof(false),
        [arg] if arg == "database-compare" => preservation::proof(true),
        _ => Err(()),
    }
}
fn main() {
    if dispatch().is_err() {
        eprintln!("Wallet operation refused or failed; diagnostics withheld");
        std::process::exit(1)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_and_sha_are_exact() {
        let sha = "a".repeat(40);
        assert!(valid_source(&sha, "2.2.1"));
        for v in ["2.2", ".2.1", "v1.0.0", "1.2.3-ci-check"] {
            assert!(!valid_source(&sha, v));
        }
        assert!(!valid_source(&sha.to_uppercase(), "2.2.1"));
    }
}
