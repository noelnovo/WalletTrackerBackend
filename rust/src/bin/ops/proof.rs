//! Strictly opt-in, read-only, no renewal, revocation, files or child processes.
use super::*;
use std::time::Instant;
const READS: [&str; 4] = [
    HARBOR,
    "downops/data/apps/wallettracker/delivery/harbor-ci",
    MIRROR,
    "downops/data/apps/wallettracker/delivery/argocd-dev",
];
const OLD: [&str; 9] = [
    "dev/database",
    "dev/rsa",
    "dev/signing",
    "delivery/harbor-ci",
    "delivery/harbor-pull",
    "delivery/github-mirror",
    "delivery/gitops-read",
    "delivery/argocd-dev",
    "delivery/argocd-prod",
];
const OTHER: [&str; 2] = [
    "downops/data/apps/wallettracker/prod/runtime",
    "downops/data/services/opencode/server",
];
fn batch(v: &Value, kind: &str, ttl: &str) -> Result<()> {
    ensure(
        v[kind] == "batch"
            && v["renewable"] == false
            && v["policies"] == json!(["wallettracker-ci-dev"])
            && v[ttl].as_u64().is_some_and(|n| (1..=900).contains(&n)),
    )
}
fn check(
    mut fetch: impl FnMut(&str, Option<&str>) -> Result<(u16, Value)>,
) -> Result<(i32, Value)> {
    let (code, auth) = fetch("auth/gitlab-ci/login", None)?;
    ensure(code == 200)?;
    batch(&auth["auth"], "token_type", "lease_duration")?;
    let token = Some(field(&auth["auth"], "client_token")?);
    let (code, lookup) = fetch("auth/token/lookup-self", token)?;
    ensure(code == 200)?;
    batch(&lookup["data"], "type", "ttl")?;
    let mut reads = json!({});
    let mut old = json!({});
    let mut other = json!({});
    for path in READS {
        let (code, value) = fetch(path, token)?;
        ensure(code == 200 && value["data"]["data"].is_object())?;
        reads[path] = json!(code);
    }
    for suffix in OLD {
        let path = format!("wallettracker/data/{suffix}");
        old[&path] = json!(fetch(&path, token)?.0);
    }
    for path in OTHER {
        other[path] = json!(fetch(path, token)?.0);
    }
    let (code, gate) = if other.as_object().ok_or(())?.values().any(|s| s != 403) {
        (4, "UNRELATED_DENIAL_FAILED")
    } else if old.as_object().ok_or(())?.values().any(|s| s == 200) {
        (3, "OLD_GRANTS_STILL_PRESENT_NOT_A_READ_FAILURE")
    } else if old.as_object().ok_or(())?.values().any(|s| s != 403) {
        (3, "OLD_MOUNT_DENIAL_MUST_BE_403_BEFORE_DISABLE")
    } else {
        (0, "AUTH_READ_DENIAL_PROOF_PASSED")
    };
    Ok((
        code,
        json!({"gate":gate,"authenticated":true,"batch_token":true,"canonical_reads_passed":true,"lookup_status":200,"read_statuses":reads,"old_statuses":old,"unrelated_statuses":other,"writes_or_artifacts":false,"retirement_ready":false}),
    ))
}
pub fn proof() -> Result<()> {
    identity()?;
    for (name, value) in [
        ("VAULT_LAYOUT_PROOF_ONLY", "true"),
        ("CI_COMMIT_BRANCH", "dev"),
        ("CI_COMMIT_REF_NAME", "dev"),
        ("CI_COMMIT_REF_PROTECTED", "true"),
        ("CI_PROJECT_NAMESPACE", "downops"),
    ] {
        ensure(var(name)? == value)?;
    }
    ensure(matches!(var("CI_PIPELINE_SOURCE")?.as_str(), "api" | "web"))?;
    let client = https()?;
    let deadline = Instant::now() + Duration::from_secs(75);
    let (code, report) = check(|path, token| {
        let url = format!("{VAULT}{path}");
        let req = if let Some(token) = token {
            client.get(url).header("X-Vault-Token", token)
        } else {
            ensure(path == "auth/gitlab-ci/login")?;
            client
                .post(url)
                .json(&json!({"role":"wallettracker-ci-dev","jwt":var("VAULT_ID_TOKEN")?}))
        };
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or(())?
            .min(Duration::from_secs(10));
        let response = req.timeout(timeout).send().map_err(|_| ())?;
        let code = response.status().as_u16();
        let mut body = Vec::new();
        response
            .take(1048577)
            .read_to_end(&mut body)
            .map_err(|_| ())?;
        ensure(body.len() <= 1048576)?;
        Ok((
            code,
            if code == 200 {
                serde_json::from_slice(&body).map_err(|_| ())?
            } else {
                Value::Null
            },
        ))
    })?;
    println!("{report}");
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn denies_without_disclosure() {
        for (old, other, expected) in [(403, 403, 0), (200, 403, 3), (404, 403, 3), (403, 200, 4)] {
            let sample = uuid::Uuid::new_v4().to_string();
            let mut posts = 0;
            let (code,result)=check(|path,token|{
                if token.is_none(){posts+=1;return Ok((200,json!({"auth":{"token_type":"batch","policies":["wallettracker-ci-dev"],"client_token":sample,"lease_duration":900,"renewable":false}})));}
                assert!(token==Some(sample.as_str()));
                if path=="auth/token/lookup-self"{return Ok((200,json!({"data":{"ttl":890,"type":"batch","policies":["wallettracker-ci-dev"],"renewable":false}})));}
                let status=if READS.contains(&path){200}else if OTHER.contains(&path){other}else{assert!(path.starts_with("wallettracker/data/"));old};
                Ok((status,json!({"data":{"data":{"sample":sample}}})))
            }).unwrap();
            assert_eq!(posts, 1);
            assert_eq!(code, expected);
            assert!(!result.to_string().contains(&sample));
            assert_eq!(result["retirement_ready"], false);
        }
    }
    #[test]
    fn batch_only() {
        let mut data =
            json!({"ttl":900,"type":"batch","policies":["wallettracker-ci-dev"],"renewable":false});
        assert!(batch(&data, "type", "ttl").is_ok());
        for (k, v) in [
            ("ttl", json!(0)),
            ("ttl", json!(901)),
            ("type", json!("service")),
            ("renewable", json!(true)),
            ("policies", json!([])),
        ] {
            let old = data[k].take();
            data[k] = v;
            assert!(batch(&data, "type", "ttl").is_err());
            data[k] = old;
        }
    }
}
