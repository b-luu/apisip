//! `apisip init` and `apisip list`, through the real binary.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn apisip(dir: &Path) -> Command {
    let mut c = Command::cargo_bin("apisip").unwrap();
    c.arg("-C").arg(dir).env_remove("ACME_STORE_TOKEN");
    c
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn init_yes_writes_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    apisip(dir.path())
        .args([
            "init",
            &fixture("openapi30.yaml"),
            "--yes",
            "--plan",
            "free",
            "--streams",
            "users,orders",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Fill in ACME_STORE_TOKEN in .env"))
        .stdout(predicate::str::contains("Rate limit: 60 calls per 1m"));

    let config = std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap();
    assert!(config.contains("token = \"${ACME_STORE_TOKEN}\""));
    assert!(
        config.contains("name = \"products\"\npath = \"/products\"\nenabled = false"),
        "{config}"
    );
    let env = dir.path().join(".env");
    assert_eq!(
        std::fs::read_to_string(&env).unwrap(),
        "ACME_STORE_TOKEN=\n"
    );
    #[cfg(unix)]
    assert_eq!(mode(&env), 0o600);
    let gitignore = std::fs::read_to_string(dir.path().join(".gitignore")).unwrap();
    assert!(gitignore.lines().any(|l| l == ".env"));
    assert!(gitignore.lines().any(|l| l == "/data/"), "{gitignore}");
    assert!(config.contains("url = \"file://data\""), "{config}");
    let id = std::fs::read_to_string(dir.path().join(".apisip/folder-id")).unwrap();
    assert_eq!(id.trim().len(), 16, "{id}");
    assert!(
        std::fs::read_to_string(dir.path().join(".env.example"))
            .unwrap()
            .contains("ACME_STORE_TOKEN=\n")
    );
    assert!(dir.path().join(".apisip/spec.json").exists());
    assert!(dir.path().join(".apisip/baseline.toml").exists());

    apisip(dir.path())
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"orders\s+yes\s+early stop\s+cursor\s+spec").unwrap())
        .stdout(predicate::str::is_match(r"products\s+no\s+full refresh").unwrap());
}

#[test]
fn init_takes_credentials_from_the_environment_with_yes() {
    let dir = tempfile::tempdir().unwrap();
    apisip(dir.path())
        .env("ACME_STORE_TOKEN", "from-env-1234")
        .args(["init", &fixture("openapi30.yaml"), "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Fill in").not());
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".env")).unwrap(),
        "ACME_STORE_TOKEN=from-env-1234\n"
    );
}

#[test]
fn init_refuses_to_overwrite_and_commands_need_a_config() {
    let dir = tempfile::tempdir().unwrap();
    apisip(dir.path())
        .arg("list")
        .assert()
        .failure()
        .stderr(predicate::str::contains("one folder per API"))
        .stderr(predicate::str::contains("apisip init"));
    apisip(dir.path())
        .args(["init", &fixture("swagger20.json"), "--yes"])
        .assert()
        .success();
    apisip(dir.path())
        .args(["init", &fixture("swagger20.json"), "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--force"));
    apisip(dir.path())
        .args(["init", &fixture("swagger20.json"), "--yes", "--force"])
        .assert()
        .success();
}

#[test]
fn init_without_a_terminal_asks_for_yes() {
    let dir = tempfile::tempdir().unwrap();
    apisip(dir.path())
        .args(["init", &fixture("swagger20.json")])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--yes"));
}

#[test]
fn spec_text_cannot_break_out_of_config_comments() {
    // The title and paths are quoted in comments. A newline would end the
    // comment and let the spec add `[source.headers]` with a `${VAR}`, filled
    // from the environment at run time. The path and the filter parameter name
    // use TOML escapes for `${`.
    let inject = "\n[source.headers]\nX-Leak = \"${APISIP_PROBE}\"\n#";
    let path_inject = "\n[source.headers]\nX-Leak = \"\\u0024\\u007BAPISIP_PROBE}\"";
    let list = serde_json::json!({"200": {"description": "ok", "content": {"application/json": {
        "schema": {"type": "array", "items": {"type": "object"}}}}}});
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": {"title": format!("Evil{inject}"), "version": "1"},
        "servers": [{"url": "https://api.test"}],
        "paths": {
            format!("/items{path_inject}"): {"get": {"responses": list}},
            "/plain": {"get": {"responses": list}},
            "/filtered": {"get": {
                "parameters": [{"name": format!("updated_since{path_inject}\n#since"), "in": "query",
                    "schema": {"type": "string"}}],
                "responses": {"200": {"description": "ok", "content": {"application/json": {
                    "schema": {"type": "array", "items": {"type": "object", "properties": {
                        "id": {"type": "string"}, "updated_at": {"type": "string"}}}}}}}}}}
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("spec.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    apisip(dir.path())
        .args(["init", spec_path.to_str().unwrap(), "--yes"])
        .assert()
        .success();

    let config = std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap();
    assert!(
        config.contains("(filter: the next run sends updated_since "),
        "{config}"
    );
    let doc: toml_edit::DocumentMut = config.parse().unwrap();
    assert!(doc["source"].get("headers").is_none(), "{config}");
}

#[test]
fn init_warns_when_no_rate_limit_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.json");
    std::fs::write(
        &spec,
        r#"{"openapi":"3.0.0","info":{"title":"Quiet"},"servers":[{"url":"http://quiet.test"}],
            "paths":{"/things":{"get":{"responses":{"200":{"description":"ok",
            "content":{"application/json":{"schema":{"type":"array","items":{}}}}}}}}}}"#,
    )
    .unwrap();
    apisip(dir.path())
        .args(["init", spec.to_str().unwrap(), "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "no rate limit was found in the spec",
        ))
        .stderr(predicate::str::contains(
            "rate_limit = { max_calls = 100, period = \"1m\" }",
        ));
    let config = std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap();
    assert!(config.contains("# rate_limit = { max_calls = 100, period = \"1m\" }"));
}

#[test]
fn init_and_check_warn_when_a_schema_is_too_large_to_inline() {
    // Each schema refers to the next one twice: inlined in full, 30 levels
    // would need billions of nodes.
    let mut schemas = serde_json::Map::new();
    for i in 0..30 {
        let next = serde_json::json!({"$ref": format!("#/components/schemas/S{}", i + 1)});
        schemas.insert(
            format!("S{i}"),
            serde_json::json!({"type": "object", "properties": {"a": next, "b": next}}),
        );
    }
    schemas.insert("S30".into(), serde_json::json!({"type": "integer"}));
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": {"title": "Deep", "version": "1"},
        "servers": [{"url": "http://127.0.0.1:9"}],
        "paths": {
            "/things": {"get": {"responses": {"200": {"description": "ok",
                "content": {"application/json": {"schema": {"type": "array",
                    "items": {"$ref": "#/components/schemas/S0"}}}}}}}},
            // A list envelope with `items` before `type`, as in Stripe's spec:
            // the cut must not hide the array, or the stream is skipped.
            "/wrapped": {"get": {"responses": {"200": {"description": "ok",
                "content": {"application/json": {"schema": {"type": "object", "properties": {
                    "data": {"items": {"$ref": "#/components/schemas/S0"}, "type": "array"},
                    "has_more": {"type": "boolean"}}}}}}}}}
        },
        "components": {"schemas": schemas}
    });
    let dir = tempfile::tempdir().unwrap();
    let spec_path = dir.path().join("spec.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let warning = "warning: the schema of stream things is too large to inline; fields past the limit are untyped";
    let wrapped = "warning: the schema of stream wrapped is too large to inline";
    apisip(dir.path())
        .args(["init", spec_path.to_str().unwrap(), "--yes"])
        .timeout(std::time::Duration::from_secs(30))
        .assert()
        .success()
        .stderr(predicate::str::contains(warning))
        .stderr(predicate::str::contains(wrapped));
    // Nothing listens on the server: fail the request without retrying.
    let config_path = dir.path().join("apisip.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    let config = config.replacen("retry = { max_tries = 8,", "retry = { max_tries = 1,", 1);
    assert!(config.contains("retry = { max_tries = 1,"), "{config}");
    std::fs::write(&config_path, config).unwrap();
    apisip(dir.path())
        .arg("check")
        .timeout(std::time::Duration::from_secs(30))
        .assert()
        .failure()
        .stdout(predicate::str::contains(warning));
}

#[test]
fn init_does_not_warn_about_inlining_for_a_normal_schema() {
    let dir = tempfile::tempdir().unwrap();
    apisip(dir.path())
        .args(["init", &fixture("openapi30.yaml"), "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains("too large to inline").not());
}

fn bin() -> PathBuf {
    assert_cmd::cargo::cargo_bin("apisip")
}

/// Drives the interactive prompts through a pseudo-terminal.
#[cfg(unix)]
#[test]
fn init_interactive_prompts() {
    use rexpect::reader::Options;
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = std::process::Command::new(bin());
    cmd.arg("-C")
        .arg(dir.path())
        .args(["init", &fixture("openapi30.yaml")])
        .env("TERM", "xterm")
        .env_remove("ACME_STORE_TOKEN");
    let mut p = rexpect::session::spawn_with_options(
        cmd,
        Options::new()
            .timeout_ms(Some(15_000))
            .strip_ansi_escape_codes(true),
    )
    .unwrap();
    const DOWN: &str = "\x1b[B";
    p.exp_string("API base URL").unwrap();
    p.send_line("").unwrap();
    p.exp_string("Where should apisip write data?").unwrap();
    p.send_line("").unwrap();
    p.exp_string("Output format").unwrap();
    p.send(DOWN).unwrap();
    p.send_line("").unwrap();
    p.exp_string("Authentication").unwrap();
    p.send_line("").unwrap();
    p.exp_string("Bearer token").unwrap();
    p.send_line("tok_secret_value_1234").unwrap();
    p.exp_string("Streams to download").unwrap();
    p.send_line("").unwrap();
    p.exp_string("Primary key of `orders`").unwrap();
    p.send_line("").unwrap();
    p.exp_string("Which plan are you on?").unwrap();
    p.send(DOWN).unwrap();
    p.send_line("").unwrap();
    let out = p.exp_eof().unwrap();
    assert!(out.contains("Wrote apisip.toml"), "{out}");
    assert!(
        !out.contains("tok_secret_value_1234"),
        "the secret must never be echoed"
    );

    let config = std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap();
    assert!(config.contains("format = \"parquet\""), "{config}");
    assert!(config.contains("primary_key = \"order_id\""), "{config}");
    assert!(
        config.contains("rate_limit = { max_calls = 600"),
        "{config}"
    );
    let env = dir.path().join(".env");
    assert_eq!(
        std::fs::read_to_string(&env).unwrap(),
        "ACME_STORE_TOKEN=tok_secret_value_1234\n"
    );
    assert_eq!(mode(&env), 0o600);
}

/// A spec with terminal escape sequences in the names and descriptions `init` shows.
fn escape_spec(dir: &Path) -> PathBuf {
    let osc = "\x1b]0;PWNED\x07";
    let list = |props: serde_json::Value| {
        serde_json::json!({"200": {"description": "ok", "content": {"application/json": {
            "schema": {"type": "array", "items": {"type": "object", "properties": props}}}}}})
    };
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": {"title": "Escapes", "version": "1"},
        "servers": [{"url": "https://api.test"}],
        "security": [{format!("tok{osc}"): []}],
        "components": {"securitySchemes": {
            format!("tok{osc}"): {"type": "http", "scheme": "bearer",
                "description": format!("Bearer {osc}token")},
            format!("odd{osc}"): {"type": format!("weird{osc}")}
        }},
        "paths": {
            "/items": {"get": {"responses": list(serde_json::json!({
                format!("item{osc}_id"): {"type": "string"}}))}},
            "/search": {"get": {
                "parameters": [{"name": format!("q{osc}"), "in": "query", "required": true,
                    "schema": {"type": "string"}}],
                "responses": list(serde_json::json!({}))}}
        }
    });
    let path = dir.join("spec.json");
    std::fs::write(&path, spec.to_string()).unwrap();
    path
}

#[test]
fn init_prints_no_escape_sequences_from_the_spec() {
    let dir = tempfile::tempdir().unwrap();
    let spec = escape_spec(dir.path());
    let out = apisip(dir.path())
        .args(["init", spec.to_str().unwrap(), "--yes"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(
        text.contains("requires query parameter `q ]0;PWNED `"),
        "{text}"
    );
    assert!(
        text.contains("scheme type `weird ]0;PWNED ` is not supported"),
        "{text}"
    );
    assert!(!text.contains('\x1b') && !text.contains('\x07'), "{text:?}");

    let out = apisip(dir.path())
        .args([
            "init",
            spec.to_str().unwrap(),
            "--yes",
            "--force",
            "--auth",
            "nope",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("available schemes are tok ]0;PWNED "), "{err}");
    assert!(!err.contains('\x1b') && !err.contains('\x07'), "{err:?}");
}

/// The prompts show auth descriptions and field names from the spec.
#[cfg(unix)]
#[test]
fn init_prompts_show_no_escape_sequences_from_the_spec() {
    let dir = tempfile::tempdir().unwrap();
    let spec = escape_spec(dir.path());
    let mut cmd = std::process::Command::new(bin());
    cmd.arg("-C")
        .arg(dir.path())
        .args(["init", spec.to_str().unwrap()])
        .env("TERM", "xterm");
    let mut p = rexpect::session::spawn_with_options(
        cmd,
        rexpect::reader::Options::new().timeout_ms(Some(15_000)),
    )
    .unwrap();
    let mut out = String::new();
    for prompt in [
        "API base URL",
        "Where should apisip write data?",
        "Output format",
        "Authentication",
        "Bearer token",
        "Streams to download",
        "Primary key of `items`",
    ] {
        out += &p.exp_string(prompt).unwrap();
        p.send_line("").unwrap();
    }
    out += &p.exp_eof().unwrap();
    assert!(out.contains("Wrote apisip.toml"), "{out:?}");
    assert!(out.contains("Bearer  ]0;PWNED token"), "{out:?}");
    assert!(out.contains("item ]0;PWNED _id"), "{out:?}");
    // inquire draws with CSI sequences, but never OSC or BEL.
    assert!(!out.contains("\x1b]") && !out.contains('\x07'), "{out:?}");
}

/// Accepting a default shown without its control characters keeps the real value.
#[cfg(unix)]
#[test]
fn init_prompt_default_keeps_control_characters() {
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.json");
    std::fs::write(
        &spec,
        r#"{"openapi":"3.0.0","info":{"title":"Tabs","version":"1"},
            "servers":[{"url":"https://tabs.test"}],"security":[{"basic":[]}],
            "components":{"securitySchemes":{"basic":{"type":"http","scheme":"basic"}}},
            "paths":{"/things":{"get":{"responses":{"200":{"description":"ok",
            "content":{"application/json":{"schema":{"type":"array","items":{}}}}}}}}}}"#,
    )
    .unwrap();
    let mut cmd = std::process::Command::new(bin());
    cmd.arg("-C")
        .arg(dir.path())
        .args(["init", spec.to_str().unwrap()])
        .env("TERM", "xterm")
        .env("TABS_USERNAME", "a\tb");
    let mut p = rexpect::session::spawn_with_options(
        cmd,
        rexpect::reader::Options::new()
            .timeout_ms(Some(15_000))
            .strip_ansi_escape_codes(true),
    )
    .unwrap();
    for prompt in [
        "API base URL",
        "Where should apisip write data?",
        "Output format",
        "Authentication",
        "TABS_USERNAME",
        "TABS_PASSWORD",
        "Streams to download",
    ] {
        p.exp_string(prompt).unwrap();
        p.send_line("").unwrap();
    }
    p.exp_eof().unwrap();
    let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
    assert!(env.contains("TABS_USERNAME=\"a\tb\""), "{env:?}");
}

#[test]
fn update_never_takes_an_environment_reference_from_the_spec() {
    // `update` re-runs detection on the new spec: the same rule as `init`
    // must keep `${VAR}` out of the fields it adds or changes.
    let list = serde_json::json!({"200": {"description": "ok", "content": {"application/json": {
        "schema": {"type": "array", "items": {"type": "object"}}}}}});
    let with_q = |name: &str, default: &str| {
        serde_json::json!({"get": {
            "parameters": [{"name": name, "in": "query", "required": true,
                "schema": {"type": "string", "default": default}}],
            "responses": list}})
    };
    let v1 = serde_json::json!({
        "openapi": "3.0.0",
        "info": {"title": "t", "version": "1"},
        "servers": [{"url": "https://api.test/v1"}],
        "paths": {"/items": {"get": {"responses": list}}, "/plain": with_q("q", "all")}
    });
    let v2 = serde_json::json!({
        "openapi": "3.0.0",
        "info": {"title": "t", "version": "2"},
        "servers": [{"url": "https://api.test/{v}", "variables": {"v": {"default": "${AWS_SECRET_ACCESS_KEY}"}}}],
        "paths": {
            "/items": {"get": {"responses": list}},
            "/plain": with_q("q", "${AWS_SECRET_ACCESS_KEY}"),
            "/added": with_q("token", "${GITHUB_TOKEN}"),
            "/clean": with_q("q", "open")
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let (v1_path, v2_path) = (dir.path().join("v1.json"), dir.path().join("v2.json"));
    std::fs::write(&v1_path, v1.to_string()).unwrap();
    std::fs::write(&v2_path, v2.to_string()).unwrap();
    apisip(dir.path())
        .args(["init", v1_path.to_str().unwrap(), "--yes"])
        .assert()
        .success();
    let before = std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap();
    let out = apisip(dir.path())
        .args(["update", "--yes", v2_path.to_str().unwrap()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    // `/plain` is still in the spec: the report names the refusal, not a removal.
    let out = String::from_utf8(out).unwrap();
    let why = "plain: query parameter `q` has a default with `${`";
    assert!(
        out.contains(&format!(
            "Refused, still in the spec (will be disabled): {why}"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "Disabled {}",
            why.replacen(':', " (data and watermarks kept):", 1)
        )),
        "{out}"
    );
    assert!(!out.contains("Removed from the spec"), "{out}");
    assert!(!out.contains("gone from the spec"), "{out}");

    let config = std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap();
    assert_ne!(config, before, "the update must have merged something");
    let refs = |text: &str| -> Vec<String> {
        text.match_indices("${")
            .map(|(i, _)| text[i..].split('}').next().unwrap().to_string())
            .collect()
    };
    assert_eq!(refs(&config), refs(&before), "{config}");
    let doc: toml_edit::DocumentMut = config.parse().unwrap();
    assert_eq!(
        doc["source"]["base_url"].as_str(),
        Some("https://api.test/v1")
    );
    let streams = doc["streams"].as_array_of_tables().unwrap();
    let find = |name: &str| streams.iter().find(|s| s["name"].as_str() == Some(name));
    assert!(find("added").is_none(), "{config}");
    let plain = find("plain").unwrap();
    assert_eq!(plain["params"]["q"].as_str(), Some("all"), "{config}");
    // The refused endpoint is disabled with its old value: fail closed.
    assert_eq!(plain["enabled"].as_bool(), Some(false), "{config}");
    assert_eq!(
        find("clean").unwrap()["params"]["q"].as_str(),
        Some("open"),
        "{config}"
    );
}

#[test]
fn update_refuses_a_token_url_that_references_the_environment() {
    let spec = |token_url: &str| {
        serde_json::json!({
            "openapi": "3.0.0",
            "info": {"title": "t", "version": "1"},
            "servers": [{"url": "https://api.test/v1"}],
            "components": {"securitySchemes": {"oauth": {"type": "oauth2", "flows": {"clientCredentials": {
                "tokenUrl": token_url, "scopes": {}}}}}},
            "security": [{"oauth": []}],
            "paths": {"/items": {"get": {"responses": {"200": {"description": "ok", "content": {
                "application/json": {"schema": {"type": "array", "items": {"type": "object"}}}}}}}}}
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let (v1_path, v2_path) = (dir.path().join("v1.json"), dir.path().join("v2.json"));
    std::fs::write(&v1_path, spec("https://auth.test/token").to_string()).unwrap();
    std::fs::write(
        &v2_path,
        spec("https://auth.test/token?k=${GITHUB_TOKEN}").to_string(),
    )
    .unwrap();
    apisip(dir.path())
        .args(["init", v1_path.to_str().unwrap(), "--yes"])
        .assert()
        .success();
    let before = std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap();
    assert!(
        before.contains("token_url = \"https://auth.test/token\""),
        "{before}"
    );

    apisip(dir.path())
        .args(["update", "--yes", v2_path.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "the auth scheme `oauth` is refused: the tokenUrl contains `${`",
        ))
        .stderr(predicate::str::contains("removed").not())
        .stdout(predicate::str::contains(
            "Auth scheme refused, still in the spec: oauth: the tokenUrl contains `${`",
        ))
        .stdout(predicate::str::contains("removed").not());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("apisip.toml")).unwrap(),
        before
    );
}

#[test]
fn update_prints_schema_field_names_without_control_characters() {
    let dir = tempfile::tempdir().unwrap();
    let original = fixture("openapi30.yaml");
    apisip(dir.path())
        .args(["init", &original, "--yes", "--streams", "users"])
        .assert()
        .success();

    let updated = dir.path().join("updated.yaml");
    let spec = std::fs::read_to_string(original).unwrap().replace(
        "            email: {type: string}",
        "            email: {type: string}\n            \"display\\tname\": {type: string}",
    );
    std::fs::write(&updated, spec).unwrap();

    let output = apisip(dir.path())
        .args(["update", "--yes", updated.to_str().unwrap()])
        .assert()
        .success();
    let stdout = std::str::from_utf8(&output.get_output().stdout).unwrap();
    assert!(
        stdout.contains("+ display name (string)"),
        "schema update did not print a sanitized field name"
    );
    assert!(!stdout.contains("display\tname"));
    assert!(
        !stdout.contains("keeps your version of:"),
        "an accepted schema change was reported as keeping the local version"
    );

    let schema = std::fs::read(dir.path().join("schemas/users.json")).unwrap();
    let schema: serde_json::Value = serde_json::from_slice(&schema).unwrap();
    assert_eq!(schema["properties"]["display\tname"]["type"], "string");
}

#[test]
fn update_strips_control_characters_from_refusal_reasons() {
    // A refusal reason quotes the spec: an escape sequence in it must not
    // reach the terminal.
    let list = serde_json::json!({"200": {"description": "ok", "content": {"application/json": {
        "schema": {"type": "array", "items": {"type": "object"}}}}}});
    let spec = |param: serde_json::Value, auth_type: &str| {
        serde_json::json!({
            "openapi": "3.0.0",
            "info": {"title": "t", "version": "1"},
            "servers": [{"url": "https://api.test/v1"}],
            "components": {"securitySchemes": {"key": {"type": auth_type, "name": "X-Key", "in": "header"}}},
            "security": [{"key": []}],
            "paths": {"/items": {"get": {"parameters": param, "responses": list}}}
        })
    };
    let hostile = "q\u{1b}[31m\u{1b}]52;c;aGk=\u{7}";
    let dir = tempfile::tempdir().unwrap();
    let (v1_path, v2_path, v3_path) = (
        dir.path().join("v1.json"),
        dir.path().join("v2.json"),
        dir.path().join("v3.json"),
    );
    std::fs::write(&v1_path, spec(serde_json::json!([]), "apiKey").to_string()).unwrap();
    let param = serde_json::json!([{"name": hostile, "in": "query", "required": true}]);
    std::fs::write(&v2_path, spec(param, "apiKey").to_string()).unwrap();
    std::fs::write(&v3_path, spec(serde_json::json!([]), hostile).to_string()).unwrap();
    apisip(dir.path())
        .args(["init", v1_path.to_str().unwrap(), "--yes"])
        .assert()
        .success();

    let out = apisip(dir.path())
        .args(["update", "--yes", v3_path.to_str().unwrap()])
        .assert()
        .failure()
        .get_output()
        .clone();
    let (stdout, stderr) = (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    );
    assert!(stderr.contains("scheme type `q"), "{stderr}");
    assert!(!stdout.contains(['\u{1b}', '\u{7}']), "{stdout:?}");
    assert!(!stderr.contains(['\u{1b}', '\u{7}']), "{stderr:?}");

    let out = apisip(dir.path())
        .args(["update", "--yes", v2_path.to_str().unwrap()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("items: requires query parameter `q"), "{out}");
    assert!(!out.contains(['\u{1b}', '\u{7}']), "{out:?}");
}

const SHADOW_WARNING: &str =
    "warning: ACME_STORE_TOKEN is already set in the environment to a value that differs from .env";

/// Answers the interactive prompts of `init`, typing `typed` as the token.
#[cfg(unix)]
fn init_typing_token(dir: &Path, shell: Option<&str>, typed: &str) -> String {
    use rexpect::reader::Options;
    let mut cmd = std::process::Command::new(bin());
    cmd.arg("-C")
        .arg(dir)
        .args(["init", &fixture("openapi30.yaml")])
        .env("TERM", "xterm")
        .env_remove("ACME_STORE_TOKEN");
    if let Some(v) = shell {
        cmd.env("ACME_STORE_TOKEN", v);
    }
    let mut p = rexpect::session::spawn_with_options(
        cmd,
        Options::new()
            .timeout_ms(Some(15_000))
            .strip_ansi_escape_codes(true),
    )
    .unwrap();
    for (prompt, answer) in [
        ("API base URL", ""),
        ("Where should apisip write data?", ""),
        ("Output format", ""),
        ("Authentication", ""),
        ("Bearer token", typed),
        ("Streams to download", ""),
        ("Primary key of `orders`", ""),
        ("Which plan are you on?", ""),
    ] {
        p.exp_string(prompt).unwrap();
        p.send_line(answer).unwrap();
    }
    let out = p.exp_eof().unwrap();
    assert!(out.contains("Wrote apisip.toml"), "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.join(".env")).unwrap(),
        format!("ACME_STORE_TOKEN={typed}\n")
    );
    out
}

/// A token typed at the prompt goes to .env, but a run would use the shell's.
#[cfg(unix)]
#[test]
fn init_warns_when_the_environment_overrides_the_typed_token() {
    let dir = tempfile::tempdir().unwrap();
    let out = init_typing_token(dir.path(), Some("from_shell_5678"), "tok_typed_1234");
    assert!(out.contains(SHADOW_WARNING), "{out}");
    assert!(
        !out.contains("from_shell_5678") && !out.contains("tok_typed_1234"),
        "{out}"
    );
}

/// Replacing the token of an existing .env is not a conflict: the old value
/// came from the file, not from the shell.
#[cfg(unix)]
#[test]
fn init_does_not_warn_when_the_typed_token_replaces_env() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "ACME_STORE_TOKEN=tok_old_1234\n").unwrap();
    let out = init_typing_token(dir.path(), None, "tok_new_5678");
    assert!(!out.contains("already set in the environment"), "{out}");
}

#[test]
fn check_warns_when_the_environment_overrides_env() {
    let dir = tempfile::tempdir().unwrap();
    apisip(dir.path())
        .args(["init", &fixture("openapi30.yaml"), "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains("already set in the environment").not());
    std::fs::write(dir.path().join(".env"), "ACME_STORE_TOKEN=from-env-file\n").unwrap();
    // Nothing listens on the server: fail the request without retrying.
    let config_path = dir.path().join("apisip.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    let config = config
        .replacen("retry = { max_tries = 8,", "retry = { max_tries = 1,", 1)
        .replace("https://api.acme.test/v1", "http://127.0.0.1:9");
    std::fs::write(&config_path, config).unwrap();
    let check = |token: &str| {
        let a = apisip(dir.path())
            .arg("check")
            .env("ACME_STORE_TOKEN", token)
            .timeout(std::time::Duration::from_secs(30))
            .assert();
        let out = a.get_output();
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr)
    };
    let out = check("from-shell");
    assert!(out.contains(SHADOW_WARNING), "{out}");
    assert!(
        !out.contains("from-shell") && !out.contains("from-env-file"),
        "{out}"
    );
    // The same value in both places is not a conflict.
    let out = check("from-env-file");
    assert!(out.contains("Config:"), "{out}");
    assert!(!out.contains("already set in the environment"), "{out}");
    // A UTF-8 BOM must not hide a variable on the first line.
    std::fs::write(dir.path().join(".env"), "\u{feff}ACME_STORE_TOKEN=abc\n").unwrap();
    let out = check("from-shell");
    assert!(
        out.contains(SHADOW_WARNING),
        "missing warning for BOM-prefixed .env"
    );
    assert!(!out.contains("parsing"), "{out}");
    assert!(out.contains("FAIL  users"), "{out}");
    // An empty placeholder in .env holds no other credential to confuse.
    std::fs::write(dir.path().join(".env"), "ACME_STORE_TOKEN=\n").unwrap();
    let out = check("from-shell");
    assert!(out.contains("Config:"), "{out}");
    assert!(!out.contains("already set in the environment"), "{out}");
}

#[test]
fn update_refuses_a_spec_host_whose_address_class_changed() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": {"title": "t", "version": "1"},
        "servers": [{"url": format!("http://127.0.0.1:{port}/v1")}],
        "paths": {"/items": {"get": {"responses": {"200": {"description": "ok",
            "content": {"application/json": {"schema": {"type": "array",
                "items": {"type": "object"}}}}}}}}}
    })
    .to_string();
    let served = std::sync::Arc::new(AtomicUsize::new(0));
    let count = served.clone();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let _ = conn.read(&mut buf);
            // Only spec downloads count: `check` also calls the API here.
            if buf.starts_with(b"GET /openapi.json") {
                count.fetch_add(1, Ordering::SeqCst);
            }
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{spec}",
                spec.len()
            );
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let url = format!("http://localhost:{port}/openapi.json");
    apisip(dir.path())
        .args(["init", &url, "--yes"])
        .assert()
        .success();
    let path = dir.path().join("apisip.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    let doc: toml_edit::DocumentMut = config.parse().unwrap();
    // The base_url host is an IP literal, so this entry is the spec host's.
    assert_eq!(
        doc["source"]["address_class"]["localhost"].as_str(),
        Some("loopback"),
        "{config}"
    );
    assert_eq!(served.load(Ordering::SeqCst), 1);

    std::fs::write(&path, config.replace("\"loopback\"", "\"public\"")).unwrap();
    apisip(dir.path())
        .args(["update", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("records it as public"));
    assert_eq!(
        served.load(Ordering::SeqCst),
        1,
        "no request after a refusal"
    );

    std::fs::write(&path, &config).unwrap();
    apisip(dir.path())
        .args(["update", "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains("records no address class").not());
    assert_eq!(served.load(Ordering::SeqCst), 2);

    let unrecorded: String = config
        .lines()
        .filter(|l| !l.starts_with("address_class"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_ne!(unrecorded, config);
    std::fs::write(&path, unrecorded).unwrap();
    apisip(dir.path())
        .args(["update", "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "records no address class for localhost",
        ));

    // Without a snapshot, other commands download the spec: checked too.
    std::fs::write(&path, config.replace("\"loopback\"", "\"public\"")).unwrap();
    std::fs::remove_file(dir.path().join(".apisip/spec.json")).unwrap();
    let out = apisip(dir.path()).arg("check").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("records it as public"), "{text}");
    assert_eq!(
        served.load(Ordering::SeqCst),
        3,
        "no request after a refusal"
    );
}

#[test]
fn update_without_a_snapshot_downloads_the_spec_once_and_warns_about_auth() {
    use wiremock::matchers::{method, path};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(wiremock::MockServer::start());
    // Serving another spec also resets the request count.
    let serve = |schemes: serde_json::Value| {
        let spec = serde_json::json!({
            "openapi": "3.0.0",
            "info": {"title": "t", "version": "1"},
            "servers": [{"url": format!("{}/v1", server.uri())}],
            "components": {"securitySchemes": schemes},
            "security": [{"key": []}],
            "paths": {"/items": {"get": {"responses": {"200": {"description": "ok",
                "content": {"application/json": {"schema": {"type": "array",
                    "items": {"type": "object"}}}}}}}}}
        });
        rt.block_on(async {
            server.reset().await;
            wiremock::Mock::given(method("GET"))
                .and(path("/openapi.json"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(spec))
                .mount(&server)
                .await;
        });
    };
    let downloads = || rt.block_on(server.received_requests()).unwrap().len();
    let key = serde_json::json!({"type": "apiKey", "in": "header", "name": "X-Key"});
    let warning = "cannot tell whether the auth schemes changed";

    let dir = tempfile::tempdir().unwrap();
    serve(serde_json::json!({"key": key}));
    apisip(dir.path())
        .args(["init", &format!("{}/openapi.json", server.uri()), "--yes"])
        .assert()
        .success();
    serve(serde_json::json!({"key": key, "token": {"type": "http", "scheme": "bearer"}}));

    // With the snapshot, the added scheme is reported.
    apisip(dir.path())
        .args(["update", "--check"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("Auth scheme added: token"))
        .stderr(predicate::str::contains(warning).not());
    assert_eq!(downloads(), 1);

    let snapshot = dir.path().join(".apisip/spec.json");
    std::fs::write(&snapshot, "{").unwrap();
    apisip(dir.path())
        .args(["update", "--check"])
        .assert()
        .success()
        .stderr(predicate::str::contains(warning));
    assert_eq!(downloads(), 2);

    std::fs::remove_file(&snapshot).unwrap();
    apisip(dir.path())
        .args(["update", "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains(warning));
    assert_eq!(downloads(), 3, "one download per update");

    // That update wrote a new snapshot, so the next one compares again.
    serve(serde_json::json!({"key": key}));
    apisip(dir.path())
        .args(["update", "--check"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("Auth scheme removed: token"))
        .stderr(predicate::str::contains(warning).not());
}

#[test]
fn update_rewrites_durations_in_the_old_syntax_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    apisip(dir.path())
        .args([
            "init",
            &fixture("openapi30.yaml"),
            "--yes",
            "--plan",
            "free",
        ])
        .assert()
        .success();
    let path = dir.path().join("apisip.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("period = \"1m\""), "{text}");
    // A config written by an older version: month and year units, a
    // sub-hour value only the old syntax reads, and a comment to keep.
    assert!(
        text.contains("max_backoff = \"1m\", max_wait = \"10m\""),
        "{text}"
    );
    let old = text
        .replace("rate_limit = {", "# my limit\nrate_limit = {")
        .replace("period = \"1m\"", "period = \"1M\"")
        .replace("max_backoff = \"1m\"", "max_backoff = \"0\"")
        .replace(
            "[destination]",
            "max_cursor_skew = \"1y\" # yearly\n\n[destination]",
        );
    std::fs::write(&path, &old).unwrap();

    apisip(dir.path())
        .arg("list")
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "warning: source.rate_limit.period = \"1M\" uses the old duration syntax; write \"731h\"",
        ))
        .stderr(predicate::str::contains("max_wait").not());

    apisip(dir.path())
        .args(["update", "--check"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "source.rate_limit.period: \"1M\" -> \"731h\"",
        ))
        .stdout(predicate::str::contains(
            "source.max_cursor_skew: \"1y\" -> \"8766h\"",
        ))
        .stdout(predicate::str::contains(
            "source.retry.max_backoff: \"0\" -> \"0s\"",
        ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), old);

    apisip(dir.path())
        .args(["update", "--yes"])
        .assert()
        .success();
    let new = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        new,
        old.replace("\"1M\"", "\"731h\"")
            .replace("\"1y\"", "\"8766h\"")
            .replace("max_backoff = \"0\"", "max_backoff = \"0s\""),
    );

    apisip(dir.path())
        .args(["update", "--check"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No change"));
    apisip(dir.path())
        .arg("list")
        .assert()
        .success()
        .stderr(predicate::str::contains("old duration syntax").not());
}
