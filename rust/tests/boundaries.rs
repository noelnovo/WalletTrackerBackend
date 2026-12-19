//! Process boundaries: never inherit a developer's credentials or CI environment.
use std::process::Command;
use uuid::Uuid;

#[test]
fn restricted_commands_refuse_missing_authority() {
    let dir = tempfile::tempdir().unwrap();
    // Instrumented children default to writing default.profraw in cwd when
    // env_clear removes LLVM_PROFILE_FILE. Route only compiler output to a
    // different directory, keeping the no-side-effects assertion exact.
    let profiles = tempfile::tempdir().unwrap();
    for args in [
        "plan --apply",
        "--apply",
        "publish dev",
        "publish prod",
        "publish other",
        "package",
        "verify",
        "scan",
        "diagnostics",
        "smoke",
        "fixture seed",
        "database-compare",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_wallet-ops"))
            .env_clear()
            .env("LLVM_PROFILE_FILE", profiles.path().join("%p-%m.profraw"))
            .current_dir(dir.path())
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args}");
    }
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn proof_rejects_ineligible_context_before_transport() {
    let sample = Uuid::new_v4().to_string();
    for (name, value) in [
        ("VAULT_LAYOUT_PROOF_ONLY", "false"),
        ("CI_COMMIT_BRANCH", "main"),
        ("CI_COMMIT_REF_NAME", "main"),
        ("CI_COMMIT_REF_PROTECTED", "false"),
        ("CI_PROJECT_ID", "31"),
        ("CI_PROJECT_NAMESPACE", "fork/downops"),
        ("CI_PIPELINE_SOURCE", "merge_request_event"),
        ("CI_PIPELINE_SOURCE", "schedule"),
        ("CI_PIPELINE_SOURCE", "trigger"),
        ("CI_PIPELINE_SOURCE", "parent_pipeline"),
        ("CI_PIPELINE_SOURCE", "push"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_wallet-ops"))
            .env_clear()
            .envs([
                ("GITLAB_CI", "true"),
                ("CI_PROJECT_ID", "1"),
                ("CI_PROJECT_PATH", "downops/wallet-tracker-backend"),
                ("CI_PROJECT_NAMESPACE", "downops"),
                ("CI_COMMIT_BRANCH", "dev"),
                ("CI_COMMIT_REF_NAME", "dev"),
                ("CI_COMMIT_REF_PROTECTED", "true"),
                ("VAULT_LAYOUT_PROOF_ONLY", "true"),
                ("CI_PIPELINE_SOURCE", "web"),
            ])
            .env(name, value)
            .env("VAULT_ID_TOKEN", &sample)
            .arg("proof")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        for data in [output.stdout, output.stderr] {
            assert!(!String::from_utf8_lossy(&data).contains(&sample));
        }
    }
}

#[test]
fn missing_and_invalid_managed_inputs_never_generate_keys_or_disclose_values() {
    let dir = tempfile::tempdir().unwrap();
    let sample = Uuid::new_v4().to_string();
    let key = dir.path().join("identity");
    for present in [false, true] {
        if present {
            std::fs::write(&key, &sample).unwrap();
        }
        for command in [None, Some("migrate")] {
            let output = Command::new(env!("CARGO_BIN_EXE_wallet-api"))
                .args(command)
                .current_dir(dir.path())
                .env_clear()
                .env("WALLET_TRACKER_SECRET", &sample)
                .env("DATABASE_ROOT_PASSWORD", &sample)
                .env("WALLET_TRACKER_PRIVATE_KEY_FILE", &key)
                .env("WALLET_TRACKER_PUBLIC_KEY_FILE", &key)
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert_eq!(key.exists(), present);
            for data in [output.stdout, output.stderr] {
                assert!(!String::from_utf8_lossy(&data).contains(&sample));
            }
            if present {
                assert!(std::fs::read_to_string(&key).unwrap() == sample);
            }
        }
    }
}

#[test]
fn receipt_binds_archive_both_source_trees_revision_and_version() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let sha = "a".repeat(40);
    fs::write(path.join("VERSION"), "2.2.1\n").unwrap();
    fs::write(
        path.join("git"),
        r#"#!/bin/sh
case "$2" in
 HEAD) echo "$CI_COMMIT_SHA";;
 HEAD:app) echo "$APP_TREE";;
 HEAD:rust) echo "$RUST_TREE";;
 *) exit 1;;
esac
"#,
    )
    .unwrap();
    fs::write(path.join("docker"),r#"#!/bin/sh
case "$1" in
 save) printf 'synthetic' > "$4";;
 image) case "$4" in
  '{{.Id}}') echo 'image-id';;
  *) printf '{"org.opencontainers.image.revision":"%s","org.opencontainers.image.version":"2.2.1"}' "$LABEL_SHA";;
 esac;;
 *) exit 1;;
esac
"#).unwrap();
    for exe in ["git", "docker"] {
        fs::set_permissions(path.join(exe), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let invoke = |arg: &str, k: &str, v: &str| {
        Command::new(env!("CARGO_BIN_EXE_wallet-ops"))
            .arg(arg)
            .env_clear()
            .current_dir(path)
            .env("PATH", path)
            .envs([
                ("CI_PROJECT_ID", "1"),
                ("CI_PROJECT_PATH", "downops/wallet-tracker-backend"),
                ("GITLAB_CI", "true"),
                ("CI_PIPELINE_SOURCE", "push"),
                ("CI_COMMIT_SHA", sha.as_str()),
                ("LABEL_SHA", sha.as_str()),
                ("APP_TREE", "app"),
                ("RUST_TREE", "rust"),
            ])
            .env(k, v)
            .output()
            .unwrap()
            .status
            .success()
    };
    for (key, value) in [
        ("CI_PROJECT_ID", "31"),
        ("CI_PIPELINE_SOURCE", "merge_request_event"),
        ("LABEL_SHA", "different"),
    ] {
        assert!(!invoke("package", key, value));
    }
    assert!(invoke("package", "APP_TREE", "app"));
    assert!(invoke("verify", "RUST_TREE", "rust"));
    for (key, value) in [
        ("RUST_TREE", "other"),
        ("APP_TREE", "other"),
        ("CI_COMMIT_SHA", &"b".repeat(40)),
    ] {
        assert!(!invoke("verify", key, value));
    }
    fs::write(path.join("VERSION"), "2.3.0\n").unwrap();
    assert!(!invoke("verify", "RUST_TREE", "rust"));
    fs::write(path.join("VERSION"), "2.2.1\n").unwrap();
    fs::write(path.join("devops/artifacts/backend-image.tar"), "changed").unwrap();
    assert!(!invoke("verify", "RUST_TREE", "rust"));
}
