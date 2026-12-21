//! OpenAI-兼容 providers differ in a handful of details. Rather than branching on
//! `if provider == "..."`, the differences live in this table: defaults are derived
//! from the base URL, and the config only writes the exceptions.

use serde::{Deserialize, Serialize};

/// Resolved provider capabilities. Build with [`Compat::from_base_url`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compat {
    /// The official DeepSeek Responses endpoint has its own effort and cache defaults.
    pub deepseek_responses: bool,
    /// The official DeepSeek Messages endpoint uses explicit `thinking.type` and `output_config.effort`.
    pub deepseek_messages: bool,
    /// `strict` on a Responses function definition: the endpoint rejects an unknown key, so
    /// this is sent only where the host accepts it.
    pub supports_strict_mode: bool,
    /// Send `x-session-affinity` so a session sticks to one backend (better cache hits).
    pub send_session_affinity: bool,
    /// Server keeps prompt caches longer than the default; enables the 1h/24h hints.
    pub supports_long_cache: bool,
}

impl Default for Compat {
    fn default() -> Self {
        Compat {
            deepseek_responses: false,
            deepseek_messages: false,
            supports_strict_mode: false,
            send_session_affinity: true,
            supports_long_cache: false,
        }
    }
}

impl Compat {
    pub fn from_base_url(base_url: &str, api: crate::llm::Api) -> Self {
        let mut compat = Compat::default();
        let url = reqwest::Url::parse(base_url).ok();
        let host = url
            .as_ref()
            .and_then(|url| url.host_str())
            .unwrap_or_default();
        compat.deepseek_responses =
            api == crate::llm::Api::OpenAiResponses && host == "api.deepseek.com";
        compat.deepseek_messages =
            api == crate::llm::Api::AnthropicMessages && host == "api.deepseek.com";
        if api == crate::llm::Api::OpenAiResponses && host == "api.openai.com" {
            compat.supports_strict_mode = true;
            compat.supports_long_cache = true;
        }
        if matches!(host, "openrouter.ai" | "localhost" | "127.0.0.1" | "[::1]") {
            compat.send_session_affinity = false;
        }
        compat
    }

    /// Layer a config-supplied patch on top. Only the fields the user wrote change.
    pub fn apply(&mut self, patch: &CompatPatch) {
        if let Some(value) = patch.supports_strict_mode {
            self.supports_strict_mode = value;
        }
        if let Some(value) = patch.send_session_affinity {
            self.send_session_affinity = value;
        }
        if let Some(value) = patch.supports_long_cache {
            self.supports_long_cache = value;
        }
    }
}

/// The same switches, all optional, as they appear in `config.json`.
///
/// A key this struct does not name is rejected by `config.rs`, which lists the fields it
/// understands: an unrecognised `compat` entry is a typo the user should hear about, not a
/// setting that silently does nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CompatPatch {
    pub supports_strict_mode: Option<bool>,
    pub send_session_affinity: Option<bool>,
    pub supports_long_cache: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Api;

    #[test]
    fn capabilities_follow_exact_hosts_not_substrings_or_url_credentials() {
        for url in [
            "https://notapi.openai.com/v1",
            "https://api.openai.com.example/v1",
            "https://api.openai.com@proxy.test/v1",
            "https://notapi.deepseek.com/v1",
            "https://api.deepseek.com.example/v1",
            "https://api.deepseek.com@proxy.test/v1",
        ] {
            let compat = Compat::from_base_url(url, Api::OpenAiResponses);
            assert!(
                !compat.supports_strict_mode
                    && !compat.supports_long_cache
                    && !compat.deepseek_responses
                    && !compat.deepseek_messages
            );
            let msg = Compat::from_base_url(url, Api::AnthropicMessages);
            assert!(!msg.deepseek_responses && !msg.deepseek_messages);
        }
        assert!(
            Compat::from_base_url("https://api.openai.com:443/v1", Api::OpenAiResponses)
                .supports_strict_mode
        );
        let ds_resp = Compat::from_base_url("https://api.deepseek.com", Api::OpenAiResponses);
        assert!(ds_resp.deepseek_responses && !ds_resp.deepseek_messages);
        let ds_msg =
            Compat::from_base_url("https://api.deepseek.com/anthropic", Api::AnthropicMessages);
        assert!(ds_msg.deepseek_messages && !ds_msg.deepseek_responses);
    }

    #[test]
    fn a_local_gateway_keeps_the_permissive_defaults() {
        // A local runner is not a load balancer, so pinning a session to one backend would
        // be meaningless; everything else stays at the permissive default.
        let compat = Compat::from_base_url("http://127.0.0.1:8000/v1", Api::OpenAiResponses);
        assert!(!compat.send_session_affinity);
        assert!(!compat.supports_strict_mode);
        assert!(!compat.supports_long_cache);
    }

    #[test]
    fn config_patch_overrides_only_what_it_names() {
        let mut compat = Compat::from_base_url("https://api.openai.com/v1", Api::OpenAiResponses);
        assert!(compat.supports_strict_mode);
        let patch: CompatPatch = serde_json::from_str(r#"{"supports_strict_mode":true}"#).unwrap();
        compat.apply(&patch);
        assert!(compat.supports_strict_mode);
        // Untouched fields keep their detected values.
        assert!(compat.send_session_affinity);
    }
}
