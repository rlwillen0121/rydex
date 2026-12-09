use crate::agent::Options;
use crate::model::{GenerationSpeedSource, Protocol, TurnMetrics};
use tokio::task::JoinSet;

/// One catalog lookup per selected route. A slow catalog never holds up a frame or a model turn.
#[derive(Default)]
pub(super) struct ContextWindow {
    route: Option<(String, String, Protocol, Option<String>)>,
    lookups: JoinSet<Option<u64>>,
    pub tokens: Option<u64>,
}

impl ContextWindow {
    pub fn select(&mut self, options: &Options) {
        if self
            .route
            .as_ref()
            .is_some_and(|(url, model, protocol, id)| {
                url == &options.base_url
                    && model == &options.model
                    && *protocol == options.protocol
                    && id == &options.connection_id
            })
        {
            return;
        }
        // Dropping the previous set cancels it and discards any result for the old model.
        self.lookups = JoinSet::new();
        self.tokens = None;
        self.route = Some((
            options.base_url.clone(),
            options.model.clone(),
            options.protocol,
            options.connection_id.clone(),
        ));
        let options = options.clone();
        self.lookups
            .spawn(async move { super::context_capacity::fetch(&options).await });
    }

    pub fn pending(&self) -> bool {
        !self.lookups.is_empty()
    }

    pub async fn receive(&mut self) {
        self.tokens = self
            .lookups
            .join_next()
            .await
            .and_then(Result::ok)
            .flatten();
    }
}

pub(super) fn details(metrics: &TurnMetrics) -> String {
    let count = |value: Option<u64>| value.map_or_else(|| "unavailable".into(), |v| v.to_string());
    let rate = metrics
        .generation_tokens_per_second
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or_else(
            || "unavailable".into(),
            |v| {
                let basis = match metrics.generation_speed_source {
                    Some(GenerationSpeedSource::ProviderNative) => "reported by provider",
                    Some(GenerationSpeedSource::ProviderEvalTiming) => "provider generation time",
                    Some(GenerationSpeedSource::StreamEstimate) => "stream estimate",
                    None if metrics.generation_speed_approximate => "stream estimate",
                    None => "timing source unavailable",
                };
                format!("{v:.1} tok/s ({basis})")
            },
        );
    format!(
        "Last response context  {} tokens\nInput  {}   Output  {}\nGeneration  {rate}",
        count(metrics.context_tokens),
        count(metrics.input_tokens),
        count(metrics.output_tokens)
    )
}
