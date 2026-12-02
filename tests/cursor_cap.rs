//! A far-future cursor must not become the watermark: later records would
//! never be fetched again.

use apisip::cmd::run::{RunOptions, run};
use apisip::workspace::Workspace;
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FUTURE: &str = "2099-01-01T00:00:00Z";

fn spec() -> Value {
    json!({
        "openapi": "3.0.3",
        "info": {"title": "Cap Test", "version": "1"},
        "paths": {"/users": {"get": {
            "parameters": [
                {"name": "updated_since", "in": "query", "schema": {"type": "string"}},
                {"name": "sort", "in": "query", "schema": {"type": "string"}}
            ],
            "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {
                "type": "array",
                "items": {"type": "object", "properties": {
                    "id": {"type": "integer"},
                    "updated_at": {"type": "string", "format": "date-time"}
                }}
            }}}}}
        }}}
    })
}

fn users(ids: &[(i64, &str)]) -> Value {
    Value::Array(
        ids.iter()
            .map(|(id, t)| json!({"id": id, "updated_at": t}))
            .collect(),
    )
}

fn setup(dir: &std::path::Path, server: &MockServer, incremental: &str, extra: &str) -> Workspace {
    std::fs::write(dir.join("spec.json"), spec().to_string()).unwrap();
    std::fs::write(
        dir.join("apisip.toml"),
        format!(
            r#"
[source]
spec = "spec.json"
base_url = "{}"
retry = {{ max_tries = 1 }}
{extra}

[destination]
url = "file://out"

[[streams]]
name = "users"
path = "/users"
primary_key = "id"
incremental = {incremental}
"#,
            server.uri()
        ),
    )
    .unwrap();
    Workspace::new(Some(dir.to_path_buf())).unwrap()
}

fn state(dir: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("out/_apisip/state.json")).unwrap()).unwrap()
}

fn watermark(dir: &std::path::Path) -> Option<String> {
    state(dir)["streams"]["users"]["watermark"]
        .as_str()
        .map(str::to_owned)
}

fn last_report(dir: &std::path::Path) -> Value {
    let st = state(dir);
    let id = st["streams"]["users"]["last_run_id"].as_str().unwrap();
    let mut m: Value = serde_json::from_slice(
        &std::fs::read(dir.join(format!("out/_apisip/runs/{id}.json"))).unwrap(),
    )
    .unwrap();
    m["streams"]["users"].take()
}

fn warnings(report: &Value) -> impl Iterator<Item = &str> {
    report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
}

#[tokio::test]
async fn filter_mode_keeps_fetching_after_a_far_future_cursor() {
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ws = setup(
        dir,
        &server,
        r#"{ cursor = "updated_at", param = "updated_since" }"#,
        "",
    );

    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param_is_missing("updated_since"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(users(&[(1, "2026-01-01T00:00:00Z"), (2, FUTURE)])),
        )
        .mount(&server)
        .await;
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some("2026-01-01T00:00:00Z"));
    let r = last_report(dir);
    assert_eq!(r["records"], 2, "the far-future record is still written");
    assert!(
        warnings(&r).any(
            |w| w.starts_with("1 record(s) have a `updated_at` value later than")
                && w.contains("Z (run start + 24h): they were written")
        ),
        "{:?}",
        r["warnings"]
    );

    // The next run asks from the real watermark and gets the newer record.
    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param("updated_since", "2026-01-01T00:00:00Z"))
        .respond_with(ResponseTemplate::new(200).set_body_json(users(&[
            (1, "2026-01-01T00:00:00Z"),
            (2, FUTURE),
            (3, "2026-01-02T00:00:00Z"),
        ])))
        .mount(&server)
        .await;
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some("2026-01-02T00:00:00Z"));
    let r = last_report(dir);
    assert_eq!(
        (r["records"].as_u64(), r["unchanged"].as_u64()),
        (Some(2), Some(1))
    );
}

#[tokio::test]
async fn early_stop_keeps_fetching_after_a_far_future_cursor() {
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ws = setup(
        dir,
        &server,
        r#"{ cursor = "updated_at", sort = { param = "sort", value = "-updated_at" } }"#,
        "",
    );

    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(users(&[(2, FUTURE), (1, "2026-01-01T00:00:00Z")])),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some("2026-01-01T00:00:00Z"));

    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(ResponseTemplate::new(200).set_body_json(users(&[
            (2, FUTURE),
            (3, "2026-01-02T00:00:00Z"),
            (1, "2026-01-01T00:00:00Z"),
        ])))
        .mount(&server)
        .await;
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some("2026-01-02T00:00:00Z"));
    assert_eq!(last_report(dir)["records"], 2, "records 2 and 3");
}

#[tokio::test]
async fn full_refresh_keeps_a_watermark_under_the_cap() {
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ws = setup(
        dir,
        &server,
        r#"{ cursor = "updated_at", param = "updated_since" }"#,
        "",
    );
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(users(&[(2, "2026-01-02T00:00:00Z")])),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(users(&[(1, "2026-01-01T00:00:00Z")])),
        )
        .mount(&server)
        .await;
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    let full = RunOptions {
        full_refresh: true,
        ..Default::default()
    };
    assert!(run(&ws, full).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some("2026-01-02T00:00:00Z"));
}

#[tokio::test]
async fn full_refresh_lowers_a_far_future_watermark() {
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let incremental = r#"{ cursor = "updated_at", param = "updated_since" }"#;
    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param_is_missing("updated_since"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(users(&[(1, "2026-01-01T00:00:00Z"), (2, FUTURE)])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param("updated_since", FUTURE))
        .respond_with(ResponseTemplate::new(200).set_body_json(users(&[(2, FUTURE)])))
        .mount(&server)
        .await;

    // A skew this large lets the far-future value in, as before the cap existed.
    let ws = setup(dir, &server, incremental, r#"max_cursor_skew = "200y""#);
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some(FUTURE));

    // With the default skew, an incremental run warns but does not lower it.
    let ws = setup(dir, &server, incremental, "");
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some(FUTURE));
    let r = last_report(dir);
    assert!(
        warnings(&r).any(|w| w
            .starts_with(&format!("the stored watermark ({FUTURE}) is later than"))
            && w.contains("apisip run --full-refresh --stream users")),
        "{:?}",
        r["warnings"]
    );

    // A full refresh saw every record: it resets the watermark.
    let full = RunOptions {
        full_refresh: true,
        ..Default::default()
    };
    assert!(run(&ws, full).await.unwrap());
    assert_eq!(watermark(dir).as_deref(), Some("2026-01-01T00:00:00Z"));
}

#[tokio::test]
async fn integer_cursors_above_2_53_advance_exactly() {
    // 2^53 + 1: as an f64 it rounds to its neighbour below.
    const W: u64 = 9_007_199_254_740_993;
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ws = setup(
        dir,
        &server,
        r#"{ cursor = "id", param = "updated_since" }"#,
        "",
    );
    let ids = |v: &[u64]| Value::Array(v.iter().map(|i| json!({"id": i})).collect());

    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param_is_missing("updated_since"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ids(&[W - 1, W])))
        .mount(&server)
        .await;
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir), Some(W.to_string()));

    // The record at the watermark is skipped; the one just above it is new.
    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param("updated_since", W.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(ids(&[W, W + 1])))
        .mount(&server)
        .await;
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir), Some((W + 1).to_string()));
    let r = last_report(dir);
    assert_eq!(
        (r["records"].as_u64(), r["unchanged"].as_u64()),
        (Some(1), Some(1))
    );
}

#[tokio::test]
async fn an_epoch_number_cursor_is_capped() {
    const NOW: u64 = 1_767_225_600; // 2026-01-01
    const FAR: u64 = 4_102_444_800; // 2100-01-01
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let incremental = r#"{ cursor = "id", param = "updated_since", epoch = "seconds" }"#;
    let ids = |v: &[u64]| Value::Array(v.iter().map(|i| json!({"id": i})).collect());

    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param_is_missing("updated_since"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ids(&[NOW, FAR])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .and(query_param("updated_since", FAR.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(ids(&[FAR])))
        .mount(&server)
        .await;
    let ws = setup(dir, &server, incremental, "");
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    assert_eq!(watermark(dir), Some(NOW.to_string()));
    let r = last_report(dir);
    assert_eq!(r["records"], 2, "the far-future record is still written");
    assert!(
        warnings(&r).any(
            |w| w.starts_with("1 record(s) have a `id` value later than")
                && w.contains(r#"with incremental.epoch = "seconds""#)
        ),
        "{:?}",
        r["warnings"]
    );

    // A watermark stored past the cap (here, by a huge skew) gets a warning,
    // and a full refresh lowers it.
    let full = || RunOptions {
        full_refresh: true,
        ..Default::default()
    };
    let wide = setup(dir, &server, incremental, r#"max_cursor_skew = "200y""#);
    assert!(run(&wide, full()).await.unwrap());
    assert_eq!(watermark(dir), Some(FAR.to_string()));
    let ws = setup(dir, &server, incremental, "");
    assert!(run(&ws, RunOptions::default()).await.unwrap());
    let r = last_report(dir);
    assert!(
        warnings(&r).any(|w| w.starts_with(&format!("the stored watermark ({FAR}) is later than"))),
        "{:?}",
        r["warnings"]
    );
    assert!(run(&ws, full()).await.unwrap());
    assert_eq!(watermark(dir), Some(NOW.to_string()));
}
