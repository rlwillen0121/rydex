use std::time::Duration;

use crate::agent::Options;
use crate::model::{DiscoveredModel, Model, Protocol};
use tokio::task::JoinSet;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

async fn fetch(options: &Options) -> Option<Vec<DiscoveredModel>> {
    let key = options.key().ok()?;
    let model = Model::with_protocol_and_read_timeout(
        &options.base_url,
        options.model.clone(),
        options.effort.clone(),
        key,
        options.protocol,
        LOOKUP_TIMEOUT,
    )
    .ok()?;
    model.discover_models().await.ok()
}

/// The model list and context sizes come from the same response on the active connection.
#[derive(Default)]
pub(super) struct Catalog {
    route: Option<(String, Protocol, Option<String>, Option<String>)>,
    requests: JoinSet<Option<Vec<DiscoveredModel>>>,
    pub models: Vec<DiscoveredModel>,
    pub unavailable: bool,
}

impl Catalog {
    fn matches(&self, options: &Options) -> bool {
        self.route
            .as_ref()
            .is_some_and(|(url, protocol, connection, key)| {
                url == &options.base_url
                    && *protocol == options.protocol
                    && connection == &options.connection_id
                    && key == &options.key_env
            })
    }

    pub fn select(&mut self, options: &Options, retry: bool) {
        if self.matches(options) && !(retry && self.unavailable) {
            return;
        }
        self.requests = JoinSet::new();
        self.models.clear();
        self.unavailable = false;
        self.route = Some((
            options.base_url.clone(),
            options.protocol,
            options.connection_id.clone(),
            options.key_env.clone(),
        ));
        let options = options.clone();
        self.requests.spawn(async move { fetch(&options).await });
    }

    pub fn pending(&self) -> bool {
        !self.requests.is_empty()
    }

    pub async fn receive(&mut self) {
        let reply = self
            .requests
            .join_next()
            .await
            .and_then(Result::ok)
            .flatten();
        self.unavailable = reply.is_none();
        self.models = reply.unwrap_or_default();
    }

    pub fn state(&self) -> super::model_picker::CatalogState {
        if self.pending() {
            super::model_picker::CatalogState::Loading
        } else if self.unavailable {
            super::model_picker::CatalogState::Unavailable
        } else {
            super::model_picker::CatalogState::Ready
        }
    }

    pub fn entry(&self, options: &Options, name: &str) -> Option<&DiscoveredModel> {
        self.matches(options)
            .then(|| self.models.iter().find(|m| m.id == name))
            .flatten()
    }
}
