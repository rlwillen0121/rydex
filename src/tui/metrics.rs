use crate::model::{GenerationSpeedSource, TurnMetrics};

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
