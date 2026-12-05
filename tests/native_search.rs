//! Native search travels with the model request and never enters the local tool executor.

use mpi::config::{ModelConfig, Provider};
use mpi::llm::{Api, Message, Request, anthropic, client::summary_request_body, responses};

#[test]
fn search_uses_the_protocol_on_official_and_gateway_endpoints() {
    let messages = [Message::user_text("查询最新文档")];
    let local_tools = mpi::tools::specs();
    assert!(local_tools.iter().all(|tool| tool.name != "web_search"));
    for api in Api::ALL {
        for base_url in [api.default_base_url(), "https://gateway.example/v1"] {
            let provider = Provider {
                name: "test".into(),
                api: api.name().into(),
                base_url: base_url.into(),
                ..Default::default()
            };
            for tools in [&[][..], local_tools.as_slice()] {
                for search in [false, true] {
                    let model = ModelConfig {
                        id: "model".into(),
                        search,
                        ..Default::default()
                    };
                    let req = Request {
                        provider: &provider,
                        model: &model,
                        messages: &messages,
                        tools,
                        level: "high",
                        session_id: "session",
                        cache_hints: true,
                    };
                    let normal = match api {
                        Api::AnthropicMessages => {
                            serde_json::to_value(anthropic::build_request(&req)).unwrap()
                        }
                        Api::OpenAiResponses => {
                            serde_json::to_value(responses::build_request(&req, true)).unwrap()
                        }
                    };
                    let declared = normal["tools"].as_array().cloned().unwrap_or_default();
                    assert_eq!(declared.len(), tools.len() + usize::from(search));
                    for (declared, local) in declared.iter().zip(tools) {
                        assert_eq!(declared["name"], local.name);
                    }
                    if search {
                        let native = match api {
                            Api::AnthropicMessages => serde_json::json!({
                                "type":"web_search_20250305", "name":"web_search", "max_uses":5
                            }),
                            Api::OpenAiResponses => serde_json::json!({"type":"web_search"}),
                        };
                        assert_eq!(declared.last().unwrap(), &native);
                    }
                    if api == Api::OpenAiResponses {
                        assert_eq!(normal.get("tool_choice").is_some(), !declared.is_empty());
                    }
                    let summary =
                        serde_json::to_value(summary_request_body(&req).unwrap()).unwrap();
                    assert_eq!(summary["tools"], normal["tools"]);
                    assert_eq!(summary["stream"], false);
                    if !declared.is_empty() {
                        assert_eq!(
                            summary["tool_choice"],
                            match api {
                                Api::AnthropicMessages => serde_json::json!({"type":"none"}),
                                Api::OpenAiResponses => serde_json::json!("none"),
                            }
                        );
                    }
                }
            }
        }
    }
}
