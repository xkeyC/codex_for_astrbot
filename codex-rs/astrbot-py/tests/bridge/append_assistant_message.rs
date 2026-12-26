//! AstrBot: a reply the host wrote is recorded as the assistant's own message.

use anyhow::Result;
use codex_astrbot::engine::assistant_message;
use core_test_support::responses;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_reply_reaches_the_next_request_without_a_turn_of_its_own() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let responses_mock = responses::mount_sse_sequence(
        &server,
        vec![
            // A blank turn: nothing but its end.
            sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_completed("resp-1"),
            ]),
            sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_assistant_message("msg-1", "Hello!"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let test = test_codex().build(&server).await?;
    test.submit_text_turn("hi").await?;

    test.codex
        .inject_response_items(vec![assistant_message("Sorry, ask again.".to_string())?])
        .await?;
    assert_eq!(responses_mock.requests().len(), 1);

    test.submit_text_turn("again").await?;
    let requests = responses_mock.requests();
    assert_eq!(requests.len(), 2);
    let replies: Vec<serde_json::Value> = requests[1]
        .input()
        .into_iter()
        .filter(|item| item["role"] == "assistant")
        .map(|item| item["content"].clone())
        .collect();
    assert_eq!(
        replies,
        vec![serde_json::json!([{"type": "output_text", "text": "Sorry, ask again."}])]
    );
    Ok(())
}
