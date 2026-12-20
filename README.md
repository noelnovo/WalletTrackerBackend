# WalletTracker Backend

## Compatible Android release candidate: 2.2.1

This patch release retains the reviewed 2.2.0 debt/person record validation and
authenticated server-properties API needed by Android 3.2.0. Production 2.0.0 does
not implement those record kinds. The release must pass its own tests and fresh
Sonar gate before manual production publication and Argo sync.
Owner-created protected `vX.Y.Z-ci-check.N` tags may validate the exact candidate
before integration; their pipelines run real security but cannot publish images
or change production. Final release tags still require the strict `vX.Y.Z` form.

The existing additive main-schema migration `d2c100000001` creates only the
`AppProperty` table and initial currency/kind rows. It must not reset/import tenant
data, change registration defaults, create backups or run destructive downgrades.
Keep the existing database/PVC, tenant schema, managed keys and credentials.

Security delivery uses checksum-pinned Syft/scanner images, the complete runtime
CycloneDX without component filtering, environment-only scanner authentication,
and exact-analysis verification of all configured new/overall DT conditions.
Android's scanner/signing role contracts belong to project31; the old combined
branch-scanner/production-keystore grant must not be bootstrapped from this repo.

The Rust/Axum API behind [WalletTracker](https://github.com/noelnovo/WalletTracker),
with database migrations and a complete container-based delivery workflow.

This project connects development, automated testing, software supply-chain analysis,
GitOps deployment, secret management and centralized logging. The overview below
focuses on how the technologies work together, rather than where they are hosted.

## End-to-end architecture

```mermaid
flowchart TB
    subgraph Source["Development and dual remotes"]
        Developer["Development"] --> GitLab["GitLab / primary"]
        GitLab -. "Code backup" .-> GitHub["GitHub / mirror"]
    end

    subgraph Pipeline["Continuous integration and security"]
        CI["GitLab CI / Runner<br/>Tests and coverage"] --> Image["Docker / DinD<br/>Build and smoke-test"]
        CI --> SonarQube["SonarQube<br/>Quality gate"]
        Image --> Syft["Syft / CycloneDX<br/>Image SBOM"]
        Syft --> DependencyTrack["Dependency-Track<br/>Vulnerability analysis"]
        SonarQube --> Gate["Security checks passed"]
        DependencyTrack --> Gate
        Image --> Publish["Publish tested artifact"]
        Gate --> Publish
    end
    GitLab --> CI

    subgraph Delivery["Registry and GitOps delivery"]
        Harbor["Harbor<br/>Immutable images"]
        GitOps["GitOps manifests"] --> ArgoCD["ArgoCD / Kustomize"]
    end
    Publish -->|"Push image"| Harbor
    Publish -->|"Commit image reference"| GitOps
    GitOps -->|"CI refresh webhook"| ArgoCD

    subgraph Runtime["Kubernetes / k3s - dev and production"]
        Workloads["API / Rust migrations"] --> MariaDB["MariaDB<br/>Persistent volumes"]
        VSO["Vault Secrets Operator"]
    end
    ArgoCD -->|"Dev auto / prod manual"| Workloads
    Harbor -->|"Pull image"| Workloads
    Vault["HashiCorp Vault"] -. "CI secrets / OIDC" .-> Pipeline
    Vault -. "Runtime secrets" .-> VSO
    VSO -. "Application secrets" .-> Workloads
    VSO -. "DB credentials" .-> MariaDB

    Public["Internet clients"] --> Cloudflare["Cloudflare<br/>HTTPS / Tunnel"]
    Cloudflare -->|"Production Service"| Workloads
    Internal["Internal clients"] --> Nginx["Nginx Proxy Manager<br/>Internal proxy / TLS certs"]
    Nginx -->|"Development Service"| Workloads

    Workloads -->|"stdout / stderr"| Alloy["Grafana Alloy"]
    MariaDB -->|"stdout / stderr"| Alloy
    Alloy --> Loki["Loki"]
    Loki --> Grafana["Grafana<br/>Logs / dashboards / alerts"]
```

### Technologies and responsibilities

| Area | Technology | Role in the workflow |
|---|---|---|
| Development | Rust, Axum, Cargo, SQLx | Implement the API, test its behavior and version database schema changes. The Android client is maintained separately. |
| Source availability | GitLab + GitHub dual remotes | GitLab is the authoritative backend source and CI platform; GitHub holds a synchronized code backup. This preserves a second copy, not automatic CI or deployment failover. Backend GitHub Actions are disabled to avoid duplicate pipelines. |
| Continuous integration | GitLab CI / Runner | Run operational contracts, application tests, coverage and real migration checks against disposable databases before an image can be published. Merge requests use credential-free checks; trusted protected refs run the privileged security and publication steps. |
| Image validation | Docker / DinD, OCI artifacts | Build and smoke-test the container, then bind it to its source revision, version and SHA-256 receipt. Publication reuses the tested artifact instead of rebuilding it. Docker is the CI build tool; Kubernetes runs the image through containerd. |
| Code quality | SonarQube | Analyze source and coverage, report maintainability and security findings, and require a successful quality gate before publication. |
| Dependency security | Syft, CycloneDX, Dependency-Track | Generate a software bill of materials (SBOM) from the tested image and submit it for dependency and vulnerability analysis. CI waits for processing; this is distinct from SonarQube's source-quality gate. |
| Image registry | Harbor | Store versioned, immutable OCI images over HTTPS. Scoped push and pull identities separate CI publication from workload image access. |
| Desired state | Git, Kustomize | Keep Kubernetes configuration and each environment's image reference under version control. After publication, CI writes the selected reference to Git and immediately refreshes ArgoCD through its webhook. |
| Continuous delivery | ArgoCD | Apply the desired state from Git, run migration hooks and reconcile Kubernetes resources. Development syncs automatically; production requires an approved release and manual sync. CI does not deploy using a cluster-admin kubeconfig. |
| Application runtime | Kubernetes / k3s, containerd | Run isolated development and production workloads with Services, non-root containers, read-only API filesystems, health probes and NetworkPolicies. CI verifies the exact dev revision, image and readiness after rollout. |
| Database | MariaDB, Rust migrations, persistent volumes | Keep each environment's data separate and persistent across pod replacement. Version main and tenant schemas; a failed migration blocks rollout. Persistence alone is not a backup or high availability. |
| Secrets | HashiCorp Vault, Vault Secrets Operator (VSO) | Store scoped credentials centrally. CI uses short-lived GitLab OIDC access; VSO delivers filtered Kubernetes Secrets for applications, databases, registry pulls and repository access. Private keys and passwords stay out of Git and images. |
| Internal HTTPS | Nginx Proxy Manager | Manage TLS certificates and reverse-proxy internal service names, including the development API. Internal routing is separate from the public production tunnel. |
| Internet exposure | Cloudflare, Cloudflare Tunnel | Terminate public HTTPS and route requests through an outbound encrypted connector to the production Kubernetes Service, without opening a new inbound WAN port. Databases and development are not publicly exposed. |
| Log collection | Grafana Alloy | Collect API and database stdout/stderr with Kubernetes context and forward logs to centralized storage. |
| Log storage | Loki | Store and query aggregated logs using labels and LogQL, enabling investigation across workloads and environments. |
| Operational visibility | Grafana | Explore Loki logs through shared dashboards and existing alert rules. This documents log-based visibility, not custom business analytics or distributed tracing. |

Solid arrows show delivery, traffic or log flow; dotted arrows show code backup or
credential delivery. Registry-pull and shared tunnel credentials are also delivered
through VSO; their individual edges are omitted to keep the overview readable.
Shared services have their own lifecycle—this repository does not install the whole platform.

## Delivery policy

- **Development:** reviewed changes land on protected `dev`; successful tests,
  security checks and image publication lead to GitOps writeback, an immediate
  ArgoCD refresh and an automatically verified rollout. Image tags include the
  version and source revision.
- **Production:** a reviewed `dev` → `main` release and matching protected `vX.Y.Z`
  tag precede manual image publication and an approved manual ArgoCD sync.
  Routine source or documentation updates are not production releases.
- **Source backup:** corresponding branches are synchronized across GitLab and
  GitHub. A second remote protects source availability, not database contents.
- **Data safety:** dev checks use synthetic data, never production finances.
  Persistent volumes are not a recovery plan, and there is no scheduled
  WalletTracker database backup in Kubernetes. Vault backups protect secrets,
  not application data; risky database work needs an explicitly approved recovery plan.

## Repository guide

| Path | Contents |
|---|---|
| `rust/` | Axum HTTP service and contract unit tests (stable Rust, SQLx/MySQL with rustls) |
| `app/` | Non-root runtime image definition for the API and migration hook |
| `.gitlab/ci.yml` | Backend pipeline; the root `.gitlab-ci.yml` includes it |
| `rust/src/bin/ops/`, `devops/tests/` | Rust CI and operator commands, plus an archived GitLab-native compiler check |
| `k8s/`, `argocd/`, `bootstrap/` | Environment manifests, VSO declarations, Argo Applications and operator-owned bootstrap resources |
| `rust/src/migration/`, `devops/database/sql/` | Forward-only schema graph, checkpoints and separately authorized operator SQL |
| `devops/config/`, `VERSION` | Current environment policy and delivery version |
| `devops/records/` | Historical migration/audit evidence, not the active deployment runbook |
| `bruno/` | API request collections |

## API image

Build from the repository root with BuildKit: `docker build --build-context wallet-src=./rust -t wallettracker-ci app`.
The builder runs the locked Rust tests before compiling the release binary. The final
Alpine image serves port 5000 using `/app/wallet-api` as UID 10001. It contains
no delivery tools. The same binary with `migrate` runs the Argo Sync hook before
the Deployment. API startup never migrates, provisions or generates keys. Keep the
existing VSO environment and mounted matching RSA pair; missing inputs fail closed.

The Rust migrator reads the existing `alembic_version` table. The main graph is
`f19f76872f76 → d2a100000001 → d2c100000001`; the tenant graph is
`c34bd55b3ea7 → d2b100000001`. Unversioned nonempty databases, unknown or multiple
heads and partial DDL stop migration. Never stamp or reset a schema to recover.
MariaDB DDL implicitly commits; review incomplete steps before another attempt.
The existing upgrade/restore checkpoints remain mandatory where configured. The
schema-only approval is bound to the exact image, database and namespace; no new
approval is generated. The two reviewed v2 main heads plus the exact tenant head
require no repeat approval. Legacy expenses are copied using decimal half-up cents,
ordered revisions and stable UUIDv5 IDs without deleting legacy data.

The deployed v2-only contract is permanent in this binary: v1 health and readiness
remain, other v1 calls return 410. `/api/v2` supports login, register, rotating refresh,
logout, properties and GET/POST sync. The main database owns sessions, grants, rate
limits and properties. Each sync uses the authenticated user's tenant credentials,
integer minor units, a tenant-local clock and retry receipts. Never enable registration
as a migration workaround. Provisioning failure can leave an account requiring review;
do not drop databases or replay grants automatically.

## Local checks

Run from the repository root with stable Rust:

```sh
cargo test --locked --manifest-path rust/Cargo.toml --all-targets
cargo run --locked --manifest-path rust/Cargo.toml --bin wallet-ops -- check
cargo run --locked --manifest-path rust/Cargo.toml --bin wallet-ops -- plan
```

`check` verifies the reviewed inputs, gated CI includes, scoped Vault policy data,
GitOps isolation and the derived production manifest. The dev resource list is the
base; `render` only rewrites `k8s/prod/resources.json`. Review changes to pinned
inputs and their SHA-256 digests together. Neither command changes image tags.
`plan` is read-only; the legacy writer is not supported. The operator-only
`database-proof` command emits digests/counts to a protected pipe; `database-compare`
reads that receipt on stdin and fails if preservation checks differ. These are not
part of CI or an authorization to read a database.

CI uses separate test jobs, Rust coverage and disposable MariaDB 11.4.12 image
checks. `wallet-ops smoke` requires disposable DinD; the fixture uses only synthetic
credentials, keys and rows. Keep the complete image SBOM, exact-analysis gate,
protected job identities and manual production publication. The new migration hook
requires a matching new image; do not sync it against the previous API binary.
Never point synthetic tests at live databases or copy production credentials.
