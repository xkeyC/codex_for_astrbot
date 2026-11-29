//! AstrBot: local compaction on a chat provider continues the last request
//! (a local server's prefix cache then covers all of it): the same system
//! message, tools and reasoning effort, the history unchanged, the
//! summarization prompt appended as a `<system>` user message, and the
//! provider's compaction output limit. A history too long for one request
//! is summarized in parts replayed from the real history, its newest part
//! kept as it was.

use anyhow::Result;
use codex_config::model_provider_options::CompactMaxOutputName;
use codex_config::model_provider_options::CompactMaxOutputTokens;
use codex_config::model_provider_options::ModelProviderOptions;
use codex_config::model_provider_options::ProviderWire;
use codex_protocol::openai_models::ReasoningEffort;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use wiremock::Mock;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

const COMPACTION_MARK: &str = "CONTEXT CHECKPOINT COMPACTION";

/// Answers a compaction request with a summary, any other with an answer;
/// each reports the next of `prompt_tokens` as its usage.
struct Chat {
    prompt_tokens: Vec<i64>,
    served: Arc<Mutex<(usize, usize)>>,
    /// The first this many compaction requests get a tool call, not a summary.
    tool_call_compactions: usize,
    /// Compaction requests get only reasoning and blank text.
    blank_compactions: bool,
}

fn is_compaction(body: &Value) -> bool {
    last_message(body)["content"]
        .as_str()
        .is_some_and(|text| text.contains(COMPACTION_MARK))
}

fn last_message(body: &Value) -> &Value {
    body["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .unwrap_or(&Value::Null)
}

impl Respond for Chat {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().unwrap_or_default();
        let (text, tokens) = {
            let mut served = self.served.lock().expect("lock");
            if is_compaction(&body) {
                served.1 += 1;
                (format!("SUMMARY-{}", served.1), 500)
            } else {
                served.0 += 1;
                let tokens = self
                    .prompt_tokens
                    .get(served.0 - 1)
                    .or(self.prompt_tokens.last())
                    .copied()
                    .unwrap_or(1_000);
                (format!("answer {}", served.0), tokens)
            }
        };
        let id = format!("chatcmpl-{text}");
        let text = if self.blank_compactions && text.starts_with("SUMMARY-") {
            "\n\n".to_string()
        } else {
            text
        };
        let calls_tool = text.starts_with("SUMMARY-")
            && text["SUMMARY-".len()..].parse::<usize>().unwrap_or(0) <= self.tool_call_compactions;
        if calls_tool {
            let name = body["tools"][0]["function"]["name"]
                .as_str()
                .unwrap_or("tool");
            let chunks = [
                json!({"id": id, "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Let me look first."}}]}),
                json!({"id": id, "choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": 0, "id": format!("call-{text}"), "type": "function",
                     "function": {"name": name, "arguments": "{}"}}]}}]}),
                json!({"id": id, "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
                json!({"id": id, "choices": [], "usage": {"prompt_tokens": tokens, "completion_tokens": 9,
                       "total_tokens": tokens + 9}}),
            ];
            let mut sse: String = chunks
                .iter()
                .map(|chunk| format!("data: {chunk}\n\n"))
                .collect();
            sse.push_str("data: [DONE]\n\n");
            return ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse, "text/event-stream");
        }
        let chunks = [
            json!({"id": id, "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "Thinking."}}]}),
            json!({"id": id, "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]}),
            json!({"id": id, "choices": [], "usage": {"prompt_tokens": tokens, "completion_tokens": 9,
                   "total_tokens": tokens + 9}}),
        ];
        let mut sse: String = chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect();
        sse.push_str("data: [DONE]\n\n");
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_raw(sse, "text/event-stream")
    }
}

/// A local chat provider ("local") whose model has a `window`-token window
/// and compacts past `auto_compact`, at medium effort.
fn local(window: i64, auto_compact: i64) -> TestCodexBuilder {
    test_codex().with_config(move |config| {
        let mut provider = config.model_provider.clone();
        provider.name = "local".to_string();
        config.model_provider_id = "local".to_string();
        config.model_provider = provider.clone();
        config.model_providers.insert("local".to_string(), provider);
        config.model_reasoning_effort = Some(ReasoningEffort::Medium);
        let mut models = BTreeMap::new();
        models.insert(
            config.model.clone().unwrap_or_default(),
            json!({
                "context_window": window,
                "auto_compact_token_limit": auto_compact,
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "low"},
                    {"effort": "medium", "description": "medium"}
                ],
                "default_reasoning_level": "low"
            }),
        );
        config.model_provider_options.insert(
            "local".to_string(),
            ModelProviderOptions {
                wire: ProviderWire::Chat,
                compact_max_output_tokens: Some(CompactMaxOutputTokens::Named(
                    CompactMaxOutputName::Max,
                )),
                models,
                ..Default::default()
            },
        );
    })
}

async fn chat_requests(server: &wiremock::MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().ends_with("/chat/completions"))
        .map(|request| request.body_json().expect("a JSON body"))
        .collect()
}

fn messages(body: &Value) -> &[Value] {
    body["messages"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn mount(
    server: &wiremock::MockServer,
    prompt_tokens: Vec<i64>,
) -> impl std::future::Future<Output = ()> + '_ {
    mount_with(server, prompt_tokens, 0)
}

fn mount_with(
    server: &wiremock::MockServer,
    prompt_tokens: Vec<i64>,
    tool_call_compactions: usize,
) -> impl std::future::Future<Output = ()> + '_ {
    Mock::given(method("POST"))
        .and(path_regex(".*/chat/completions$"))
        .respond_with(Chat {
            prompt_tokens,
            served: Arc::new(Mutex::new((0, 0))),
            tool_call_compactions,
            blank_compactions: false,
        })
        .mount(server)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_continues_the_last_request() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    // The first answer passes the auto-compaction limit.
    mount(&server, vec![1_500, 400]).await;
    let test = local(100_000, 1_000).build(&server).await?;
    test.submit_text_turn("first question").await?;
    test.submit_text_turn("second question").await?;

    let requests = chat_requests(&server).await;
    let at = requests
        .iter()
        .position(is_compaction)
        .expect("a compaction request");
    assert_eq!(at, 1, "{requests:#?}");
    let (first, compaction, after) = (&requests[0], &requests[1], &requests[2]);

    // The system part (effort, tools, instructions) is the sampling request's.
    assert!(
        first["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty()),
        "{first}"
    );
    assert_eq!(compaction["tools"], first["tools"]);
    assert_eq!(compaction["tool_choice"], first["tool_choice"]);
    assert_eq!(
        compaction["parallel_tool_calls"],
        first["parallel_tool_calls"]
    );
    assert_eq!(first["reasoning_effort"], json!("medium"));
    assert_eq!(compaction["reasoning_effort"], first["reasoning_effort"]);
    assert_eq!(messages(compaction)[0], messages(first)[0]);
    assert_eq!(messages(compaction)[0]["role"], json!("system"));

    // The history unchanged: the first request, its answer, the prompt.
    let sent = messages(first);
    let continued = messages(compaction);
    assert_eq!(&continued[..sent.len()], sent, "{continued:#?}");
    assert_eq!(continued.len(), sent.len() + 2, "{continued:#?}");
    assert_eq!(continued[sent.len()]["role"], json!("assistant"));
    assert_eq!(continued[sent.len()]["content"], json!("answer 1"));
    assert_eq!(
        continued[sent.len()]["reasoning_content"],
        json!("Thinking.")
    );
    let prompt = &continued[sent.len() + 1];
    assert_eq!(prompt["role"], json!("user"));
    let text = prompt["content"].as_str().unwrap_or_default();
    assert!(text.starts_with("<system>\n"), "{text}");
    assert!(text.ends_with("</system>"), "{text}");

    // Only compaction asks for an output limit: the whole window.
    assert_eq!(first.get("max_tokens"), None);
    assert_eq!(compaction["max_tokens"], json!(100_000));
    assert_eq!(
        after.get("max_tokens"),
        None,
        "{:?}",
        requests
            .iter()
            .map(|r| (
                r.get("max_tokens").cloned(),
                last_message(r)["content"]
                    .as_str()
                    .map(|s| s.chars().take(60).collect::<String>())
            ))
            .collect::<Vec<_>>()
    );

    // The next turn keeps the system part, and has the summary.
    assert_eq!(after["tools"], first["tools"]);
    assert_eq!(after["reasoning_effort"], first["reasoning_effort"]);
    assert_eq!(messages(after)[0], messages(first)[0]);
    let after_text = serde_json::to_string(messages(after))?;
    assert!(after_text.contains("SUMMARY-1"), "{after_text}");
    assert!(!after_text.contains(COMPACTION_MARK), "{after_text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_history_too_long_for_one_request_is_compacted_in_parts() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    // Three long turns; the third answer reports a history near the window.
    mount(&server, vec![12_000, 18_000, 37_000, 9_000]).await;
    let test = local(40_000, 20_000).build(&server).await?;
    let long = |tag: &str| format!("{tag} {}", "lorem ipsum dolor sit amet ".repeat(1_100));
    test.submit_text_turn(&long("ALPHA")).await?;
    test.submit_text_turn(&long("BRAVO")).await?;
    test.submit_text_turn("CHARLIE short").await?;
    test.submit_text_turn("DELTA").await?;

    let requests = chat_requests(&server).await;
    let parts: Vec<&Value> = requests.iter().filter(|r| is_compaction(r)).collect();
    assert!(!parts.is_empty(), "{requests:#?}");
    // Long enough for two pieces: the second starts from the first summary.
    assert!(parts.len() >= 2, "{} parts", parts.len());
    let first_turn = &requests[0];
    let third_turn = requests
        .iter()
        .rfind(|r| {
            !is_compaction(r)
                && serde_json::to_string(r)
                    .unwrap_or_default()
                    .contains("CHARLIE short")
                && !serde_json::to_string(r)
                    .unwrap_or_default()
                    .contains("DELTA")
        })
        .expect("the third turn");
    // Every part keeps the system part.
    for part in &parts {
        assert_eq!(part["tools"], first_turn["tools"]);
        assert_eq!(part["reasoning_effort"], first_turn["reasoning_effort"]);
        assert_eq!(messages(part)[0], messages(first_turn)[0]);
        assert_eq!(part["max_tokens"], json!(40_000));
    }
    // The first part is the real history's start, up to a cut, then the prompt.
    let first_part = messages(parts[0]);
    let history = messages(third_turn);
    let replayed = first_part.len() - 1;
    assert_eq!(&first_part[..replayed], &history[..replayed]);
    assert!(
        first_part[replayed]["content"]
            .as_str()
            .is_some_and(|t| t.starts_with("<system>\n") && t.contains("oldest part")),
        "{:#?}",
        first_part[replayed]
    );
    let first_part_text = serde_json::to_string(first_part)?;
    assert!(first_part_text.contains("ALPHA"));
    assert!(
        !first_part_text.contains("CHARLIE short"),
        "the newest turn is kept, not summarized"
    );
    // A later part starts from the summary so far.
    for (i, part) in parts.iter().enumerate().skip(1) {
        let text = serde_json::to_string(messages(part))?;
        assert!(text.contains(&format!("SUMMARY-{i}")), "{text}");
    }

    // After compaction: the last summary, then the newest turn as it was; no
    // further compaction request.
    let last = requests.last().expect("the fourth turn");
    assert!(!is_compaction(last));
    let text = serde_json::to_string(messages(last))?;
    assert!(text.contains(&format!("SUMMARY-{}", parts.len())), "{text}");
    assert!(text.contains("CHARLIE short"), "{text}");
    assert!(text.contains("answer 3"), "{text}");
    assert!(!text.contains("ALPHA"), "{text}");
    assert_eq!(last_message(last)["content"], json!("DELTA"));
    assert_eq!(requests.len(), 4 + parts.len(), "{requests:#?}");
    Ok(())
}

fn has_tool_call(body: &Value, id: &str) -> bool {
    serde_json::to_string(messages(body)).is_ok_and(|text| text.contains(id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compaction_that_calls_a_tool_is_asked_again() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    mount_with(&server, vec![1_500, 400], 1).await;
    let test = local(100_000, 1_000).build(&server).await?;
    test.submit_text_turn("first question").await?;
    test.submit_text_turn("second question").await?;

    let requests = chat_requests(&server).await;
    let compactions: Vec<&Value> = requests.iter().filter(|r| is_compaction(r)).collect();
    assert_eq!(compactions.len(), 2, "{requests:#?}");
    // The same request again (the cache covers it), not one with the call.
    assert_eq!(compactions[0]["messages"], compactions[1]["messages"]);
    let last = requests.last().expect("the second turn");
    assert!(!is_compaction(last));
    let text = serde_json::to_string(messages(last))?;
    assert!(text.contains("SUMMARY-2"), "{text}");
    assert!(!has_tool_call(last, "call-SUMMARY-1"), "{text}");
    // A preamble before a tool call is not a summary.
    assert!(!text.contains("Let me look first."), "{text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compaction_without_a_summary_fails_without_leaving_its_call() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    mount_with(&server, vec![1_500, 400], usize::MAX).await;
    let test = local(100_000, 1_000).build(&server).await?;
    test.submit_text_turn("first question").await?;
    let _ = test.submit_text_turn("second question").await;

    let requests = chat_requests(&server).await;
    let compactions: Vec<&Value> = requests.iter().filter(|r| is_compaction(r)).collect();
    // The same request twice, then once without tools; then it gives up.
    assert_eq!(compactions.len(), 3, "{requests:#?}");
    assert_eq!(compactions[0]["tools"], compactions[1]["tools"]);
    assert!(compactions[0].get("tools").is_some());
    assert_eq!(compactions[2].get("tools"), None);
    assert_eq!(
        compactions[2]["reasoning_effort"],
        compactions[0]["reasoning_effort"]
    );
    // No earlier answer became the summary, and no call was left behind.
    for request in requests.iter().filter(|r| !is_compaction(r)) {
        let text = serde_json::to_string(messages(request))?;
        assert!(!text.contains(SUMMARY_PREFIX_START), "{text}");
        assert!(!text.contains("call-SUMMARY-"), "{text}");
    }
    Ok(())
}

/// The start of the summary prefix Codex gives a compacted history.
const SUMMARY_PREFIX_START: &str = "Another language model started to solve this problem";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blank_compaction_replies_stay_out_of_the_history() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .and(path_regex(".*/chat/completions$"))
        .respond_with(Chat {
            prompt_tokens: vec![1_500, 400],
            served: Arc::new(Mutex::new((0, 0))),
            tool_call_compactions: 0,
            blank_compactions: true,
        })
        .mount(&server)
        .await;
    let test = local(100_000, 1_000).build(&server).await?;
    test.submit_text_turn("first question").await?;
    let _ = test.submit_text_turn("second question").await;
    let _ = test.submit_text_turn("third question").await;

    let requests = chat_requests(&server).await;
    assert!(requests.iter().filter(|r| is_compaction(r)).count() >= 3);
    // A turn ran after the failed compaction (it would carry what was left).
    assert!(
        requests.iter().filter(|r| !is_compaction(r)).count() >= 2,
        "{requests:#?}"
    );
    // The failed compaction left nothing behind: one assistant message per
    // answered turn, none blank.
    for request in requests.iter().filter(|r| !is_compaction(r)) {
        for message in messages(request)
            .iter()
            .filter(|m| m["role"] == "assistant")
        {
            let content = message["content"].as_str().unwrap_or_default();
            assert!(!content.trim().is_empty(), "{message}");
        }
    }
    Ok(())
}
