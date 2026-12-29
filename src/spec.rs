//! Loading OpenAPI 3.0 / 3.1 and Swagger 2.0 documents, and walking them.
//!
//! The spec is kept as a plain `serde_json::Value`: one walker covers every
//! version, and unknown vendor extensions survive untouched.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Swagger2,
    OpenApi30,
    OpenApi31,
}

#[derive(Debug, Clone)]
pub struct Spec {
    pub root: Value,
    /// Where the spec came from: a URL or a file path. Used to resolve
    /// relative server URLs.
    pub origin: String,
}

#[derive(Debug, Clone)]
pub struct Operation<'a> {
    pub method: &'static str,
    pub path: &'a str,
    pub op: &'a Value,
    /// Path-level and operation-level parameters, refs resolved, operation-level winning.
    /// Their `schema` is not resolved: readers call `Spec::resolve` on it.
    pub params: Vec<&'a Value>,
}

impl<'a> Operation<'a> {
    #[cfg(test)]
    pub fn param(&self, name: &str) -> Option<&'a Value> {
        self.params
            .iter()
            .copied()
            .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
    }

    pub fn query_params(&self) -> impl Iterator<Item = &'a Value> + '_ {
        self.params
            .iter()
            .copied()
            .filter(|p| p.get("in").and_then(Value::as_str) == Some("query"))
    }

    pub fn description(&self) -> String {
        let s = |k: &str| self.op.get(k).and_then(Value::as_str).unwrap_or("");
        format!("{}\n{}", s("summary"), s("description"))
    }
}

/// Largest spec download, decoded. GitHub's full REST spec is about 12 MB of JSON.
const SPEC_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Longest spec download, body included, as for one API request.
const SPEC_TIMEOUT: Duration = Duration::from_secs(300);

/// Most redirects one spec download follows.
const SPEC_MAX_REDIRECTS: usize = 10;

/// Fetches a spec from a URL, connecting to the addresses in `pins` for their
/// hosts, or reads it from a file relative to `base_dir`.
pub async fn fetch_text(
    src: &str,
    base_dir: &Path,
    pins: &[(String, Vec<SocketAddr>)],
) -> Result<String> {
    if src.starts_with("http://") || src.starts_with("https://") {
        fetch_url(src, pins, SPEC_MAX_BYTES, SPEC_TIMEOUT).await
    } else {
        let path = src.strip_prefix("file://").unwrap_or(src);
        let path = base_dir.join(path);
        std::fs::read_to_string(&path).with_context(|| format!("reading spec {}", path.display()))
    }
}

async fn fetch_url(
    src: &str,
    pins: &[(String, Vec<SocketAddr>)],
    limit: u64,
    timeout: Duration,
) -> Result<String> {
    let url = reqwest::Url::parse(src).context("invalid spec URL")?;
    // A signed spec URL may carry credentials under arbitrary query keys.
    let mut display_url = url.clone();
    let _ = display_url.set_username("");
    let _ = display_url.set_password(None);
    display_url.set_query(None);
    display_url.set_fragment(None);
    let shown = crate::http::masked_url(&display_url, &[]);
    let download = async {
        let resp = follow(url, pins.to_vec())
            .await
            .with_context(|| format!("fetching spec {shown}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("fetching spec {shown}: HTTP {status}");
        }
        let hint = format!(
            "over the {} MiB limit for a spec download: save the spec to a file and pass its path",
            limit / (1024 * 1024)
        );
        let body = crate::http::read_limited(resp, limit, &hint)
            .await
            .with_context(|| format!("fetching spec {shown}"))?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    };
    match tokio::time::timeout(timeout, download).await {
        Ok(text) => text,
        Err(_) => bail!(
            "fetching spec {shown}: no complete answer after {timeout:?}: save the spec to a file \
             and pass its path"
        ),
    }
}

/// Requests `url` and follows its redirects. Each hop has its own client, which
/// connects only to the addresses checked for that hop.
async fn follow(
    mut url: reqwest::Url,
    mut pins: Vec<(String, Vec<SocketAddr>)>,
) -> Result<reqwest::Response> {
    for _ in 0..=SPEC_MAX_REDIRECTS {
        let mut builder = reqwest::Client::builder();
        for (host, addrs) in &pins {
            builder = builder.resolve_to_addrs(host, addrs);
        }
        let resp = builder
            .user_agent(concat!("apisip/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()?
            .get(url.clone())
            .header(
                "accept",
                "application/json, application/yaml;q=0.9, */*;q=0.5",
            )
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let location = match resp.status().as_u16() {
            301 | 302 | 303 | 307 | 308 => resp.headers().get(reqwest::header::LOCATION),
            _ => None,
        };
        let Some(location) = location else {
            return Ok(resp);
        };
        let mut next = url
            .join(&String::from_utf8_lossy(location.as_bytes()))
            .context("invalid redirect URL")?;
        if next.origin() == url.origin() {
            // The same server, at the address just used, so a new DNS answer
            // cannot move it. It gets the credentials of the spec URL again.
            if pins.is_empty()
                && let (Some(url::Host::Domain(host)), Some(addr)) =
                    (url.host(), resp.remote_addr())
            {
                pins = vec![(host.to_string(), vec![SocketAddr::new(addr.ip(), 0)])];
            }
            let _ = next.set_username(url.username());
            let _ = next.set_password(url.password());
        } else {
            pins = crate::http::address::redirect_pins(&next)?;
        }
        url = next;
    }
    bail!("too many redirects")
}

/// Nodes past which one `Spec::inline` call follows no more refs. GitHub's largest
/// record schema is about 9,400 nodes; Stripe's expandable objects pass it.
const INLINE_BUDGET: usize = 20_000;

/// Nodes past which one `Spec::inline` call copies nothing more. Literal nodes are still
/// copied past `INLINE_BUDGET`, and refs into the middle of large schemas can make those
/// many times the size of the spec.
const INLINE_CEILING: usize = 5 * INLINE_BUDGET;

/// YAML 1.2 booleans and last duplicate key wins, as with serde_yaml_ng. No node or event
/// cap: real specs such as GitHub's pass 250,000 nodes. No alias/anchor ratio check: specs
/// reuse one anchor (a shared error response) across hundreds of operations. Depth, scalar
/// bytes, anchors, merge keys and alias replay stay bounded.
fn yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_events: usize::MAX,
            max_nodes: usize::MAX,
            max_depth: 128,
            enforce_alias_anchor_ratio: false,
        },
        duplicate_keys: serde_saphyr::options::DuplicateKeyPolicy::LastWins,
        strict_booleans: true,
    }
}

impl Spec {
    pub async fn load(
        src: &str,
        base_dir: &Path,
        pins: &[(String, Vec<SocketAddr>)],
    ) -> Result<Spec> {
        let text = fetch_text(src, base_dir, pins).await?;
        Spec::parse(&text, src)
    }

    /// Parses JSON first, then YAML (a superset of JSON, but slower and laxer).
    pub fn parse(text: &str, origin: &str) -> Result<Spec> {
        let root: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => serde_saphyr::from_str_with_options(text, yaml_options())
                .context("the spec is neither valid JSON nor YAML")?,
        };
        let spec = Spec {
            root,
            origin: origin.to_string(),
        };
        if spec.root.get("openapi").is_none() && spec.root.get("swagger").is_none() {
            bail!(
                "not an OpenAPI or Swagger document: no `openapi` or `swagger` field at the top level"
            );
        }
        if spec.root.get("paths").and_then(Value::as_object).is_none() {
            bail!("the spec has no `paths`");
        }
        Ok(spec)
    }

    pub fn version(&self) -> Version {
        if self.root.get("swagger").is_some() {
            return Version::Swagger2;
        }
        match self.root.get("openapi").and_then(Value::as_str) {
            Some(v) if v.starts_with("3.0") => Version::OpenApi30,
            _ => Version::OpenApi31,
        }
    }

    pub fn title(&self) -> &str {
        self.root
            .pointer("/info/title")
            .and_then(Value::as_str)
            .unwrap_or("API")
    }

    /// Follows a `$ref` chain to its target. Only local refs (`#/...`) are supported.
    pub fn resolve<'a>(&'a self, mut v: &'a Value) -> &'a Value {
        for _ in 0..32 {
            match v.get("$ref").and_then(Value::as_str) {
                Some(r) => match self.lookup(r) {
                    Some(target) => v = target,
                    None => return v,
                },
                None => return v,
            }
        }
        v
    }

    fn lookup(&self, reference: &str) -> Option<&Value> {
        let pointer = reference.strip_prefix('#')?;
        let decoded = percent_decode(pointer);
        self.root.pointer(&decoded)
    }

    /// Returns a deep copy of a schema with every local `$ref` inlined and
    /// `allOf` merged. A recursive ref is replaced by an empty (free-form) schema.
    #[cfg(test)]
    pub fn inline(&self, v: &Value) -> Value {
        self.inline_bounded(v).0
    }

    /// As `inline`, and whether the copy hit `INLINE_BUDGET` nodes. Past the
    /// budget, a ref is no longer followed and becomes an empty (free-form)
    /// schema: refs that fan out can make the copy exponential in the size of
    /// the spec. Nodes written in the spec itself are still copied, so a `type`
    /// next to a cut ref survives, up to `INLINE_CEILING` nodes. Past depth 64
    /// the copy is cut too.
    pub fn inline_bounded(&self, v: &Value) -> (Value, bool) {
        let mut stack = Vec::new();
        let (mut nodes, mut cut) = (0, false);
        let out = self.inline_inner(v, &mut stack, 0, &mut nodes, &mut cut);
        (out, cut)
    }

    fn inline_inner(
        &self,
        v: &Value,
        stack: &mut Vec<String>,
        depth: usize,
        nodes: &mut usize,
        cut: &mut bool,
    ) -> Value {
        // A long string counts as one node per 64 bytes, so copies of it stay bounded too.
        *nodes += 1 + v.as_str().map_or(0, |t| t.len() / 64);
        if depth > 64 || *nodes > INLINE_CEILING {
            *cut = true;
            return Value::Object(Map::new());
        }
        match v {
            Value::Object(map) => {
                if let Some(r) = map.get("$ref").and_then(Value::as_str) {
                    if stack.iter().any(|s| s == r) {
                        return Value::Object(Map::new());
                    }
                    if *nodes > INLINE_BUDGET {
                        *cut = true;
                        return Value::Object(Map::new());
                    }
                    let Some(target) = self.lookup(r) else {
                        return Value::Object(Map::new());
                    };
                    stack.push(r.to_string());
                    let out = self.inline_inner(target, stack, depth + 1, nodes, cut);
                    stack.pop();
                    return out;
                }
                let mut out = Map::new();
                for (k, child) in map {
                    *nodes += k.len() / 64;
                    if *nodes > INLINE_CEILING {
                        *cut = true;
                        break;
                    }
                    out.insert(
                        k.clone(),
                        self.inline_inner(child, stack, depth + 1, nodes, cut),
                    );
                }
                if let Some(Value::Array(parts)) = out.remove("allOf") {
                    merge_all_of(&mut out, parts);
                }
                Value::Object(out)
            }
            Value::Array(items) => {
                let mut out = Vec::new();
                for i in items {
                    if *nodes > INLINE_CEILING {
                        *cut = true;
                        break;
                    }
                    out.push(self.inline_inner(i, stack, depth + 1, nodes, cut));
                }
                Value::Array(out)
            }
            other => other.clone(),
        }
    }

    /// The API base URL: `servers[0]` for 3.x, `schemes`/`host`/`basePath` for 2.0.
    /// Relative URLs are resolved against the spec's own URL.
    pub fn base_url(&self) -> Option<String> {
        let raw = match self.version() {
            Version::Swagger2 => {
                let scheme = self
                    .root
                    .pointer("/schemes/0")
                    .and_then(Value::as_str)
                    .unwrap_or("https");
                let base_path = self
                    .root
                    .get("basePath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match self.root.get("host").and_then(Value::as_str) {
                    Some(host) => format!("{scheme}://{host}{base_path}"),
                    None => base_path.to_string(),
                }
            }
            _ => {
                let server = self.root.pointer("/servers/0")?;
                let mut url = server.get("url")?.as_str()?.to_string();
                if let Some(vars) = server.get("variables").and_then(Value::as_object) {
                    for (name, var) in vars {
                        if let Some(default) = var.get("default").and_then(Value::as_str) {
                            url = url.replace(&format!("{{{name}}}"), default);
                        }
                    }
                }
                url
            }
        };
        let raw = raw.trim_end_matches('/').to_string();
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Some(raw);
        }
        // Relative server URL: resolve against the spec URL, when it has one.
        let origin = url::Url::parse(&self.origin).ok()?;
        if !origin.scheme().starts_with("http") {
            return None;
        }
        let joined = origin.join(if raw.is_empty() { "/" } else { &raw }).ok()?;
        Some(joined.as_str().trim_end_matches('/').to_string())
    }

    pub fn operations(&self) -> Vec<Operation<'_>> {
        const METHODS: [&str; 8] = [
            "get", "put", "post", "delete", "options", "head", "patch", "trace",
        ];
        let mut out = Vec::new();
        let Some(paths) = self.root.get("paths").and_then(Value::as_object) else {
            return out;
        };
        for (path, item) in paths {
            let item = self.resolve(item);
            let path_params: Vec<&Value> = item
                .get("parameters")
                .and_then(Value::as_array)
                .map(|ps| ps.iter().map(|p| self.resolve(p)).collect())
                .unwrap_or_default();
            for method in METHODS {
                let Some(op) = item.get(method) else { continue };
                let mut params = path_params.clone();
                if let Some(ps) = op.get("parameters").and_then(Value::as_array) {
                    for p in ps {
                        let p = self.resolve(p);
                        let key = |v: &Value| (v.get("name").cloned(), v.get("in").cloned());
                        params.retain(|existing| key(existing) != key(p));
                        params.push(p);
                    }
                }
                out.push(Operation {
                    method,
                    path,
                    op,
                    params,
                });
            }
        }
        out
    }

    pub fn operation(&self, method: &str, path: &str) -> Option<Operation<'_>> {
        self.operations()
            .into_iter()
            .find(|o| o.method == method && o.path == path)
    }

    /// The success response object (200, else the first 2xx, else `default`).
    pub fn success_response<'a>(&'a self, op: &'a Value) -> Option<&'a Value> {
        let responses = op.get("responses")?.as_object()?;
        let pick = responses
            .get("200")
            .or_else(|| {
                responses
                    .iter()
                    .find(|(code, _)| code.starts_with('2'))
                    .map(|(_, v)| v)
            })
            .or_else(|| responses.get("default"))?;
        Some(self.resolve(pick))
    }

    /// Why the success response cannot hold records, if it declares no body
    /// (OpenAPI 3: no `content`; Swagger 2.0: no `schema`) or no JSON one.
    pub fn no_json_body(&self, op: &Value) -> Option<&'static str> {
        let Some(resp) = self.success_response(op) else {
            return Some("declares no success response");
        };
        match self.version() {
            // Swagger 2.0 defines a missing `schema` as "no content returned".
            Version::Swagger2 if resp.get("schema").is_none() => Some("declares no response body"),
            Version::Swagger2 => {
                let produces = op
                    .get("produces")
                    .or_else(|| self.root.get("produces"))
                    .and_then(Value::as_array);
                match produces {
                    // An empty list says nothing about the media type.
                    Some(types)
                        if !types.is_empty()
                            && !types.iter().filter_map(Value::as_str).any(json_media_type) =>
                    {
                        Some("does not return JSON")
                    }
                    _ => None,
                }
            }
            _ => match resp.get("content").and_then(Value::as_object) {
                None => Some("declares no response body"),
                Some(c) if !c.keys().any(|k| json_media_type(k)) => Some("does not return JSON"),
                Some(_) => None,
            },
        }
    }

    /// The inlined JSON schema of the success response, if the spec declares one.
    pub fn response_schema(&self, op: &Value) -> Option<Value> {
        self.response_schema_bounded(op).map(|(v, _)| v)
    }

    /// As `response_schema`, and whether it was cut at the inlining budget.
    pub fn response_schema_bounded(&self, op: &Value) -> Option<(Value, bool)> {
        let resp = self.success_response(op)?;
        let schema = match self.version() {
            Version::Swagger2 => resp.get("schema")?,
            _ => {
                let content = resp.get("content")?.as_object()?;
                let media = content
                    .iter()
                    .find(|(k, _)| k.to_ascii_lowercase().contains("json"))
                    .or_else(|| content.iter().next())?
                    .1;
                media.get("schema")?
            }
        };
        Some(self.inline_bounded(schema))
    }

    /// Names of the headers the success response declares (lowercased), refs resolved.
    pub fn response_headers<'a>(&'a self, op: &'a Value) -> Vec<(String, &'a Value)> {
        self.success_response(op)
            .and_then(|r| r.get("headers"))
            .and_then(Value::as_object)
            .map(|h| {
                h.iter()
                    .map(|(k, v)| (k.to_ascii_lowercase(), self.resolve(v)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Declared security schemes, refs resolved, in declaration order.
    pub fn security_schemes(&self) -> Vec<(String, &Value)> {
        let schemes = match self.version() {
            Version::Swagger2 => self.root.get("securityDefinitions"),
            _ => self.root.pointer("/components/securitySchemes"),
        };
        schemes
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), self.resolve(v)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Scheme names from the top-level `security` requirement, in order.
    pub fn default_security(&self) -> Vec<String> {
        self.root
            .get("security")
            .and_then(Value::as_array)
            .map(|reqs| {
                reqs.iter()
                    .filter_map(Value::as_object)
                    .flat_map(|m| m.keys().cloned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Type of a schema, accepting the 3.1 form `type: [T, "null"]`.
pub fn schema_type(schema: &Value) -> Option<&str> {
    match schema.get("type")? {
        Value::String(s) => Some(s),
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).find(|t| *t != "null"),
        _ => None,
    }
}

fn merge_all_of(out: &mut Map<String, Value>, parts: Vec<Value>) {
    for part in parts {
        let Value::Object(part) = part else { continue };
        for (k, v) in part {
            match (k.as_str(), out.get_mut(&k)) {
                ("properties", Some(Value::Object(existing))) => {
                    if let Value::Object(props) = v {
                        existing.extend(props);
                    }
                }
                ("required", Some(Value::Array(existing))) => {
                    if let Value::Array(req) = v {
                        existing.extend(req);
                    }
                }
                (_, Some(_)) => {}
                (_, None) => {
                    out.insert(k, v);
                }
            }
        }
    }
    if out.contains_key("properties") && !out.contains_key("type") {
        out.insert("type".into(), Value::String("object".into()));
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `application/json`, `application/vnd.api+json`, `*/*`, in any case.
fn json_media_type(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    t.contains("json") || t.starts_with("*/*")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn yaml_with_integer_response_codes() {
        let spec = Spec::parse(
            "openapi: 3.0.3\ninfo: {title: t, version: '1'}\npaths:\n  /a:\n    get:\n      responses:\n        200:\n          description: ok\n",
            "x.yaml",
        )
        .unwrap();
        let op = spec.operation("get", "/a").unwrap();
        assert!(spec.success_response(op.op).is_some());
    }

    #[test]
    fn yaml_anchors_aliases_and_merge_keys() {
        let spec = Spec::parse(
            "openapi: 3.0.3\npaths: {}\ncomponents:\n  schemas:\n    Id: &id {type: integer, format: int64}\n    Page:\n      type: object\n      properties:\n        id: *id\n        size: {<<: *id, maximum: 100}\n        ratio: {type: string, type: number, default: 1.5, minimum: 0}\n        on: {type: boolean, default: yes}\n",
            "x.yaml",
        )
        .unwrap();
        let props = &spec.root["components"]["schemas"]["Page"]["properties"];
        assert_eq!(props["id"], json!({"type": "integer", "format": "int64"}));
        assert_eq!(props["ratio"]["type"], "number");
        assert!(props["ratio"]["default"].is_f64());
        assert!(props["ratio"]["minimum"].is_u64());
        // YAML 1.2: `on` and `yes` stay strings.
        assert_eq!(props["on"]["default"], "yes");
        assert_eq!(
            props["size"],
            json!({"type": "integer", "format": "int64", "maximum": 100})
        );
        assert!(props["size"]["maximum"].is_u64());
    }

    #[test]
    fn large_yaml_spec() {
        let items: String = (0..300_000).map(|i| format!("  - {i}\n")).collect();
        let spec = Spec::parse(
            &format!("openapi: 3.0.3\npaths: {{}}\nx-big:\n{items}"),
            "x.yaml",
        )
        .unwrap();
        assert_eq!(spec.root["x-big"].as_array().unwrap().len(), 300_000);
    }

    #[test]
    fn yaml_anchor_reused_by_many_operations() {
        let paths: String = (0..200)
            .map(|i| format!("  /p{i}:\n    get:\n      responses:\n        '500': *err\n"))
            .collect();
        let spec = Spec::parse(
            &format!("openapi: 3.0.3\nx-err: &err {{description: Error}}\npaths:\n{paths}"),
            "x.yaml",
        )
        .unwrap();
        assert_eq!(
            spec.root["paths"]["/p199"]["get"]["responses"]["500"]["description"],
            "Error"
        );
    }

    #[test]
    fn yaml_alias_bomb_is_refused() {
        let mut text =
            String::from("openapi: 3.0.3\npaths: {}\nl0: &l0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..10 {
            let p = i - 1;
            text += &format!(
                "l{i}: &l{i} [*l{p}, *l{p}, *l{p}, *l{p}, *l{p}, *l{p}, *l{p}, *l{p}, *l{p}, *l{p}]\n"
            );
        }
        let err = format!("{:#}", Spec::parse(&text, "x.yaml").unwrap_err());
        assert!(err.contains("budget breached"), "{err}");
    }

    #[test]
    fn invalid_yaml_error_names_the_line() {
        let err = Spec::parse("openapi: 3.0.3\npaths:\n  /a: [unclosed\n", "x.yaml").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("neither valid JSON nor YAML"), "{msg}");
        assert!(msg.contains("line 3"), "{msg}");
    }

    #[test]
    fn json_bodies_are_recognised_in_any_case_and_from_produces() {
        let v3 = Spec::parse(
            &json!({"openapi": "3.0.3", "info": {"title": "t", "version": "1"}, "paths": {
                "/a": {"get": {"responses": {"200": {"description": "ok",
                    "content": {"Application/JSON; charset=utf-8": {"schema": {"type": "array"}}}}}}}
            }})
            .to_string(),
            "x.json",
        )
        .unwrap();
        assert_eq!(v3.no_json_body(v3.operation("get", "/a").unwrap().op), None);
        let ok = json!({"200": {"description": "ok", "schema": {"type": "array"}}});
        let v2 = Spec::parse(
            &json!({"swagger": "2.0", "info": {"title": "t", "version": "1"},
                "produces": ["application/xml"], "paths": {
                "/xml": {"get": {"responses": ok}},
                "/json": {"get": {"produces": ["application/json"], "responses": ok}},
                "/unknown": {"get": {"produces": [], "responses": ok}}
            }})
            .to_string(),
            "x.json",
        )
        .unwrap();
        let op = |p| v2.operation("get", p).unwrap().op;
        assert_eq!(v2.no_json_body(op("/xml")), Some("does not return JSON"));
        assert_eq!(v2.no_json_body(op("/json")), None);
        assert_eq!(v2.no_json_body(op("/unknown")), None);
    }

    #[test]
    fn inline_follows_chains_and_breaks_cycles() {
        let spec = Spec::parse(
            &json!({
                "openapi": "3.1.0",
                "paths": {},
                "components": {"schemas": {
                    "A": {"$ref": "#/components/schemas/B"},
                    "B": {"type": "object", "properties": {"self": {"$ref": "#/components/schemas/B"}, "n": {"type": "integer"}}},
                }}
            })
            .to_string(),
            "x",
        )
        .unwrap();
        let out = spec.inline(&json!({"$ref": "#/components/schemas/A"}));
        assert_eq!(out["properties"]["n"]["type"], "integer");
        assert_eq!(out["properties"]["self"], json!({}));
    }

    /// Each schema refers to the next one twice, so the inlined copy doubles
    /// at every level.
    fn doubling(levels: usize, leaf: Value) -> Spec {
        let mut schemas = Map::new();
        for i in 0..levels {
            let next = json!({"$ref": format!("#/components/schemas/S{}", i + 1)});
            schemas.insert(
                format!("S{i}"),
                json!({"type": "object", "properties": {"a": next, "b": next}}),
            );
        }
        schemas.insert(format!("S{levels}"), leaf);
        let root = json!({"openapi": "3.1.0", "paths": {}, "components": {"schemas": schemas}});
        Spec::parse(&root.to_string(), "x").unwrap()
    }

    fn nodes(v: &Value) -> usize {
        1 + match v {
            Value::Object(m) => m.values().map(nodes).sum(),
            Value::Array(a) => a.iter().map(nodes).sum(),
            _ => 0,
        }
    }

    #[test]
    fn inline_stops_at_the_node_budget() {
        let root = json!({"$ref": "#/components/schemas/S0"});
        let (small, cut) = doubling(4, json!({"type": "integer"})).inline_bounded(&root);
        assert!(!cut);
        assert_eq!(
            small.pointer("/properties/a/properties/b/properties/a/properties/b"),
            Some(&json!({"type": "integer"}))
        );
        // 15 levels build about 160,000 nodes, 30 levels about 5 billion.
        for levels in [15, 30] {
            let start = std::time::Instant::now();
            let (out, cut) = doubling(levels, json!({"type": "integer"})).inline_bounded(&root);
            assert!(cut, "{levels} levels");
            assert!(nodes(&out) <= INLINE_BUDGET + 1_000, "{levels} levels");
            assert!(start.elapsed() < std::time::Duration::from_secs(1));
        }
    }

    #[test]
    fn inline_counts_string_bytes_against_the_budget() {
        // 1,024 copies of a 20 KB value or key: few nodes, 20 MB of text.
        let long = "x".repeat(20_000);
        let mut props = Map::new();
        props.insert(long.clone(), json!({"type": "integer"}));
        let leaves = [
            json!({"type": "integer", "description": long}),
            json!({"type": "object", "properties": props}),
        ];
        for leaf in leaves {
            let (out, cut) =
                doubling(10, leaf).inline_bounded(&json!({"$ref": "#/components/schemas/S0"}));
            assert!(cut);
            assert!(out.to_string().len() < 64 * INLINE_BUDGET + 1_000_000);
        }
    }

    fn bare() -> Spec {
        Spec::parse(
            r#"{"openapi": "3.1.0", "paths": {}, "components": {"schemas": {"T": {"type": "integer"}}}}"#,
            "x",
        )
        .unwrap()
    }

    fn t() -> Value {
        json!({"$ref": "#/components/schemas/T"})
    }

    /// `items`, then a ref: whether the budget cut that ref.
    fn ref_cut_after(items: Vec<Value>) -> bool {
        let mut items = items;
        items.push(t());
        let (out, cut) = bare().inline_bounded(&Value::Array(items.clone()));
        let last = out.as_array().unwrap().last().unwrap();
        assert_eq!(cut, *last == json!({}), "{last}");
        cut
    }

    #[test]
    fn inline_budget_boundary_is_exact() {
        // The array, `n` integers and the ref: the ref is followed while that is
        // at most INLINE_BUDGET nodes.
        assert!(!ref_cut_after(vec![json!(1); INLINE_BUDGET - 2]));
        assert!(ref_cut_after(vec![json!(1); INLINE_BUDGET - 1]));
        // Nodes written in the spec are never cut, only refs.
        let (out, cut) = bare().inline_bounded(&Value::Array(vec![json!(1); INLINE_BUDGET + 5]));
        assert!(!cut);
        assert_eq!(out[INLINE_BUDGET + 4], json!(1));
    }

    #[test]
    fn inline_counts_each_64_bytes_of_a_string_or_key() {
        // A 64-byte string costs 2 nodes: the array, 49,999 strings and the ref fill the budget.
        let mut items = vec![json!("x".repeat(64)); (INLINE_BUDGET - 2) / 2];
        assert!(!ref_cut_after(items.clone()));
        items.push(json!(1));
        assert!(ref_cut_after(items));
        // A 64-byte key costs one node on top of its value.
        let keyed = |n: usize| {
            let mut m = Map::from_iter((0..n).map(|i| (format!("{i:064}"), json!(1))));
            m.insert("z".into(), t());
            bare().inline_bounded(&Value::Object(m))
        };
        let (out, cut) = keyed((INLINE_BUDGET - 2) / 2);
        assert!(!cut);
        assert_eq!(out["z"], json!({"type": "integer"}));
        let (out, cut) = keyed(INLINE_BUDGET / 2);
        assert!(cut);
        assert_eq!(out["z"], json!({}));
    }

    #[test]
    fn inline_keeps_the_total_across_short_keys() {
        let mut m = Map::from_iter((0..=INLINE_BUDGET).map(|i| (format!("k{i}"), json!(1))));
        m.insert("z".into(), t());
        assert!(bare().inline_bounded(&Value::Object(m)).1);
    }

    #[test]
    fn parameters_and_headers_are_not_copied() {
        // 200 parameters and headers that each refer to a large schema: each
        // operation borrows them from the spec instead of copying them.
        let s0 = json!({"$ref": "#/components/schemas/S0"});
        let mut spec = doubling(30, json!({"type": "integer"})).root;
        spec["components"]["parameters"]["P"] = json!({"name": "p", "in": "query", "schema": s0});
        let mut params: Vec<Value> = (0..199)
            .map(|i| json!({"name": format!("p{i}"), "in": "query", "schema": {"type": "array", "items": s0}}))
            .collect();
        params.push(json!({"$ref": "#/components/parameters/P"}));
        let headers = Map::from_iter((0..200).map(|i| (format!("x-h{i}"), json!({"schema": s0}))));
        spec["paths"] = json!({"/things": {"parameters": params, "get": {"responses": {"200": {
            "description": "ok", "headers": headers}}}}});
        let spec = Spec::parse(&spec.to_string(), "x").unwrap();
        let op = spec.operation("get", "/things").unwrap();
        let declared = &spec.root["paths"]["/things"]["parameters"];
        assert_eq!(op.params.len(), 200);
        assert!(std::ptr::eq(op.params[0], &declared[0]));
        assert!(std::ptr::eq(op.param("p1").unwrap(), &declared[1]));
        assert!(op.param("missing").is_none());
        assert!(std::ptr::eq(
            op.params[199],
            &spec.root["components"]["parameters"]["P"]
        ));
        let headers = spec.response_headers(op.op);
        assert_eq!(headers.len(), 200);
        assert!(std::ptr::eq(
            headers[0].1,
            &spec.root["paths"]["/things"]["get"]["responses"]["200"]["headers"]["x-h0"]
        ));
    }

    #[test]
    fn inline_copies_nothing_past_the_ceiling() {
        // Each schema refers to the next before its own literal nodes, so every
        // ref is followed under the budget and the literals pile up afterwards.
        let levels = 25;
        let mut schemas = Map::new();
        for i in 0..levels {
            schemas.insert(
                format!("S{i}"),
                json!({"a": {"$ref": format!("#/components/schemas/S{}", i + 1)}, "z": vec![1; 6_000]}),
            );
        }
        schemas.insert(format!("S{levels}"), json!({"type": "integer"}));
        let root = json!({"openapi": "3.1.0", "paths": {}, "components": {"schemas": schemas}});
        let spec = Spec::parse(&root.to_string(), "x").unwrap();
        let (out, cut) = spec.inline_bounded(&json!({"$ref": "#/components/schemas/S0"}));
        assert!(cut);
        assert!(nodes(&out) <= INLINE_CEILING + 1, "{}", nodes(&out));
        // The same holds for a wide object, and for a long string reached just under the ceiling.
        let wide = Map::from_iter((0..INLINE_CEILING + 10).map(|i| (format!("k{i}"), json!(1))));
        let (out, cut) = bare().inline_bounded(&Value::Object(wide));
        assert!(cut);
        assert!(nodes(&out) <= INLINE_CEILING + 1, "{}", nodes(&out));
        let mut items = vec![json!(1); INLINE_CEILING - 2];
        items.push(json!("x".repeat(64_000)));
        let (out, cut) = bare().inline_bounded(&Value::Array(items));
        assert!(cut);
        assert_eq!(out[INLINE_CEILING - 2], json!({}));
    }

    #[test]
    fn inline_ceiling_boundary_is_exact() {
        // The array and n integers: copied whole while that is at most INLINE_CEILING nodes.
        let ints = |n: usize| Value::Array(vec![json!(1); n]);
        let (out, cut) = bare().inline_bounded(&ints(INLINE_CEILING - 1));
        assert!(!cut);
        assert_eq!(out, ints(INLINE_CEILING - 1));
        // One more node is cut, and nothing after it is visited.
        let (out, cut) = bare().inline_bounded(&ints(INLINE_CEILING + 5));
        assert!(cut);
        let out = out.as_array().unwrap();
        assert_eq!(out.len(), INLINE_CEILING);
        assert_eq!(out[INLINE_CEILING - 2], json!(1));
        assert_eq!(out[INLINE_CEILING - 1], json!({}));
        // The same for an object's members.
        let keys = |n: usize| Map::from_iter((0..n).map(|i| (format!("k{i:06}"), json!(1))));
        let (out, cut) = bare().inline_bounded(&Value::Object(keys(INLINE_CEILING - 1)));
        assert!(!cut);
        assert_eq!(out.as_object().unwrap().len(), INLINE_CEILING - 1);
        let (out, cut) = bare().inline_bounded(&Value::Object(keys(INLINE_CEILING + 5)));
        assert!(cut);
        let out = out.as_object().unwrap();
        assert_eq!(out.len(), INLINE_CEILING);
        assert_eq!(out[&format!("k{:06}", INLINE_CEILING - 2)], json!(1));
        assert_eq!(out[&format!("k{:06}", INLINE_CEILING - 1)], json!({}));
    }

    #[test]
    fn security_schemes_are_not_copied() {
        let spec = Spec::parse(
            r##"{"openapi": "3.1.0", "paths": {}, "components": {"securitySchemes": {
                "a": {"$ref": "#/components/securitySchemes/b"},
                "b": {"type": "http", "scheme": "bearer"}}}}"##,
            "x",
        )
        .unwrap();
        let b = &spec.root["components"]["securitySchemes"]["b"];
        let schemes = spec.security_schemes();
        assert!(schemes.iter().all(|(_, s)| std::ptr::eq(*s, b)));
    }

    #[test]
    fn inline_keeps_the_shape_around_a_cut_ref() {
        // A list envelope whose record schema is too large: the array type and
        // the sibling field must survive, or the stream looks like a single object.
        let item = json!({"$ref": "#/components/schemas/S0"});
        let envelope = json!({"type": "object", "properties": {
            "data": {"items": item, "type": "array"},
            "has_more": {"type": "boolean"}
        }});
        let (out, cut) = doubling(30, json!({"type": "integer"})).inline_bounded(&envelope);
        assert!(cut);
        assert_eq!(out.pointer("/properties/data/type"), Some(&json!("array")));
        assert_eq!(
            out.pointer("/properties/has_more"),
            Some(&json!({"type": "boolean"}))
        );
        assert_eq!(
            out.pointer("/properties/data/items/properties/a/type"),
            Some(&json!("object"))
        );
    }

    #[test]
    fn inline_stops_at_depth_64_through_arrays_and_refs() {
        let spec = bare();
        let nested = |depth: usize| (0..depth).fold(json!(1), |v, _| json!([v]));
        assert_eq!(spec.inline_bounded(&nested(64)), (nested(64), false));
        assert!(spec.inline_bounded(&nested(65)).1);
        // Depth 65 is cut to an empty schema, and nothing below it is kept.
        let mut cursor = spec.inline(&nested(70));
        for _ in 0..65 {
            cursor = cursor[0].clone();
        }
        assert_eq!(cursor, json!({}));
        // Object members deepen the copy too.
        let nested_obj = |depth: usize| (0..depth).fold(json!(1), |v, _| json!({"k": v}));
        assert_eq!(spec.inline(&nested_obj(64)), nested_obj(64));
        assert_eq!(
            spec.inline(&nested_obj(70)).pointer(&"/k".repeat(65)),
            Some(&json!({}))
        );
        // Refs deepen the copy too: a chain of 70 distinct refs ends past the limit.
        let mut schemas = Map::new();
        for i in 0..70 {
            let next = format!("#/components/schemas/S{}", i + 1);
            schemas.insert(format!("S{i}"), json!({"$ref": next}));
        }
        schemas.insert("S70".into(), json!({"type": "integer"}));
        let root = json!({"openapi": "3.1.0", "paths": {}, "components": {"schemas": schemas}});
        let spec = Spec::parse(&root.to_string(), "x").unwrap();
        let out = spec.inline(&json!({"$ref": "#/components/schemas/S0"}));
        assert_eq!(out, json!({}));
    }

    #[test]
    fn all_of_is_merged() {
        let spec = Spec::parse(
            &json!({
                "openapi": "3.0.0", "paths": {},
                "components": {"schemas": {"Base": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}}}
            })
            .to_string(),
            "x",
        )
        .unwrap();
        let out = spec.inline(&json!({"allOf": [{"$ref": "#/components/schemas/Base"}, {"properties": {"name": {"type": "string"}}}]}));
        assert_eq!(out["type"], "object");
        assert_eq!(out["properties"]["id"]["type"], "integer");
        assert_eq!(out["properties"]["name"]["type"], "string");
    }

    #[test]
    fn base_url_variants() {
        let v3 = Spec::parse(
            &json!({"openapi": "3.0.0", "paths": {}, "servers": [{"url": "https://{region}.example.com/v1/", "variables": {"region": {"default": "eu"}}}]}).to_string(),
            "x",
        )
        .unwrap();
        assert_eq!(v3.base_url().as_deref(), Some("https://eu.example.com/v1"));
        let rel = Spec::parse(
            &json!({"openapi": "3.0.0", "paths": {}, "servers": [{"url": "/api/v3"}]}).to_string(),
            "https://petstore3.example.org/api/v3/openapi.json",
        )
        .unwrap();
        assert_eq!(
            rel.base_url().as_deref(),
            Some("https://petstore3.example.org/api/v3")
        );
        let v2 = Spec::parse(
            &json!({"swagger": "2.0", "paths": {}, "host": "api.example.com", "basePath": "/v2", "schemes": ["https"]}).to_string(),
            "x",
        )
        .unwrap();
        assert_eq!(v2.base_url().as_deref(), Some("https://api.example.com/v2"));
    }

    #[test]
    fn rejects_non_specs() {
        assert!(Spec::parse("{\"hello\": 1}", "x").is_err());
        assert!(Spec::parse("<html>", "x").is_err());
    }

    #[tokio::test]
    async fn a_spec_url_is_fetched_from_the_pinned_address() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"openapi": "3.0.0", "info": {"title": "t", "version": "1"}, "paths": {}}"#,
            ))
            .mount(&server)
            .await;
        // `.invalid` never resolves through the system, so the request reaches
        // the server only through the pinned address.
        let url = format!(
            "http://spec.invalid:{}/openapi.json",
            server.address().port()
        );
        let pins = [("spec.invalid".to_string(), vec![*server.address()])];
        Spec::load(&url, Path::new("."), &pins).await.unwrap();
    }

    async fn spec_server(body: Vec<u8>, delay: Duration) -> wiremock::MockServer {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body, "application/json")
                    .set_delay(delay),
            )
            .mount(&server)
            .await;
        server
    }

    async fn fetch_pinned_spec(
        server: &wiremock::MockServer,
        limit: u64,
        timeout: Duration,
    ) -> Result<String> {
        let url = format!(
            "http://demo-user:demo-pass@spec.invalid:{}/openapi.json?token=demo-token",
            server.address().port()
        );
        let pins = [("spec.invalid".to_string(), vec![*server.address()])];
        fetch_url(&url, &pins, limit, timeout).await
    }

    #[tokio::test]
    async fn a_pinned_spec_download_is_capped_in_size() {
        const MIB: usize = 1024 * 1024;
        let server = spec_server(vec![b' '; MIB], Duration::ZERO).await;
        assert_eq!(
            fetch_pinned_spec(&server, MIB as u64, SPEC_TIMEOUT)
                .await
                .expect("pinned spec must download at the size limit")
                .len(),
            MIB
        );
        let server = spec_server(vec![b' '; MIB + 1], Duration::ZERO).await;
        let Err(err) = fetch_pinned_spec(&server, MIB as u64, SPEC_TIMEOUT).await else {
            panic!("oversized pinned spec must be refused");
        };
        let err = format!("{err:#}");
        assert!(
            err.contains("over the 1 MiB limit for a spec download"),
            "{err}"
        );
        assert!(
            !err.contains("demo-user") && !err.contains("demo-pass") && !err.contains("demo-token"),
            "spec size error exposed URL credentials"
        );
    }

    #[tokio::test]
    async fn a_spec_as_large_as_real_ones_downloads() {
        // GitHub's full REST spec is about 12 MB.
        let size = 16 * 1024 * 1024;
        let server = spec_server(vec![b' '; size], Duration::ZERO).await;
        let url = format!("{}/openapi.json", server.uri());
        assert_eq!(
            fetch_text(&url, Path::new("."), &[]).await.unwrap().len(),
            size
        );
    }

    #[tokio::test]
    async fn a_pinned_spec_download_is_capped_in_time() {
        let server = spec_server(b"{}".to_vec(), Duration::from_secs(1)).await;
        let err = fetch_pinned_spec(&server, SPEC_MAX_BYTES, Duration::from_millis(100))
            .await
            .expect_err("slow pinned spec must time out")
            .to_string();
        assert!(err.contains("no complete answer after 100ms"), "{err}");
        assert!(
            !err.contains("demo-user") && !err.contains("demo-pass") && !err.contains("demo-token"),
            "spec timeout error exposed URL credentials"
        );
    }

    /// Mounts a redirect from `from` on `server`.
    async fn redirect(server: &wiremock::MockServer, status: u16, from: &str, to: &str) {
        use wiremock::{Mock, ResponseTemplate, matchers::path};
        Mock::given(path(from))
            .respond_with(ResponseTemplate::new(status).insert_header("location", to))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_redirect_to_a_non_public_address_is_refused() {
        let target = spec_server(b"{}".to_vec(), Duration::ZERO).await;
        let port = target.address().port();
        crate::http::address::FAKE_DNS.with_borrow_mut(|f| {
            f.insert("inside.invalid".into(), vec![*target.address()]);
            f.insert(
                "mixed.invalid".into(),
                vec!["93.184.216.34:0".parse().unwrap(), *target.address()],
            );
        });
        for (to, why) in [
            (target.uri(), "127.0.0.1 is a loopback address"),
            (
                format!("http://inside.invalid:{port}/x?sig=demo-sig"),
                "127.0.0.1 is a loopback address",
            ),
            (
                format!("http://mixed.invalid:{port}/"),
                "127.0.0.1 is a loopback address",
            ),
            (
                "http://169.254.169.254/latest/meta-data".into(),
                "169.254.169.254 is a link-local address",
            ),
            ("http://[fd00::1]/".into(), "fd00::1 is a private address"),
            ("file:///etc/passwd".into(), "a URL with no host"),
        ] {
            let server = wiremock::MockServer::start().await;
            redirect(&server, 302, "/openapi.json", &to).await;
            let err = fetch_pinned_spec(&server, SPEC_MAX_BYTES, SPEC_TIMEOUT)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains("refused a redirect to") && err.contains(why),
                "{to}: {err}"
            );
            assert!(!err.contains("demo-"), "{err}");
        }
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_redirect_to_a_public_address_connects_to_the_checked_one() {
        // The broadcast address counts as public, and a connection to it fails
        // at once without the network. `.invalid` never resolves through the
        // system, so without the pin the error would be a DNS one.
        crate::http::address::FAKE_DNS.with_borrow_mut(|f| {
            f.insert(
                "public.invalid".into(),
                vec!["255.255.255.255:0".parse().unwrap()],
            );
        });
        let server = wiremock::MockServer::start().await;
        redirect(&server, 302, "/openapi.json", "http://public.invalid/spec").await;
        let err = fetch_pinned_spec(&server, SPEC_MAX_BYTES, SPEC_TIMEOUT)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("tcp connect error"), "{err}");
    }

    #[tokio::test]
    async fn a_redirect_on_the_same_server_is_followed_with_the_credentials() {
        use wiremock::{Mock, ResponseTemplate, matchers};
        let server = wiremock::MockServer::start().await;
        redirect(&server, 301, "/a", "/b").await;
        redirect(&server, 302, "/b", "c").await;
        redirect(&server, 303, "/c", "/d").await;
        redirect(&server, 307, "/d", "/e").await;
        let port = server.address().port();
        redirect(&server, 308, "/e", &format!("http://localhost:{port}/f")).await;
        Mock::given(matchers::path("/f"))
            .and(matchers::basic_auth("demo-user", "demo-pass"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        let url = format!("http://demo-user:demo-pass@localhost:{port}/a");
        let text = fetch_text(&url, Path::new("."), &[]).await.unwrap();
        assert_eq!(text, "{}");
    }

    #[tokio::test]
    async fn a_redirect_loop_ends() {
        let server = wiremock::MockServer::start().await;
        redirect(&server, 302, "/openapi.json", "/openapi.json").await;
        let err = fetch_pinned_spec(&server, SPEC_MAX_BYTES, SPEC_TIMEOUT)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("too many redirects"), "{err:#}");
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            SPEC_MAX_REDIRECTS + 1
        );
    }
}
