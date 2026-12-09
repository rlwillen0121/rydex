use std::time::Duration;

use crate::agent::Options;
use crate::model::Model;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Read the provider-advertised context size for the active model, if available.
pub(super) async fn fetch(options: &Options) -> Option<u64> {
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
    model.advertised_context_capacity().await.ok().flatten()
}
