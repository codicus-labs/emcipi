use std::collections::HashMap;

use super::*;
use crate::upstream::{ResourceWatch, SubscriptionBackoff};
use rmcp::model::ResourceUpdatedNotificationParam;

#[derive(Default)]
pub(super) struct LegacyWatches(Mutex<HashMap<String, CancellationToken>>);

impl Drop for LegacyWatches {
    fn drop(&mut self) {
        for token in self.0.get_mut().values() {
            token.cancel();
        }
    }
}

impl Gateway {
    pub(super) fn filter_subscriptions(
        &self,
        requested: &SubscriptionFilter,
    ) -> SubscriptionFilter {
        let state = self.hub.state();
        let mut filter = requested.clone();
        if let Some(uris) = &mut filter.resource_subscriptions {
            uris.retain(|uri| resource_upstream(&state, uri).is_some());
            uris.sort_unstable();
            uris.dedup();
        }
        filter
    }

    pub(super) async fn listen_for_changes(&self, context: SubscriptionContext) {
        let filter = context.accepted();
        let changes = (filter.tools_list_changed == Some(true)
            || filter.resources_list_changed == Some(true)
            || filter.prompts_list_changed == Some(true))
        .then(|| self.hub.catalog_changed.subscribe());
        let watches = filter.resource_subscriptions.iter().flatten().map(|uri| {
            self.hub
                .follow_resource(uri, None, ResourceTarget::Inline(&context))
        });
        let catalog = async {
            let Some(mut changes) = changes else { return };
            loop {
                let change = match changes.recv().await {
                    Ok(change) => Some(change),
                    Err(broadcast::error::RecvError::Lagged(_)) => None,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if let Some(change) = change {
                    if forward_catalog_change(&context, change).await.is_err() {
                        break;
                    }
                } else {
                    for change in CatalogChange::ALL {
                        if forward_catalog_change(&context, change).await.is_err() {
                            return;
                        }
                    }
                }
            }
        };
        tokio::select! {
            _ = context.cancelled() => {},
            _ = self.hub.stopping.cancelled() => {},
            _ = async { tokio::join!(catalog, join_all(watches)); } => {},
        }
    }

    pub(super) async fn subscribe_legacy(
        &self,
        uri: String,
        peer: Peer<RoleServer>,
    ) -> Result<(), McpError> {
        let mut watches = self.legacy_watches.0.lock().await;
        watches.retain(|_, watch| !watch.is_cancelled());
        if watches.contains_key(&uri) {
            return Ok(());
        }
        let watch = self.hub.state().watch_resource(&uri).await?;
        let cancel = CancellationToken::new();
        watches.insert(uri.clone(), cancel.clone());
        let hub = self.hub.clone();
        tokio::spawn(async move {
            let _done = cancel.clone().drop_guard();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = hub.stopping.cancelled() => {},
                _ = hub.follow_resource(&uri, Some(watch), ResourceTarget::Legacy(&peer)) => {},
            }
        });
        Ok(())
    }

    pub(super) async fn unsubscribe_legacy(&self, uri: &str) {
        if let Some(watch) = self.legacy_watches.0.lock().await.remove(uri) {
            watch.cancel();
        }
    }
}

async fn forward_catalog_change(
    context: &SubscriptionContext,
    change: CatalogChange,
) -> Result<(), rmcp::service::SubscriptionSendError> {
    let filter = context.accepted();
    match change {
        CatalogChange::Tools if filter.tools_list_changed == Some(true) => {
            context.sink().notify_tool_list_changed().await
        }
        CatalogChange::Resources if filter.resources_list_changed == Some(true) => {
            context.sink().notify_resource_list_changed().await
        }
        CatalogChange::Prompts if filter.prompts_list_changed == Some(true) => {
            context.sink().notify_prompt_list_changed().await
        }
        _ => Ok(()),
    }
}

enum ResourceTarget<'a> {
    Inline(&'a SubscriptionContext),
    Legacy(&'a Peer<RoleServer>),
}

impl ResourceTarget<'_> {
    async fn notify(&self, uri: &str) -> bool {
        match self {
            Self::Inline(context) => context.sink().notify_resource_updated(uri).await.is_ok(),
            Self::Legacy(peer) => peer
                .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri))
                .await
                .is_ok(),
        }
    }
}

impl Hub {
    pub(super) async fn has_catalog_listeners(&self) -> bool {
        // The permanent receiver forwards catalog events to legacy sessions.
        self.catalog_changed.receiver_count() > 1
            || self
                .peers
                .lock()
                .await
                .iter()
                .any(|peer| !peer.is_transport_closed())
    }

    pub(super) fn recover_catalog_connections(hub: &Arc<Self>) {
        let weak = Arc::downgrade(hub);
        let stopping = hub.stopping.clone();
        tokio::spawn(async move {
            while !stopping.is_cancelled() {
                tokio::select! {
                    _ = stopping.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                }
                let Some(hub) = weak.upgrade() else { break };
                if !hub.has_catalog_listeners().await {
                    continue;
                }
                let state = hub.state();
                drop(hub);
                tokio::select! {
                    _ = stopping.cancelled() => break,
                    _ = join_all(state.upstreams.iter().map(|upstream| upstream.reconnect_if_disconnected())) => {},
                }
            }
        });
    }

    async fn follow_resource(
        &self,
        uri: &str,
        mut current: Option<ResourceWatch>,
        target: ResourceTarget<'_>,
    ) {
        let mut backoff = SubscriptionBackoff::default();
        let mut recovering = false;
        loop {
            let mut watch = match current.take() {
                Some(watch) => watch,
                None => match self.state().watch_resource(uri).await {
                    Ok(watch) => watch,
                    Err(error) => {
                        tracing::debug!(%uri, ?error, "cannot watch resource; retrying");
                        recovering = true;
                        backoff.wait().await;
                        continue;
                    }
                },
            };
            // The upstream cannot replay updates missed while the watch was down.
            if recovering && !target.notify(uri).await {
                return;
            }
            while watch.next().await {
                backoff = SubscriptionBackoff::default();
                if !target.notify(uri).await {
                    return;
                }
            }
            drop(watch);
            recovering = true;
            backoff.wait().await;
        }
    }
}

impl State {
    async fn watch_resource(&self, uri: &str) -> Result<ResourceWatch, McpError> {
        let (upstream, original) = resource_upstream(self, uri)
            .ok_or_else(|| McpError::resource_not_found("unknown resource URI", None))?;
        upstream_result(
            tokio::time::timeout(
                self.tool_timeout,
                upstream.watch_resource(original, self.tool_timeout),
            )
            .await,
        )
    }
}
