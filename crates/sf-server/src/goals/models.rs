//! Model availability checks shared by session and goal creation paths.

use std::collections::BTreeSet;

use sf_core::{ids::OrgId, store::StoreResult};

use crate::http::AppState;

/// Returns the model ids the org can use right now, sorted.
pub(crate) async fn available_models(
    state: &AppState,
    org: OrgId,
) -> StoreResult<BTreeSet<String>> {
    let rows = state.providers.list_enabled(org).await?;
    let mut models = BTreeSet::new();
    for row in rows {
        let mut names = BTreeSet::new();
        for (model, _) in state.providers.prices_for_provider(row.id).await? {
            names.insert(model);
        }
        for (model, _) in state.providers.prices_for_kind(row.kind).await? {
            names.insert(model);
        }
        for model in names {
            models.insert(format!("{}/{}", row.name, model));
        }
    }
    Ok(models)
}

/// Normalises a model id an agent may have written, removing `sf/` and a
/// trailing `#variant`.
pub(crate) fn normalize_model(model: &str) -> String {
    let trimmed = model.trim();
    let without_prefix = trimmed.strip_prefix("sf/").unwrap_or(trimmed);
    let without_variant = match without_prefix.rsplit_once('#') {
        Some((base, _)) => base,
        None => without_prefix,
    };
    without_variant.trim().to_owned()
}

/// Returns the reason an unknown model is refused, listing up to ten valid ids.
pub(crate) fn unknown_model_message(model: &str, available: &BTreeSet<String>) -> String {
    if available.is_empty() {
        return format!("unknown model {model:?}; no models are available");
    }
    let ids: Vec<&str> = available.iter().take(10).map(String::as_str).collect();
    format!("unknown model {model:?}; valid models: {}", ids.join(", "))
}

/// Normalises `model` and checks it belongs to the available set.
pub(crate) fn validate_model(model: &str, available: &BTreeSet<String>) -> Result<String, String> {
    let normalized = normalize_model(model);
    if available.contains(&normalized) {
        Ok(normalized)
    } else {
        Err(unknown_model_message(&normalized, available))
    }
}

/// Returns the first model id available to the org, in sorted order.
pub(crate) async fn first_available_model(
    state: &AppState,
    org: OrgId,
) -> StoreResult<Option<String>> {
    Ok(available_models(state, org).await?.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::{normalize_model, unknown_model_message};

    #[test]
    fn normalises_provider_prefix_and_variant() {
        assert_eq!(normalize_model("test/model"), "test/model");
        assert_eq!(normalize_model("sf/test/model"), "test/model");
        assert_eq!(normalize_model("test/model#low"), "test/model");
        assert_eq!(normalize_model("sf/test/model#low"), "test/model");
        assert_eq!(
            normalize_model("  sf/openrouter/deepseek/chat#high  "),
            "openrouter/deepseek/chat"
        );
    }

    #[test]
    fn unknown_model_message_lists_at_most_ten_ids() {
        let available = (1..=12)
            .map(|index| format!("acme/model-{index:02}"))
            .collect();
        let message = unknown_model_message("acme/missing", &available);
        assert!(message.contains("acme/missing"));
        assert!(message.contains("acme/model-01"));
        assert!(message.contains("acme/model-10"));
        assert!(!message.contains("acme/model-11"));
        assert!(!message.contains("acme/model-12"));
    }
}
