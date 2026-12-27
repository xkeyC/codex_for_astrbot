//! AstrBot: warming a chat provider's prefix cache sends exactly what the
//! next turn starts with, and leaves no trace in the thread.

use anyhow::Result;
use codex_config::model_provider_options::ModelProviderOptions;
use codex_config::model_provider_options::ProviderWire;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_up_is_the_next_turn_without_its_input() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let thinking = json!({"id": "c", "choices": [{"index": 0,
        "delta": {"role": "assistant", "reasoning_content": "Thinking."}}]});
    let answer = json!({"id": "c", "choices": [{"index": 0,
        "delta": {"content": "answer"}, "finish_reason": "stop"}]});
    // A thinking model's one token is reasoning.
    let cut_off =
        json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]});
    let usage = json!({"id": "c", "choices": [], "usage": {"prompt_tokens": 1200,
        "completion_tokens": 1, "total_tokens": 1201,
        "prompt_tokens_details": {"cached_tokens": 1024}}});
    let reply = |chunks: [&Value; 3]| {
        let body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_raw(format!("{body}data: [DONE]\n\n"), "text/event-stream")
    };
    Mock::given(method("POST"))
        .and(path_regex(".*/chat/completions$"))
        .and(body_partial_json(json!({"max_tokens": 1})))
        .respond_with(reply([&thinking, &cut_off, &usage]))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(".*/chat/completions$"))
        .respond_with(reply([&thinking, &answer, &usage]))
        .mount(&server)
        .await;
    let test = test_codex()
        .with_config(|config| {
            let provider = config.model_provider.clone();
            config.model_provider_id = "local".to_string();
            config.model_providers.insert("local".to_string(), provider);
            config.model_provider_options.insert(
                "local".to_string(),
                ModelProviderOptions {
                    wire: ProviderWire::Chat,
                    ..Default::default()
                },
            );
        })
        .build(&server)
        .await?;

    test.submit_text_turn("first question").await?;
    let before = test.codex.token_usage_info().await;
    let usage = test.codex.warm_prompt_cache().await?.expect("usage");
    assert_eq!(
        (usage.input_tokens, usage.cached_input_tokens),
        (1200, 1024)
    );
    assert_eq!(test.codex.token_usage_info().await, before);
    test.submit_text_turn("second question").await?;

    let requests: Vec<Value> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().ends_with("/chat/completions"))
        .map(|r| r.body_json().expect("a JSON body"))
        .collect();
    assert_eq!(requests.len(), 3);
    let (first, warm, next) = (&requests[0], &requests[1], &requests[2]);
    let messages = |r: &Value| r["messages"].as_array().cloned().unwrap_or_default();
    // Everything ahead of the messages is the turn's too.
    for field in ["tools", "tool_choice", "reasoning_effort", "model"] {
        assert_eq!(warm.get(field), next.get(field), "{field}");
    }
    assert_eq!(warm["max_tokens"], json!(1));
    assert_eq!(next.get("max_tokens"), None);
    // The history up to the first answer, which the next turn goes on from:
    // its own message is all that is new, so the warm-up's answer is not kept.
    let (sent, warmed, continued) = (messages(first), messages(warm), messages(next));
    assert_eq!(warmed.len(), sent.len() + 1, "{warmed:#?}");
    assert_eq!(&continued[..warmed.len()], &warmed[..]);
    assert_eq!(continued.len(), warmed.len() + 1, "{continued:#?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_responses_provider_is_not_warmed() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex().build(&server).await?;
    // Nothing to send before the first turn; no request either way.
    let warmed = test.codex.warm_prompt_cache().await;
    assert!(!matches!(warmed, Ok(Some(_))), "{warmed:?}");
    let requests = server.received_requests().await.unwrap_or_default();
    assert!(
        !requests
            .iter()
            .any(|r| r.url.path().ends_with("/responses"))
    );
    Ok(())
}
