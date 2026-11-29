use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn item(v: serde_json::Value) -> ResponseItem {
    serde_json::from_value(v).expect("valid response item")
}

fn user(text: &str) -> ResponseItem {
    item(
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}),
    )
}

fn assistant(text: &str) -> ResponseItem {
    item(
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}),
    )
}

fn developer(text: &str) -> ResponseItem {
    item(
        json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]}),
    )
}

fn call(id: &str) -> ResponseItem {
    item(
        json!({"type": "function_call", "name": "exec", "arguments": "{\"cmd\":\"ls\"}", "call_id": id}),
    )
}

fn output(id: &str, text: &str) -> ResponseItem {
    item(json!({"type": "function_call_output", "call_id": id, "output": text}))
}

fn envelopes(items: &[ResponseItem]) -> Vec<ResponseItemEnvelope> {
    items
        .iter()
        .cloned()
        .map(ResponseItemEnvelope::new)
        .collect()
}

fn t(items: &[ResponseItem]) -> Vec<i64> {
    items.iter().map(tokens).collect()
}

fn open_calls(items: &[ResponseItem]) -> std::collections::HashSet<String> {
    let mut open = std::collections::HashSet::new();
    for (id, is_output) in items.iter().filter_map(call_link) {
        if is_output {
            open.remove(&id);
        } else {
            open.insert(id);
        }
    }
    open
}

#[test]
fn one_request_fits_with_room_for_the_summary() {
    // 262k window, auto compaction at 200k: one request (62k left for the output).
    assert!(fits_one_request(200_000, 262_144));
    assert!(fits_one_request(229_000, 262_144));
    assert!(!fits_one_request(240_000, 262_144));
    assert!(!fits_one_request(330_549, 262_144));
    assert_eq!(output_room(262_144), 32_768);
    assert_eq!(output_room(16_000), 4_096);
}

#[test]
fn conversation_starts_after_the_instruction_prefix() {
    let items = [
        developer("rules"),
        developer("env"),
        user("hi"),
        assistant("hello"),
    ];
    assert_eq!(conversation_start(&envelopes(&items)), Some(2));
    let summary = part_summary_item("earlier");
    let items = [developer("rules"), summary, user("next")];
    assert_eq!(conversation_start(&envelopes(&items)), Some(1));
    assert_eq!(conversation_start(&envelopes(&[developer("rules")])), None);
}

#[test]
fn the_compaction_prompt_is_a_developer_message() {
    let ResponseItem::Message { role, content, .. } = compaction_instruction("Summarize.\n") else {
        panic!("a message");
    };
    assert_eq!(role, "developer");
    let ContentItem::InputText { text } = &content[0] else {
        panic!("text");
    };
    assert!(text.starts_with("Summarize.\n\n"), "{text}");
    assert!(text.contains(NO_TOOLS_NOTE));
}

fn sample() -> Vec<ResponseItem> {
    let big = "x".repeat(4_000); // ~1000 tokens
    vec![
        user("q1"),
        call("c1"),
        output("c1", &big),
        call("c2"),
        call("c3"),
        output("c3", "done"),
        output("c2", &big),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
        user("q3"),
        call("c4"),
        output("c4", &big),
        assistant("a3"),
    ]
}

#[test]
fn the_kept_part_never_starts_inside_a_call() {
    let items = sample();
    let tokens = t(&items);
    for budget in [1, 50, 500, 1_200, 2_500, 10_000, 1_000_000] {
        let cut = kept_start(&items, &tokens, 0, budget);
        assert!(cut > 0 && cut <= items.len(), "budget {budget}: cut {cut}");
        assert!(
            open_calls(&items[..cut]).is_empty(),
            "budget {budget}: cut {cut} leaves a call without its output"
        );
        let kept: i64 = tokens[cut..].iter().sum();
        assert!(kept <= budget, "budget {budget}: keeps {kept}");
    }
}

#[test]
fn the_kept_part_prefers_whole_user_turns() {
    let items = sample();
    let tokens = t(&items);
    let last_turn: i64 = tokens[10..].iter().sum();
    // Room for exactly the last turn: it starts at that turn.
    assert_eq!(kept_start(&items, &tokens, 0, last_turn), 10);
    // Room for two turns: both are kept.
    let two_turns: i64 = tokens[8..].iter().sum();
    assert_eq!(kept_start(&items, &tokens, 0, two_turns), 8);
    // Everything fits: something is still left to summarize.
    assert!(kept_start(&items, &tokens, 0, 1_000_000) > 0);
    // Not even the last item fits: nothing is kept.
    assert_eq!(kept_start(&items, &tokens, 0, 0), items.len());
}

#[test]
fn piece_end_never_separates_a_call_from_its_output() {
    let items = sample();
    let tokens = t(&items);
    for budget in [1, 50, 500, 1_200, 2_500, 10_000, 1_000_000] {
        let end = piece_end(&items, &tokens, 0, items.len(), budget);
        assert!(end > 0 && end <= items.len(), "budget {budget}: cut {end}");
        assert!(
            open_calls(&items[..end]).is_empty(),
            "budget {budget}: cut {end} leaves a call without its output"
        );
    }
    // Inside c2..c3 there is no valid cut, so a small budget never lands there.
    assert!(![4, 5, 6].contains(&piece_end(&items, &tokens, 3, items.len(), 1)));
    // A piece never passes its end.
    assert_eq!(piece_end(&items, &tokens, 0, 8, 1_000_000), 8);
}

#[test]
fn piece_end_prefers_a_turn_boundary() {
    let items = [
        user("q1"),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
        user("q3"),
        assistant("a3"),
    ];
    let tokens = t(&items);
    let up_to_q3: i64 = tokens[..4].iter().sum();
    assert_eq!(piece_end(&items, &tokens, 0, items.len(), up_to_q3 + 1), 4);
    assert!(is_user_turn_boundary(&items[4]));
}

#[test]
fn an_oversized_item_is_a_piece_of_its_own_and_is_clipped() {
    let huge = format!("{}needle-7731{}", "y".repeat(200_000), "y".repeat(200_000));
    let items = [user(&huge), assistant("a"), user("q")];
    let tokens = t(&items);
    assert_eq!(piece_end(&items, &tokens, 0, items.len(), 100), 1);
    let clipped = clip_item(&items[0], 1_000);
    assert!(tokens_of(&clipped) <= 1_100, "{}", tokens_of(&clipped));
    let small = clip_item(&items[1], 1_000);
    assert_eq!(small, items[1]);
    let image = item(json!({"type": "message", "role": "user", "content": [
        {"type": "input_text", "text": "look"},
        {"type": "input_image", "image_url": format!("data:image/png;base64,{}", "A".repeat(400_000))}
    ]}));
    let clipped = clip_item(&image, 1_000);
    assert!(
        serde_json::to_string(&clipped)
            .unwrap()
            .contains("[inline data omitted]"),
        "{clipped:?}"
    );
}

fn tokens_of(item: &ResponseItem) -> i64 {
    tokens(item)
}

#[test]
fn part_summaries_count_as_compaction_summaries() {
    let ResponseItem::Message { content, .. } = part_summary_item("s") else {
        panic!("a message");
    };
    let ContentItem::InputText { text } = &content[0] else {
        panic!("text");
    };
    assert!(is_summary_message(text));
    assert!(text.contains(PART_SUMMARY_HEADER));
}

#[test]
fn a_call_left_without_output_does_not_block_later_cuts() {
    // An interrupted run left c0 without an output.
    let items = [
        user("q0"),
        call("c0"),
        assistant("a0"),
        user("q1"),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
    ];
    let tokens = t(&items);
    let last_turn: i64 = tokens[5..].iter().sum();
    assert_eq!(kept_start(&items, &tokens, 0, last_turn), 5);
    assert_eq!(
        piece_end(&items, &tokens, 0, 5, tokens[..3].iter().sum()),
        3
    );
}

#[test]
fn no_cut_falls_between_the_outputs_of_one_call() {
    // Code mode's notify(): one call, two outputs.
    let items = [
        user("q1"),
        call("c1"),
        output("c1", "first"),
        assistant("between"),
        output("c1", "second"),
        assistant("a1"),
        user("q2"),
    ];
    let tokens = t(&items);
    for budget in [1, 5, 10, 20, 1_000] {
        let cut = kept_start(&items, &tokens, 0, budget);
        assert!(!(2..=4).contains(&cut), "budget {budget}: cut {cut}");
        let end = piece_end(&items, &tokens, 0, items.len(), budget);
        assert!(!(2..=4).contains(&end), "budget {budget}: end {end}");
    }
}

#[test]
fn a_reused_call_id_keeps_the_cuts_between_its_calls() {
    let items = [
        user("q0"),
        call("x"),
        output("x", "one"),
        assistant("a0"),
        user("q1"),
        call("x"),
        output("x", "two"),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
    ];
    let cuts = clean_cuts(&items, 0, items.len());
    assert_eq!(cuts, vec![0, 1, 3, 4, 5, 7, 8, 9, 10]);
}

#[test]
fn a_reply_that_calls_a_tool_has_no_summary() {
    assert_eq!(
        summary_of(&[assistant("the summary")]),
        Some("the summary".to_owned())
    );
    assert_eq!(
        summary_of(&[assistant("Let me look first."), call("c1")]),
        None
    );
    assert_eq!(summary_of(&[call("c1")]), None);
    assert_eq!(summary_of(&[assistant("  ")]), None);
}

fn reasoning() -> ResponseItem {
    item(
        json!({"type": "reasoning", "summary": [], "content": [{"type": "reasoning_text", "text": "think"}]}),
    )
}

#[test]
fn no_cut_falls_after_a_steps_reasoning() {
    let items = [
        user("q1"),
        reasoning(),
        call("c1"),
        output("c1", "done"),
        reasoning(),
        assistant("a1"),
    ];
    let cuts = clean_cuts(&items, 0, items.len());
    assert!(!cuts.contains(&2), "{cuts:?}");
    assert!(!cuts.contains(&5), "{cuts:?}");
    assert!(cuts.contains(&4), "{cuts:?}");
}
