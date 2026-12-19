use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use rust_decimal::Decimal;
use std::thread::sleep;

const PROJECT: &str = "noelpatata_WalletTrackerAPI_0cf0ca12-f6dd-434b-9dbd-b121383d2888";
const SCANNER: &str = "sonarsource/sonar-scanner-cli@sha256:38207bba3d98c8ce6f6c051ea2b9f05a24480da78c9ee5945ceafc3d9de02b88";
fn annotation(value: &str) -> String {
    value
        .chars()
        .take(1000)
        .collect::<String>()
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}
fn decimal(v: &Value, key: &str) -> Result<Decimal> {
    Decimal::from_str_exact(field(v, key)?).map_err(|_| ())
}
fn conditions(config: &Value, actual: &Value) -> Result<usize> {
    ensure(actual["status"] == "OK")?;
    let rows = actual["conditions"].as_array().ok_or(())?;
    let mut count = 0;
    for wanted in config["conditions"].as_array().ok_or(())? {
        let metric = field(wanted, "metric")?;
        if !metric.starts_with("dependencytrack_") && !metric.starts_with("new_dependencytrack_") {
            continue;
        }
        let mut matching = rows.iter().filter(|r| r["metricKey"] == metric);
        let row = matching.next().ok_or(())?;
        ensure(
            matching.next().is_none()
                && row["status"] == "OK"
                && field(row, "comparator")? == field(wanted, "op")?
                && decimal(row, "errorThreshold")? == decimal(wanted, "error")?,
        )?;
        decimal(row, "actualValue")?;
        count += 1;
    }
    ensure(count > 0)?;
    Ok(count)
}
struct Sonar<'a> {
    client: &'a Client,
    base: &'a str,
    token: &'a str,
}
impl Sonar<'_> {
    fn query(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        response(
            self.client
                .get(format!("{}{path}", self.base))
                .basic_auth(self.token, Some(""))
                .query(params),
        )
    }
    fn verify(&self, report: &str) -> Result<()> {
        let id = report
            .lines()
            .find_map(|s| s.strip_prefix("ceTaskId="))
            .filter(|s| !s.is_empty())
            .ok_or(())?;
        let data = self.query("/api/ce/task", &[("id", id)])?;
        let task = &data["task"];
        ensure(task["status"] == "SUCCESS" && task["componentKey"] == PROJECT)?;
        let analysis = field(task, "analysisId")?;
        let assigned = self.query("/api/qualitygates/get_by_project", &[("project", PROJECT)])?;
        let config = self.query(
            "/api/qualitygates/show",
            &[("name", field(&assigned["qualityGate"], "name")?)],
        )?;
        let actual = self.query(
            "/api/qualitygates/project_status",
            &[("analysisId", analysis)],
        )?;
        let count = conditions(&config, &actual["projectStatus"])?;
        println!(
            "{}",
            json!({"exact_analysis_id":analysis,"configured_dt_conditions_evaluated":count,"sonarqube_quality_gate_passed":true,"dependency_track_analyzed":true})
        );
        Ok(())
    }
    fn diagnostics(&self) -> Result<()> {
        let status = self.query(
            "/api/qualitygates/project_status",
            &[("projectKey", PROJECT)],
        )?;
        for condition in status["projectStatus"]["conditions"].as_array().ok_or(())? {
            if condition["status"] == "ERROR" {
                eprintln!(
                    "::error title=Sonar quality gate::{}",
                    annotation(&format!(
                        "{}: actual={}; required={}",
                        field(condition, "metricKey")?,
                        field(condition, "actualValue")?,
                        field(condition, "errorThreshold")?
                    ))
                );
                println!(
                    "{}",
                    json!({"failed_metric":condition["metricKey"],"actual":condition["actualValue"],"required":condition["errorThreshold"],"op":condition["comparator"]})
                );
            }
        }
        let issues = self.query(
            "/api/issues/search",
            &[
                ("componentKeys", PROJECT),
                ("resolved", "false"),
                ("inNewCodePeriod", "true"),
                ("ps", "100"),
            ],
        )?;
        for issue in issues["issues"].as_array().ok_or(())? {
            println!(
                "{}",
                json!({"rule":issue["rule"],"component":issue["component"],"line":issue["line"],"severity":issue["severity"]})
            );
        }
        if let Ok(hotspots) = self.query(
            "/api/hotspots/search",
            &[
                ("projectKey", PROJECT),
                ("status", "TO_REVIEW"),
                ("ps", "100"),
            ],
        ) {
            for item in hotspots["hotspots"].as_array().ok_or(())? {
                println!(
                    "{}",
                    json!({"hotspot":item["key"],"component":item["component"],"line":item["line"]})
                );
            }
        }
        Ok(())
    }
}
fn endpoint(value: &str) -> Result<&str> {
    let url = reqwest::Url::parse(value).map_err(|_| ())?;
    ensure(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
    )?;
    Ok(value.trim_end_matches('/'))
}
fn track(client: &Client, dt: &Value) -> Result<()> {
    let url = endpoint(field(dt, "DT_URL")?)?;
    let api = field(dt, "DT_API_KEY")?;
    let body = json!({"project":field(dt,"DT_PROJECT_UUID")?,"bom":STANDARD.encode(fs::read("bom.json").map_err(|_|())?)});
    let result = response(
        client
            .put(format!("{url}/api/v1/bom"))
            .header("X-Api-Key", api)
            .json(&body),
    )?;
    let token = uuid::Uuid::parse_str(field(&result, "token")?).map_err(|_| ())?;
    for _ in 0..120 {
        let state = response(
            client
                .get(format!("{url}/api/v1/event/token/{token}"))
                .header("X-Api-Key", api),
        )?;
        match state["processing"].as_bool() {
            Some(false) => return Ok(()),
            Some(true) => sleep(Duration::from_secs(5)),
            None => return Err(()),
        }
    }
    Err(())
}
pub fn scan(diagnostics: bool) -> Result<()> {
    let client = https()?;
    let token = login(&client, "scan")?;
    let values = vault(&client, &token, SONAR)?;
    let sonar = Sonar {
        client: &client,
        base: endpoint(field(&values, "SONAR_HOST_URL")?)?,
        token: field(&values, "SONAR_TOKEN")?,
    };
    ensure(
        sonar.base.starts_with("https://")
            && values.get("SONAR_PROJECT_KEY").is_none_or(|p| p == PROJECT),
    )?;
    if diagnostics {
        return sonar.diagnostics();
    }
    track(&client, &vault(&client, &token, TRACK)?)?;
    let report = ".scannerwork/report-task.txt";
    if std::path::Path::new(report).exists() {
        fs::remove_file(report).map_err(|_| ())?;
    }
    let volume = format!("{}:/usr/src", env::current_dir().map_err(|_| ())?.display());
    let output = Command::new("timeout")
        .args([
            "600",
            "docker",
            "run",
            "--rm",
            "--entrypoint",
            "sonar-scanner",
            "--env",
            "SONAR_TOKEN",
            "--env",
            "SONAR_HOST_URL",
            "--volume",
            &volume,
            SCANNER,
            "-Dsonar.qualitygate.wait=true",
            "-Dsonar.qualitygate.timeout=300",
        ])
        .env("SONAR_TOKEN", sonar.token)
        .env("SONAR_HOST_URL", sonar.base)
        .output()
        .map_err(|_| ())?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).to_lowercase();
        for hint in [
            "quality gate status: failed",
            "not authorized",
            "authentication failed",
            "project not found",
            "permission denied",
            "failed to connect",
            "unknownhostexception",
            "sslhandshakeexception",
            "cannot resolve",
            "unable to create",
            "analysis report uploaded",
            "does not exist",
            "outofmemoryerror",
        ] {
            if text.contains(hint) {
                eprintln!("Scanner: {hint}");
            }
        }
        let _ = sonar.diagnostics();
        return Err(());
    }
    sonar.verify(&read(report)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_unverified_or_credential_bearing_endpoints() {
        for value in [
            "http://example.invalid",
            "https://test@example.invalid",
            "https://example.invalid/?unexpected=1",
            "not a URL",
        ] {
            assert!(endpoint(value).is_err());
        }
        assert_eq!(
            endpoint("https://example.invalid/"),
            Ok("https://example.invalid")
        );
    }
    #[test]
    fn diagnostics_bound_and_escape_commands() {
        let text = annotation(&format!("coverage\n::notice::unsafe% {}", "x".repeat(2000)));
        assert!(text.contains("%0A::notice::unsafe%25"));
        assert!(text.len() < 1100);
        assert!(!text.contains('\n'));
    }
    #[test]
    fn all_configured_conditions_required() {
        let mut config = json!({"conditions":[]});
        let mut actual = json!({"status":"OK","conditions":[]});
        assert!(conditions(&config, &actual).is_err());
        for metric in ["dependencytrack_high", "new_dependencytrack_high"] {
            config["conditions"]
                .as_array_mut()
                .unwrap()
                .push(json!({"metric":metric,"op":"GT","error":"0"}));
            assert!(conditions(&config, &actual).is_err());
            actual["conditions"].as_array_mut().unwrap().push(json!({"metricKey":metric,"status":"OK","comparator":"GT","actualValue":"0","errorThreshold":"0.0"}));
        }
        assert_eq!(conditions(&config, &actual), Ok(2));
        for (key, wrong) in [
            ("status", "ERROR"),
            ("comparator", "LT"),
            ("actualValue", "NaN"),
            ("errorThreshold", "1"),
        ] {
            let mut changed = actual.clone();
            changed["conditions"][1][key] = json!(wrong);
            assert!(conditions(&config, &changed).is_err());
        }
        actual["status"] = json!("ERROR");
        assert!(conditions(&config, &actual).is_err());
    }
}
