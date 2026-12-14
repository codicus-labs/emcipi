use std::{
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use axum::http::{HeaderName, HeaderValue};
use process_wrap::tokio::CommandWrap;
use rmcp::{
    ClientHandler, ErrorData, RoleClient, ServiceError,
    model::{
        CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig, ClientRequest,
        GetPromptRequestParams, GetPromptResponse, GetSkillRequestParams, GetSkillResult,
        Implementation, PingRequest, Prompt, ProtocolVersion, ReadResourceRequestParams,
        ReadResourceResponse, Resource, ResourceTemplate, ServerNotification, Skill,
        SubscriptionFilter, Tool,
    },
    service::{
        ClientInitializeError, ClientLifecycleMode, ClientServiceExt, NotificationContext,
        RunningService,
    },
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::{
    cache::ToolStore,
    config::{ServerConfig, Transport},
    oauth,
    platform::{self, ProcessTree},
};

/// After a failed connect, further attempts are suppressed for this long so that
/// a broken server does not stall every `tools/list`.
const RETRY_BACKOFF: Duration = Duration::from_secs(30);
const MAX_CATALOG_PAGES: usize = 100;

mod resource_watch;
pub use resource_watch::ResourceWatch;

#[derive(Clone, Copy)]
pub enum CatalogChange {
    Tools,
    Resources,
    Prompts,
}

impl CatalogChange {
    pub(crate) const ALL: [Self; 3] = [Self::Tools, Self::Resources, Self::Prompts];
}

/// How long a stopping server gets after stdin is closed, and again after SIGTERM.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// Start of the error message when an OAuth server needs `emcipi login`.
pub const LOGIN_REQUIRED: &str = "authentication required";

type Client = RunningService<RoleClient, UpstreamHandler>;
type ToolCache = Arc<RwLock<Option<Arc<Vec<Tool>>>>>;
type Instructions = Arc<std::sync::Mutex<Option<String>>>;

pub struct Upstream {
    pub name: String,
    pub cfg: ServerConfig,
    base_dir: PathBuf,
    startup_timeout: Duration,
    idle_timeout: Option<Duration>,
    conn: Mutex<ConnState>,
    /// Filtered tools. Survives idle stops and is preloaded from [`ToolStore`], so listing
    /// and searching tools does not start the server.
    tools: ToolCache,
    catalog_changed: broadcast::Sender<CatalogChange>,
    active_resource_watches: Arc<AtomicUsize>,
    in_flight: AtomicUsize,
    last_used: std::sync::Mutex<Instant>,
    /// `instructions` from the server's initialize result; kept across idle stops.
    instructions: Instructions,
    store: ToolStore,
    fingerprint: String,
    cached_at_start: bool,
    /// Concurrent first `tools/list` calls share one fetch.
    fetching: Mutex<()>,
}

#[derive(Default)]
struct ConnState {
    conn: Option<Connection>,
    last_failure: Option<(Instant, String)>,
    reconnect_pending: bool,
}

struct Connection {
    client: Arc<Client>,
    /// Process tree of a stdio server.
    process_tree: Option<ProcessTree>,
}

pub struct UpstreamOptions {
    pub base_dir: PathBuf,
    pub startup_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub catalog_changed: broadcast::Sender<CatalogChange>,
    pub store: ToolStore,
}

impl Upstream {
    pub fn new(name: String, cfg: ServerConfig, opts: UpstreamOptions) -> Self {
        let fingerprint = cfg.fingerprint();
        let cached = opts.store.load(&name, &fingerprint);
        let cached_at_start = cached.is_some();
        let (tools, instructions) = match cached {
            Some(c) => (Some(Arc::new(filter_tools(&cfg, c.tools))), c.instructions),
            None => (None, None),
        };
        Self {
            name,
            cfg,
            base_dir: opts.base_dir,
            startup_timeout: opts.startup_timeout,
            idle_timeout: opts.idle_timeout,
            conn: Mutex::default(),
            tools: Arc::new(RwLock::new(tools)),
            catalog_changed: opts.catalog_changed,
            active_resource_watches: Default::default(),
            in_flight: AtomicUsize::new(0),
            last_used: std::sync::Mutex::new(Instant::now()),
            instructions: Arc::new(std::sync::Mutex::new(instructions)),
            store: opts.store,
            fingerprint,
            cached_at_start,
            fetching: Mutex::new(()),
        }
    }

    /// Whether this upstream was created from the same server config and options, so it
    /// can be kept running across a config reload.
    pub fn has_setup(&self, cfg: &ServerConfig, opts: &UpstreamOptions) -> bool {
        self.cfg == *cfg
            && self.base_dir == opts.base_dir
            && self.startup_timeout == opts.startup_timeout
            && self.idle_timeout == opts.idle_timeout
    }

    /// Waits until no call is running, at most `limit`.
    pub async fn wait_idle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while self.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether the tool list came from disk, so the server need not be started for it.
    pub fn cached_at_start(&self) -> bool {
        self.cached_at_start
    }

    pub fn idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout
    }

    pub fn instructions(&self) -> Option<String> {
        self.instructions.lock().expect("instructions lock").clone()
    }

    /// The known tool list, without contacting the server.
    pub async fn cached_tools(&self) -> Option<Arc<Vec<Tool>>> {
        self.tools.read().await.clone()
    }

    /// Tools after include/exclude filtering, with their original (unprefixed) names.
    pub async fn tools(&self) -> Result<Arc<Vec<Tool>>> {
        if let Some(tools) = self.tools.read().await.clone() {
            return Ok(tools);
        }
        let _fetching = self.fetching.lock().await;
        if let Some(tools) = self.tools.read().await.clone() {
            return Ok(tools);
        }
        self.refresh_tools().await
    }

    /// Fetches the tool list from the server, starting it if needed, and updates the
    /// in-memory and on-disk caches.
    pub async fn refresh_tools(&self) -> Result<Arc<Vec<Tool>>> {
        let _busy = self.busy();
        let client = self.client().await?;
        let result = self.sync().fetch(&client).await;
        if let Err(error) = &result
            && let Some(error) = error.downcast_ref::<ServiceError>()
        {
            self.retire_failed_session(&client, error).await;
        }
        result
    }

    fn sync(&self) -> ToolSync {
        ToolSync {
            name: self.name.clone(),
            cfg: self.cfg.clone(),
            fingerprint: self.fingerprint.clone(),
            store: self.store.clone(),
            tools: self.tools.clone(),
            instructions: self.instructions.clone(),
            catalog_changed: self.catalog_changed.clone(),
        }
    }

    pub async fn call(&self, params: CallToolRequestParams) -> Result<CallToolResponse> {
        if !self.cfg.tool_allowed(&params.name) {
            return Err(anyhow!(
                "tool '{}' is disabled by the gateway config",
                params.name
            ));
        }
        let _busy = self.busy();
        let client = self.client().await?;
        self.request_result(&client, client.call_tool_once(params).await)
            .await
            .map_err(|error| match error {
                ServiceError::McpError(error) => anyhow!("{}", error.message),
                _ => anyhow!("upstream request failed"),
            })
    }

    pub async fn prompts(&self) -> Result<Vec<Prompt>> {
        let _busy = self.busy();
        let client = self.client().await?;
        if !has_prompts(&client) {
            return Ok(Vec::new());
        }
        Ok(self
            .request_result(
                &client,
                client
                    .list_all_prompts_with_max_pages(MAX_CATALOG_PAGES)
                    .await,
            )
            .await?
            .items)
    }

    pub async fn get_prompt(&self, params: GetPromptRequestParams) -> Result<GetPromptResponse> {
        let _busy = self.busy();
        let client = self.client().await?;
        if !has_prompts(&client) {
            return Err(ServiceError::McpError(ErrorData::invalid_params(
                "upstream does not expose prompts",
                None,
            ))
            .into());
        }
        Ok(self
            .request_result(&client, client.get_prompt_once(params).await)
            .await?)
    }

    pub async fn skills(&self) -> Result<Vec<Skill>> {
        let _busy = self.busy();
        let client = self.client().await?;
        if !client
            .peer_info()
            .is_some_and(|info| info.capabilities.supports_skills())
        {
            return Ok(Vec::new());
        }
        Ok(self
            .request_result(
                &client,
                client
                    .list_all_skills_with_max_pages(MAX_CATALOG_PAGES)
                    .await,
            )
            .await?
            .items)
    }

    pub async fn get_skill(&self, params: GetSkillRequestParams) -> Result<GetSkillResult> {
        let _busy = self.busy();
        let client = self.client().await?;
        Ok(self
            .request_result(&client, client.get_skill(params).await)
            .await?)
    }

    pub async fn resources(&self) -> Result<Vec<Resource>> {
        let _busy = self.busy();
        let client = self.client().await?;
        if !has_resources(&client) {
            return Ok(Vec::new());
        }
        Ok(self
            .request_result(
                &client,
                client
                    .list_all_resources_with_max_pages(MAX_CATALOG_PAGES)
                    .await,
            )
            .await?
            .items)
    }

    pub async fn resource_templates(&self) -> Result<Vec<ResourceTemplate>> {
        let _busy = self.busy();
        let client = self.client().await?;
        if !has_resources(&client) {
            return Ok(Vec::new());
        }
        Ok(self
            .request_result(
                &client,
                client
                    .list_all_resource_templates_with_max_pages(MAX_CATALOG_PAGES)
                    .await,
            )
            .await?
            .items)
    }

    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse> {
        let _busy = self.busy();
        let client = self.client().await?;
        if !has_resources(&client) {
            return Err(
                ServiceError::McpError(ErrorData::resource_not_found(params.uri, None)).into(),
            );
        }
        Ok(self
            .request_result(&client, client.read_resource_once(params).await)
            .await?)
    }

    /// Stops the server if it has been unused for `idle_timeout` and nothing is running.
    pub async fn stop_if_idle(&self) {
        let Some(idle) = self.idle_timeout else {
            return;
        };
        let mut state = self.conn.lock().await;
        if state.conn.is_none()
            || self.in_flight.load(Ordering::SeqCst) > 0
            || self.active_resource_watches.load(Ordering::SeqCst) != 0
            || self.last_used().elapsed() < idle
        {
            return;
        }
        if let Some(conn) = state.conn.take() {
            tracing::info!(server = %self.name, "idle for {idle:?}, stopping");
            tokio::spawn(stop(conn));
        }
    }

    pub async fn shutdown(&self) {
        let conn = {
            let mut state = self.conn.lock().await;
            state.reconnect_pending = false;
            state.conn.take()
        };
        if let Some(conn) = conn {
            stop(conn).await;
        }
    }

    pub async fn reconnect_if_disconnected(&self) {
        let (pending, client) = {
            let state = self.conn.lock().await;
            (
                state.reconnect_pending,
                state.conn.as_ref().map(|conn| conn.client.clone()),
            )
        };
        if let Some(client) = client {
            if !client.is_closed() {
                // A legacy HTTP session can expire while its local client still looks open.
                if !self.is_legacy_http(&client) || self.legacy_session_reachable(&client).await {
                    return;
                }
                self.retire_connection(&client).await;
            }
        } else if !pending {
            return;
        }
        let _busy = self.busy();
        let _ = self.client().await;
    }

    async fn request_result<T>(
        &self,
        client: &Arc<Client>,
        result: Result<T, ServiceError>,
    ) -> Result<T, ServiceError> {
        if let Err(error) = &result {
            self.retire_failed_session(client, error).await;
        }
        result
    }

    async fn retire_failed_session(&self, client: &Arc<Client>, error: &ServiceError) {
        if self.is_legacy_http(client)
            && matches!(
                error,
                ServiceError::TransportSend(_) | ServiceError::TransportClosed
            )
        {
            self.retire_connection(client).await;
        }
    }

    fn is_legacy_http(&self, client: &Client) -> bool {
        self.cfg.url.is_some()
            && client
                .peer_info()
                .is_some_and(|info| info.protocol_version < ProtocolVersion::V_2026_07_28)
    }

    async fn retire_connection(&self, client: &Arc<Client>) {
        let mut state = self.conn.lock().await;
        if state
            .conn
            .as_ref()
            .is_some_and(|conn| Arc::ptr_eq(&conn.client, client))
            && let Some(conn) = state.conn.take()
        {
            state.reconnect_pending = true;
            *self.tools.write().await = None;
            tokio::spawn(stop(conn));
        }
    }

    async fn legacy_session_reachable(&self, client: &Client) -> bool {
        matches!(
            tokio::time::timeout(
                self.startup_timeout.min(Duration::from_secs(5)),
                client.send_request(ClientRequest::PingRequest(PingRequest::default())),
            )
            .await,
            Ok(Ok(_) | Err(ServiceError::McpError(_)))
        )
    }

    fn last_used(&self) -> Instant {
        *self.last_used.lock().expect("last_used lock")
    }

    /// Counted before connecting, so an idle stop cannot race with a starting call.
    fn busy(&self) -> BusyGuard<'_> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        BusyGuard(self)
    }

    async fn client(&self) -> Result<Arc<Client>> {
        let mut state = self.conn.lock().await;
        if let Some(conn) = &state.conn {
            if !conn.client.is_closed() {
                return Ok(conn.client.clone());
            }
            tracing::warn!(server = %self.name, "connection closed, reconnecting");
            state.reconnect_pending = true;
            if let Some(conn) = state.conn.take() {
                tokio::spawn(stop(conn));
            }
            *self.tools.write().await = None;
        }
        if let Some((at, err)) = &state.last_failure
            && at.elapsed() < RETRY_BACKOFF
            && !self.logged_in_since(*at)
        {
            return Err(anyhow!("[{}] unavailable: {err}", self.name));
        }
        match tokio::time::timeout(self.startup_timeout, self.connect()).await {
            Ok(Ok(conn)) => {
                let reconnecting = std::mem::take(&mut state.reconnect_pending);
                let watching = self.watch_catalog_changes(&conn.client, reconnecting);
                // A cached list may be outdated: compare it with the server's in the background.
                if self.tools.read().await.is_some() {
                    let sync = self.sync();
                    let client = conn.client.clone();
                    tokio::spawn(async move {
                        if let Err(e) = sync.fetch(&client).await {
                            tracing::debug!(server = %sync.name, "tool list refresh failed: {e:#}");
                        }
                    });
                }
                let client = conn.client.clone();
                state.conn = Some(conn);
                state.last_failure = None;
                if reconnecting && !watching {
                    for change in CatalogChange::ALL {
                        let _ = self.catalog_changed.send(change);
                    }
                }
                tracing::info!(server = %self.name, "connected");
                Ok(client)
            }
            Ok(Err(e)) => {
                let msg = if oauth::needs_login(&e) {
                    format!("{LOGIN_REQUIRED}: run `emcipi login {}`", self.name)
                } else {
                    "upstream connection failed".to_owned()
                };
                tracing::error!(server = %self.name, error = %msg, "connect failed");
                state.last_failure = Some((Instant::now(), msg.clone()));
                Err(anyhow!("[{}] connect failed: {msg}", self.name))
            }
            Err(_) => {
                let msg = format!("startup timed out after {:?}", self.startup_timeout);
                tracing::error!(server = %self.name, "{msg}");
                state.last_failure = Some((Instant::now(), msg.clone()));
                Err(anyhow!("[{}] {msg}", self.name))
            }
        }
    }

    /// A login in another process (`emcipi login`) should not wait for the retry backoff.
    fn logged_in_since(&self, failure: Instant) -> bool {
        let Some(path) = oauth::credentials_path(&self.name) else {
            return false;
        };
        let failed_at = std::time::SystemTime::now() - failure.elapsed();
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .is_ok_and(|modified| modified > failed_at)
    }

    async fn connect(&self) -> Result<Connection> {
        let transport = self
            .cfg
            .transport(&self.base_dir)
            .await
            .context("resolving config values")?;
        let auto = ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
        };
        match self.connect_transport(&transport, auto).await {
            Err(error) if needs_legacy_reconnect(&error) => {
                tracing::debug!(server = %self.name, "discovery rejected; reconnecting with initialize");
                self.connect_transport(&transport, ClientLifecycleMode::Initialize)
                    .await
            }
            result => result,
        }
    }

    async fn connect_transport(
        &self,
        transport: &Transport,
        lifecycle: ClientLifecycleMode,
    ) -> Result<Connection> {
        let handler = UpstreamHandler {
            tools: self.tools.clone(),
            catalog_changed: self.catalog_changed.clone(),
            resource_updates: broadcast::channel(64).0,
            resource_registrations: Default::default(),
        };
        match transport {
            Transport::Stdio {
                command,
                args,
                env,
                inherit_env,
                cwd,
            } => {
                let workdir = cwd.clone().unwrap_or_else(|| self.base_dir.clone());
                let path_override = env
                    .iter()
                    .find(|(k, _)| is_path_var(k))
                    .map(|(_, v)| std::ffi::OsString::from(v));
                let program =
                    platform::resolve_program(command, path_override.as_deref(), &workdir)?;
                let mut cmd = tokio::process::Command::new(&program);
                if !inherit_env {
                    cmd.env_clear().envs(Transport::base_env());
                }
                cmd.args(args)
                    .envs(env.iter().map(|(key, value)| (key, value)));
                if let Some(cwd) = cwd {
                    cmd.current_dir(cwd);
                }
                let mut wrapped = CommandWrap::from(cmd);
                ProcessTree::isolate(&mut wrapped);
                let (transport, _) = TokioChildProcess::builder(wrapped)
                    .stderr(Stdio::inherit())
                    .spawn()
                    .with_context(|| format!("cannot spawn '{command}'"))?;
                let process_tree = transport.id().map(ProcessTree::from_pid);
                let client = match handler.serve_with_lifecycle(transport, lifecycle).await {
                    Ok(client) => client,
                    Err(e) => {
                        if let Some(tree) = process_tree {
                            tree.kill();
                        }
                        return Err(e.into());
                    }
                };
                Ok(Connection {
                    client: Arc::new(client),
                    process_tree,
                })
            }
            Transport::Http { url, headers } => {
                let mut custom = std::collections::HashMap::new();
                for (k, v) in headers {
                    custom.insert(
                        HeaderName::try_from(k.as_str())
                            .with_context(|| format!("invalid header name '{k}'"))?,
                        HeaderValue::try_from(v)
                            .with_context(|| format!("invalid value for header '{k}'"))?,
                    );
                }
                // A fresh session must restore subscriptions instead of replaying old requests.
                let config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(custom)
                    .reinit_on_expired_session(false);
                let client = if oauth::applies_to(&self.cfg) {
                    let auth = oauth::client(&self.name, url, &self.cfg, &self.base_dir).await?;
                    let transport = StreamableHttpClientTransport::with_client(auth, config);
                    handler.serve_with_lifecycle(transport, lifecycle).await?
                } else {
                    handler
                        .serve_with_lifecycle(
                            StreamableHttpClientTransport::from_config(config),
                            lifecycle,
                        )
                        .await?
                };
                Ok(Connection {
                    client: Arc::new(client),
                    process_tree: None,
                })
            }
        }
    }

    fn watch_catalog_changes(&self, client: &Arc<Client>, reconnecting: bool) -> bool {
        let Some(info) = client.peer_info() else {
            return false;
        };
        if info.protocol_version < ProtocolVersion::V_2026_07_28 {
            return false;
        }
        let filter = SubscriptionFilter::builder()
            .tools_list_changed()
            .resources_list_changed()
            .prompts_list_changed()
            .build()
            .supported_by(&info.capabilities);
        if filter.tools_list_changed != Some(true)
            && filter.resources_list_changed != Some(true)
            && filter.prompts_list_changed != Some(true)
        {
            return false;
        }
        let peer = client.peer().clone();
        let tools = self.tools.clone();
        let catalog_changed = self.catalog_changed.clone();
        let name = self.name.clone();
        let timeout = self.startup_timeout;
        tokio::spawn(async move {
            let mut backoff = SubscriptionBackoff::default();
            let mut first_attempt = true;
            let mut needs_full_invalidation = reconnecting;
            while !peer.is_transport_closed() {
                match tokio::time::timeout(timeout, peer.listen(filter.clone())).await {
                    Ok(Ok(mut sub)) => {
                        if std::mem::take(&mut needs_full_invalidation) {
                            *tools.write().await = None;
                            for change in CatalogChange::ALL {
                                let _ = catalog_changed.send(change);
                            }
                        } else if !first_attempt {
                            let restored = sub.acknowledged();
                            if restored.tools_list_changed == Some(true) {
                                *tools.write().await = None;
                                let _ = catalog_changed.send(CatalogChange::Tools);
                            }
                            if restored.resources_list_changed == Some(true) {
                                let _ = catalog_changed.send(CatalogChange::Resources);
                            }
                            if restored.prompts_list_changed == Some(true) {
                                let _ = catalog_changed.send(CatalogChange::Prompts);
                            }
                        }
                        while let Ok(Some(n)) = sub.next().await {
                            backoff = SubscriptionBackoff::default();
                            let change = match n {
                                ServerNotification::ToolListChangedNotification(_) => {
                                    *tools.write().await = None;
                                    CatalogChange::Tools
                                }
                                ServerNotification::ResourceListChangedNotification(_) => {
                                    CatalogChange::Resources
                                }
                                ServerNotification::PromptListChangedNotification(_) => {
                                    CatalogChange::Prompts
                                }
                                _ => continue,
                            };
                            let _ = catalog_changed.send(change);
                        }
                    }
                    error => {
                        tracing::debug!(server = %name, timed_out = error.is_err(), "cannot listen for upstream catalog changes");
                    }
                }
                first_attempt = false;
                if !peer.is_transport_closed() {
                    backoff.wait().await;
                }
            }
        });
        true
    }
}

pub(crate) struct SubscriptionBackoff(Duration);

impl Default for SubscriptionBackoff {
    fn default() -> Self {
        Self(Duration::from_millis(250))
    }
}

impl SubscriptionBackoff {
    pub(crate) async fn wait(&mut self) {
        tokio::time::sleep(self.0).await;
        self.0 = (self.0 * 2).min(Duration::from_secs(10));
    }
}

fn has_prompts(client: &Client) -> bool {
    client
        .peer_info()
        .is_some_and(|info| info.capabilities.prompts.is_some())
}

fn has_resources(client: &Client) -> bool {
    client
        .peer_info()
        .is_some_and(|info| info.capabilities.resources.is_some())
}

fn needs_legacy_reconnect(error: &anyhow::Error) -> bool {
    let Some(error) = error.downcast_ref::<ClientInitializeError>() else {
        return false;
    };
    match error {
        ClientInitializeError::TransportError { context, .. } => {
            context == "send discover request" && error.auth_challenge().is_none()
        }
        ClientInitializeError::ConnectionClosed(context) => context == "discover response",
        _ => false,
    }
}

/// Everything needed to update a server's tool list, detached from [`Upstream`] so it
/// can run in a background task.
struct ToolSync {
    name: String,
    cfg: ServerConfig,
    fingerprint: String,
    store: ToolStore,
    tools: ToolCache,
    instructions: Instructions,
    catalog_changed: broadcast::Sender<CatalogChange>,
}

impl ToolSync {
    async fn fetch(&self, client: &Client) -> Result<Arc<Vec<Tool>>> {
        let all = client
            .list_all_tools()
            .await
            .with_context(|| format!("[{}] tools/list failed", self.name))?;
        let instructions = client.peer_info().and_then(|i| i.instructions.clone());
        self.store
            .save(&self.name, &self.fingerprint, &all, instructions.as_deref());
        *self.instructions.lock().expect("instructions lock") = instructions;
        let tools = Arc::new(filter_tools(&self.cfg, all));
        let previous = self.tools.write().await.replace(tools.clone());
        if previous.is_some_and(|p| *p != *tools) {
            tracing::info!(server = %self.name, "tool list changed");
            let _ = self.catalog_changed.send(CatalogChange::Tools);
        }
        Ok(tools)
    }
}

fn filter_tools(cfg: &ServerConfig, tools: Vec<Tool>) -> Vec<Tool> {
    tools
        .into_iter()
        .filter(|t| cfg.tool_allowed(&t.name))
        .collect()
}

struct BusyGuard<'a>(&'a Upstream);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        *self.0.last_used.lock().expect("last_used lock") = Instant::now();
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Closes the session (stdin EOF), then ends whatever is left of the process tree.
async fn stop(conn: Connection) {
    let Connection {
        client,
        process_tree,
    } = conn;
    match Arc::try_unwrap(client) {
        Ok(client) => {
            let _ = tokio::time::timeout(STOP_GRACE, client.cancel()).await;
        }
        Err(shared) => shared.cancellation_token().cancel(),
    }
    if let Some(tree) = process_tree {
        tree.terminate(STOP_GRACE).await;
    }
}

/// `PATH` from a server's `env` decides where its command is looked up.
fn is_path_var(key: &str) -> bool {
    if cfg!(windows) {
        key.eq_ignore_ascii_case("PATH")
    } else {
        key == "PATH"
    }
}

#[derive(Clone)]
pub struct UpstreamHandler {
    tools: ToolCache,
    catalog_changed: broadcast::Sender<CatalogChange>,
    resource_updates: broadcast::Sender<String>,
    resource_registrations: resource_watch::LegacyCounts,
}

impl ClientHandler for UpstreamHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("emcipi", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        *self.tools.write().await = None;
        let _ = self.catalog_changed.send(CatalogChange::Tools);
    }

    async fn on_prompt_list_changed(&self, _: NotificationContext<RoleClient>) {
        let _ = self.catalog_changed.send(CatalogChange::Prompts);
    }

    async fn on_resource_list_changed(&self, _: NotificationContext<RoleClient>) {
        let _ = self.catalog_changed.send(CatalogChange::Resources);
    }

    async fn on_resource_updated(
        &self,
        update: rmcp::model::ResourceUpdatedNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        let _ = self.resource_updates.send(update.uri);
    }
}
