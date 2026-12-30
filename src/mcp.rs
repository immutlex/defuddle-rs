use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use rmcp::{
    ErrorData, Json, ServerHandler,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::{CallToolRequestParams, CallToolResponse, ServerCapabilities, ServerInfo},
    schemars::JsonSchema,
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

mod connection;
mod outcomes;
mod saved_search;
pub use connection::{ClientConnection, ClientIo, ClientListener, ClientSocket};

/// How many outcomes of writes a sessionful server keeps, for clients that did
/// not have the answer, and how large the answer kept in one may be.
#[derive(Debug, Clone, Copy)]
pub struct OutcomeLimits {
    /// When that many are held, the oldest of the session that has the most
    /// makes way.
    pub kept_outcomes: NonZeroUsize,
    /// A larger answer is kept as ended, without it. A write whose request id
    /// is longer is refused.
    pub kept_outcome_bytes: NonZeroUsize,
}

/// A streamable HTTP server, served by `axum::serve` on a [`ClientListener`].
pub type HttpServer = IntoMakeServiceWithConnectInfo<Router, ClientConnection>;
pub use saved_search::{SearchSavedRequest, SearchSavedResponse};

fn nullable_object_schema(_: &mut rmcp::schemars::SchemaGenerator) -> rmcp::schemars::Schema {
    schemars::json_schema!({"anyOf": [{"type": "object", "additionalProperties": {}}, {"type": "null"}]})
}

use crate::{Defuddle, DefuddleError, DefuddleResult, FetchLimits};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ParseHtmlRequest {
    pub html: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FetchAndParseUrlRequest {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FetchAndSaveMarkdownRequest {
    pub url: String,
    pub output_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractMetadataResponse {
    pub title: String,
    pub author: Option<String>,
    pub published: Option<String>,
    pub site: Option<String>,
    pub description: Option<String>,
    pub image: Option<String>,
    pub language: Option<String>,
    #[schemars(schema_with = "nullable_object_schema")]
    pub schema_org: Option<serde_json::Value>,
}

impl ExtractMetadataResponse {
    fn from_html(html: &str, url: &str) -> Result<Self, DefuddleError> {
        let parsed_url = Url::parse(url).map_err(|e| DefuddleError::InvalidUrl(e.to_string()))?;
        let doc = dom_query::Document::from(html);
        let metadata = crate::metadata::extract(&doc, &parsed_url);
        let schema_org = crate::metadata::extract_schema_org(&doc);

        Ok(Self {
            title: metadata.title,
            author: metadata.author,
            published: metadata.published,
            site: metadata.site,
            description: metadata.description,
            image: metadata.image,
            language: metadata.language,
            schema_org,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractMarkdownResponse {
    pub title: String,
    pub author: Option<String>,
    pub published: Option<String>,
    pub site: Option<String>,
    pub description: Option<String>,
    pub language: Option<String>,
    pub content_markdown: String,
    pub word_count: usize,
}

impl From<DefuddleResult> for ExtractMarkdownResponse {
    fn from(value: DefuddleResult) -> Self {
        Self {
            title: value.title,
            author: value.author,
            published: value.published,
            site: value.site,
            description: value.description,
            language: value.language,
            content_markdown: value.content_markdown,
            word_count: value.word_count,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DefuddleMcpServer {
    tool_router: ToolRouter<Self>,
    workspace_root: Option<PathBuf>,
    broker_socket: Option<PathBuf>,
    limits: FetchLimits,
}

impl DefuddleMcpServer {
    #[must_use]
    pub fn new(limits: FetchLimits) -> Self {
        Self::with_options(
            std::env::var_os("DEFUDDLE_WORKSPACE_ROOT").map(PathBuf::from),
            std::env::var_os("KAGMUS_BROKER_SOCKET").map(PathBuf::from),
            limits,
        )
    }

    #[must_use]
    pub fn with_workspace_root(workspace_root: Option<PathBuf>, limits: FetchLimits) -> Self {
        Self::with_options(
            workspace_root,
            std::env::var_os("KAGMUS_BROKER_SOCKET").map(PathBuf::from),
            limits,
        )
    }

    #[must_use]
    pub fn with_workspace_and_broker(
        workspace_root: Option<PathBuf>,
        broker_socket: Option<PathBuf>,
        limits: FetchLimits,
    ) -> Self {
        Self::with_options(workspace_root, broker_socket, limits)
    }

    fn with_options(
        workspace_root: Option<PathBuf>,
        broker_socket: Option<PathBuf>,
        limits: FetchLimits,
    ) -> Self {
        Self {
            tool_router: Self::tool_router(),
            workspace_root,
            broker_socket,
            limits,
        }
    }

    fn workspace_root(&self, tool: &str) -> Result<&Path, ErrorData> {
        self.workspace_root.as_deref().ok_or_else(|| {
            ErrorData::invalid_params(format!("{tool} requires a configured workspace root"), None)
        })
    }

    /// The sessionful streamable HTTP server mounted at `path`.
    ///
    /// Serve it with `axum::serve` on a [`ClientListener`], which tells it which
    /// connections carry each session; its type allows no other listener. At most
    /// `max_sessions` are kept. A new client then ends the session longest
    /// without a connection, or else the one whose listening stream was cut
    /// longest ago and that has sent nothing since, or is refused.
    ///
    /// What a write came to is read with `POST <path>/outcome` and
    /// `{"sessionId": ..., "requestId": ...}`, as `outcome_limits` keeps it.
    #[must_use]
    pub fn streamable_http_router(
        path: &str,
        config: StreamableHttpServerConfig,
        workspace_root: Option<PathBuf>,
        max_sessions: NonZeroUsize,
        limits: FetchLimits,
        outcome_limits: OutcomeLimits,
    ) -> HttpServer {
        let manager = session_manager();
        let allowed = Arc::new(outcomes::Allowed {
            hosts: config.allowed_hosts.clone(),
            origins: config.allowed_origins.clone(),
        });
        let max_request_bytes = config.max_request_body_bytes;
        let sessions = connection::Sessions::new(
            Arc::clone(&manager),
            max_sessions,
            config.max_request_body_bytes,
        );
        let config = config.with_legacy_session_mode(true);
        let outcomes = outcomes::Outcomes::new(
            outcome_limits.kept_outcomes,
            outcome_limits.kept_outcome_bytes,
        );
        let mcp = Router::new()
            .nest_service(path, Self::service(config, workspace_root, manager, limits))
            .layer(from_fn_with_state(sessions, connection::hold_sessions))
            .layer(Extension(Arc::clone(&outcomes)));
        Router::new()
            .route(
                &format!("{}/outcome", path.trim_end_matches('/')),
                post(outcomes::read)
                    .with_state(outcomes)
                    .layer(DefaultBodyLimit::max(max_request_bytes))
                    .layer(from_fn_with_state(allowed, outcomes::check_route)),
            )
            .fallback_service(mcp)
            .into_make_service_with_connect_info::<ClientConnection>()
    }

    /// The streamable HTTP server mounted at `path` that keeps no sessions.
    #[must_use]
    pub fn stateless_http_router(
        path: &str,
        config: StreamableHttpServerConfig,
        workspace_root: Option<PathBuf>,
        limits: FetchLimits,
    ) -> HttpServer {
        let config = config.with_legacy_session_mode(false);
        Router::new()
            .nest_service(
                path,
                Self::service(config, workspace_root, session_manager(), limits),
            )
            .into_make_service_with_connect_info::<ClientConnection>()
    }

    /// The one place the MCP HTTP service is built: its clocks are off.
    fn service(
        config: StreamableHttpServerConfig,
        workspace_root: Option<PathBuf>,
        manager: Arc<LocalSessionManager>,
        limits: FetchLimits,
    ) -> StreamableHttpService<Self, LocalSessionManager> {
        let workspace_root = workspace_root
            .or_else(|| std::env::var_os("DEFUDDLE_WORKSPACE_ROOT").map(PathBuf::from));
        let broker_socket = std::env::var_os("KAGMUS_BROKER_SOCKET").map(PathBuf::from);
        StreamableHttpService::new(
            move || {
                Ok(Self::with_options(
                    workspace_root.clone(),
                    broker_socket.clone(),
                    limits,
                ))
            },
            manager,
            config.with_sse_keep_alive(None).with_sse_retry(None),
        )
    }
}

/// Sessions that no duration ends. Nothing is retained for a completed request.
fn session_manager() -> Arc<LocalSessionManager> {
    let mut manager = LocalSessionManager::default();
    manager.session_config.keep_alive = None;
    manager.session_config.init_timeout = None;
    manager.session_config.sse_retry = None;
    manager.session_config.completed_cache_ttl = Duration::ZERO;
    Arc::new(manager)
}

#[tool_router(router = tool_router)]
impl DefuddleMcpServer {
    #[tool(
        name = "parse_html",
        description = "Parse raw HTML for a source URL and return the full Defuddle extraction result.",
        annotations(read_only_hint = true)
    )]
    pub async fn parse_html(
        &self,
        Parameters(ParseHtmlRequest { html, url }): Parameters<ParseHtmlRequest>,
    ) -> Result<Json<DefuddleResult>, ErrorData> {
        let parsed = Defuddle::parse(&html, &url).map_err(defuddle_error_to_mcp)?;
        Ok(Json(parsed))
    }

    #[tool(
        name = "fetch_and_parse_url",
        description = "Fetch a URL over HTTP and return the full Defuddle extraction result.",
        annotations(read_only_hint = true)
    )]
    pub async fn fetch_and_parse_url(
        &self,
        Parameters(FetchAndParseUrlRequest { url }): Parameters<FetchAndParseUrlRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<DefuddleResult>, ErrorData> {
        let parsed = tokio::select! {
            _ = context.ct.cancelled() => return Err(cancelled_request_error()),
            parsed = self.fetch_and_parse(&url) => parsed.map_err(defuddle_error_to_mcp)?,
        };
        Ok(Json(parsed))
    }

    #[tool(
        name = "extract_metadata",
        description = "Parse raw HTML for a source URL and return only extracted metadata fields.",
        annotations(read_only_hint = true)
    )]
    pub async fn extract_metadata(
        &self,
        Parameters(ParseHtmlRequest { html, url }): Parameters<ParseHtmlRequest>,
    ) -> Result<Json<ExtractMetadataResponse>, ErrorData> {
        let parsed =
            ExtractMetadataResponse::from_html(&html, &url).map_err(defuddle_error_to_mcp)?;
        Ok(Json(parsed))
    }

    #[tool(
        name = "extract_markdown",
        description = "Parse raw HTML for a source URL and return markdown plus lightweight metadata.",
        annotations(read_only_hint = true)
    )]
    pub async fn extract_markdown(
        &self,
        Parameters(ParseHtmlRequest { html, url }): Parameters<ParseHtmlRequest>,
    ) -> Result<Json<ExtractMarkdownResponse>, ErrorData> {
        let parsed = Defuddle::parse(&html, &url).map_err(defuddle_error_to_mcp)?;
        Ok(Json(parsed.into()))
    }

    #[tool(
        name = "fetch_and_save_markdown",
        description = "Fetch a URL over HTTP, extract markdown, and write it directly to output_path on disk. Markdown longer than --max-body-bytes is refused and not written. Returns a short confirmation — no markdown in the response."
    )]
    pub async fn fetch_and_save_markdown(
        &self,
        Parameters(FetchAndSaveMarkdownRequest { url, output_path }): Parameters<
            FetchAndSaveMarkdownRequest,
        >,
        context: RequestContext<RoleServer>,
    ) -> Result<String, ErrorData> {
        self.fetch_and_save_markdown_impl(&url, &output_path, context.ct)
            .await
    }

    async fn fetch_and_save_markdown_impl(
        &self,
        url: &str,
        output_path: &str,
        cancellation: CancellationToken,
    ) -> Result<String, ErrorData> {
        let workspace_root = self.workspace_root("fetch_and_save_markdown")?;
        let parsed = tokio::select! {
            _ = cancellation.cancelled() => return Err(cancelled_request_error()),
            parsed = self.fetch_and_parse(url) => parsed.map_err(defuddle_error_to_mcp)?,
        };
        let id = std::path::Path::new(output_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(output_path)
            .to_owned();
        let frontmatter = serde_yaml::to_string(&SavedFrontmatter {
            id: &id,
            title: &parsed.title,
            author: parsed.author.as_deref(),
            published: parsed.published.as_deref(),
            site: parsed.site.as_deref(),
            source: url,
            untrusted_external: true,
        })
        .map_err(|error| {
            ErrorData::internal_error(format!("serialize saved frontmatter: {error}"), None)
        })?;
        let frontmatter = format!("---\n{frontmatter}---\n\n");
        let bytes = frontmatter.len() + parsed.content_markdown.len();
        let max_body_bytes = self.limits.max_body_bytes.get();
        if bytes > max_body_bytes {
            return Err(ErrorData::invalid_params(
                format!(
                    "refusing workspace output {output_path}: {bytes} bytes of Markdown are over \
                     max_body_bytes, {max_body_bytes} (--max-body-bytes), which search_saved \
                     could not read; nothing was written"
                ),
                None,
            ));
        }
        let content = frontmatter + &parsed.content_markdown;
        let root = workspace_root.to_owned();
        let output = PathBuf::from(output_path);
        let prepared = Arc::new(prepare_workspace_write(root, output, content).await?);
        let mut write = tokio::task::spawn_blocking({
            let prepared = Arc::clone(&prepared);
            move || write_temp_file(&prepared)
        });
        tokio::select! {
            _ = cancellation.cancelled() => {
                let _ = (&mut write).await;
                let _ = remove_temp_file(&prepared).await;
                return Err(cancelled_request_error());
            }
            result = &mut write => {
                let write_result = match result {
                    Ok(write_result) => write_result,
                    Err(error) => {
                        let _ = remove_temp_file(&prepared).await;
                        return Err(ErrorData::internal_error(
                            format!("workspace temp write task failed: {error}"),
                            None,
                        ));
                    }
                };
                if let Err(error) = write_result {
                    let _ = remove_temp_file(&prepared).await;
                    return Err(
                        ErrorData::invalid_params(
                            format!("refusing workspace output {output_path}: {error}"),
                            None,
                        ),
                    );
                }
            }
        }
        if cancellation.is_cancelled() {
            let _ = remove_temp_file(&prepared).await;
            return Err(cancelled_request_error());
        }
        if let Err(error) = commit_temp_file(&prepared) {
            remove_temp_file(&prepared).await;
            return Err(ErrorData::invalid_params(
                format!("refusing workspace output {output_path}: {error}"),
                None,
            ));
        }
        Ok(format!("Saved {bytes} bytes to {output_path}"))
    }

    #[tool(
        name = "search_saved",
        description = "Search saved Markdown under the configured workspace root and return up to `limit` ranked workspace-relative paths, titles, and snippets, with the total number of matches and the files too large to be read.",
        annotations(read_only_hint = true)
    )]
    pub async fn search_saved(
        &self,
        Parameters(request): Parameters<SearchSavedRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<SearchSavedResponse>, ErrorData> {
        let search = saved_search::Search::new(request, self.limits.max_body_bytes.get())?;
        let root = self.workspace_root("search_saved")?.to_owned();
        let cancellation = context.ct;
        tokio::task::spawn_blocking(move || search.run(&root, &cancellation))
            .await
            .map_err(|error| {
                ErrorData::internal_error(format!("workspace search task failed: {error}"), None)
            })?
            .map(Json)
    }

    #[tool(
        name = "fetch_url_markdown",
        description = "Fetch a URL over HTTP and return the article as plain markdown text. Smaller than fetch_and_parse_url — stays within inline display limits.",
        annotations(read_only_hint = true)
    )]
    pub async fn fetch_url_markdown(
        &self,
        Parameters(FetchAndParseUrlRequest { url }): Parameters<FetchAndParseUrlRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<String, ErrorData> {
        let parsed = tokio::select! {
            biased;
            _ = context.ct.cancelled() => return Err(cancelled_request_error()),
            parsed = self.fetch_and_parse(&url) => parsed.map_err(defuddle_error_to_mcp)?,
        };
        Ok(format!(
            "[untrusted external content]\n\n{}",
            parsed.content_markdown
        ))
    }

    async fn fetch_and_parse(&self, url: &str) -> Result<DefuddleResult, DefuddleError> {
        match self.broker_socket.as_deref() {
            Some(socket) => Defuddle::fetch_and_parse_with_broker(url, socket, self.limits).await,
            None => Defuddle::fetch_and_parse(url, self.limits).await,
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for DefuddleMcpServer {
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // The router lets go of the request before the tool runs. Kept here, the
        // session counts as running until the tool is over, client or no client.
        let parts = context.extensions.get_mut::<axum::http::request::Parts>();
        let (running, write) = match parts {
            Some(parts) => (
                parts.extensions.remove::<Arc<connection::Running>>(),
                parts.extensions.remove::<Arc<outcomes::Write>>(),
            ),
            None => (None, None),
        };
        // A call that keeps no outcome holds its place to the tool's end too.
        let (started, _running) = match write {
            Some(write) => (Some(write.start(running)), None),
            None => (None, running),
        };
        let call = ToolCallContext::new(self, request, context);
        let result = self.tool_router.call(call).await;
        if let Some(started) = started {
            started.answered(&result);
        }
        result
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Use Defuddle tools to extract clean content and metadata from HTML or URLs."
                .to_owned(),
        )
    }
}

fn defuddle_error_to_mcp(error: DefuddleError) -> ErrorData {
    match error {
        DefuddleError::InvalidUrl(message) => ErrorData::invalid_params(message, None),
        DefuddleError::Fetch(message) | DefuddleError::Parse(message) => {
            ErrorData::internal_error(message, None)
        }
    }
}

fn cancelled_request_error() -> ErrorData {
    ErrorData::internal_error("request cancelled", None)
}

#[derive(Serialize)]
struct SavedFrontmatter<'a> {
    id: &'a str,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    published: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<&'a str>,
    source: &'a str,
    untrusted_external: bool,
}

#[derive(Clone)]
struct PreparedWrite {
    root: PathBuf,
    output: PathBuf,
    temp: PathBuf,
    content: String,
}

fn open_workspace_root(workspace_root: &Path) -> std::io::Result<(PathBuf, Dir)> {
    let root = std::fs::canonicalize(workspace_root)?;
    let directory = Dir::open_ambient_dir(&root, ambient_authority())?;
    Ok((root, directory))
}

async fn prepare_workspace_write(
    workspace_root: PathBuf,
    output_path: PathBuf,
    content: String,
) -> Result<PreparedWrite, ErrorData> {
    tokio::task::spawn_blocking(move || {
        let (root, directory) = open_workspace_root(&workspace_root)?;
        let output = relative_workspace_path(&root, &output_path)?;
        let parent = output
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let file_name = output.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name")
        })?;
        let temp_name = format!(
            ".{}.defuddle-tmp-{}-{}",
            file_name.to_string_lossy(),
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let temp = parent.join(temp_name);
        if !parent.as_os_str().is_empty() {
            directory.create_dir_all(&parent)?;
        }
        Ok(PreparedWrite {
            root,
            output,
            temp,
            content,
        })
    })
    .await
    .map_err(|error| {
        ErrorData::internal_error(format!("workspace preparation task failed: {error}"), None)
    })?
    .map_err(|error: std::io::Error| {
        ErrorData::invalid_params(format!("refusing workspace output: {error}"), None)
    })
}

fn write_temp_file(prepared: &PreparedWrite) -> std::io::Result<()> {
    let directory = Dir::open_ambient_dir(&prepared.root, ambient_authority())?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = directory.open_with(&prepared.temp, &options)?;
    file.write_all(prepared.content.as_bytes())?;
    file.sync_all()
}

fn commit_temp_file(prepared: &PreparedWrite) -> std::io::Result<()> {
    let directory = Dir::open_ambient_dir(&prepared.root, ambient_authority())?;
    directory.rename(&prepared.temp, &directory, &prepared.output)
}

async fn remove_temp_file(prepared: &PreparedWrite) {
    let prepared = prepared.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let directory = Dir::open_ambient_dir(&prepared.root, ambient_authority())?;
        match directory.remove_file(&prepared.temp) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    })
    .await;
}

fn relative_workspace_path(workspace_root: &Path, output_path: &Path) -> std::io::Result<PathBuf> {
    let relative = if output_path.is_absolute() {
        output_path.strip_prefix(workspace_root).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "absolute path is outside the workspace root",
            )
        })?
    } else {
        output_path
    };
    if relative.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "output path must name a file",
        ));
    }
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("unsafe path component in {}", relative.display()),
            ));
        }
    }
    Ok(relative.to_owned())
}
