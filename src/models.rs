use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use axum::http::{HeaderMap, header};
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::config::ModelMetadata;

pub fn is_codex_client(headers: &HeaderMap, query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(key, version)| key == "client_version" && !version.is_empty())
    }) || headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("codex"))
}

/// Keep only the models the provider allows.
///
/// A configured alias is always kept, mirroring `ProviderConfig::allows_model`:
/// an alias is an explicit opt-in that stays usable for generation even when
/// the allow-list names neither it nor the model it resolves to, so hiding it
/// would advertise a smaller catalog than the proxy actually accepts.
pub fn restrict_catalog(value: &mut Value, models: &[String], aliases: &BTreeMap<String, String>) {
    for (list, id) in [("data", "id"), ("models", "slug")] {
        if let Some(entries) = value.get_mut(list).and_then(Value::as_array_mut) {
            entries.retain(|entry| {
                entry[id].as_str().is_some_and(|id| {
                    aliases.contains_key(id) || models.iter().any(|allowed| allowed == id)
                })
            });
        }
    }
}

/// Price fields every catalog entry advertises. llmapi has no price data of
/// its own, so fields the upstream (or a bundled card) does not provide are
/// zero, letting a client read `cost.input` without feature detection.
const COST_FIELDS: [&str; 4] = ["input", "output", "cacheRead", "cacheWrite"];

/// Ensure every catalog entry carries a complete `cost` object. Upstream and
/// bundled values win; only missing fields are filled with `0`. Returns
/// whether the catalog changed.
pub fn ensure_cost(value: &mut Value) -> bool {
    let mut changed = false;
    for list in ["data", "models"] {
        let Some(entries) = value.get_mut(list).and_then(Value::as_array_mut) else {
            continue;
        };
        for entry in entries.iter_mut() {
            let Some(object) = entry.as_object_mut() else {
                continue;
            };
            let cost = object.entry("cost").or_insert_with(|| json!({}));
            if cost.is_null() {
                *cost = json!({});
                changed = true;
            }
            // An upstream that sends a non-object here owns that shape; leave
            // it alone instead of overwriting its value.
            let Some(cost) = cost.as_object_mut() else {
                continue;
            };
            for field in COST_FIELDS {
                if cost.get(field).is_none_or(Value::is_null) {
                    cost.insert(field.into(), json!(0));
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Client-facing catalog overrides derived from a provider configuration.
#[derive(Debug, Clone, Default)]
pub struct CatalogOptions {
    pub allowed: Vec<String>,
    /// Provider label used to pick between provider-specific bundled cards
    /// (for example `openai` versus `openai-codex`).
    pub provider: Option<String>,
    pub aliases: BTreeMap<String, String>,
    /// Provider-wide card overrides: they apply to every model the catalog
    /// lists and act as defaults for [`Self::metadata`].
    pub context_window: Option<u32>,
    pub max_tokens: Option<u32>,
    pub input: Vec<String>,
    pub reasoning: Option<bool>,
    /// Per-model card overrides keyed by client-facing model ID. They win over
    /// the provider-wide fields above.
    pub metadata: BTreeMap<String, ModelMetadata>,
}

/// A model that needs metadata from OpenRouter because it has no bundled
/// card and the upstream catalog did not describe it completely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalModel {
    pub id: String,
    pub author: String,
    pub slug: String,
}

impl CatalogOptions {
    pub fn is_customized(&self) -> bool {
        !self.aliases.is_empty()
            || self.context_window.is_some()
            || self.max_tokens.is_some()
            || !self.input.is_empty()
            || self.reasoning.is_some()
            || !self.metadata.is_empty()
    }

    /// Card overrides that apply to one model ID. An alias resolves to the
    /// metadata of the model it points at, and so does a bundled alias such as
    /// `deepseek-chat`.
    fn metadata_for(&self, id: &str) -> Option<&ModelMetadata> {
        if let Some(metadata) = self.metadata.get(id) {
            return Some(metadata);
        }
        let target = self.aliases.get(id).map(String::as_str).unwrap_or(id);
        self.metadata.get(target).or_else(|| {
            bundled_target(target, self.provider.as_deref())
                .and_then(|target| self.metadata.get(target))
        })
    }

    /// Context window and output limit configuration will report for a model,
    /// whether or not the upstream catalog describes them.
    fn configured_limits(&self, id: &str) -> (Option<u32>, Option<u32>) {
        let metadata = self.metadata_for(id);
        (
            metadata
                .and_then(|metadata| metadata.context_window)
                .or(self.context_window),
            metadata
                .and_then(|metadata| metadata.max_tokens)
                .or(self.max_tokens),
        )
    }
}

/// Collect catalog entries that have no bundled card and are still missing
/// core metadata. The author is taken from `owned_by` (or an `author/slug`
/// model ID) so it can be queried against OpenRouter.
pub fn external_models(value: &Value, options: &CatalogOptions) -> Vec<ExternalModel> {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for (list, key) in [("data", "id"), ("models", "slug")] {
        let Some(entries) = value.get(list).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(id) = entry.get(key).and_then(Value::as_str) else {
                continue;
            };
            if !options.allowed.is_empty() && !options.allowed.iter().any(|allowed| allowed == id) {
                continue;
            }
            if model_defaults(id, options.provider.as_deref()).is_some() {
                continue;
            }
            let (configured_context_window, configured_max_tokens) = options.configured_limits(id);
            let complete = [
                ("context_window", configured_context_window),
                ("max_output_tokens", configured_max_tokens),
            ]
            .iter()
            .all(|(field, configured)| {
                configured.is_some() || entry.get(*field).is_some_and(|value| !value.is_null())
            });
            if complete || !seen.insert(id.to_string()) {
                continue;
            }
            let (author, slug) = match id.split_once('/') {
                Some((author, slug)) => (author, slug),
                None => match entry.get("owned_by").and_then(Value::as_str) {
                    Some(owned_by) => match openrouter_author(owned_by) {
                        Some(author) => (author, id),
                        None => continue,
                    },
                    None => continue,
                },
            };
            models.push(ExternalModel {
                id: id.to_string(),
                author: author.to_string(),
                slug: slug.to_string(),
            });
        }
    }
    models
}

/// OpenRouter identifies authors without our provider suffixes.
fn openrouter_author(owned_by: &str) -> Option<&str> {
    let author = owned_by.strip_suffix("-codex").unwrap_or(owned_by);
    (!author.is_empty() && !matches!(author, "unknown" | "llmapi" | "test")).then_some(author)
}

/// Merge fetched OpenRouter cards into the catalog. Upstream values always
/// win, so only missing or null fields are filled.
pub fn apply_external_metadata(
    value: &mut Value,
    models: &[ExternalModel],
    cards: &[Option<Value>],
) -> bool {
    let mut by_id: BTreeMap<&str, &Map<String, Value>> = BTreeMap::new();
    for (model, card) in models.iter().zip(cards) {
        if let Some(card) = card.as_ref().and_then(Value::as_object) {
            by_id.insert(model.id.as_str(), card);
        }
    }
    if by_id.is_empty() {
        return false;
    }
    let mut changed = false;
    for (list, key) in [("data", "id"), ("models", "slug")] {
        let Some(entries) = value.get_mut(list).and_then(Value::as_array_mut) else {
            continue;
        };
        for entry in entries {
            let Some(id) = entry.get(key).and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let Some(card) = by_id.get(id.as_str()) else {
                continue;
            };
            let Some(object) = entry.as_object_mut() else {
                continue;
            };
            changed |= merge_card_fields(object, card);
        }
    }
    changed
}

/// Fill in bundled model-card metadata, add alias entries, and apply
/// provider overrides before the catalog is filtered by the allow-list and
/// converted for the requesting client. Returns whether the catalog changed.
pub fn customize_catalog(
    value: &mut Value,
    options: &CatalogOptions,
) -> Result<bool, &'static str> {
    let mut changed = false;
    for (list, id) in [("data", "id"), ("models", "slug")] {
        let Some(entries) = value.get_mut(list).and_then(Value::as_array_mut) else {
            continue;
        };
        for entry in entries.iter_mut() {
            changed |= merge_entry_defaults(entry, &options.aliases, options.provider.as_deref())?;
            changed |= apply_metadata(entry, id, options);
        }
        changed |= expose_bundled_aliases(entries, id, options);
        for (alias, target) in &options.aliases {
            if entries
                .iter()
                .any(|entry| entry[id].as_str() == Some(alias))
            {
                continue;
            }
            let mut entry = entries
                .iter()
                .find(|entry| entry[id].as_str() == Some(target))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let Some(object) = entry.as_object_mut() else {
                return Err("upstream model item is not an object");
            };
            if list == "data" {
                object.insert("id".into(), json!(alias));
                object.remove("slug");
            } else {
                object.insert("slug".into(), json!(alias));
                object.remove("id");
            }
            object.entry("object").or_insert_with(|| json!("model"));
            object.entry("created").or_insert_with(|| json!(0));
            object.entry("owned_by").or_insert_with(|| json!("llmapi"));
            merge_entry_defaults(&mut entry, &options.aliases, options.provider.as_deref())?;
            apply_metadata(&mut entry, id, options);
            entries.push(entry);
            changed = true;
        }
    }
    Ok(changed)
}

/// Expose a bundled alias as a catalog entry when the upstream already lists
/// the model it points at. Models the upstream does not serve are not added.
fn expose_bundled_aliases(entries: &mut Vec<Value>, key: &str, options: &CatalogOptions) -> bool {
    let Some(cards) = bundled_cards() else {
        return false;
    };
    let mut additions = Vec::new();
    for card in cards {
        if !card_applies_to_provider(card, options.provider.as_deref()) {
            continue;
        }
        let Some(target) = card.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(aliases) = card.get("alias").and_then(Value::as_object) else {
            continue;
        };
        if !entries
            .iter()
            .any(|entry| entry[key].as_str() == Some(target))
        {
            continue;
        }
        for (alias, name) in aliases {
            let Some(name) = name.as_str() else {
                continue;
            };
            let alias = alias.as_str();
            if entries
                .iter()
                .any(|entry| entry[key].as_str() == Some(alias))
            {
                continue;
            }
            let mut entry = if key == "slug" {
                // Keep the Codex-shaped target entry and only swap its name.
                entries
                    .iter()
                    .find(|entry| entry[key].as_str() == Some(target))
                    .cloned()
                    .unwrap_or_else(|| json!({}))
            } else {
                let mut card = card.clone();
                if let Some(object) = card.as_object_mut() {
                    object.remove("alias");
                    object.remove("provider");
                }
                card
            };
            if key == "slug" {
                entry["slug"] = json!(alias);
                entry["display_name"] = json!(name);
                if let Some(object) = entry.as_object_mut() {
                    object.remove("id");
                }
            } else {
                entry["id"] = json!(alias);
                if let Some(object) = entry.as_object_mut() {
                    object.remove("slug");
                    object.remove("provider");
                }
            }
            entry["name"] = json!(name);
            apply_metadata(&mut entry, key, options);
            additions.push(entry);
        }
    }
    let added = !additions.is_empty();
    entries.extend(additions);
    added
}

/// Merge the bundled metadata for an entry, resolving aliases to the model
/// they point at.
fn merge_entry_defaults(
    entry: &mut Value,
    aliases: &BTreeMap<String, String>,
    provider: Option<&str>,
) -> Result<bool, &'static str> {
    let Some(id) = entry
        .get("id")
        .or_else(|| entry.get("slug"))
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(false);
    };
    let target = aliases.get(&id).map(String::as_str).unwrap_or(&id);
    let Some(object) = entry.as_object_mut() else {
        return Err("upstream model item is not an object");
    };
    Ok(merge_model_defaults(object, target, provider))
}

/// Fill fields the upstream left out from the bundled model table. Upstream
/// values always win, and models without a bundled entry are left untouched.
fn merge_model_defaults(object: &mut Map<String, Value>, id: &str, provider: Option<&str>) -> bool {
    let Some(defaults) = model_defaults(id, provider) else {
        return false;
    };
    let mut changed = false;
    if let Some(name) = defaults
        .get("alias")
        .and_then(|aliases| aliases.get(id))
        .and_then(Value::as_str)
        && object.get("name").is_none_or(Value::is_null)
    {
        object.insert("name".into(), json!(name));
        changed = true;
    }
    changed |= merge_card_fields(object, defaults);
    changed
}

/// Fill fields the entry does not have yet. Used for both bundled cards and
/// OpenRouter metadata.
fn merge_card_fields(object: &mut Map<String, Value>, card: &Map<String, Value>) -> bool {
    let mut changed = false;
    for (key, value) in card {
        // `alias` only describes alternate IDs and `provider` only selects the
        // bundled card; neither is part of a client-facing model card.
        if key == "alias" || key == "provider" {
            continue;
        }
        if object.get(key).is_none_or(Value::is_null) {
            object.insert(key.clone(), value.clone());
            changed = true;
        }
    }
    changed
}

/// The model a bundled alias points at, when the ID belongs to a bundled
/// card's `alias` map (for example `deepseek-chat` → `deepseek-flash`).
fn bundled_target(id: &str, provider: Option<&str>) -> Option<&'static str> {
    let card = model_defaults(id, provider)?;
    let target = card.get("id").and_then(Value::as_str)?;
    (target != id).then_some(target)
}

fn model_defaults(id: &str, provider: Option<&str>) -> Option<&'static Map<String, Value>> {
    let models = defaults_document().get("models")?.as_array()?;
    models
        .iter()
        .filter(|model| {
            model.get("id").and_then(Value::as_str) == Some(id)
                || model
                    .get("alias")
                    .and_then(|aliases| aliases.get(id))
                    .is_some()
        })
        .find(|model| card_applies_to_provider(model, provider))?
        .as_object()
}

/// A card without a `provider` applies to every provider; a card with one
/// only applies when the requested provider label matches.
fn card_applies_to_provider(card: &Value, provider: Option<&str>) -> bool {
    card.get("provider")
        .and_then(Value::as_str)
        .is_none_or(|label| Some(label) == provider)
}

fn bundled_cards() -> Option<&'static Vec<Value>> {
    defaults_document().get("models")?.as_array()
}

fn defaults_document() -> &'static Value {
    static DEFAULTS: OnceLock<Value> = OnceLock::new();
    DEFAULTS.get_or_init(|| {
        serde_json::from_str(include_str!("model_defaults.json"))
            .expect("bundled model defaults must be valid JSON")
    })
}

fn apply_metadata(entry: &mut Value, key: &str, options: &CatalogOptions) -> bool {
    let Some(object) = entry.as_object_mut() else {
        return false;
    };
    // Per-model overrides win over the provider-wide ones.
    // A bundled card can add its canonical `id` to a Codex entry, but that
    // entry's client-facing identity is still its `slug`.
    let metadata = object
        .get(key)
        .and_then(Value::as_str)
        .and_then(|id| options.metadata_for(id));
    let context_window = metadata
        .and_then(|metadata| metadata.context_window)
        .or(options.context_window);
    let max_tokens = metadata
        .and_then(|metadata| metadata.max_tokens)
        .or(options.max_tokens);
    let input = metadata
        .map(|metadata| metadata.input.as_slice())
        .filter(|input| !input.is_empty())
        .unwrap_or(options.input.as_slice());
    let reasoning = metadata
        .and_then(|metadata| metadata.reasoning)
        .or(options.reasoning);
    let mut changed = false;
    if let Some(context_window) = context_window {
        let value = json!(context_window);
        if object.get("context_window") != Some(&value) {
            object.insert("context_window".into(), value);
            changed = true;
        }
    }
    if let Some(max_tokens) = max_tokens {
        let value = json!(max_tokens);
        if object.get("max_output_tokens") != Some(&value) {
            object.insert("max_output_tokens".into(), value);
            changed = true;
        }
    }
    if !input.is_empty() {
        let value = json!(input);
        if object.get("input_modalities") != Some(&value) {
            object.insert("input_modalities".into(), value);
            changed = true;
        }
    }
    if let Some(reasoning) = reasoning {
        let value = json!(reasoning);
        if object.get("reasoning") != Some(&value) {
            object.insert("reasoning".into(), value);
            changed = true;
        }
    }
    changed
}

pub fn for_client(value: Value, codex: bool) -> Result<Value, &'static str> {
    if codex {
        if value.get("models").and_then(Value::as_array).is_some() {
            let mut value = value;
            value.as_object_mut().unwrap().remove("data");
            return Ok(value);
        }
        let data = value
            .get("data")
            .and_then(Value::as_array)
            .ok_or("upstream models response has no data or models array")?;
        let models = data
            .iter()
            .filter_map(|entry| match to_codex_model(entry) {
                Ok(model) => Some(model),
                Err(err) => {
                    warn!(target: "llmapi", error = err, "skipping invalid upstream model entry");
                    None
                }
            })
            .collect::<Vec<_>>();
        Ok(json!({"models": models}))
    } else {
        if value.get("data").and_then(Value::as_array).is_some() {
            let mut value = value;
            value.as_object_mut().unwrap().remove("models");
            return Ok(value);
        }
        let models = value
            .get("models")
            .and_then(Value::as_array)
            .ok_or("upstream models response has no data or models array")?;
        let data = models
            .iter()
            .filter_map(|entry| match to_api_model(entry) {
                Ok(model) => Some(model),
                Err(err) => {
                    warn!(target: "llmapi", error = err, "skipping invalid upstream model entry");
                    None
                }
            })
            .collect::<Vec<_>>();
        Ok(json!({"object": "list", "data": data}))
    }
}

fn to_codex_model(value: &Value) -> Result<Value, &'static str> {
    let source = value
        .as_object()
        .ok_or("upstream data item is not an object")?;
    let id = source
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("upstream data item has no id")?;
    let mut model = source.clone();
    if let Some(defaults) = deepseek_defaults(id) {
        merge_missing(&mut model, defaults);
        if let Some(instructions) = source.get("base_instructions") {
            if source
                .get("model_messages")
                .and_then(|messages| messages.get("instructions_template"))
                .is_none()
                // `merge_missing` leaves a non-object `model_messages` alone, and
                // `Value::index_mut` would panic on it; only write into objects.
                && let Some(messages) = model.get_mut("model_messages").and_then(Value::as_object_mut)
            {
                // The catalog default may already be present, but the source
                // deliberately left it unset, so `base_instructions` wins.
                messages.insert("instructions_template".into(), instructions.clone());
            }
        } else if let Some(instructions) = source
            .get("model_messages")
            .and_then(|messages| messages.get("instructions_template"))
        {
            model.insert("base_instructions".into(), instructions.clone());
        }
    }
    model.insert("slug".into(), json!(id));
    if id.starts_with("deepseek-") {
        enrich_deepseek_model(&mut model, source)?;
    }
    enrich_reasoning(&mut model, source)?;
    let display_name = model.get("name").cloned().unwrap_or_else(|| json!(id));
    model.entry("display_name").or_insert(display_name);
    model
        .entry("supported_reasoning_levels")
        .or_insert_with(|| json!([]));
    model
        .entry("shell_type")
        .or_insert_with(|| json!("unified_exec"));
    model.entry("visibility").or_insert_with(|| json!("list"));
    model
        .entry("supported_in_api")
        .or_insert_with(|| json!(true));
    model.entry("priority").or_insert_with(|| json!(0));
    model.entry("availability_nux").or_insert(Value::Null);
    model.entry("upgrade").or_insert(Value::Null);
    model
        .entry("support_verbosity")
        .or_insert_with(|| json!(false));
    model
        .entry("truncation_policy")
        .or_insert_with(|| json!({"mode": "tokens", "limit": 10000}));
    model
        .entry("experimental_supported_tools")
        .or_insert_with(|| json!([]));
    model
        .entry("input_modalities")
        .or_insert_with(|| json!(["text"]));
    model
        .entry("base_instructions")
        .or_insert_with(|| json!(""));
    Ok(Value::Object(model))
}

fn deepseek_defaults(id: &str) -> Option<&'static Map<String, Value>> {
    static CATALOG: OnceLock<Value> = OnceLock::new();
    let catalog = CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("deepseek_defaults.json"))
            .expect("bundled DeepSeek model defaults must be valid JSON")
    });
    catalog
        .get("models")?
        .as_array()?
        .iter()
        .find(|model| model.get("slug").and_then(Value::as_str) == Some(id))?
        .as_object()
}

fn merge_missing(model: &mut Map<String, Value>, defaults: &Map<String, Value>) {
    for (key, fallback) in defaults {
        if let Some(current) = model.get_mut(key) {
            if let (Value::Object(current), Value::Object(fallback)) = (current, fallback) {
                merge_missing(current, fallback);
            }
        } else {
            model.insert(key.clone(), fallback.clone());
        }
    }
}

fn enrich_deepseek_model(
    model: &mut Map<String, Value>,
    source: &Map<String, Value>,
) -> Result<(), &'static str> {
    if !source.contains_key("display_name")
        && let Some(name) = source.get("name").and_then(Value::as_str)
    {
        model.insert("display_name".into(), json!(name));
    }
    if !source.contains_key("max_context_window")
        && let Some(context_window) = source.get("context_window")
    {
        model.insert("max_context_window".into(), context_window.clone());
    }
    model
        .entry("shell_type")
        .or_insert_with(|| json!("shell_command"));
    Ok(())
}

/// Populate the Codex catalog's reasoning fields from whichever shape the
/// upstream exposes: DeepSeek's native `effort` object, Codex's
/// `supported_reasoning_levels`, or a bare `reasoning_effort` value.
fn enrich_reasoning(
    model: &mut Map<String, Value>,
    source: &Map<String, Value>,
) -> Result<(), &'static str> {
    let native = match source.get("effort") {
        Some(effort) => Some(
            effort
                .as_object()
                .ok_or("upstream effort is not an object")?,
        ),
        None => None,
    };
    let default_level = match native {
        Some(effort) => match effort.get("default_level") {
            Some(value) => Some(
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or("upstream default_level is not a string")?,
            ),
            None => None,
        },
        None => source
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                source
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }),
    };
    let supported_levels = match native {
        Some(effort) => match effort.get("supported_levels") {
            Some(value) => Some(parse_reasoning_levels(value)?),
            None => None,
        },
        None => {
            let levels = source
                .get("supported_reasoning_levels")
                .and_then(Value::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|level| level.get("effort").cloned())
                        .collect::<Vec<_>>()
                })
                .filter(|levels| !levels.is_empty());
            match levels {
                Some(levels) => Some(levels),
                None => match source.get("reasoning_effort") {
                    Some(Value::Array(levels)) => Some(levels.clone()),
                    _ => None,
                },
            }
        }
    };
    if let Some(level) = default_level.as_ref()
        && !source.contains_key("default_reasoning_level")
    {
        model.insert("default_reasoning_level".into(), json!(level));
    }
    if supported_levels.as_ref().is_none_or(Vec::is_empty)
        && !source.contains_key("supported_reasoning_levels")
        && let Some(level) = default_level.as_ref()
    {
        let level = level.as_str();
        model.insert(
            "supported_reasoning_levels".into(),
            json!([{"effort": level, "description": reasoning_description(level)}]),
        );
    } else if let Some(levels) = supported_levels
        && !source.contains_key("supported_reasoning_levels")
    {
        model.insert(
            "supported_reasoning_levels".into(),
            Value::Array(
                levels
                    .into_iter()
                    .map(|level| {
                        let effort = level.as_str().unwrap_or_default();
                        json!({
                            "effort": effort,
                            "description": reasoning_description(effort)
                        })
                    })
                    .collect(),
            ),
        );
    }
    Ok(())
}

fn reasoning_description(level: &str) -> &str {
    match level {
        "low" => "Fast responses with lighter reasoning",
        "high" => "Extra high reasoning depth for complex problems",
        "max" => "Maximum reasoning depth for the hardest problems",
        _ => level,
    }
}

fn parse_reasoning_levels(value: &Value) -> Result<Vec<Value>, &'static str> {
    let levels = value
        .as_array()
        .ok_or("upstream supported_levels is not an array")?;
    levels
        .iter()
        .map(|level| {
            level
                .as_str()
                .map(|level| json!(level))
                .ok_or("upstream supported level is not a string")
        })
        .collect()
}

fn to_api_model(value: &Value) -> Result<Value, &'static str> {
    let slug = value
        .get("slug")
        .and_then(Value::as_str)
        .filter(|slug| !slug.is_empty())
        .ok_or("upstream model has no slug")?;
    let mut model = json!({
        "id": slug,
        "object": "model",
        "created": value.get("created").and_then(Value::as_u64).unwrap_or(0),
        "owned_by": value.get("owned_by").and_then(Value::as_str).unwrap_or(if slug.starts_with("deepseek-") { "deepseek" } else { "unknown" }),
    });
    // Keep the descriptive metadata a Codex catalog carries; plain OpenAI
    // clients ignore unknown fields, and dropping it makes the converted
    // catalog useless for anything that reads model cards.
    let fields = model.as_object_mut().ok_or("invalid model object")?;
    for field in [
        "context_window",
        "max_input_tokens",
        "max_output_tokens",
        "input_modalities",
        "output_modalities",
        "api_capabilities",
        "cost",
        "reasoning",
    ] {
        if let Some(field_value) = value.get(field) {
            fields.insert(field.into(), field_value.clone());
        }
    }
    if let Some(name) = value.get("name").or_else(|| value.get("display_name")) {
        fields.insert("name".into(), name.clone());
    }
    if let Some(effort) = api_effort(value) {
        fields.insert("effort".into(), effort);
    }
    merge_model_defaults(fields, slug, None);
    if slug.starts_with("deepseek-") && value.get("created").is_none() {
        fields.remove("created");
    }
    Ok(model)
}

/// Normalize the reasoning metadata a Codex catalog exposes into the DeepSeek
/// model-card shape: `effort.supported_levels` (the accepted `reasoning_effort`
/// values) plus an optional `effort.default_level`.
fn api_effort(value: &Value) -> Option<Value> {
    let native = value.get("effort").and_then(Value::as_object);
    let mut supported = native
        .and_then(|effort| effort.get("supported_levels"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if supported.is_empty() {
        supported = value
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|level| level.get("effort").cloned())
                    .collect()
            })
            .unwrap_or_default();
    }
    if supported.is_empty() {
        supported = match value.get("reasoning_effort") {
            Some(Value::Array(levels)) => levels.clone(),
            Some(Value::String(level)) => vec![Value::String(level.clone())],
            _ => Vec::new(),
        };
    }

    let default_level = native
        .and_then(|effort| effort.get("default_level"))
        .cloned()
        .or_else(|| value.get("default_reasoning_level").cloned())
        .or_else(|| {
            value
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .map(|level| json!(level))
        })
        // The DeepSeek schema requires the default to be one of the supported
        // levels; drop a stale default instead of publishing an invalid card.
        .filter(|level| {
            supported.is_empty() || supported.iter().any(|supported| supported == level)
        });

    if supported.is_empty() && default_level.is_none() {
        return None;
    }
    if supported.is_empty()
        && let Some(level) = default_level.as_ref()
    {
        supported.push(level.clone());
    }
    let mut effort = Map::new();
    effort.insert("supported_levels".into(), Value::Array(supported));
    if let Some(default_level) = default_level {
        effort.insert("default_level".into(), default_level);
    }
    Some(Value::Object(effort))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_cost_fills_missing_price_fields() {
        let mut value = json!({
            "data": [
                {"id": "plain"},
                {"id": "priced", "cost": {"input": 0.5}},
                {"id": "nulled", "cost": null},
                {"id": "foreign", "cost": "free"},
            ],
            "models": [{"slug": "codex-plain"}],
        });
        assert!(ensure_cost(&mut value));

        let find = |id: &str| {
            value["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == id)
                .unwrap()
        };
        let zeros = json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0});
        assert_eq!(find("plain")["cost"], zeros);
        assert_eq!(find("nulled")["cost"], zeros);
        assert_eq!(
            find("priced")["cost"],
            json!({"input": 0.5, "output": 0, "cacheRead": 0, "cacheWrite": 0})
        );
        // A non-object `cost` belongs to the upstream; do not replace it.
        assert_eq!(find("foreign")["cost"], "free");
        assert_eq!(value["models"][0]["cost"], zeros);

        // A catalog that already carries every field is left untouched.
        let mut complete = json!({
            "models": [{"slug": "priced", "cost": {"input": 1, "output": 2, "cacheRead": 3, "cacheWrite": 4}}]
        });
        assert!(!ensure_cost(&mut complete));
    }

    #[test]
    fn per_model_metadata_overrides_provider_wide_fields() {
        let mut value = json!({"data": [{"id": "large"}, {"id": "small"}, {"id": "plain"}]});
        let options = CatalogOptions {
            context_window: Some(8192),
            max_tokens: Some(1024),
            input: vec!["text".into()],
            reasoning: Some(false),
            aliases: BTreeMap::from([("fast".into(), "large".into())]),
            metadata: BTreeMap::from([
                (
                    "large".into(),
                    ModelMetadata {
                        context_window: Some(200_000),
                        max_tokens: Some(32_768),
                        input: vec!["text".into(), "image".into()],
                        reasoning: Some(true),
                    },
                ),
                (
                    "small".into(),
                    ModelMetadata {
                        max_tokens: Some(2048),
                        ..ModelMetadata::default()
                    },
                ),
            ]),
            ..CatalogOptions::default()
        };
        customize_catalog(&mut value, &options).unwrap();

        let entries = value["data"].as_array().unwrap();
        let find = |id: &str| entries.iter().find(|entry| entry["id"] == id).unwrap();
        // The per-model card wins on every field it sets.
        assert_eq!(find("large")["context_window"], 200_000);
        assert_eq!(find("large")["max_output_tokens"], 32_768);
        assert_eq!(find("large")["input_modalities"], json!(["text", "image"]));
        assert_eq!(find("large")["reasoning"], true);
        // Fields a per-model card leaves unset keep the provider-wide value.
        assert_eq!(find("small")["max_output_tokens"], 2048);
        assert_eq!(find("small")["context_window"], 8192);
        assert_eq!(find("small")["input_modalities"], json!(["text"]));
        assert_eq!(find("small")["reasoning"], false);
        // Models without a card use the provider-wide values only.
        assert_eq!(find("plain")["context_window"], 8192);
        assert_eq!(find("plain")["max_output_tokens"], 1024);
        // A configured alias inherits the card of the model it points at.
        assert_eq!(find("fast")["context_window"], 200_000);
        assert_eq!(find("fast")["max_output_tokens"], 32_768);
    }

    #[test]
    fn per_model_metadata_reaches_bundled_alias_entries() {
        let mut value = json!({"data": [{"id": "deepseek-flash"}]});
        let options = CatalogOptions {
            metadata: BTreeMap::from([(
                "deepseek-flash".into(),
                ModelMetadata {
                    context_window: Some(65_536),
                    max_tokens: Some(4096),
                    ..ModelMetadata::default()
                },
            )]),
            ..CatalogOptions::default()
        };
        customize_catalog(&mut value, &options).unwrap();

        let entries = value["data"].as_array().unwrap();
        let alias = entries
            .iter()
            .find(|entry| entry["id"] == "deepseek-chat")
            .expect("bundled alias entry");
        assert_eq!(alias["context_window"], 65_536);
        assert_eq!(alias["max_output_tokens"], 4096);
        let target = entries
            .iter()
            .find(|entry| entry["id"] == "deepseek-flash")
            .unwrap();
        assert_eq!(target["context_window"], 65_536);
        assert_eq!(target["max_output_tokens"], 4096);
    }

    #[test]
    fn per_model_metadata_uses_the_codex_slug_for_alias_overrides() {
        let options = CatalogOptions {
            aliases: BTreeMap::from([("fast".into(), "deepseek-flash".into())]),
            metadata: BTreeMap::from([
                (
                    "deepseek-flash".into(),
                    ModelMetadata {
                        context_window: Some(65_536),
                        max_tokens: Some(4096),
                        input: vec!["text".into(), "image".into()],
                        reasoning: Some(true),
                    },
                ),
                (
                    "deepseek-chat".into(),
                    ModelMetadata {
                        context_window: Some(8192),
                        max_tokens: Some(1024),
                        input: vec!["text".into()],
                        reasoning: Some(false),
                    },
                ),
                (
                    "fast".into(),
                    ModelMetadata {
                        context_window: Some(16_384),
                        max_tokens: Some(2048),
                        input: vec!["text".into()],
                        reasoning: Some(false),
                    },
                ),
            ]),
            ..CatalogOptions::default()
        };
        for upstream_lists_aliases in [true, false] {
            let mut value = json!({"models": [{"slug": "deepseek-flash"}]});
            if upstream_lists_aliases {
                value["models"]
                    .as_array_mut()
                    .unwrap()
                    .extend([json!({"slug": "deepseek-chat"}), json!({"slug": "fast"})]);
            }
            // Also check a second pass after bundled cards have supplied
            // canonical `id` fields to entries identified by their `slug`.
            for _ in 0..2 {
                customize_catalog(&mut value, &options).unwrap();
                let entries = value["models"].as_array().unwrap();
                for (slug, context, output, input, reasoning) in [
                    (
                        "deepseek-flash",
                        65_536,
                        4096,
                        json!(["text", "image"]),
                        true,
                    ),
                    ("deepseek-chat", 8192, 1024, json!(["text"]), false),
                    ("fast", 16_384, 2048, json!(["text"]), false),
                ] {
                    let entry = entries.iter().find(|entry| entry["slug"] == slug).unwrap();
                    assert_eq!(entry["context_window"], context, "{slug}");
                    assert_eq!(entry["max_output_tokens"], output, "{slug}");
                    assert_eq!(entry["input_modalities"], input, "{slug}");
                    assert_eq!(entry["reasoning"], reasoning, "{slug}");
                }
            }
        }
    }

    #[test]
    fn per_model_metadata_follows_configured_aliases_to_bundled_aliases() {
        let options = CatalogOptions {
            aliases: BTreeMap::from([("fast".into(), "deepseek-chat".into())]),
            context_window: Some(8192),
            max_tokens: Some(1024),
            input: vec!["text".into()],
            reasoning: Some(false),
            metadata: BTreeMap::from([(
                "deepseek-flash".into(),
                ModelMetadata {
                    context_window: Some(65_536),
                    max_tokens: Some(4096),
                    input: vec!["text".into(), "image".into()],
                    reasoning: Some(true),
                },
            )]),
            ..CatalogOptions::default()
        };
        for (list, key) in [("data", "id"), ("models", "slug")] {
            for upstream_model in ["deepseek-flash", "deepseek-chat", "other"] {
                let mut value = json!({list: [{key: upstream_model}]});
                customize_catalog(&mut value, &options).unwrap();
                let alias = value[list]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry[key] == "fast")
                    .unwrap();
                assert_eq!(alias["context_window"], 65_536, "{list}: {upstream_model}");
                assert_eq!(alias["max_output_tokens"], 4096);
                assert_eq!(alias["input_modalities"], json!(["text", "image"]));
                assert_eq!(alias["reasoning"], true);
            }
        }
    }

    #[test]
    fn configured_limits_skip_openrouter_lookups() {
        let value = json!({"data": [{"id": "mythos-9", "owned_by": "acme"}]});
        assert_eq!(external_models(&value, &CatalogOptions::default()).len(), 1);
        for options in [
            CatalogOptions {
                metadata: BTreeMap::from([(
                    "mythos-9".into(),
                    ModelMetadata {
                        context_window: Some(1000),
                        max_tokens: Some(100),
                        ..ModelMetadata::default()
                    },
                )]),
                ..CatalogOptions::default()
            },
            CatalogOptions {
                context_window: Some(1000),
                max_tokens: Some(100),
                ..CatalogOptions::default()
            },
        ] {
            assert!(external_models(&value, &options).is_empty());
        }
    }

    #[test]
    fn customizes_catalog_with_aliases_and_model_metadata() {
        let mut value = json!({"data": [{"id": "upstream", "context_window": 1000}]});
        let options = CatalogOptions {
            allowed: Vec::new(),
            aliases: BTreeMap::from([
                ("fast".into(), "upstream".into()),
                ("orphan".into(), "missing".into()),
            ]),
            context_window: Some(2000),
            max_tokens: Some(64),
            input: vec!["text".into(), "image".into()],
            reasoning: Some(true),
            ..CatalogOptions::default()
        };
        customize_catalog(&mut value, &options).unwrap();

        let entries = value["data"].as_array().unwrap();
        let find = |id: &str| entries.iter().find(|entry| entry["id"] == id).unwrap();
        assert_eq!(find("upstream")["context_window"], 2000);
        assert_eq!(find("upstream")["max_output_tokens"], 64);
        assert_eq!(find("upstream")["reasoning"], true);
        let alias = find("fast");
        assert_eq!(alias["id"], "fast");
        assert!(alias.get("slug").is_none());
        assert_eq!(alias["context_window"], 2000);
        assert_eq!(alias["input_modalities"], json!(["text", "image"]));
        assert_eq!(find("orphan")["owned_by"], "llmapi");

        restrict_catalog(&mut value, &["fast".to_string()], &options.aliases);
        let ids: Vec<&str> = value["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        // `upstream` is not allowed; both configured aliases stay.
        assert_eq!(ids, ["fast", "orphan"]);

        // A configured alias stays in the catalog when the allow-list names
        // only the model it resolves to: generation accepts the alias either
        // way, so the catalog must advertise it.
        let mut value = json!({"data": [{"id": "upstream"}]});
        customize_catalog(&mut value, &options).unwrap();
        restrict_catalog(&mut value, &["upstream".to_string()], &options.aliases);
        let ids: Vec<&str> = value["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["upstream", "fast", "orphan"]);
    }

    #[test]
    fn restrict_catalog_drops_bundled_aliases_the_provider_does_not_accept() {
        // Bundled aliases are not configured aliases: `allows_model` rejects
        // them unless the allow-list names them.
        let mut value = json!({"data": [{"id": "deepseek-flash"}]});
        let options = CatalogOptions::default();
        customize_catalog(&mut value, &options).unwrap();
        restrict_catalog(
            &mut value,
            &["deepseek-flash".to_string()],
            &options.aliases,
        );
        let ids: Vec<&str> = value["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["deepseek-flash"]);
    }

    #[test]
    fn customizes_model_catalogs_for_codex_clients() {
        let mut value = json!({"models": [{"id": "upstream", "slug": "upstream"}]});
        let options = CatalogOptions {
            aliases: BTreeMap::from([("fast".into(), "upstream".into())]),
            reasoning: Some(false),
            ..CatalogOptions::default()
        };
        customize_catalog(&mut value, &options).unwrap();

        let codex = for_client(value, true).unwrap();
        let entries = codex["models"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        let alias = entries
            .iter()
            .find(|entry| entry["slug"] == "fast")
            .unwrap();
        assert!(alias.get("id").is_none());
        assert_eq!(alias["reasoning"], false);
    }

    #[test]
    fn codex_catalog_keeps_effort_for_aliases() {
        let mut value = json!({"data": [{
            "id": "deepseek-flash",
            "object": "model",
            "owned_by": "deepseek",
            "name": "DeepSeek-V4.1-Flash",
            "context_window": 1048576,
            "effort": {
                "supported_levels": ["low", "high", "max"],
                "default_level": "high"
            }
        }]});
        let options = CatalogOptions {
            aliases: BTreeMap::from([("fast".into(), "deepseek-flash".into())]),
            ..CatalogOptions::default()
        };
        customize_catalog(&mut value, &options).unwrap();

        let codex = for_client(value, true).unwrap();
        let alias = codex["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == "fast")
            .unwrap();
        assert_eq!(alias["default_reasoning_level"], "high");
        assert_eq!(alias["supported_reasoning_levels"][0]["effort"], "low");
        assert_eq!(alias["supported_reasoning_levels"][2]["effort"], "max");

        let api = for_client(codex, false).unwrap();
        let alias = api["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == "fast")
            .unwrap();
        assert_eq!(
            alias["effort"],
            json!({"supported_levels": ["low", "high", "max"], "default_level": "high"})
        );
    }

    #[test]
    fn detects_codex_query_or_user_agent() {
        let mut headers = HeaderMap::new();
        assert!(!is_codex_client(&headers, None));
        assert!(!is_codex_client(&headers, Some("not_client_version=1.0")));
        assert!(is_codex_client(
            &headers,
            Some("limit=1&client_version=1.0")
        ));
        headers.insert(header::USER_AGENT, "Codex_CLI_RS/1.0".parse().unwrap());
        assert!(is_codex_client(&headers, None));
    }

    #[test]
    fn converts_catalogs_and_preserves_native_metadata() {
        let data = json!({"object": "list", "data": [{"id": "gpt-6-sol", "created": 1790035200, "owned_by": "openai", "context_window": 272000, "reasoning_effort": "high"}]});
        let codex = for_client(data.clone(), true).unwrap();
        assert_eq!(codex["models"][0]["slug"], "gpt-6-sol");
        assert_eq!(codex["models"][0]["context_window"], 272000);
        assert_eq!(codex["models"][0]["shell_type"], "unified_exec");
        assert_eq!(codex["models"][0]["truncation_policy"]["limit"], 10000);
        assert_eq!(for_client(data.clone(), false).unwrap(), data);

        let api = for_client(codex.clone(), false).unwrap();
        assert_eq!(api["data"][0]["id"], "gpt-6-sol");
        assert_eq!(api["data"][0]["created"], 1790035200);
        assert_eq!(api["data"][0]["owned_by"], "openai");
        // Converting back keeps the model card instead of dropping it.
        assert_eq!(api["data"][0]["context_window"], 272000);
        assert_eq!(
            api["data"][0]["effort"]["supported_levels"],
            json!(["high"])
        );
        assert_eq!(api["data"][0]["effort"]["default_level"], "high");
        assert!(api["data"][0].get("reasoning_effort").is_none());
        assert_eq!(for_client(codex.clone(), true).unwrap(), codex);
        let both = json!({"models": [], "data": []});
        assert_eq!(
            for_client(both.clone(), true).unwrap(),
            json!({"models": []})
        );
        assert_eq!(for_client(both, false).unwrap(), json!({"data": []}));
        assert_eq!(
            for_client(json!({"data": []}), true).unwrap(),
            json!({"models": []})
        );
        assert_eq!(
            for_client(json!({"models": []}), false).unwrap(),
            json!({"object": "list", "data": []})
        );
    }

    #[test]
    fn emits_deepseek_model_card_fields_for_any_catalog_entry() {
        let codex = json!({"models": [{
            "slug": "fast",
            "display_name": "Fast",
            "context_window": 1048576,
            "max_output_tokens": 393216,
            "input_modalities": ["text", "image"],
            "output_modalities": ["text"],
            "api_capabilities": {
                "anthropic_messages": {
                    "system_prompt_update": "in-history",
                    "tool_update": "addition-only"
                }
            },
            "default_reasoning_level": "high",
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Low"},
                {"effort": "high", "description": "High"}
            ]
        }]});
        let api = for_client(codex, false).unwrap();
        let model = &api["data"][0];
        assert_eq!(model["name"], "Fast");
        assert_eq!(
            model["effort"],
            json!({"supported_levels": ["low", "high"], "default_level": "high"})
        );
        assert_eq!(model["output_modalities"], json!(["text"]));
        assert_eq!(
            model["api_capabilities"]["anthropic_messages"]["tool_update"],
            "addition-only"
        );
        assert!(model.get("reasoning_effort").is_none());
    }

    #[test]
    fn fills_missing_model_metadata_from_bundled_defaults() {
        let mut value = json!({"data": [{
            "id": "deepseek-flash",
            "object": "model",
            "owned_by": "deepseek",
            "name": "Upstream Name",
            "context_window": 500
        }]});
        assert!(customize_catalog(&mut value, &CatalogOptions::default()).unwrap());

        let entry = &value["data"][0];
        // Upstream values win; only the gaps are filled from the bundled card.
        assert_eq!(entry["name"], "Upstream Name");
        assert_eq!(entry["context_window"], 500);
        assert_eq!(entry["max_output_tokens"], 393216);
        assert_eq!(entry["input_modalities"], json!(["text", "image"]));
        assert_eq!(entry["output_modalities"], json!(["text"]));
        assert_eq!(
            entry["effort"],
            json!({"supported_levels": ["low", "high", "max"], "default_level": "high"})
        );
        assert_eq!(
            entry["api_capabilities"]["anthropic_messages"]["tool_update"],
            "addition-only"
        );
    }

    #[test]
    fn bundled_tencent_defaults_fill_model_cards() {
        let mut value = json!({
            "data": [{"id": "tencent/hy4"}, {"id": "tencent/hy4-flash"}]
        });
        assert!(customize_catalog(&mut value, &CatalogOptions::default()).unwrap());
        for (entry, name) in [
            (&value["data"][0], "Tencent Hy4"),
            (&value["data"][1], "Tencent Hy4 Flash"),
        ] {
            assert_eq!(entry["name"], name);
            assert_eq!(entry["owned_by"], "tencent");
            assert_eq!(entry["context_window"], 1048576);
            assert_eq!(entry["max_output_tokens"], 65536);
            assert_eq!(entry["input_modalities"], json!(["text", "image"]));
            assert_eq!(entry["output_modalities"], json!(["text"]));
            assert_eq!(entry["reasoning"], true);
        }
    }

    #[test]
    fn bundled_openai_defaults_fill_model_cards() {
        let options = |provider: &str| CatalogOptions {
            provider: Some(provider.into()),
            ..CatalogOptions::default()
        };

        let mut api = json!({"data": [{"id": "gpt-6.2-sol"}, {"id": "gpt-6.1-terra"}]});
        assert!(customize_catalog(&mut api, &options("openai")).unwrap());
        let sol = &api["data"][0];
        assert_eq!(sol["name"], "GPT-6.2 Sol");
        assert_eq!(sol["owned_by"], "openai");
        assert_eq!(sol["context_window"], 1050000);
        assert_eq!(sol["max_input_tokens"], 922000);
        assert_eq!(sol["max_output_tokens"], 128000);
        assert_eq!(sol["input_modalities"], json!(["text", "image"]));
        assert_eq!(sol["output_modalities"], json!(["text"]));
        assert_eq!(sol["reasoning"], true);
        assert_eq!(
            sol["effort"]["supported_levels"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(api["data"][1]["context_window"], 1050000);

        let mut codex = json!({"data": [{"id": "gpt-6.2-sol"}, {"id": "gpt-6.2-astra"}]});
        assert!(customize_catalog(&mut codex, &options("openai-codex")).unwrap());
        let sol = &codex["data"][0];
        assert_eq!(sol["owned_by"], "openai-codex");
        assert_eq!(sol["context_window"], 500000);
        assert_eq!(sol["max_output_tokens"], 128000);
        assert!(sol.get("max_input_tokens").is_none());
        assert_eq!(codex["data"][1]["context_window"], 272000);
        assert_eq!(
            codex["data"][1]["effort"]["supported_levels"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
    }

    #[test]
    fn finds_models_without_bundled_cards() {
        let value = json!({
            "data": [
                {"id": "deepseek-flash"},
                {"id": "mythos-9", "owned_by": "acme"},
                {"id": "openai/gpt-5", "owned_by": "openai"},
                {"id": "complete", "owned_by": "acme", "context_window": 1, "max_output_tokens": 2},
                {"id": "orphan"}
            ]
        });
        let models = external_models(&value, &CatalogOptions::default());
        let found: Vec<_> = models
            .iter()
            .map(|model| {
                (
                    model.id.as_str(),
                    model.author.as_str(),
                    model.slug.as_str(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("mythos-9", "acme", "mythos-9"),
                ("openai/gpt-5", "openai", "gpt-5")
            ]
        );
    }

    #[test]
    fn merges_openrouter_metadata_without_overwriting_upstream() {
        let mut value = json!({
            "data": [
                {"id": "mythos-9", "owned_by": "acme", "context_window": 42},
                {"id": "other", "owned_by": "acme"}
            ]
        });
        let models = external_models(&value, &CatalogOptions::default());
        let cards = [
            Some(json!({
                "name": "Mythos 9",
                "context_window": 1000,
                "max_output_tokens": 10,
                "input_modalities": ["text"]
            })),
            Some(json!({"max_output_tokens": 20})),
        ];
        assert!(apply_external_metadata(&mut value, &models, &cards));
        assert_eq!(value["data"][0]["name"], "Mythos 9");
        assert_eq!(value["data"][0]["context_window"], 42);
        assert_eq!(value["data"][0]["max_output_tokens"], 10);
        assert_eq!(value["data"][1]["max_output_tokens"], 20);
    }

    #[test]
    fn openrouter_authors_drop_provider_suffixes() {
        assert_eq!(openrouter_author("openai-codex"), Some("openai"));
        assert_eq!(openrouter_author("deepseek"), Some("deepseek"));
        assert_eq!(openrouter_author("llmapi"), None);
        assert_eq!(openrouter_author(""), None);
    }

    #[test]
    fn bundled_defaults_resolve_aliases_without_emitting_them() {
        let mut value = json!({"data": [{"id": "deepseek-chat"}]});
        assert!(customize_catalog(&mut value, &CatalogOptions::default()).unwrap());

        let entry = &value["data"][0];
        assert_eq!(entry["id"], "deepseek-chat");
        assert_eq!(entry["name"], "DeepSeek Chat");
        assert_eq!(entry["max_output_tokens"], 393216);
        assert_eq!(
            entry["effort"],
            json!({"supported_levels": ["low", "high", "max"], "default_level": "high"})
        );
        assert!(entry.get("alias").is_none());
    }

    #[test]
    fn bundled_aliases_are_exposed_with_their_display_names() {
        let mut value = json!({"data": [{"id": "deepseek-flash"}]});
        assert!(customize_catalog(&mut value, &CatalogOptions::default()).unwrap());

        let entries = value["data"].as_array().unwrap();
        let alias = entries
            .iter()
            .find(|entry| entry["id"] == "deepseek-flash-cyber")
            .unwrap();
        assert_eq!(alias["name"], "Deepseek Flash Cyber");
        assert_eq!(alias["context_window"], 1048576);
        assert_eq!(alias["max_output_tokens"], 393216);
        assert_eq!(
            alias["effort"],
            json!({"supported_levels": ["low", "high", "max"], "default_level": "high"})
        );
        assert!(alias.get("alias").is_none());
        assert!(
            entries
                .iter()
                .any(|entry| entry["id"] == "deepseek-chat" && entry["name"] == "DeepSeek Chat")
        );
    }

    #[test]
    fn bundled_aliases_are_not_exposed_without_their_target() {
        let mut value = json!({"data": [{"id": "gpt-6-sol"}]});
        assert!(!customize_catalog(&mut value, &CatalogOptions::default()).unwrap());
        assert_eq!(value["data"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn bundled_aliases_are_exposed_to_codex_clients() {
        let mut value = json!({"models": [{"slug": "deepseek-flash"}]});
        assert!(customize_catalog(&mut value, &CatalogOptions::default()).unwrap());

        let alias = value["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["slug"] == "deepseek-flash-cyber")
            .unwrap();
        assert_eq!(alias["display_name"], "Deepseek Flash Cyber");
        assert_eq!(alias["name"], "Deepseek Flash Cyber");
    }

    #[test]
    fn bundled_defaults_follow_aliases_and_provider_overrides_win() {
        let mut value = json!({"data": [{"id": "deepseek-v4-pro"}]});
        let options = CatalogOptions {
            aliases: BTreeMap::from([("fast".into(), "deepseek-v4-pro".into())]),
            context_window: Some(64000),
            max_tokens: Some(8192),
            input: vec!["image".into()],
            reasoning: Some(true),
            ..CatalogOptions::default()
        };
        customize_catalog(&mut value, &options).unwrap();

        let entries = value["data"].as_array().unwrap();
        let alias = entries.iter().find(|entry| entry["id"] == "fast").unwrap();
        assert_eq!(alias["name"], "DeepSeek-V4-Pro");
        assert_eq!(alias["context_window"], 64000);
        assert_eq!(alias["max_output_tokens"], 8192);
        assert_eq!(alias["input_modalities"], json!(["image"]));
        assert_eq!(alias["reasoning"], true);
        assert_eq!(
            alias["effort"],
            json!({"supported_levels": ["low", "high", "max"], "default_level": "high"})
        );
        assert_eq!(
            alias["api_capabilities"]["anthropic_messages"]["system_prompt_update"],
            "leading-only"
        );
    }

    #[test]
    fn leaves_models_without_bundled_defaults_untouched() {
        let original =
            json!({"data": [{"id": "gpt-6-sol", "object": "model", "owned_by": "openai"}]});
        let mut value = original.clone();
        assert!(!customize_catalog(&mut value, &CatalogOptions::default()).unwrap());
        assert_eq!(value, original);
    }

    #[test]
    fn bundled_defaults_apply_when_converting_codex_catalogs() {
        let codex =
            json!({"models": [{"slug": "deepseek-flash", "display_name": "DeepSeek-Flash"}]});
        let api = for_client(codex, false).unwrap();
        let entry = &api["data"][0];
        assert_eq!(entry["name"], "DeepSeek-Flash");
        assert_eq!(entry["max_output_tokens"], 393216);
        assert_eq!(
            entry["effort"],
            json!({"supported_levels": ["low", "high", "max"], "default_level": "high"})
        );
        assert_eq!(
            entry["api_capabilities"]["anthropic_messages"]["tool_update"],
            "addition-only"
        );
    }

    #[test]
    fn skips_invalid_upstream_catalog_entries() {
        // A missing catalog is still a hard error.
        assert!(for_client(json!({"error": "missing"}), true).is_err());

        let codex = for_client(json!({"data": [{}, {"id": "ok"}]}), true).unwrap();
        assert_eq!(codex["models"].as_array().unwrap().len(), 1);
        assert_eq!(codex["models"][0]["slug"], "ok");

        let api = for_client(json!({"models": [{}, {"slug": "ok"}]}), false).unwrap();
        assert_eq!(api["data"].as_array().unwrap().len(), 1);
        assert_eq!(api["data"][0]["id"], "ok");
    }

    #[test]
    fn metadata_only_configuration_marks_the_catalog_changed() {
        let options = CatalogOptions {
            context_window: Some(2000),
            max_tokens: Some(64),
            ..CatalogOptions::default()
        };
        let mut value = json!({"object": "list", "data": [{"id": "m", "context_window": 1000}]});
        assert!(customize_catalog(&mut value, &options).unwrap());
        assert_eq!(value["data"][0]["context_window"], 2000);
        assert_eq!(value["data"][0]["max_output_tokens"], 64);

        // Applying the same overrides again is a no-op.
        assert!(!customize_catalog(&mut value, &options).unwrap());
    }

    #[test]
    fn adapts_deepseek_model_metadata_in_both_directions() {
        let data = json!({"object": "list", "data": [
            {
                "id": "deepseek-flash", "object": "model", "owned_by": "deepseek",
                "name": "DeepSeek-V4.1-Flash", "context_window": 1048576,
                "max_output_tokens": 393216, "input_modalities": ["text", "image"],
                "output_modalities": ["text"],
                "effort": {"supported_levels": ["low", "high", "max"], "default_level": "high"},
                "api_capabilities": {"anthropic_messages": {"system_prompt_update": "in-history"}}
            },
            {
                "id": "deepseek-v4-pro", "object": "model", "owned_by": "deepseek",
                "name": "DeepSeek-V4-Pro", "context_window": 1048576,
                "max_output_tokens": 393216, "input_modalities": ["text"],
                "output_modalities": ["text"],
                "effort": {"supported_levels": ["low", "high", "max"], "default_level": "high"},
                "api_capabilities": {"anthropic_messages": {"system_prompt_update": "leading-only"}}
            }
        ]});
        let codex = for_client(data.clone(), true).unwrap();
        for (model, expected_name, expected_priority) in codex["models"]
            .as_array()
            .unwrap()
            .iter()
            .zip([("DeepSeek-V4.1-Flash", 1), ("DeepSeek-V4-Pro", 2)])
            .map(|(model, (name, priority))| (model, name, priority))
        {
            assert_eq!(model["display_name"], expected_name);
            assert_eq!(model["default_reasoning_level"], "high");
            assert_eq!(model["supported_reasoning_levels"][0]["effort"], "low");
            assert_eq!(model["supported_reasoning_levels"][2]["effort"], "max");
            assert_eq!(model["shell_type"], "shell_command");
            assert_eq!(model["max_context_window"], 1048576);
            assert_eq!(model["max_output_tokens"], 393216);
            assert_eq!(model["priority"], expected_priority);
            assert_eq!(model["support_verbosity"], true);
            assert_eq!(model["multi_agent_version"], "v2");
            assert!(!model["base_instructions"].as_str().unwrap().is_empty());
            assert_eq!(
                model["base_instructions"],
                model["model_messages"]["instructions_template"]
            );
        }
        assert_eq!(
            codex["models"][0]["input_modalities"],
            json!(["text", "image"])
        );
        assert_eq!(codex["models"][1]["input_modalities"], json!(["text"]));
        assert_eq!(for_client(codex, false).unwrap()["data"], data["data"]);
    }

    #[test]
    fn preserves_existing_deepseek_codex_fields_and_rejects_bad_effort() {
        let model = json!({
            "id": "deepseek-flash", "name": "From API",
            "display_name": "From Catalog", "shell_type": "disabled",
            "priority": 99, "model_messages": {"tools": null},
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [{"effort": "medium", "description": "Existing"}],
            "effort": {"default_level": "high", "supported_levels": ["low"]}
        });
        let converted = for_client(json!({"data": [model]}), true).unwrap();
        let result = &converted["models"][0];
        assert_eq!(result["display_name"], "From Catalog");
        assert_eq!(result["shell_type"], "disabled");
        assert_eq!(result["default_reasoning_level"], "medium");
        assert_eq!(result["supported_reasoning_levels"][0]["effort"], "medium");
        assert_eq!(result["priority"], 99);
        assert!(result["model_messages"].get("tools").is_some());
        assert_eq!(
            result["model_messages"]["instructions_template"],
            result["base_instructions"]
        );
        let custom = for_client(
            json!({"data": [{"id": "deepseek-flash", "base_instructions": "Custom instructions"}]}),
            true,
        )
        .unwrap();
        assert_eq!(
            custom["models"][0]["model_messages"]["instructions_template"],
            "Custom instructions"
        );
        assert!(
            for_client(
                json!({"data": [{"id": "deepseek-x", "effort": {"supported_levels": "low"}}]}),
                true
            )
            .unwrap()["models"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            for_client(json!({"data": [{"id": "other", "name": "Other"}]}), true).unwrap()["models"]
                [0]["display_name"],
            "Other"
        );
        let unknown = for_client(json!({"data": [{"id": "deepseek-new"}]}), true).unwrap();
        assert_eq!(unknown["models"][0]["priority"], 0);
        assert_eq!(unknown["models"][0]["base_instructions"], "");
    }
}
