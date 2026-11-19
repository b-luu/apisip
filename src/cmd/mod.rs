pub mod check;
pub mod init;
pub mod inspect;
pub mod list;
pub mod replay;
pub mod run;
pub mod update;

use anyhow::{Context, Result, bail};
use url::Url;

use crate::config::{Config, Pagination, StreamConfig, interpolate};
use crate::detect::{schema_truncated, stream_record_schema};
use crate::http::ApiClient;
use crate::schema::{RecordSchema, SOURCE_KEY};
use crate::sink::Store;
use crate::spec::Spec;
use crate::workspace::Workspace;

/// The streams to run: the named ones, or every enabled one.
pub(crate) fn select_streams(config: &Config, names: &[String]) -> Result<Vec<StreamConfig>> {
    if names.is_empty() {
        return Ok(config
            .streams
            .iter()
            .filter(|s| s.enabled)
            .cloned()
            .collect());
    }
    names
        .iter()
        .map(|n| {
            let s = find_stream(config, n)?;
            if !s.enabled {
                bail!("stream `{n}` is disabled in apisip.toml (set enabled = true)");
            }
            Ok(s.clone())
        })
        .collect()
}

/// The stream named `name` in apisip.toml, or an error that lists the known ones.
pub(super) fn find_stream<'a>(config: &'a Config, name: &str) -> Result<&'a StreamConfig> {
    config
        .streams
        .iter()
        .find(|s| s.name == name)
        .with_context(|| {
            format!(
                "no stream `{name}` in apisip.toml; known: {}",
                config
                    .streams
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

/// Where a stream's schema comes from: `spec`, `inferred`, `edited` (the
/// file differs from what apisip wrote), or `?` when the spec is unreadable.
pub(crate) fn schema_label(ws: &Workspace, spec: Option<&Spec>, s: &StreamConfig) -> &'static str {
    match ws.read_schema(&s.name).ok().flatten() {
        Some(_) if ws.schema_edited(&s.name).unwrap_or(false) => "edited",
        Some(v) if v.get(SOURCE_KEY).and_then(|v| v.as_str()) == Some("inferred") => "inferred",
        Some(_) => "spec",
        None => match spec {
            Some(spec) if stream_record_schema(spec, s).is_some() => "spec",
            Some(_) => "inferred",
            None => "?",
        },
    }
}

/// The destination, or `None` when it is a local folder nothing was written to yet.
pub(crate) fn open_existing_store(ws: &Workspace, config: &Config) -> Option<Store> {
    let url = interpolate(&config.destination.url).ok()?;
    if !url.starts_with("s3://") && !Store::local_dir(&url, &ws.dir).ok()?.exists() {
        return None;
    }
    Store::open(&config.destination, &ws.dir).ok()
}

/// A stream's record schema: `schemas/<stream>.json`, or the spec's when
/// the file is missing. `None` when there is neither: the run infers one.
pub(crate) fn load_schema(
    ws: &Workspace,
    spec: Option<&Spec>,
    s: &StreamConfig,
) -> Result<Option<RecordSchema>> {
    let cast = s.cast;
    if let Some(v) = ws.read_schema(&s.name)? {
        return match RecordSchema::from_file(&v) {
            Some(schema) => Ok(Some(RecordSchema { cast, ..schema })),
            None => bail!(
                "schemas/{}.json has no `properties`: it must describe one record as an object",
                s.name
            ),
        };
    }
    let schema = spec
        .and_then(|sp| stream_record_schema(sp, s))
        .and_then(|i| RecordSchema::from_spec(&i))
        .map(|schema| RecordSchema { cast, ..schema });
    if schema.is_some() {
        eprintln!(
            "warning: schemas/{}.json is missing, so the spec's schema is used; `apisip update` writes the file",
            s.name
        );
    }
    Ok(schema)
}

/// One warning per `.env` variable that the process environment overrides.
/// A `.env` this cannot read gives no warning: a warning never fails a command.
pub fn shadow_warnings(ws: &Workspace) -> Vec<String> {
    crate::envfile::shadowed(&ws.env_path())
        .unwrap_or_default()
        .into_iter()
        .map(|k| {
            format!(
                "warning: {k} is already set in the environment to a value that differs from .env; \
                 apisip uses the environment value. Unset it, or make both agree."
            )
        })
        .collect()
}

/// The warning for a stream whose spec schema is too large to inline in full.
pub(crate) fn truncation_warning(spec: &Spec, s: &StreamConfig) -> Option<String> {
    schema_truncated(spec, s).then(|| {
        format!(
            "warning: the schema of stream {} is too large to inline; fields past the limit are untyped",
            s.name
        )
    })
}

/// The content of a schema file for a stream the spec describes.
pub(crate) fn spec_schema_file(spec: &Spec, s: &StreamConfig) -> Option<serde_json::Value> {
    let mut item = stream_record_schema(spec, s)?;
    RecordSchema::from_spec(&item)?;
    item[SOURCE_KEY] = "spec".into();
    Some(item)
}

/// The endpoint URL with the stream's fixed params, before paging and incremental params.
pub(crate) fn first_url(client: &ApiClient, s: &StreamConfig) -> Result<Url> {
    let mut url = client.endpoint(&s.path)?;
    for (k, v) in &s.params {
        crate::http::paginate::set_param(&mut url, k, &interpolate(v)?);
    }
    if let Some(sort) = s.incremental.as_ref().and_then(|i| i.sort.as_ref()) {
        crate::http::paginate::set_param(&mut url, &sort.param, &sort.value);
        for (k, v) in &sort.params {
            crate::http::paginate::set_param(&mut url, k, v);
        }
    }
    Ok(url)
}

pub(crate) fn pagination_label(p: &Option<Pagination>) -> &'static str {
    match p {
        None => "single page",
        Some(Pagination::PageNumber { .. }) => "page number",
        Some(Pagination::Offset { .. }) => "offset",
        Some(Pagination::Cursor { .. }) => "cursor",
        Some(Pagination::NextUrl { .. }) => "next url",
        Some(Pagination::LinkHeader) => "link header",
    }
}

/// Spec text made safe to print: a control character could start a terminal
/// escape sequence that rewrites the screen.
pub(crate) fn printable(s: &str) -> String {
    s.replace(char::is_control, " ")
}

/// The warning printed when no static rate limit is configured.
pub(crate) fn print_rate_limit_warning(long: bool) {
    if long {
        eprintln!(
            "warning: no rate limit was found in the spec, so none is configured.\n\
             apisip still backs off on 429 responses and follows rate-limit headers, but a\n\
             static limit avoids hitting the API too hard. Check the provider's docs or\n\
             pricing page, then add under [source] in apisip.toml:\n\
             \n    rate_limit = {{ max_calls = 100, period = \"1m\" }}\n"
        );
    } else {
        eprintln!(
            "warning: no rate_limit in apisip.toml; add `rate_limit = {{ max_calls = N, period = \"1m\" }}` under [source]"
        );
    }
}
