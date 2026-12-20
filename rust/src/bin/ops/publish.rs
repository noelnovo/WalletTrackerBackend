use super::*;
use std::{os::unix::fs::OpenOptionsExt, path::Path, thread::sleep};
const IMAGE: &str = "registry.int.downops.win/downops/wallettracker/backend";
const PUSH: &str = "registry.downops.win/downops/wallettracker/backend";
const MIRROR_REMOTE: &str = "git@github.com:noelnovo/WalletTrackerBackend.git";
const ARGO: &str = "https://argocd.int.downops.win/api";
const GITLAB: &str = "https://gitlab.downops.win/downops/wallet-tracker-backend.git";
fn private(path: &Path, content: &str) -> Result<()> {
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| ())?
        .write_all(content.as_bytes())
        .map_err(|_| ())
}
fn push_image(dir: &Path, robot: &Value, tag: &str, receipt: &Value) -> Result<()> {
    let target = format!("{PUSH}:{tag}");
    let docker = |args: &[&str], input: Option<&str>| {
        execute(
            Command::new("docker")
                .env("DOCKER_CONFIG", dir.join("docker"))
                .args(args),
            input,
        )
    };
    docker(
        &[
            "login",
            "registry.downops.win",
            "--username",
            field(robot, "HARBOR_ROBOT_NAME")?,
            "--password-stdin",
        ],
        Some(field(robot, "HARBOR_ROBOT_SECRET")?),
    )?;
    let exists = docker(&["manifest", "inspect", &target], None).is_ok();
    let local = if exists {
        docker(&["pull", &target], None)?;
        target.as_str()
    } else {
        docker(&["load", "-i", TAR], None)?;
        "wallettracker-ci"
    };
    let info = parse(&docker(&["image", "inspect", local], None)?)?;
    ensure(
        field(&info[0], "Id")? == field(receipt, "image_id")?
            && info[0]["Config"]["Labels"]["org.opencontainers.image.revision"]
                == receipt["source_revision"],
    )?;
    if !exists {
        docker(&["tag", local, &target], None)?;
        docker(&["push", &target], None)?;
    }
    Ok(())
}
fn writeback(target: &str, branch: &str, sha: &str, tag: &str) -> Result<Option<String>> {
    let remote = match var("CI_SERVER_URL")?.trim_end_matches('/') {
        "https://gitlab.downops.win" => GITLAB,
        "https://gitlab.int.downops.win" => {
            "https://gitlab.int.downops.win/downops/wallet-tracker-backend.git"
        }
        "https://10.2.0.11" => "https://10.2.0.11/downops/wallet-tracker-backend.git",
        _ => return Err(()),
    };
    // The helper writes only to Git's private pipe; no embedded credential or token argument.
    let git = |args: &[&str]| {
        execute(Command::new("git").env("GIT_TERMINAL_PROMPT","0").args(["-c","credential.helper=","-c",r#"credential.helper=!f() { if [ "$1" = get ]; then printf 'username=gitlab-ci-token\npassword=%s\n' "$CI_JOB_TOKEN"; fi; }; f"#]).args(args),None)
    };
    git(&["fetch", remote, branch])?;
    let head = run(&["git", "rev-parse", "FETCH_HEAD"])?;
    let path = format!("k8s/{target}/kustomization.yaml");
    let expected = json!([{"name":IMAGE,"newTag":tag}]);
    if head != sha {
        let diff = run(&["git", "diff", "--name-only", sha, &head])?;
        let manifest = parse(&run(&["git", "show", &format!("{head}:{path}")])?)?;
        if diff.lines().any(|f| f != path) || manifest["images"] != expected {
            return Ok(None);
        }
    }
    run(&["git", "checkout", "-B", "gitops-writeback", "FETCH_HEAD"])?;
    let mut manifest = file(&path)?;
    if manifest["images"] == expected {
        return Ok(Some(head));
    }
    manifest["images"] = expected;
    write(&path, &manifest)?;
    run(&["git", "config", "user.name", "WalletTracker GitOps CI"])?;
    run(&[
        "git",
        "config",
        "user.email",
        "wallettracker-ci@downops.invalid",
    ])?;
    run(&["git", "add", &path])?;
    run(&[
        "git",
        "commit",
        "-m",
        &format!("[gitops {target}] {tag}"),
        "--",
        &path,
    ])?;
    let revision = run(&["git", "rev-parse", "HEAD"])?;
    git(&["push", "-o", "ci.skip", remote, &format!("HEAD:{branch}")])?;
    Ok(Some(revision))
}
fn mirror(dir: &Path, creds: &Value, prod: bool, revision: &str) -> Result<()> {
    let key = dir.join("github-key");
    let known = dir.join("known_hosts");
    private(&key, field(creds, "SSH_PRIVATE_KEY")?)?;
    private(&known, field(creds, "KNOWN_HOSTS")?)?;
    let ssh = format!(
        "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile={}",
        key.display(),
        known.display()
    );
    let git = |args: &[&str]| {
        execute(
            Command::new("git").env("GIT_SSH_COMMAND", &ssh).args(args),
            None,
        )
    };
    if !prod {
        git(&["push", MIRROR_REMOTE, "HEAD:dev"])?;
        return Ok(());
    }
    println!("Approved production mirror pending: {revision}");
    for _ in 0..120 {
        if git(&["ls-remote", MIRROR_REMOTE, "refs/heads/main"])?
            .split_whitespace()
            .next()
            == Some(revision)
        {
            return Ok(());
        }
        sleep(Duration::from_secs(5));
    }
    Err(())
}
fn deployed(d: &Value, expected: &str) -> bool {
    d["spec"]["template"]["spec"]["containers"][0]["image"] == expected
        && d["status"]["readyReplicas"]
            .as_u64()
            .is_some_and(|n| n >= 1)
        && d["metadata"]["generation"].is_u64()
        && d["status"]["observedGeneration"] == d["metadata"]["generation"]
}
fn rollout_ready(
    client: &Client,
    token: &str,
    url: &str,
    app: &str,
    revision: &str,
    tag: &str,
) -> Result<bool> {
    let res = client.get(url).bearer_auth(token).send().map_err(|_| ())?;
    if matches!(res.status().as_u16(), 404 | 502 | 503) {
        return Ok(false);
    }
    ensure(res.status().is_success())?;
    let value: Value = res.json().map_err(|_| ())?;
    let status = &value["status"];
    if status["sync"]["revision"] != revision
        || status["sync"]["status"] != "Synced"
        || status["health"]["status"] != "Healthy"
    {
        return Ok(false);
    }
    let resource=response(client.get(format!("{url}/resource?namespace={app}&resourceName=wallettracker-api&version=v1&kind=Deployment&group=apps")).bearer_auth(token))?;
    Ok(deployed(
        &parse(field(&resource, "manifest")?)?,
        &format!("{IMAGE}:{tag}"),
    ))
}

fn api_ready(client: &Client, host: &str, sha: &str) -> bool {
    let Ok(r) = client.get(format!("https://{host}/api/v1/ready")).send() else {
        return false;
    };
    r.status().is_success()
        && r.headers()
            .get("x-wallettracker-revision")
            .is_some_and(|v| v == sha)
        && r.json::<Value>().is_ok_and(|v| v["success"] == true)
}

fn verify(
    client: &Client,
    token: &str,
    target: &str,
    revision: &str,
    tag: &str,
    sha: &str,
) -> Result<()> {
    let app = format!("wallettracker-{target}");
    let url = format!("{ARGO}/v1/applications/{app}");
    let host = if target == "prod" {
        "api.downops.win"
    } else {
        "wallettracker-dev.int.downops.win"
    };
    for attempt in 0..120 {
        if attempt > 0 {
            sleep(Duration::from_secs(5));
        }
        if rollout_ready(client, token, &url, &app, revision, tag)? && api_ready(client, host, sha)
        {
            println!("{target}: {revision} Synced/Healthy, tested image {tag} ready");
            return Ok(());
        }
    }
    Err(())
}
pub fn publish(target: &str) -> Result<()> {
    ensure(matches!(target, "dev" | "prod") && var("CI_COMMIT_REF_PROTECTED")? == "true")?;
    let (sha, version) = source()?;
    let prod = target == "prod";
    let (branch, tag) = if prod {
        ensure(var("CI_COMMIT_TAG")? == format!("v{version}"))?;
        run(&[
            "git",
            "fetch",
            "origin",
            "refs/heads/main:refs/remotes/origin/main",
        ])?;
        run(&["git", "merge-base", "--is-ancestor", &sha, "origin/main"])?;
        ("main", version)
    } else {
        ensure(var("CI_COMMIT_BRANCH")? == "dev")?;
        ("dev", format!("dev-{version}-{}", &sha[..8]))
    };
    let receipt = package(false)?;
    let client = https()?;
    let token = login(&client, target)?;
    let robot = vault(&client, &token, HARBOR)?;
    let github = vault(&client, &token, MIRROR)?;
    let status = vault(
        &client,
        &token,
        &format!("downops/data/apps/wallettracker/delivery/argocd-{target}"),
    )?;
    let dir = tempfile::Builder::new()
        .prefix("wallet-delivery-")
        .tempdir_in("/tmp")
        .map_err(|_| ())?;
    push_image(dir.path(), &robot, &tag, &receipt)?;
    let Some(revision) = writeback(target, branch, &sha, &tag)? else {
        println!("Source superseded; no stale writeback");
        return Ok(());
    };
    let event = json!({"object_kind":"push","ref":format!("refs/heads/{branch}"),"project":{"web_url":"https://10.2.0.11/downops/wallet-tracker-backend"},"repository":{"url":"ssh://git@10.2.0.11:2222/downops/wallet-tracker-backend.git"}});
    ensure(
        client
            .post(format!("{ARGO}/webhook"))
            .header("X-Gitlab-Event", "Push Hook")
            .json(&event)
            .send()
            .map_err(|_| ())?
            .status()
            .is_success(),
    )?;
    mirror(dir.path(), &github, prod, &revision)?;
    verify(
        &client,
        field(&status, "TOKEN")?,
        target,
        &revision,
        &tag,
        &sha,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_rollout_required() {
        let mut d = json!({"spec":{"template":{"spec":{"containers":[{"image":"a"}]}}},"metadata":{"generation":5},"status":{"observedGeneration":5,"readyReplicas":1}});
        assert!(deployed(&d, "a"));
        assert!(!deployed(&d, "b"));
        d["status"]["observedGeneration"] = json!(4);
        assert!(!deployed(&d, "a"));
        d["status"]["observedGeneration"] = json!(5);
        d["status"]["readyReplicas"] = json!(0);
        assert!(!deployed(&d, "a"));
    }
}
