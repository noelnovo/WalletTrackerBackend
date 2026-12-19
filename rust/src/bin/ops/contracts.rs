//! The reviewed dev list is the base manifest. Generate only environment deltas;
//! GitOps image references, bootstrap resources and approval records are not outputs.
use super::*;
const PLAN: &str = "devops/config/vault-contract.json";
const PROD: &str = "k8s/prod/resources.json";
fn production(base: &Value, state: &Value) -> Result<Value> {
    ensure(
        state["kubernetes_backup_policy"] == "vault-only"
            && state["backup_enabled"] == json!({"dev":false,"prod":false}),
    )?;
    let enabled = state["production_api_enabled"].as_bool().ok_or(())?;
    ensure(!enabled || state["production_restore_verified"] == true)?;
    let mut output = parse(
        &base
            .to_string()
            .replace("wallettracker-dev", "wallettracker-prod")
            .replace("apps/wallettracker/dev/", "apps/wallettracker/prod/"),
    )?;
    let approved = state["production_schema_upgrade"].is_object();
    for item in output["items"].as_array_mut().ok_or(())? {
        match (field(item, "kind")?, field(&item["metadata"], "name")?) {
            ("ConfigMap", "wallettracker-config") => {
                let data = &mut item["data"];
                data.as_object_mut()
                    .ok_or(())?
                    .remove("WALLET_TRACKER_TRUSTED_PROXIES");
                data["ENABLE_REGISTER"] = json!("false");
                data["WALLET_TRACKER_REQUIRED_UPGRADE_CHECKPOINT"] = json!("wallettracker-api-v2");
                data["POD_NAMESPACE"] = json!("wallettracker-prod");
                if approved {
                    data["WALLET_TRACKER_SCHEMA_UPGRADE_APPROVAL_FILE"] =
                        json!("/migration/schema-upgrade-approval.json");
                } else {
                    data["WALLET_TRACKER_REQUIRE_RESTORE_CHECKPOINT"] = json!("true");
                }
            }
            ("ConfigMap", "wallettracker-migration") if approved => {
                item["data"]["schema-upgrade-approval.json"] =
                    json!(state["production_schema_upgrade"].to_string())
            }
            ("Deployment" | "Job" | "StatefulSet", _) => {
                let memory = if item["kind"] == "StatefulSet" {
                    "384Mi"
                } else {
                    "256Mi"
                };
                item["spec"]["template"]["spec"]["containers"][0]["resources"]["limits"]["memory"] =
                    json!(memory);
                if item["kind"] == "Deployment" {
                    item["spec"]["replicas"] = json!(u8::from(enabled));
                }
            }
            ("Service", "wallettracker-api") => item["spec"]["ports"][0]["nodePort"] = json!(31411),
            _ => (),
        }
    }
    Ok(output)
}
fn resources(list: &Value, env: &str) -> Result<()> {
    let items = list["items"].as_array().ok_or(())?;
    let mut readers = vec![];
    for item in items {
        let name = field(&item["metadata"], "name")?;
        ensure(item["metadata"]["namespace"] == format!("wallettracker-{env}"))?;
        match field(item, "kind")? {
            "Secret" | "CronJob" | "PersistentVolumeClaim" => return Err(()),
            "VaultStaticSecret" => {
                let spec = &item["spec"];
                let t = &spec["destination"]["transformation"];
                ensure(
                    spec["mount"] == "downops"
                        && t["excludeRaw"] == true
                        && t["excludes"] == json!([".*"])
                        && t["templates"].as_object().is_some_and(|m| !m.is_empty()),
                )?;
                readers.push(field(spec, "path")?.to_owned());
            }
            "ConfigMap" if name == "wallettracker-config" => {
                let c = &item["data"];
                ensure(
                    c["WALLET_TRACKER_REQUIRE_MANAGED_KEYS"] == "true"
                        && c["WALLET_TRACKER_V2_ONLY"] == "true"
                        && c.get("WALLET_TRACKER_DEV_NETWORKS").is_none(),
                )?;
                if env == "prod" {
                    ensure(
                        c["ENABLE_REGISTER"] == "false"
                            && c["WALLET_TRACKER_REQUIRED_UPGRADE_CHECKPOINT"]
                                == "wallettracker-api-v2",
                    )?;
                } else {
                    ensure(c["WALLET_TRACKER_TRUSTED_PROXIES"] == "10.2.0.10/32")?;
                }
            }
            "Deployment" | "Job" | "StatefulSet" => {
                let pod = &item["spec"]["template"]["spec"];
                let container = &pod["containers"][0];
                ensure(
                    pod["automountServiceAccountToken"] == false
                        && pod["securityContext"]["seccompProfile"]["type"] == "RuntimeDefault",
                )?;
                if item["kind"] == "StatefulSet" {
                    ensure(
                        container["image"] == "mariadb:11.4.12"
                            && item["spec"]["persistentVolumeClaimRetentionPolicy"]["whenDeleted"]
                                == "Retain",
                    )?;
                } else {
                    ensure(
                        container["securityContext"]["readOnlyRootFilesystem"] == true
                            && container["securityContext"]["runAsNonRoot"] == true,
                    )?;
                }
                if item["kind"] == "Job" {
                    ensure(
                        container["command"] == json!(["/app/wallet-api", "migrate"])
                            && item["metadata"]["annotations"]["argocd.argoproj.io/hook"] == "Sync",
                    )?;
                }
            }
            _ => (),
        }
    }
    readers.sort();
    let mut expected = vec!["services/harbor/pull/instance-004".to_owned()];
    for key in ["rsa", "runtime", "signing"] {
        expected.push(format!("apps/wallettracker/{env}/{key}"));
    }
    expected.sort();
    ensure(readers == expected && !list.to_string().contains(":latest"))
}
fn policies(c: &Value) -> Result<()> {
    ensure(
        c["new_kv_mount"].is_null()
            && c["canonical_dev_plan"] == true
            && c["canonical_kv_mount"] == "downops",
    )?;
    for (name, role) in c["roles"].as_object().ok_or(())? {
        ensure(role["token_no_default_policy"] == true)?;
        if name.starts_with("jwt/") {
            let subject = field(role, "bound_subject")?;
            ensure(
                subject.starts_with("system:serviceaccount:")
                    && !subject.contains('*')
                    && role["bound_audiences"] == json!(["vault-vso"]),
            )?;
        } else {
            let claims = &role["bound_claims"];
            ensure(
                role["token_type"] == "batch"
                    && role["token_ttl"] == 900
                    && role["token_max_ttl"] == 900
                    && claims["project_id"] == "1"
                    && claims["namespace_path"] == "downops"
                    && claims["ref_protected"] == "true",
            )?;
            ensure(match name.as_str() {
                "gitlab-ci/wallettracker-ci-prod" => {
                    claims["ref"] == "v*" && claims["ref_type"] == "tag"
                }
                "gitlab-ci/wallettracker-ci-dev" => {
                    claims["ref"] == "dev" && claims["ref_type"] == "branch"
                }
                "gitlab-ci/wallettracker-ci-scan" => claims["ref"] == json!(["dev", "main", "v*"]),
                _ => false,
            })?;
        }
    }
    for policy in c["policies"].as_object().ok_or(())?.values() {
        let text = policy.as_str().ok_or(())?;
        ensure(
            !text.contains("\"wallettracker/")
                && !text.contains("lxc-root-passwords")
                && !text.contains("jenkins"),
        )?;
    }
    Ok(())
}
pub fn plan() -> Result<()> {
    let c = file(PLAN)?;
    policies(&c)?;
    println!(
        "{}",
        json!({"mode":"plan-only","operator_access_required":true,"recovery_performed":false,"vault_writes_supported":false,"canonical_kv_mount":c["canonical_kv_mount"],"canonical_app_prefix":c["canonical_app_prefix"],"policies":c["policies"].as_object().ok_or(())?.keys().collect::<Vec<_>>(),"roles":c["roles"].as_object().ok_or(())?.keys().collect::<Vec<_>>(),"input_record_keys":c["required_input_records"],"legacy_shared_records_preserved":c["legacy_shared_records_preserved"]})
    );
    Ok(())
}
fn ci() -> Result<()> {
    let proof = file(".gitlab/vault-layout-proof.yml")?;
    let plan = file("devops/config/vault-layout-proof-plan.json")?;
    let job = &proof["vault-layout-auth-proof"];
    ensure(
        plan["normal_ci_sha256"] == sha(".gitlab/ci.yml")?
            && job == &plan["proposed_integration"]["job_definition"]
            && plan["authorization"]["job_invoke"] == false,
    )?;
    ensure(
        job["rules"][0]["when"] == "manual"
            && job["rules"][0]["allow_failure"] == false
            && job["needs"] == json!([])
            && job["services"] == json!([])
            && job.get("artifacts").is_none(),
    )?;
    let root = file(".gitlab-ci.yml")?;
    ensure(
        root.as_object().ok_or(())?.len() == 1
            && root["include"][1]["rules"][0] == proof["workflow"]["rules"][0]
            && root["include"][1]["rules"][0]["if"] == job["rules"][0]["if"],
    )?;
    let normal_rule = r#"$VAULT_LAYOUT_PROOF_ONLY == null || $VAULT_LAYOUT_PROOF_ONLY == """#;
    let proof_rule = r#"$VAULT_LAYOUT_PROOF_ONLY == "true" && $CI_PROJECT_ID == "1" && $CI_PROJECT_NAMESPACE == "downops" && $CI_COMMIT_BRANCH == "dev" && $CI_COMMIT_REF_PROTECTED == "true" && ($CI_PIPELINE_SOURCE == "api" || $CI_PIPELINE_SOURCE == "web")"#;
    ensure(
        root == json!({"include":[{"local":".gitlab/ci.yml","rules":[{"if":normal_rule}]},{"local":".gitlab/vault-layout-proof.yml","rules":[{"if":proof_rule}]}]}),
    )?;
    ensure(
        proof["workflow"]["rules"] == json!([{"if":proof_rule},{"when":"never"}])
            && job["rules"]
                == json!([{"if":proof_rule,"when":"manual","allow_failure":false},{"when":"never"}]),
    )?;
    let normal = read(".gitlab/ci.yml")?;
    for job in [
        "application-tests:",
        "delivery-tests:",
        "security-gates:",
        "image-smoke:",
        "publish-dev:",
        "publish-prod:",
        "./wallet-ops scan",
        "./wallet-ops verify",
        "./wallet-ops smoke",
        "$CI_COMMIT_BRANCH != \"dev\" && $CI_COMMIT_BRANCH != \"main\" && $CI_OPEN_MERGE_REQUESTS",
    ] {
        ensure(normal.contains(job))?;
    }
    let (pre, prod) = normal.split_once("publish-prod:").ok_or(())?;
    ensure(
        pre.contains("-ci-check")
            && !prod.contains("-ci-check")
            && prod.contains("when: manual")
            && !std::path::Path::new(".github/workflows/backend.yml").exists(),
    )?;
    let delivery = file("devops/config/delivery.json")?;
    ensure(
        delivery["ci_owner"] == "gitlab"
            && delivery["android"]["ci_owner"] == "gitlab"
            && delivery["production"]["automatic"] == false,
    )
}
pub fn check(render: bool) -> Result<()> {
    let inputs = file("devops/config/reviewed-inputs.json")?;
    let inputs = inputs.as_object().ok_or(())?;
    ensure(inputs.len() == 11)?;
    for (path, expected) in inputs {
        ensure(sha(path)? == *expected)?;
    }
    ci()?;
    policies(&file(PLAN)?)?;
    let base = file("k8s/dev/resources.json")?;
    let prod = production(&base, &file("devops/config/environment-state.json")?)?;
    resources(&base, "dev")?;
    resources(&prod, "prod")?;
    if render {
        write(PROD, &prod)?;
    }
    let mut actual = file(PROD)?;
    for item in actual["items"].as_array_mut().ok_or(())? {
        if item["metadata"]["name"] == "wallettracker-migration"
            && item["data"]["schema-upgrade-approval.json"].is_string()
        {
            let approval = parse(field(&item["data"], "schema-upgrade-approval.json")?)?;
            item["data"]["schema-upgrade-approval.json"] = json!(approval.to_string());
        }
    }
    ensure(actual == prod)?;
    for env in ["dev", "prod"] {
        let app = file(&format!("argocd/{env}.yaml"))?;
        ensure(
            app["spec"]["project"] == format!("wallettracker-{env}")
                && app["spec"]["syncPolicy"].get("automated").is_some() == (env == "dev"),
        )?;
    }
    for project in file("bootstrap/projects.json")?["items"]
        .as_array()
        .ok_or(())?
    {
        ensure(
            project["spec"]["clusterResourceWhitelist"] == json!([])
                && project["spec"]["destinations"]
                    .as_array()
                    .is_some_and(|v| v.len() == 1),
        )?;
    }
    let doc = read("README.md")?;
    ensure(doc.matches("```mermaid").count() == 1)?;
    for edge in [
        "GitLab --> CI",
        "CI --> SonarQube",
        "Syft --> DependencyTrack",
        "SonarQube --> Gate",
        "DependencyTrack --> Gate",
        "Gate --> Publish",
        "Publish -->|\"Push image\"| Harbor",
        "GitOps -->|\"CI refresh webhook\"| ArgoCD",
        "ArgoCD -->|\"Dev auto / prod manual\"| Workloads",
        "Vault[\"HashiCorp Vault\"] -. \"CI secrets / OIDC\" .-> Pipeline",
        "Cloudflare -->|\"Production Service\"| Workloads",
        "Nginx -->|\"Development Service\"| Workloads",
        "Alloy --> Loki",
        "Loki --> Grafana",
        "not the active deployment runbook",
        "Publish -->|\"Commit image reference\"| GitOps",
        "Harbor -->|\"Pull image\"| Workloads",
        "VSO -. \"Application secrets\" .-> Workloads",
        "VSO -. \"DB credentials\" .-> MariaDB",
        "Workloads -->|\"stdout / stderr\"| Alloy",
        "MariaDB -->|\"stdout / stderr\"| Alloy",
        "not automatic CI or deployment failover",
        "protected `vX.Y.Z`",
        "Private keys and passwords stay out of Git and images",
        "Databases and development are not publicly exposed",
        "not custom business analytics or distributed tracing",
        "no scheduled\n  WalletTracker database backup",
        "Internal proxy / TLS certs",
    ] {
        ensure(doc.contains(edge))?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn production_does_not_rewrite_system_paths() {
        let state = json!({"production_api_enabled":false,"production_restore_verified":false,"kubernetes_backup_policy":"vault-only","backup_enabled":{"dev":false,"prod":false}});
        let base = json!({"items":[{"kind":"VaultStaticSecret","metadata":{"name":"wallettracker-db"},"path":"apps/wallettracker/dev/runtime","probe":"/dev/null"}]});
        let prod = production(&base, &state).unwrap();
        assert_eq!(prod["items"][0]["path"], "apps/wallettracker/prod/runtime");
        assert_eq!(prod["items"][0]["probe"], "/dev/null");
    }
    #[test]
    fn reject_unreviewed_activation_and_backup() {
        let mut state = json!({"production_api_enabled":true,"production_restore_verified":false,"kubernetes_backup_policy":"vault-only","backup_enabled":{"dev":false,"prod":false}});
        let base = json!({"items":[]});
        assert!(production(&base, &state).is_err());
        state["production_restore_verified"] = json!(true);
        assert!(production(&base, &state).is_ok());
        state["backup_enabled"]["dev"] = json!(true);
        assert!(production(&base, &state).is_err());
    }
}
