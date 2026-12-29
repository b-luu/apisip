//! Run state in the destination: watermarks in `_apisip/state.json`, one
//! manifest per run in `_apisip/runs/<run_id>.json`.

use std::collections::{BTreeMap, BTreeSet};

use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use object_store::path::Path;
use object_store::{GetOptions, ObjectStore, PutMode, PutPayload, UpdateVersion};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Sort};
use crate::schema::Drift;
use crate::sink::{META_DIR, Store};
use crate::workspace::Workspace;

pub(crate) const STATE_FILE: &str = "_apisip/state.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// The `.apisip/folder-id` of the folder that writes this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default)]
    pub streams: BTreeMap<String, StreamState>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamState {
    /// Highest cursor value committed so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watermark: Option<String>,
    /// The cursor field the watermark belongs to; a different field resets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::config::timestamp_str::option"
    )]
    pub(crate) last_committed_at: Option<Timestamp>,
    /// The last committed run was a full snapshot, not only the changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) last_run_full: bool,
    /// Cursor range of the last committed run, to flag overlaps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_range: Option<CursorRange>,
    /// Fingerprints of the records written at the watermark: the next run
    /// asks from the watermark inclusive and skips them when unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) boundary: Vec<String>,
    /// Set when a run saw the cursor go up under a descending sort. Holds the
    /// sort it was seen with: changing the sort in apisip.toml clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unreliable_sort: Option<String>,
}

impl StreamState {
    /// The watermark, if it belongs to this cursor field.
    pub(crate) fn watermark_for(&self, cursor: &str) -> Option<&str> {
        match &self.cursor {
            Some(c) if c == cursor => self.watermark.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn sort_is_unreliable(&self, sort: Option<&Sort>) -> bool {
        match (sort, &self.unreliable_sort) {
            (Some(s), Some(seen)) => sort_signature(s) == *seen,
            _ => false,
        }
    }
}

/// Why a folder may not write a destination another folder owns.
pub(crate) fn foreign_owner(url: &str, owner: &str, this: Option<&str>) -> String {
    format!(
        "the destination {url} belongs to another apisip folder (folder id {owner}; this \
         folder's is {}). Two folders writing one destination would mix their data. Use \
         another destination, or, if this folder is a copy of that one, copy its \
         .apisip/folder-id here.",
        this.unwrap_or("not created yet")
    )
}

pub(crate) fn sort_signature(s: &Sort) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CursorRange {
    pub(crate) min: String,
    pub(crate) max: String,
}

impl State {
    pub(crate) async fn load(store: &Store) -> Result<State> {
        match store.get(STATE_FILE).await? {
            None => Ok(State::default()),
            Some(b) => serde_json::from_slice(&b)
                .with_context(|| format!("{STATE_FILE} in {} is not valid", store.url)),
        }
    }

    /// Reads the state, applies `change` and writes it back without losing a
    /// concurrent run's update. On an object store the write is conditional
    /// on the version read, and a conflict re-reads and re-applies `change`.
    /// A local destination has no conditional writes and relies on
    /// `Store::commit_lock`, which every caller holds. Returns the state as written.
    pub(crate) async fn update(store: &Store, mut change: impl FnMut(&mut State)) -> Result<State> {
        let path = Path::from(STATE_FILE);
        let started = std::time::Instant::now();
        let mut transient = 0;
        let mut attempt = 0;
        while attempt < MAX_STATE_TRIES {
            let (mut state, version) =
                match store.inner.get_opts(&path, GetOptions::default()).await {
                    Ok(r) => {
                        let version = UpdateVersion {
                            e_tag: r.meta.e_tag.clone(),
                            version: r.meta.version.clone(),
                        };
                        let state: State =
                            serde_json::from_slice(&r.bytes().await?).with_context(|| {
                                format!("{STATE_FILE} in {} is not valid", store.url)
                            })?;
                        (state, Some(version))
                    }
                    Err(object_store::Error::NotFound { .. }) => (State::default(), None),
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("reading {STATE_FILE} from {}", store.url));
                    }
                };
            change(&mut state);
            let bytes = serde_json::to_vec_pretty(&state)?;
            let plain =
                store.local_root.is_some() || store.plain_state_writes.load(Ordering::Relaxed);
            let mode = match (plain, version) {
                (true, _) => PutMode::Overwrite,
                (false, Some(v)) => PutMode::Update(v),
                (false, None) => PutMode::Create,
            };
            let client = if plain {
                &store.inner
            } else {
                &store.state_writes
            };
            match client
                .put_opts(&path, PutPayload::from(bytes.clone()), mode.into())
                .await
            {
                Ok(_) => return Ok(state),
                Err(
                    object_store::Error::Precondition { .. }
                    | object_store::Error::AlreadyExists { .. },
                ) => {
                    // Another run committed in between: back off, then retry.
                    let ms = rand::random_range(10..50u64) << attempt.min(5);
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    attempt += 1;
                }
                Err(e) if !plain && rejects_conditional_writes(&e) => {
                    // Some S3-compatible stores reject conditional writes.
                    store.put(STATE_FILE, bytes).await.map_err(|plain| {
                        plain.context(format!("conditional write failed first: {e}"))
                    })?;
                    if !store.plain_state_writes.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "warning: {} does not support conditional writes. A run of a copy of \
                             this folder at the same time can move a watermark back: the next run \
                             then fetches some records again (duplicates, no loss)",
                            store.url
                        );
                    }
                    return Ok(state);
                }
                // The conditional client does not retry: transient errors are
                // retried here, with object_store's backoff and time limit.
                Err(e) if !plain && is_transient(&e) && started.elapsed() < STATE_RETRY_LIMIT => {
                    let step = STATE_RETRY_FIRST.saturating_mul(1 << transient.min(8));
                    let wait = step
                        .min(STATE_RETRY_MAX)
                        .mul_f64(rand::random_range(0.5..1.0));
                    tracing::warn!("writing {STATE_FILE} failed ({e}), retrying in {wait:?}");
                    tokio::time::sleep(wait).await;
                    transient += 1;
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("writing {STATE_FILE} to {}", store.url));
                }
            }
        }
        bail!(
            "{STATE_FILE} in {} kept changing under concurrent runs; try again",
            store.url
        )
    }
}

const MAX_STATE_TRIES: u32 = 10;
/// The backoff of transient state write errors, as object_store's defaults.
const STATE_RETRY_FIRST: std::time::Duration = std::time::Duration::from_millis(100);
const STATE_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(15);
const STATE_RETRY_LIMIT: std::time::Duration = std::time::Duration::from_secs(180);

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What one run did, written to `_apisip/runs/<run_id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub(crate) run_id: String,
    #[serde(with = "crate::config::timestamp_str")]
    pub(crate) started_at: Timestamp,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::config::timestamp_str::option"
    )]
    pub(crate) finished_at: Option<Timestamp>,
    pub(crate) status: RunStatus,
    pub(crate) full_refresh: bool,
    pub(crate) format: String,
    pub streams: BTreeMap<String, StreamReport>,
    #[serde(default, skip_serializing_if = "RunKind::is_fetch")]
    pub(crate) kind: RunKind,
}

/// A run fetches from the API; a replay re-reads quarantined records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunKind {
    #[default]
    Fetch,
    Replay,
}

impl RunKind {
    fn is_fetch(&self) -> bool {
        *self == RunKind::Fetch
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunStatus {
    Running,
    Success,
    Partial,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamReport {
    pub(crate) status: StreamStatus,
    pub(crate) mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
    pub records: u64,
    pub(crate) quarantined: u64,
    pub(crate) pages: u64,
    #[serde(default)]
    pub(crate) files: Vec<String>,
    /// `from` is the watermark the run started from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observed: Option<CursorRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap: Option<Overlap>,
    /// Records at the watermark skipped because an earlier run wrote them unchanged.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unchanged: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) unreliable_sort: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) schema: Option<crate::schema::SchemaSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) drift: Option<Drift>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StreamStatus {
    Committed,
    Failed,
}

/// This run fetched records older than the previous run's newest one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Overlap {
    pub(crate) previous_run_id: Option<String>,
    pub(crate) previous_max: String,
}

impl StreamReport {
    /// A committed stream with nothing done yet; `mode` as the manifest shows it.
    pub(crate) fn new(mode: &str) -> StreamReport {
        StreamReport {
            status: StreamStatus::Committed,
            mode: mode.into(),
            error: None,
            records: 0,
            quarantined: 0,
            unchanged: 0,
            pages: 0,
            files: Vec::new(),
            requested_from: None,
            observed: None,
            overlap: None,
            unreliable_sort: false,
            warnings: Vec::new(),
            schema: None,
            drift: None,
        }
    }
}

impl Manifest {
    /// Sets the status from the stream reports and the finish time. Returns
    /// the number of failed streams.
    pub(crate) fn finish(&mut self) -> usize {
        let failed = self
            .streams
            .values()
            .filter(|r| r.status == StreamStatus::Failed)
            .count();
        self.status = match failed {
            0 => RunStatus::Success,
            n if n == self.streams.len() => RunStatus::Failed,
            _ => RunStatus::Partial,
        };
        self.finished_at = Some(Timestamp::now());
        failed
    }

    pub fn path(run_id: &str) -> String {
        format!("{META_DIR}/runs/{run_id}.json")
    }

    pub(crate) async fn save(&self, store: &Store) -> Result<()> {
        store
            .put(
                &Manifest::path(&self.run_id),
                serde_json::to_vec_pretty(self)?,
            )
            .await
    }
}

/// An S3-compatible store without conditional writes answers 501 Not
/// Implemented, with or without an error body, or a client error whose body
/// says the condition header is not supported. Any other error, such as a
/// server error, a timeout or a denied access, is a failure, not a reason to
/// write without the condition. The status sits deep in the error chain, in
/// a type object_store does not export: it is read from the chain's messages.
/// Only the answer after the status is searched for a refusal, because the
/// text before it holds the request URL, which may contain any word. In an
/// S3 XML error, only the code and the message are searched: the other
/// elements repeat the object key.
fn rejects_conditional_writes(e: &object_store::Error) -> bool {
    if matches!(
        e,
        object_store::Error::NotImplemented { .. } | object_store::Error::NotSupported { .. }
    ) {
        return true;
    }
    match status_answer(e) {
        Some((501, _)) => true,
        Some((code, answer)) if (400..500).contains(&code) && code != 408 && code != 429 => {
            let answer = refusal_text(&answer).to_lowercase();
            [
                "not implemented",
                "notimplemented",
                "not supported",
                "unsupported",
            ]
            .iter()
            .any(|t| answer.contains(t))
        }
        _ => false,
    }
}

/// The `<Code>` and `<Message>` of an S3 XML error, or the whole answer when
/// it has no `<Code>`.
fn refusal_text(answer: &str) -> String {
    if !answer.contains("<Code>") {
        return answer.to_string();
    }
    ["Code", "Message"]
        .iter()
        .filter_map(|tag| {
            let (_, rest) = answer.split_once(&format!("<{tag}>"))?;
            let (text, _) = rest.split_once(&format!("</{tag}>"))?;
            Some(text)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The HTTP status of a failed request. object_store keeps its error type
/// private, so it is read from the text: "status code: 503 Service Unavailable".
fn status_code(e: &object_store::Error) -> Option<u16> {
    status_answer(e).map(|(code, _)| code)
}

/// The HTTP status of a failed request and the text that follows it: the
/// reason phrase and the response body.
fn status_answer(e: &object_store::Error) -> Option<(u16, String)> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = source {
        let text = err.to_string();
        if let Some((_, rest)) = text.split_once("status code: ")
            && let Some(code) = rest.get(..3).and_then(|c| c.parse().ok())
        {
            return Some((code, rest[3..].to_string()));
        }
        source = err.source();
    }
    None
}

/// Whether trying the same write again may work: server errors other than
/// 501 and 505, 408, 429, and errors with no answer (connection, timeout).
/// Other client errors give the same answer every time.
fn is_transient(e: &object_store::Error) -> bool {
    match status_code(e) {
        Some(501 | 505) => false,
        Some(code) => (500..600).contains(&code) || code == 408 || code == 429,
        None => matches!(e, object_store::Error::Generic { .. }),
    }
}

/// Streams whose descending sort was found unreliable by an earlier run.
pub(crate) async fn unreliable_streams(
    ws: &Workspace,
    config: &Config,
) -> Result<BTreeSet<String>> {
    if let Some(dir) = config
        .destination
        .url
        .strip_prefix("file://")
        .or(Some(config.destination.url.as_str()))
        .filter(|u| !u.contains("://"))
    {
        let dir = if std::path::Path::new(dir).is_absolute() {
            std::path::PathBuf::from(dir)
        } else {
            ws.dir.join(dir)
        };
        if !dir.join(STATE_FILE).exists() {
            return Ok(BTreeSet::new());
        }
    }
    let store = Store::open(&config.destination, &ws.dir)?;
    let state = State::load(&store).await?;
    Ok(config
        .streams
        .iter()
        .filter(|s| {
            state.streams.get(&s.name).is_some_and(|st| {
                st.sort_is_unreliable(s.incremental.as_ref().and_then(|i| i.sort.as_ref()))
            })
        })
        .map(|s| s.name.clone())
        .collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    async fn commit_streams(store: &Store, lock: bool) -> State {
        let commits = (0..5).map(|i| async move {
            let _guard = if lock {
                Some(store.commit_lock().await.unwrap())
            } else {
                None
            };
            State::update(store, |s| {
                s.streams.entry(format!("s{i}")).or_default().watermark = Some(i.to_string());
            })
            .await
            .unwrap();
        });
        futures::future::join_all(commits).await;
        State::load(store).await.unwrap()
    }

    #[tokio::test]
    async fn a_commit_racing_another_on_an_object_store_keeps_both() {
        let store = memory_store(Arc::new(object_store::memory::InMemory::new()));
        State::update(&store, |_| {}).await.unwrap();
        let mut raced = false;
        let state = State::update(&store, |s| {
            if !raced {
                // Another run commits between this read and this write.
                raced = true;
                futures::executor::block_on(State::update(&store, |o| {
                    o.streams.entry("other".into()).or_default().watermark = Some("1".into());
                }))
                .unwrap();
            }
            s.streams.entry("mine".into()).or_default().watermark = Some("2".into());
        })
        .await
        .unwrap();
        assert!(raced);
        let stored = State::load(&store).await.unwrap();
        for s in [&state, &stored] {
            assert_eq!(
                s.streams.keys().collect::<Vec<_>>(),
                ["mine", "other"],
                "{s:?}"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_commits_on_a_local_folder_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            &crate::config::Destination {
                url: "file://out".into(),
                format: Default::default(),
                rotate: Default::default(),
                endpoint: None,
                region: None,
            },
            dir.path(),
        )
        .unwrap();
        let state = commit_streams(&store, true).await;
        assert_eq!(state.streams.len(), 5, "{state:?}");
    }

    /// An S3-compatible store that refuses conditional writes, and yields on
    /// each read and write so that concurrent commits interleave.
    #[derive(Debug)]
    struct NoConditionalWrites(object_store::memory::InMemory);

    impl std::fmt::Display for NoConditionalWrites {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("NoConditionalWrites")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for NoConditionalWrites {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            tokio::task::yield_now().await;
            if opts.mode != PutMode::Overwrite {
                return Err(object_store::Error::NotImplemented {
                    operation: "conditional put".into(),
                    implementer: self.to_string(),
                });
            }
            self.0.put_opts(location, payload, opts).await
        }
        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.0.put_multipart_opts(location, opts).await
        }
        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            tokio::task::yield_now().await;
            self.0.get_opts(location, options).await
        }
        fn delete_stream(
            &self,
            locations: futures::stream::BoxStream<'static, object_store::Result<Path>>,
        ) -> futures::stream::BoxStream<'static, object_store::Result<Path>> {
            self.0.delete_stream(locations)
        }
        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.0.list(prefix)
        }
        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<object_store::ListResult> {
            self.0.list_with_delimiter(prefix).await
        }
        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.0.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn streams_of_one_run_keep_their_state_without_conditional_writes() {
        let store = memory_store(Arc::new(NoConditionalWrites(
            object_store::memory::InMemory::new(),
        )));
        let state = commit_streams(&store, true).await;
        assert_eq!(state.streams.len(), 5, "{state:?}");
    }

    #[test]
    fn a_failed_conditional_write_is_not_retried_without_the_condition() {
        let e = object_store::Error::Generic {
            store: "S3",
            source: "request timed out".into(),
        };
        assert!(!rejects_conditional_writes(&e));
        let refused = |text: &str| {
            rejects_conditional_writes(&object_store::Error::Generic {
                store: "S3",
                source: text.into(),
            })
        };
        let put = "Error performing PUT http://s3/b/unsupported/_apisip/state.json in 1ms";
        assert!(refused(&format!(
            "{put} - Server returned non-2xx status code: 501 Not Implemented: "
        )));
        assert!(refused(&format!(
            "{put} - Server returned non-2xx status code: 400 Bad Request: header If-None-Match not supported"
        )));
        // The URL holds a refusal word: only the answer counts.
        assert!(!refused(&format!(
            "{put} - Server returned non-2xx status code: 503 Service Unavailable: "
        )));
        assert!(!refused(&format!(
            "{put} - Server returned non-2xx status code: 403 Forbidden: AccessDenied"
        )));
        // An S3 error repeats the key, which holds the destination prefix.
        assert!(!refused(&format!(
            "{put} - Server returned non-2xx status code: 403 Forbidden: <Error><Code>AccessDenied</Code>\
             <Message>Access Denied</Message><Key>unsupported/_apisip/state.json</Key>\
             <Resource>/b/unsupported/_apisip/state.json</Resource></Error>"
        )));
        assert!(refused(&format!(
            "{put} - Server returned non-2xx status code: 400 Bad Request: <Error><Code>NotImplemented</Code>\
             <Message>A header you provided implies functionality that is not implemented</Message>\
             <Key>data/_apisip/state.json</Key></Error>"
        )));
        // A server error is transient whatever its body says.
        assert!(!refused(
            "Server returned non-2xx status code: 503 Service Unavailable: Feature not implemented on this node"
        ));
        // No status: a connection error or a timeout.
        assert!(!refused(
            "connection to http://notimplemented.example closed"
        ));
    }

    fn memory_store(inner: Arc<dyn ObjectStore>) -> Store {
        Store {
            inner: inner.clone(),
            state_writes: inner,
            local_root: None,
            url: "memory://".into(),
            commits: Default::default(),
            plain_state_writes: Default::default(),
        }
    }

    /// A store on a mock S3 server, with object_store's default retries.
    fn mock_s3(server: &wiremock::MockServer) -> Store {
        mock_s3_at(server, "")
    }

    fn mock_s3_at(server: &wiremock::MockServer, prefix: &str) -> Store {
        let b = object_store::aws::AmazonS3Builder::new()
            .with_endpoint(server.uri())
            .with_allow_http(true)
            .with_bucket_name("b")
            .with_region("us-east-1")
            .with_access_key_id("key")
            .with_secret_access_key("secret");
        Store::s3(b, prefix, "s3://b".into()).unwrap()
    }

    async fn mock_state_absent(server: &wiremock::MockServer) {
        use wiremock::matchers::{method, path};
        wiremock::Mock::given(method("GET"))
            .and(path("/b/_apisip/state.json"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(server)
            .await;
    }

    async fn set_watermark(store: &Store) -> Result<State> {
        State::update(store, |s| {
            s.streams.entry("users".into()).or_default().watermark = Some("1".into());
        })
        .await
    }

    #[tokio::test]
    async fn a_store_answering_501_without_a_body_gets_plain_writes_at_once() {
        use wiremock::matchers::{header_exists, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mock_state_absent(&server).await;
        // Refused once: later writes of the run skip the condition.
        Mock::given(method("PUT"))
            .and(header_exists("if-none-match"))
            .respond_with(ResponseTemplate::new(501))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/b/_apisip/state.json"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"1\""))
            .expect(2)
            .mount(&server)
            .await;
        let store = mock_s3(&server);
        let started = std::time::Instant::now();
        for _ in 0..2 {
            set_watermark(&store).await.unwrap();
        }
        // object_store alone retries a 501 for about a minute.
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(store.plain_state_writes.load(Ordering::Relaxed));
    }

    /// One 503 on the conditional write, then success: the write is retried
    /// with its condition.
    async fn conditional_write_after_503(prefix: &str, body: &str) -> Store {
        use wiremock::matchers::{header_exists, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(503).set_body_string(body))
            .with_priority(1)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(header_exists("if-none-match"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"1\""))
            .expect(1)
            .mount(&server)
            .await;
        let store = mock_s3_at(&server, prefix);
        set_watermark(&store).await.unwrap();
        store
    }

    #[tokio::test]
    async fn a_conditional_write_answered_503_is_retried() {
        let store = conditional_write_after_503("", "").await;
        assert!(!store.plain_state_writes.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_503_is_retried_whatever_the_url_or_the_body_says() {
        let store = conditional_write_after_503("unsupported", "").await;
        assert!(!store.plain_state_writes.load(Ordering::Relaxed));
        let body = "<Error><Code>ServiceUnavailable</Code><Message>Feature not implemented on this node</Message></Error>";
        let store = conditional_write_after_503("", body).await;
        assert!(!store.plain_state_writes.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_400_saying_the_header_is_not_supported_gets_plain_writes() {
        use wiremock::matchers::{header_exists, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mock_state_absent(&server).await;
        Mock::given(method("PUT"))
            .and(header_exists("if-none-match"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                "<Error><Code>NotImplemented</Code><Message>A header you provided implies functionality that is not implemented</Message></Error>",
            ))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"1\""))
            .expect(1)
            .mount(&server)
            .await;
        let store = mock_s3(&server);
        set_watermark(&store).await.unwrap();
        assert!(store.plain_state_writes.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_conditional_write_answered_400_fails_without_retry() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mock_state_absent(&server).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        let store = mock_s3(&server);
        let started = std::time::Instant::now();
        assert!(set_watermark(&store).await.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
