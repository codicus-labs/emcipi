use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use rmcp::{
    ClientHandler, ErrorData as McpError, RoleClient, RoleServer, ServerHandler, ServiceExt,
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetPromptRequestParams, GetPromptResponse, GetPromptResult, ListPromptsResult,
        ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        Prompt, PromptArgument, PromptMessage, ProtocolVersion, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
        ResourceUpdatedNotificationParam, Role, ServerCapabilities, ServerConfig,
        ServerNotification, SubscribeRequestParams, SubscriptionFilter, Tool,
        UnsubscribeRequestParams,
    },
    service::{
        ClientLifecycleMode, ClientServiceExt, NotificationContext, RequestContext,
        SubscriptionContext,
    },
    transport::{
        StreamableHttpClientTransport,
        streamable_http_server::{StreamableHttpService, session::local::LocalSessionManager},
    },
};
use tokio::{
    net::TcpListener,
    sync::{Notify, broadcast, mpsc},
};
use tokio_util::sync::CancellationToken;

use crate::{
    cache::ToolStore,
    config::{Config, HttpConfig, Overrides},
    http::{self, HttpOptions},
};

use super::{Gateway, Hub};

const DOCUMENT: &str = "file:///docs/readme.md";
const TEMPLATE: &str = "file:///docs/{name}.md";

#[derive(Clone)]
struct ResourceServer {
    legacy: bool,
    catalog_changed: Arc<Notify>,
    unsubscribed: Arc<Notify>,
    interrupt: broadcast::Sender<()>,
}

struct ResourceClient(mpsc::UnboundedSender<String>);

impl ClientHandler for ResourceClient {
    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        let _ = self.0.send(params.uri);
    }
}

impl ResourceServer {
    fn version(&self) -> ProtocolVersion {
        if self.legacy {
            ProtocolVersion::V_2025_11_25
        } else {
            ProtocolVersion::V_2026_07_28
        }
    }
}

impl ServerHandler for ResourceServer {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![self.version()])
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .enable_resources_list_changed()
                .enable_prompts()
                .enable_prompts_list_changed()
                .enable_tools()
                .build(),
        )
        .with_protocol_version(self.version())
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.clone())
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        let mut interrupt = self.interrupt.subscribe();
        let accepted = context.accepted();
        if let Some(uris) = &accepted.resource_subscriptions {
            for uri in uris {
                assert_eq!(uri, DOCUMENT);
                context.sink().notify_resource_updated(uri).await.unwrap();
            }
        }
        if accepted.resources_list_changed == Some(true) {
            tokio::select! {
                _ = context.cancelled() => return Ok(()),
                _ = self.catalog_changed.notified() => {}
            }
            context.sink().notify_resource_list_changed().await.unwrap();
            if accepted.prompts_list_changed == Some(true) {
                context.sink().notify_prompt_list_changed().await.unwrap();
            }
        }
        tokio::select! {
            _ = context.cancelled() => {},
            _ = interrupt.recv() => {},
        }
        Ok(())
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        assert!(self.legacy);
        assert_eq!(request.uri, DOCUMENT);
        context
            .peer
            .notify_resource_updated(ResourceUpdatedNotificationParam::new(request.uri))
            .await
            .unwrap();
        Ok(())
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        assert!(self.legacy);
        assert_eq!(request.uri, DOCUMENT);
        self.unsubscribed.notify_one();
        Ok(())
    }

    async fn list_prompts(
        &self,
        params: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompt = Prompt::new(
            "compose",
            Some("Compose a document"),
            Some(vec![PromptArgument::new("topic").with_required(true)]),
        );
        let mut result = ListPromptsResult::default();
        match params.and_then(|params| params.cursor).as_deref() {
            None => {
                result.prompts.push(prompt);
                result.next_cursor = Some("review".into());
            }
            Some("review") => {
                result
                    .prompts
                    .push(Prompt::new("review", Some("Review a document"), None))
            }
            _ => return Err(McpError::invalid_params("unknown cursor", None)),
        }
        Ok(result)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        if request.name != "compose" {
            return Err(McpError::invalid_params("unknown prompt", None));
        }
        let topic = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("topic"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| McpError::invalid_params("missing topic", None))?;
        Ok(GetPromptResult::new(vec![
            PromptMessage::new_text(Role::User, format!("Write about {topic}")),
            PromptMessage::new(
                Role::User,
                ContentBlock::resource_link(Resource::new(DOCUMENT, "README")),
            ),
        ])
        .into())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "readme",
            "Find the README",
            serde_json::json!({"type": "object"})
                .as_object()
                .unwrap()
                .clone(),
        )]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        assert_eq!(request.name, "readme");
        Ok(
            CallToolResult::success(vec![ContentBlock::resource_link(Resource::new(
                DOCUMENT, "README",
            ))])
            .into(),
        )
    }

    async fn list_resources(
        &self,
        params: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        assert_eq!(context.protocol_version(), Some(self.version()));
        let mut result = ListResourcesResult::default();
        match params.and_then(|p| p.cursor).as_deref() {
            None => {
                result
                    .resources
                    .push(Resource::new(DOCUMENT, "README").with_mime_type("text/markdown"));
                result.next_cursor = Some("notes".into());
            }
            Some("notes") => result
                .resources
                .push(Resource::new("file:///docs/notes.md", "Notes")),
            _ => return Err(McpError::invalid_params("unknown cursor", None)),
        }
        Ok(result)
    }

    async fn list_resource_templates(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        Ok(ListResourceTemplatesResult::with_all_items(vec![
            ResourceTemplate::new(TEMPLATE, "Document"),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let Some(name) = request
            .uri
            .strip_prefix("file:///docs/")
            .and_then(|path| path.strip_suffix(".md"))
        else {
            return Err(McpError::resource_not_found("not a document", None));
        };
        let text = format!("{name} on {}", self.version().as_str());
        Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
            vec![ResourceContents::text(text, request.uri)],
        )))
    }
}

async fn reject_discovery(request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 64 * 1024).await.unwrap();
    if serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v["method"].as_str().map(str::to_owned))
        .as_deref()
        == Some("server/discover")
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

#[tokio::test]
async fn modern_stdio_connection_uses_discovery_without_initialize() {
    let hub = Hub::with_store(
        toml::from_str("").unwrap(),
        Overrides::default(),
        ToolStore::new(None),
    );
    let (server_io, client_io) = tokio::io::duplex(8192);
    let gateway = Gateway::new(hub, None);
    let server = tokio::spawn(gateway.serve(server_io));
    let client = ()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap();
    assert_eq!(
        client.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2026_07_28
    );
    let resources = client.list_resources(None).await.unwrap();
    assert!(resources.resources.is_empty());
    assert_eq!(resources.ttl_ms, Some(0));
    client.cancel().await.unwrap();
    server.await.unwrap().unwrap().cancel().await.unwrap();
}

#[tokio::test]
#[allow(deprecated)]
async fn http_gateway_forwards_catalogs_between_modern_and_legacy_servers() {
    let catalog_changed = Arc::new(Notify::new());
    let unsubscribed = Arc::new(Notify::new());
    let (interrupt, _) = broadcast::channel(1);
    let service = |legacy| {
        let fixture = ResourceServer {
            legacy,
            catalog_changed: catalog_changed.clone(),
            unsubscribed: unsubscribed.clone(),
            interrupt: interrupt.clone(),
        };
        StreamableHttpService::new(
            move || Ok(fixture.clone()),
            Arc::new(LocalSessionManager::default()),
            Default::default(),
        )
    };
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let legacy_sessions = Arc::new(Mutex::new((None::<HeaderValue>, Vec::new())));
    let sessions = legacy_sessions.clone();
    let expire_legacy_session = || {
        let mut sessions = legacy_sessions.lock().unwrap();
        let current = sessions.0.take().unwrap();
        sessions.1.push(current);
    };
    let upstreams = Router::new()
        .route_service("/legacy", service(true))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let sessions = sessions.clone();
            async move {
                if let Some(session) = request.headers().get("mcp-session-id") {
                    let mut sessions = sessions.lock().unwrap();
                    if sessions.1.contains(session) {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    sessions.0 = Some(session.clone());
                }
                reject_discovery(request, next).await
            }
        }))
        .route_service("/modern", service(false));
    let upstream_task =
        tokio::spawn(async move { axum::serve(upstream_listener, upstreams).await.unwrap() });

    let config = format!(
        "[servers.legacy]\nurl = 'http://{upstream_addr}/legacy'\n[servers.modern]\nurl = 'http://{upstream_addr}/modern'"
    );
    let hub = Hub::with_store(
        toml::from_str::<Config>(&config).unwrap(),
        Overrides::default(),
        ToolStore::new(None),
    );
    let shutdown = CancellationToken::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/mcp/static", listener.local_addr().unwrap());
    let app = http::router(
        hub.clone(),
        HttpOptions {
            cfg: &HttpConfig::default(),
            auth_token: None,
        },
        &shutdown,
    );
    let gateway_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = ()
        .serve_with_lifecycle(
            StreamableHttpClientTransport::from_uri(uri.clone()),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap();
    let info = client.peer_info().unwrap();
    assert_eq!(info.protocol_version, ProtocolVersion::V_2026_07_28);
    assert!(info.capabilities.resources.is_some());
    let tools = client.list_tools(None).await.unwrap();
    assert_eq!(tools.cache_scope, Some(CacheScope::Private));
    assert_eq!(
        tools
            .tools
            .iter()
            .map(|t| t.name.as_ref())
            .collect::<Vec<_>>(),
        ["legacy__readme", "modern__readme"]
    );

    let listed = client.list_resources(None).await.unwrap();
    let names = listed
        .resources
        .iter()
        .map(|r| r.uri.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "mcp-resource://emcipi/legacy/file:///docs/readme.md",
            "mcp-resource://emcipi/legacy/file:///docs/notes.md",
            "mcp-resource://emcipi/modern/file:///docs/readme.md",
            "mcp-resource://emcipi/modern/file:///docs/notes.md",
        ]
    );
    assert_eq!(listed.ttl_ms, Some(0));
    let links = client
        .call_tool(CallToolRequestParams::new("modern__readme"))
        .await
        .unwrap();
    assert_eq!(
        links.content,
        [ContentBlock::resource_link(Resource::new(
            names[2], "README"
        ))]
    );
    let templates = client.list_all_resource_templates().await.unwrap();
    assert_eq!(templates.len(), 2);
    for (template, version) in templates.iter().zip(["2025-11-25", "2026-07-28"]) {
        let uri = template.uri_template.replace("{name}", "guide");
        let document = client
            .read_resource(ReadResourceRequestParams::new(&uri))
            .await
            .unwrap();
        assert_eq!(
            document.contents,
            [ResourceContents::text(format!("guide on {version}"), uri)]
        );
    }

    expire_legacy_session();
    assert!(matches!(
        client.read_resource(ReadResourceRequestParams::new(names[0])).await,
        Err(rmcp::ServiceError::McpError(error)) if error.message == "upstream request failed"
    ));
    client
        .read_resource(ReadResourceRequestParams::new(names[0]))
        .await
        .unwrap();

    let unknown = "mcp-resource://emcipi/missing/file:///docs/readme.md";
    assert!(info.capabilities.prompts.is_some());
    let prompts = client.list_prompts(None).await.unwrap();
    assert_eq!(
        prompts
            .prompts
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        [
            "legacy__compose",
            "legacy__review",
            "modern__compose",
            "modern__review"
        ]
    );
    assert_eq!(
        prompts.prompts[0].arguments.as_ref().unwrap()[0].name,
        "topic"
    );
    for (name, resource) in [("legacy__compose", names[0]), ("modern__compose", names[2])] {
        let arguments = serde_json::json!({"topic": "MCP"})
            .as_object()
            .unwrap()
            .clone();
        let prompt = client
            .get_prompt(GetPromptRequestParams::new(name).with_arguments(arguments))
            .await
            .unwrap();
        assert_eq!(
            prompt.messages,
            [
                PromptMessage::new_text(Role::User, "Write about MCP"),
                PromptMessage::new(
                    Role::User,
                    ContentBlock::resource_link(Resource::new(resource, "README"))
                ),
            ]
        );
    }
    assert!(
        client
            .get_prompt(GetPromptRequestParams::new("missing__compose"))
            .await
            .is_err()
    );
    let mut changes = client
        .listen(
            SubscriptionFilter::builder()
                .tools_list_changed()
                .resources_list_changed()
                .prompts_list_changed()
                .resource_subscriptions([names[0], names[2], unknown])
                .build(),
        )
        .await
        .unwrap();
    let mut accepted = changes
        .acknowledged()
        .resource_subscriptions
        .clone()
        .unwrap();
    accepted.sort();
    assert_eq!(accepted, [names[0], names[2]]);
    let mut updates = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while updates.len() < 2 {
            match changes.next().await.unwrap().unwrap() {
                ServerNotification::ResourceUpdatedNotification(update) => {
                    updates.push(update.params.uri)
                }
                other => panic!("unexpected notification: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    updates.sort();
    assert_eq!(updates, [names[0], names[2]]);

    catalog_changed.notify_one();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), changes.next())
            .await
            .unwrap()
            .unwrap(),
        Some(ServerNotification::ResourceListChangedNotification(_))
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), changes.next())
            .await
            .unwrap()
            .unwrap(),
        Some(ServerNotification::PromptListChangedNotification(_))
    ));

    assert_eq!(interrupt.send(()).unwrap(), 2);
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut catalog_restored = false;
        let mut resource_updates = 0;
        while !catalog_restored || resource_updates < 2 {
            match changes.next().await.unwrap().unwrap() {
                ServerNotification::ResourceListChangedNotification(_) => catalog_restored = true,
                ServerNotification::ResourceUpdatedNotification(update) => {
                    assert_eq!(update.params.uri, names[2]);
                    resource_updates += 1;
                }
                _ => {}
            }
        }
        assert_eq!(resource_updates, 2);
    })
    .await
    .unwrap();

    hub.reload(toml::from_str::<Config>(&config).unwrap()).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                changes.next().await.unwrap().unwrap(),
                ServerNotification::ToolListChangedNotification(_)
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();

    drop(changes);
    tokio::time::timeout(Duration::from_secs(3), unsubscribed.notified())
        .await
        .unwrap();

    let (events, mut updates) = mpsc::unbounded_channel();
    let legacy = ResourceClient(events)
        .serve_with_lifecycle(
            StreamableHttpClientTransport::from_uri(uri),
            ClientLifecycleMode::Initialize,
        )
        .await
        .unwrap();
    for uri in [names[0], names[2]] {
        legacy
            .subscribe(SubscribeRequestParams::new(uri))
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), updates.recv())
                .await
                .unwrap()
                .as_deref(),
            Some(uri)
        );
        if uri == names[0] {
            expire_legacy_session();
            for _ in 0..2 {
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(9), updates.recv())
                        .await
                        .unwrap()
                        .as_deref(),
                    Some(uri)
                );
            }
        }
        legacy
            .unsubscribe(UnsubscribeRequestParams::new(uri))
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(3), unsubscribed.notified())
        .await
        .unwrap();
    legacy.cancel().await.unwrap();
    client.cancel().await.unwrap();
    hub.shutdown().await;
    shutdown.cancel();
    gateway_task.abort();
    upstream_task.abort();
}
