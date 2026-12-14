use std::{collections::HashMap, sync::atomic::AtomicUsize};

use rmcp::{
    model::{SubscribeRequestParams, UnsubscribeRequestParams},
    service::Subscription,
};

use super::*;

pub(super) type LegacyCounts = Arc<Mutex<HashMap<String, usize>>>;

struct ActiveWatch(Arc<AtomicUsize>);

impl Drop for ActiveWatch {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct ResourceWatch {
    kind: WatchKind,
    _active: ActiveWatch,
}

enum WatchKind {
    Inline(Box<Subscription>),
    Legacy(LegacyWatch),
}

struct LegacyWatch {
    client: Arc<Client>,
    uri: String,
    updates: broadcast::Receiver<String>,
    counts: LegacyCounts,
    timeout: Duration,
}

impl Drop for LegacyWatch {
    #[allow(deprecated)]
    fn drop(&mut self) {
        let client = self.client.clone();
        let counts = self.counts.clone();
        let uri = self.uri.clone();
        let timeout = self.timeout;
        tokio::spawn(async move {
            let mut counts = counts.lock().await;
            let Some(count) = counts.get_mut(&uri) else {
                return;
            };
            *count -= 1;
            if *count == 0 {
                counts.remove(&uri);
                let _ = tokio::time::timeout(
                    timeout,
                    client.unsubscribe(UnsubscribeRequestParams::new(uri)),
                )
                .await;
            }
        });
    }
}

impl ResourceWatch {
    pub async fn next(&mut self) -> bool {
        match &mut self.kind {
            WatchKind::Inline(subscription) => {
                while let Ok(Some(message)) = subscription.next().await {
                    if matches!(message, ServerNotification::ResourceUpdatedNotification(_)) {
                        return true;
                    }
                }
                false
            }
            WatchKind::Legacy(watch) => loop {
                if watch.client.is_closed() {
                    return false;
                }
                match tokio::time::timeout(Duration::from_secs(2), watch.updates.recv()).await {
                    Ok(Ok(uri)) if uri == watch.uri => return true,
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => return true,
                    Ok(Err(broadcast::error::RecvError::Closed)) => return false,
                    _ => {}
                }
            },
        }
    }
}

impl Upstream {
    #[allow(deprecated)]
    pub async fn watch_resource(&self, uri: &str, timeout: Duration) -> Result<ResourceWatch> {
        self.active_resource_watches.fetch_add(1, Ordering::SeqCst);
        let active = ActiveWatch(self.active_resource_watches.clone());
        let client = self.client().await?;
        let info = client
            .peer_info()
            .context("missing upstream capabilities")?;
        if !info
            .capabilities
            .resources
            .as_ref()
            .is_some_and(|r| r.subscribe == Some(true))
        {
            return Err(ServiceError::McpError(ErrorData::invalid_params(
                "upstream does not support resource subscriptions",
                None,
            ))
            .into());
        }
        let kind = if info.protocol_version >= ProtocolVersion::V_2026_07_28 {
            let subscription = client
                .listen(
                    SubscriptionFilter::builder()
                        .resource_subscription(uri)
                        .build(),
                )
                .await?;
            if !subscription
                .acknowledged()
                .resource_subscriptions
                .as_ref()
                .is_some_and(|uris| uris.iter().any(|u| u == uri))
            {
                return Err(ServiceError::McpError(ErrorData::resource_not_found(
                    uri.to_owned(),
                    None,
                ))
                .into());
            }
            WatchKind::Inline(Box::new(subscription))
        } else {
            let counts = client.service().resource_registrations.clone();
            let updates = client.service().resource_updates.subscribe();
            let mut registrations = counts.lock().await;
            if let Some(count) = registrations.get_mut(uri) {
                *count += 1;
            } else {
                client.subscribe(SubscribeRequestParams::new(uri)).await?;
                registrations.insert(uri.to_owned(), 1);
            }
            drop(registrations);
            WatchKind::Legacy(LegacyWatch {
                client,
                uri: uri.to_owned(),
                updates,
                counts,
                timeout,
            })
        };
        Ok(ResourceWatch {
            kind,
            _active: active,
        })
    }
}
