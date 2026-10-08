//! LiteLLM `config.yaml` generation from Token Guard's provider state.
//!
//! This module is pure: no I/O and no keychain access. API keys never appear
//! in the generated file — each deployment references its key as
//! `os.environ/<VAR>` (see [`provider_key_env`]) and the supervisor injects
//! the real values from the OS keychain into the engine process environment.
//!
//! The generated file is a build artifact: Token Guard owns the engine's
//! configuration end to end, so users never edit YAML. Two providers that
//! expose the same local model name intentionally produce duplicate
//! `model_name` entries, which LiteLLM's router treats as a load-balancing /
//! fallback group.

use crate::config::{Provider, ProviderFormat};
use serde_yaml::{Mapping, Value};

/// Tunables for config generation.
#[derive(Debug, Clone)]
pub struct GenOptions {
    /// Port the LiteLLM engine listens on.
    pub port: u16,
    /// Environment variable that will hold the engine master key.
    pub master_key_env: String,
    /// Router retries per request.
    pub num_retries: u32,
    /// Upstream request timeout in seconds.
    pub request_timeout_secs: u64,
}

impl Default for GenOptions {
    fn default() -> Self {
        Self {
            port: crate::engine::ENGINE_DEFAULT_PORT,
            master_key_env: crate::engine::MASTER_KEY_ENV.to_string(),
            num_retries: 2,
            request_timeout_secs: 600,
        }
    }
}

/// Deterministic environment-variable name holding a provider's API key
/// inside the engine process, e.g. `"openai"` → `TG_ENGINE_KEY_OPENAI`.
pub fn provider_key_env(provider_name: &str) -> String {
    let slug: String = provider_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("TG_ENGINE_KEY_{slug}")
}

/// LiteLLM provider prefix for a Token Guard provider format. The Responses
/// API is served through the OpenAI-compatible family.
fn litellm_prefix(format: ProviderFormat) -> &'static str {
    match format {
        ProviderFormat::OpenAI | ProviderFormat::Responses => "openai",
        ProviderFormat::Anthropic => "anthropic",
        ProviderFormat::Google => "gemini",
    }
}

/// Default upstream endpoint per format. `api_base` is omitted from the
/// generated deployment when the provider uses this default, so LiteLLM can
/// evolve its own defaults.
fn default_base_url(format: ProviderFormat) -> Option<&'static str> {
    match format {
        ProviderFormat::OpenAI | ProviderFormat::Responses => Some("https://api.openai.com/v1"),
        ProviderFormat::Anthropic => Some("https://api.anthropic.com"),
        ProviderFormat::Google => Some("https://generativelanguage.googleapis.com"),
    }
}

/// Generate a complete LiteLLM `config.yaml` for the given providers.
///
/// Providers with no model mappings are skipped (they would expose nothing).
pub fn generate_config(providers: &[Provider], opts: &GenOptions) -> String {
    let model_list: Vec<Value> = providers
        .iter()
        .filter(|p| !p.models.is_empty())
        .flat_map(|p| {
            let prefix = litellm_prefix(p.format);
            let needs_api_base = default_base_url(p.format).is_none_or(|d| p.base_url != d);
            p.models.iter().map(move |m| {
                let mut params = Mapping::new();
                params.insert(
                    Value::String("model".into()),
                    Value::String(format!("{prefix}/{}", m.remote)),
                );
                params.insert(
                    Value::String("api_key".into()),
                    Value::String(format!("os.environ/{}", provider_key_env(&p.name))),
                );
                if needs_api_base && !p.base_url.is_empty() {
                    params.insert(
                        Value::String("api_base".into()),
                        Value::String(p.base_url.clone()),
                    );
                }
                let mut entry = Mapping::new();
                entry.insert(
                    Value::String("model_name".into()),
                    Value::String(m.local.clone()),
                );
                entry.insert(
                    Value::String("litellm_params".into()),
                    Value::Mapping(params),
                );
                Value::Mapping(entry)
            })
        })
        .collect();

    let mut litellm_settings = Mapping::new();
    litellm_settings.insert(Value::String("drop_params".into()), Value::Bool(true));
    litellm_settings.insert(
        Value::String("num_retries".into()),
        Value::Number(opts.num_retries.into()),
    );
    litellm_settings.insert(
        Value::String("request_timeout".into()),
        Value::Number(opts.request_timeout_secs.into()),
    );

    let mut general_settings = Mapping::new();
    general_settings.insert(
        Value::String("master_key".into()),
        Value::String(format!("os.environ/{}", opts.master_key_env)),
    );

    let mut root = Mapping::new();
    root.insert(
        Value::String("model_list".into()),
        Value::Sequence(model_list),
    );
    root.insert(
        Value::String("litellm_settings".into()),
        Value::Mapping(litellm_settings),
    );
    root.insert(
        Value::String("general_settings".into()),
        Value::Mapping(general_settings),
    );

    serde_yaml::to_string(&Value::Mapping(root)).unwrap_or_else(|e| {
        // serde_yaml only fails on values it cannot represent (none of ours
        // can); keep the engine from receiving a partial file regardless.
        tracing::error!("engine config serialization failed: {e}");
        String::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AuthScheme, ModelMapping};
    use crate::cost::PricingProfile;

    fn provider(
        name: &str,
        format: ProviderFormat,
        base_url: &str,
        models: &[(&str, &str)],
    ) -> Provider {
        Provider {
            id: 1,
            name: name.to_string(),
            base_url: base_url.to_string(),
            format,
            auth: AuthScheme::Bearer,
            models: models
                .iter()
                .map(|(local, remote)| ModelMapping {
                    local: (*local).to_string(),
                    remote: (*remote).to_string(),
                    pricing: PricingProfile::default(),
                })
                .collect(),
            is_default: false,
            fallback_provider_id: None,
            extra_headers: Vec::new(),
        }
    }

    #[test]
    fn env_names_are_deterministic_and_sanitized() {
        assert_eq!(provider_key_env("openai"), "TG_ENGINE_KEY_OPENAI");
        assert_eq!(
            provider_key_env("My Provider #1"),
            "TG_ENGINE_KEY_MY_PROVIDER__1"
        );
    }

    #[test]
    fn keys_are_referenced_not_embedded() {
        let p = provider(
            "openai",
            ProviderFormat::OpenAI,
            "https://api.openai.com/v1",
            &[("gpt-x", "gpt-x")],
        );
        let yaml = generate_config(&[p], &GenOptions::default());
        assert!(yaml.contains("os.environ/TG_ENGINE_KEY_OPENAI"));
        assert!(
            !yaml.contains("sk-"),
            "no key material may appear in config"
        );
    }

    #[test]
    fn formats_map_to_litellm_prefixes() {
        let ps = [
            provider(
                "anthropic",
                ProviderFormat::Anthropic,
                "https://api.anthropic.com",
                &[("claude", "claude-sonnet-4")],
            ),
            provider(
                "gemini",
                ProviderFormat::Google,
                "https://generativelanguage.googleapis.com",
                &[("gemini", "gemini-2.0-flash")],
            ),
        ];
        let yaml = generate_config(&ps, &GenOptions::default());
        assert!(yaml.contains("model: anthropic/claude-sonnet-4"));
        assert!(yaml.contains("model: gemini/gemini-2.0-flash"));
        // Default endpoints: no api_base needed.
        assert!(!yaml.contains("api_base"));
    }

    #[test]
    fn custom_base_url_becomes_api_base() {
        let p = provider(
            "local-llm",
            ProviderFormat::OpenAI,
            "http://192.168.1.20:11434/v1",
            &[("llama", "llama3")],
        );
        let yaml = generate_config(&[p], &GenOptions::default());
        assert!(yaml.contains("api_base: http://192.168.1.20:11434/v1"));
        assert!(yaml.contains("model: openai/llama3"));
    }

    #[test]
    fn same_local_name_across_providers_groups_in_router() {
        let ps = [
            provider(
                "a",
                ProviderFormat::OpenAI,
                "https://api.openai.com/v1",
                &[("gpt-x", "gpt-x")],
            ),
            provider(
                "b",
                ProviderFormat::OpenAI,
                "https://b.example/v1",
                &[("gpt-x", "gpt-x")],
            ),
        ];
        let yaml = generate_config(&[ps[0].clone(), ps[1].clone()], &GenOptions::default());
        assert_eq!(yaml.matches("model_name: gpt-x").count(), 2);
    }

    #[test]
    fn output_parses_and_has_expected_sections() {
        let p = provider(
            "openai",
            ProviderFormat::OpenAI,
            "https://api.openai.com/v1",
            &[("gpt-x", "gpt-x")],
        );
        let yaml = generate_config(&[p], &GenOptions::default());
        let parsed: Value = serde_yaml::from_str(&yaml).expect("generated config must parse");
        let root = parsed.as_mapping().expect("root mapping");
        let list = root
            .get(Value::String("model_list".into()))
            .expect("model_list");
        assert_eq!(list.as_sequence().map(|s| s.len()), Some(1));
        let general = root
            .get(Value::String("general_settings".into()))
            .expect("general_settings");
        assert!(general
            .get("master_key")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.starts_with("os.environ/")));
    }

    #[test]
    fn providers_without_models_are_skipped() {
        let p = provider(
            "empty",
            ProviderFormat::OpenAI,
            "https://api.openai.com/v1",
            &[],
        );
        let yaml = generate_config(&[p], &GenOptions::default());
        assert_eq!(yaml.matches("model_name:").count(), 0);
    }
}
