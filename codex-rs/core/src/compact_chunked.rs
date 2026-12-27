//! AstrBot: local compaction shaped for the prefix cache of the providers
//! AstrBot adds (open models served locally, DeepSeek, gateways).
//!
//! A local server can only resume a prompt it has seen: it keeps its state
//! at checkpoints (the end of each request, a turn end) and reuses one only
//! when the new prompt starts with exactly its tokens. The system part
//! (reasoning effort, tools, instructions) comes first, so a compaction
//! request that changes any of it, or rewrites the history, is processed
//! from scratch: minutes for a long thread on local hardware.
//!
//! So the compaction request is the last sampling request continued: the
//! same instructions, tools and reasoning effort, the history unchanged, and
//! the summarization prompt appended as one developer message (on the chat
//! wire, a user message in a `<system>` tag).
//!
//! A history too large for that request is compacted in parts instead. Its
//! newest part stays as it is (up to `KEEP_PERCENT` of the window, cut where
//! no tool call is left without its output); the older part is replayed, as
//! real history items, in pieces that each fit one request, the first one a
//! prefix of the history (so it can still hit a checkpoint) and each later
//! one after the summary so far. The result is the summary followed by the
//! kept part; it is not compacted again. OpenAI providers keep upstream's
//! behaviour.

use std::collections::HashSet;
use std::sync::Arc;

use codex_history::ResponseItemEnvelope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_tools::ToolSpec;
use serde_json::Value;
use tracing::info;
use tracing::warn;

use crate::client::ModelClientSession;
use crate::compact::SUMMARY_PREFIX;
use crate::compact::drain_unrecorded;
use crate::compact::is_summary_message;
use crate::context_manager::ContextManager;
use crate::context_manager::estimate_item_token_count;
use crate::context_manager::is_user_turn_boundary;
use crate::context_manager::remove_orphan_outputs;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::get_last_assistant_message_from_turn;

/// Room left in the window for the summary and the model's thinking.
const OUTPUT_ROOM_DIVISOR: i64 = 8;
const MIN_OUTPUT_ROOM: i64 = 4_096;
/// The newest part of an oversized history stays as it is, up to this share
/// of the window.
const KEEP_PERCENT: i64 = 25;
/// A piece this small that still overflows is an error.
const MIN_PIECE_TOKENS: i64 = 1_024;
const MAX_PIECES: usize = 64;
/// Bytes per token, as the estimates count them.
const BYTES_PER_TOKEN: i64 = 4;

const NO_TOOLS_NOTE: &str = "Do not call any tools: reply with the summary only.";

pub(crate) const PART_SUMMARY_HEADER: &str = "Summary of an earlier part of this conversation (written while compacting a history too long for one request):";

fn part_note(carried: bool) -> String {
    let carried = if carried {
        " The summary before this part covers what came earlier: return it updated with this part, as one summary."
    } else {
        ""
    };
    format!(
        "This conversation is too long for one request, so this request holds only its oldest part (this is not the end of the conversation).{carried} \
The newer part of the conversation follows your summary as it is, so summarize everything up to here, keeping what the newer part may depend on: \
the user's requests and preferences, decisions and their reasons, facts and results established (file paths, identifiers, codes, numbers, commands, URLs), \
tool results that matter, and anything left unfinished."
    )
}

/// Whether compaction is shaped for the prefix cache: every provider but
/// OpenAI's.
pub(crate) fn applies(step_context: &StepContext) -> bool {
    !step_context.turn.provider.info().is_openai()
}

/// The room a compaction request leaves for the summary.
pub(crate) fn output_room(window: i64) -> i64 {
    (window / OUTPUT_ROOM_DIVISOR).max(MIN_OUTPUT_ROOM.min(window / 2))
}

/// Whether a compaction request of `prompt_tokens` fits a `window`-token
/// model with room for the summary.
pub(crate) fn fits_one_request(prompt_tokens: i64, window: i64) -> bool {
    prompt_tokens.saturating_add(output_room(window)) <= window
}

fn developer_text(text: String) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "developer".to_owned(),
        content: vec![ContentItem::InputText { text }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn user_text(text: String) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_owned(),
        content: vec![ContentItem::InputText { text }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

/// The summarization prompt as the developer message that ends a
/// compaction request.
pub(crate) fn compaction_instruction(prompt: &str) -> ResponseItem {
    developer_text(format!("{}\n\n{NO_TOOLS_NOTE}", prompt.trim_end()))
}

fn part_instruction(prompt: &str, carried: bool) -> ResponseItem {
    developer_text(format!(
        "{}\n\n{}\n\n{NO_TOOLS_NOTE}",
        prompt.trim_end(),
        part_note(carried)
    ))
}

pub(crate) fn part_summary_item(summary: &str) -> ResponseItem {
    user_text(format!(
        "{SUMMARY_PREFIX}\n{PART_SUMMARY_HEADER}\n{summary}"
    ))
}

/// What a compaction request sends besides its input, as sampling sends it.
#[derive(Clone)]
pub(crate) struct RequestShape {
    pub(crate) tools: Arc<[ToolSpec]>,
    pub(crate) parallel_tool_calls: bool,
    pub(crate) max_output_tokens: Option<u64>,
}

impl RequestShape {
    /// Upstream's: no tools, the provider's output limit.
    pub(crate) fn upstream() -> Self {
        Self {
            tools: Arc::default(),
            parallel_tool_calls: false,
            max_output_tokens: None,
        }
    }

    /// The tools of the step's sampling requests (hosted ones left out: no
    /// local model runs them, and the chat wire drops them anyway), and the
    /// provider's compaction output limit.
    pub(crate) async fn of_sampling(sess: &Session, step_context: &StepContext) -> Self {
        let tools = if sess
            .current_window_uses_incremental_tools(step_context)
            .await
        {
            // The declarations are history items; sampling sends only hosted tools.
            Arc::default()
        } else {
            step_context
                .tool_router
                .model_visible_specs()
                .iter()
                .filter(|tool| !matches!(tool, ToolSpec::WebSearch { .. }))
                .cloned()
                .collect()
        };
        Self {
            tools,
            parallel_tool_calls: true,
            max_output_tokens: max_output_tokens(step_context),
        }
    }

    /// The last resort for a model that keeps calling a tool instead of
    /// summarizing: no tools (the request is then processed afresh).
    pub(crate) fn without_tools(&self) -> Self {
        Self {
            tools: Arc::default(),
            parallel_tool_calls: false,
            max_output_tokens: self.max_output_tokens,
        }
    }

    fn tokens(&self) -> i64 {
        serde_json::to_string(&*self.tools)
            .map(|json| i64::try_from(json.len()).unwrap_or(i64::MAX) / BYTES_PER_TOKEN)
            .unwrap_or(0)
    }
}

/// The provider's `compact_max_output_tokens`, resolved for the step's model.
pub(crate) fn max_output_tokens(step_context: &StepContext) -> Option<u64> {
    let config = &step_context.turn.config;
    config
        .model_provider_options
        .get(&config.model_provider_id)?
        .compact_max_output_tokens?
        .resolve(step_context.settings.model_info.resolved_context_window())
}

/// The summary in a compaction reply: its last assistant text, unless the
/// reply also called a tool (then the text is a preamble, not a summary).
pub(crate) fn summary_of(output: &[ResponseItem]) -> Option<String> {
    if output
        .iter()
        .any(|item| call_link(item).is_some_and(|(_, is_output)| !is_output))
    {
        return None;
    }
    get_last_assistant_message_from_turn(output.iter()).filter(|s| !s.trim().is_empty())
}

/// Whether a reply called a tool.
pub(crate) fn calls_a_tool(output: &[ResponseItem]) -> bool {
    output
        .iter()
        .any(|item| call_link(item).is_some_and(|(_, is_output)| !is_output))
}

/// How many replies without a summary are asked again before giving up: the
/// same request once (its prefix is cached), then once without tools.
pub(crate) const NO_SUMMARY_RETRIES: usize = 2;

fn tokens(item: &ResponseItem) -> i64 {
    estimate_item_token_count(item).max(1)
}

fn is_summary_item(item: &ResponseItem) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    role == "user"
        && content
            .iter()
            .any(|part| matches!(part, ContentItem::InputText { text } if is_summary_message(text)))
}

/// Where the conversation proper starts: after the leading instruction and
/// context items, which every part request keeps.
pub(crate) fn conversation_start(items: &[ResponseItemEnvelope]) -> Option<usize> {
    items
        .iter()
        .position(|e| is_user_turn_boundary(&e.item) || is_summary_item(&e.item))
}

/// A call or output's (call id, is_output), from its wire form.
fn call_link(item: &ResponseItem) -> Option<(String, bool)> {
    let v = serde_json::to_value(item).ok()?;
    let kind = v.get("type")?.as_str()?;
    let id = v.get("call_id")?.as_str()?.to_owned();
    match kind {
        "function_call" | "custom_tool_call" | "tool_search_call" | "local_shell_call" => {
            Some((id, false))
        }
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
            Some((id, true))
        }
        _ => None,
    }
}

/// The cuts in `start..=end` that leave no tool call of `items[start..cut]`
/// waiting for an output after the cut. A call is open from itself to its
/// last output (code mode's `notify()` gives one call several); a call with
/// no output at all (left by an interrupted run) never opens. `start` itself
/// is one.
fn clean_cuts(items: &[ResponseItem], start: usize, end: usize) -> Vec<usize> {
    let links: Vec<Option<(String, bool)>> = items.iter().map(call_link).collect();
    // Each output belongs to the latest call before it with its id (an id
    // may be reused by a later call); the call is open until its last one.
    let mut latest_call: std::collections::HashMap<&str, usize> = Default::default();
    let mut owner: Vec<Option<usize>> = vec![None; items.len()];
    let mut last_output: std::collections::HashMap<usize, usize> = Default::default();
    for (i, link) in links.iter().enumerate() {
        match link {
            Some((id, false)) => {
                latest_call.insert(id.as_str(), i);
            }
            Some((id, true)) => {
                if let Some(&call) = latest_call.get(id.as_str()) {
                    owner[i] = Some(call);
                    last_output.insert(call, i);
                }
            }
            None => {}
        }
    }
    let mut open: HashSet<usize> = HashSet::new();
    let mut cuts = vec![start];
    for (i, link) in links.iter().enumerate().take(end).skip(start) {
        match link {
            Some((_, false)) if last_output.get(&i).is_some_and(|last| *last > i) => {
                open.insert(i);
            }
            Some((_, true)) => {
                if let Some(call) = owner[i]
                    && last_output.get(&call) == Some(&i)
                {
                    open.remove(&call);
                }
            }
            _ => {}
        }
        // Never between a step's reasoning and what it produced: the step
        // would go on without its reasoning.
        if open.is_empty() && !matches!(items[i], ResponseItem::Reasoning { .. }) {
            cuts.push(i + 1);
        }
    }
    cuts
}

/// Where the kept (newest) part of an oversized history begins: the largest
/// part after `start` within `budget` tokens that begins at a clean cut,
/// preferring the start of a user turn unless that keeps less than half as
/// much. `items.len()` (nothing kept) when not even the last item fits.
pub(crate) fn kept_start(
    items: &[ResponseItem],
    tokens: &[i64],
    start: usize,
    budget: i64,
) -> usize {
    let len = items.len();
    let suffix = |cut: usize| tokens[cut..].iter().sum::<i64>();
    // Something must be left to summarize.
    let within: Vec<usize> = clean_cuts(items, start, len)
        .into_iter()
        .filter(|cut| *cut > start && suffix(*cut) <= budget)
        .collect();
    let Some(&any) = within.first() else {
        return len;
    };
    match within
        .iter()
        .copied()
        .find(|cut| *cut < len && is_user_turn_boundary(&items[*cut]))
    {
        Some(turn) if suffix(turn) * 2 >= suffix(any) => turn,
        _ => any,
    }
}

/// The end of the piece starting at `start` (before `end`): the largest clean
/// cut within `budget` tokens, preferring a cut before a user turn unless it
/// leaves most of the budget unused. A first group of items over the budget
/// makes a piece of its own (its items are clipped).
pub(crate) fn piece_end(
    items: &[ResponseItem],
    tokens: &[i64],
    start: usize,
    end: usize,
    budget: i64,
) -> usize {
    let cuts: Vec<usize> = clean_cuts(items, start, end)
        .into_iter()
        .filter(|cut| *cut > start)
        .collect();
    let used = |cut: usize| tokens[start..cut].iter().sum::<i64>();
    let Some(&first) = cuts.first() else {
        return end;
    };
    let within: Vec<usize> = cuts
        .iter()
        .copied()
        .filter(|cut| used(*cut) <= budget)
        .collect();
    let Some(&any) = within.last() else {
        return first;
    };
    match within
        .iter()
        .rev()
        .copied()
        .find(|cut| *cut < end && is_user_turn_boundary(&items[*cut]))
    {
        Some(turn) if used(turn) * 2 >= budget => turn,
        _ => any,
    }
}

/// Cuts `s` to at most `max_bytes`, keeping its start and end, on char boundaries.
fn clip(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let keep = max_bytes.saturating_sub(64);
    let mut head = keep * 3 / 4;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len() - keep / 4;
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n[… {} bytes omitted …]\n{}",
        &s[..head],
        tail - head,
        &s[tail..]
    )
}

fn clip_strings(v: &mut Value, max_bytes: usize) {
    match v {
        Value::String(s) if s.len() > max_bytes => {
            *s = if s.starts_with("data:") {
                "[inline data omitted]".to_owned()
            } else {
                clip(s, max_bytes)
            };
        }
        Value::Array(a) => a.iter_mut().for_each(|v| clip_strings(v, max_bytes)),
        Value::Object(o) => o.values_mut().for_each(|v| clip_strings(v, max_bytes)),
        _ => {}
    }
}

/// `item` with each of its texts cut to about `max_tokens` (kept as it is
/// when it fits, or cannot be rebuilt).
pub(crate) fn clip_item(item: &ResponseItem, max_tokens: i64) -> ResponseItem {
    if tokens(item) <= max_tokens {
        return item.clone();
    }
    let max_bytes =
        usize::try_from(max_tokens.max(64).saturating_mul(BYTES_PER_TOKEN)).unwrap_or(usize::MAX);
    let Ok(mut v) = serde_json::to_value(item) else {
        return item.clone();
    };
    clip_strings(&mut v, max_bytes);
    serde_json::from_value(v).unwrap_or_else(|_| item.clone())
}

/// A history compacted in parts: the summary of its older part and the
/// newer part, as it was.
pub(crate) struct PartsCompaction {
    pub(crate) summary: String,
    pub(crate) kept: Vec<ResponseItemEnvelope>,
}

/// Inputs shared by the requests of one compaction.
pub(crate) struct PartsRequest<'a> {
    pub(crate) history: &'a ContextManager,
    pub(crate) fallback_instructions: &'a BaseInstructions,
    pub(crate) shape: &'a RequestShape,
    pub(crate) compact_prompt: &'a str,
    /// The usable window of the compacting model.
    pub(crate) window: i64,
    /// The usable window of the model that continues after compaction (a
    /// smaller one after a model switch): the kept part is sized for it.
    pub(crate) keep_window: i64,
    /// The history's size as best known (the server's count of the last
    /// request plus estimates since).
    pub(crate) history_tokens: i64,
}

/// Compacts `history` in parts (see the module docs).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn compact_in_parts(
    request: &mut crate::hook_runtime::sampling::SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    responses_metadata: &CodexResponsesMetadata,
    parts: PartsRequest<'_>,
) -> CodexResult<PartsCompaction> {
    let PartsRequest {
        history,
        fallback_instructions,
        shape,
        compact_prompt,
        window,
        keep_window,
        history_tokens,
    } = parts;
    let envelopes = history.annotated_items().to_vec();
    let items: Vec<ResponseItem> = envelopes.iter().map(|e| e.item.clone()).collect();
    let Some(start) = conversation_start(&envelopes) else {
        return Err(too_long("the history has no conversation to summarize"));
    };
    let raw: Vec<i64> = items.iter().map(tokens).collect();
    let overhead_estimate = history
        .estimate_token_count_with_base_instructions(fallback_instructions)
        .unwrap_or(0)
        .saturating_sub(raw.iter().sum())
        .max(0)
        .saturating_add(shape.tokens());
    let estimate = raw
        .iter()
        .sum::<i64>()
        .saturating_add(overhead_estimate)
        .max(1);
    // Estimates undercount some text (CJK, say); scale them to the server's count.
    let scale = (history_tokens as f64 / estimate as f64).max(1.0);
    let scaled = |n: i64| (n as f64 * scale).ceil() as i64;
    let t: Vec<i64> = raw.iter().map(|n| scaled(*n)).collect();
    let overhead = scaled(overhead_estimate);
    let lead: i64 = t[..start].iter().sum();
    let instruction = scaled(tokens(&part_instruction(compact_prompt, true)));
    let request_budget = window - output_room(window) - overhead - lead - instruction;

    let kept_from = kept_start(
        &items,
        &t,
        start,
        window.min(keep_window) * KEEP_PERCENT / 100,
    );
    info!(
        history_tokens,
        window,
        start,
        kept_from,
        items = items.len(),
        scale,
        "compacting a history too long for one request in parts"
    );

    let max_retries = step_context.turn.provider.info().stream_max_retries();
    let mut summary: Option<String> = None;
    let mut at = start;
    let mut pieces = 0usize;
    while at < kept_from {
        pieces += 1;
        if pieces > MAX_PIECES {
            return Err(too_long("the history needs too many compaction requests"));
        }
        let carried = summary.as_deref().map(part_summary_item);
        let mut budget = request_budget - carried.as_ref().map_or(0, |item| scaled(tokens(item)));
        let mut no_summary = 0usize;
        let mut stream_retries = 0;
        let (end, text) = loop {
            if budget < MIN_PIECE_TOKENS {
                return Err(too_long("a history piece does not fit the model's window"));
            }
            let end = piece_end(&items, &t, at, kept_from, budget);
            let used: i64 = t[at..end].iter().sum();
            let mut input: Vec<ResponseItemEnvelope> = envelopes[..start].to_vec();
            input.extend(carried.clone().map(ResponseItemEnvelope::new));
            if used > budget {
                // One group of items larger than a request: clip its texts.
                let share = |n: i64| (n as f64 / used as f64 * budget as f64 / scale) as i64;
                input.extend(
                    (at..end).map(|i| ResponseItemEnvelope::new(clip_item(&items[i], share(t[i])))),
                );
            } else {
                input.extend_from_slice(&envelopes[at..end]);
            }
            input.push(ResponseItemEnvelope::new(part_instruction(
                compact_prompt,
                carried.is_some(),
            )));
            let mut part_history = history.clone();
            part_history.replace_annotated(input);
            let (prompt_input, _) = crate::compact::compaction_prompt_input(
                sess,
                step_context,
                &part_history,
                /*budget_audio*/ false,
            )
            .await;
            let last_resort;
            let prompt = crate::compact::compaction_prompt(
                step_context,
                prompt_input,
                fallback_instructions,
                if no_summary >= NO_SUMMARY_RETRIES {
                    last_resort = shape.without_tools();
                    &last_resort
                } else {
                    shape
                },
            );
            match drain_unrecorded(
                request,
                sess,
                step_context,
                client_session,
                responses_metadata,
                &Arc::new(prompt),
            )
            .await
            {
                Ok((output, _)) => match summary_of(&output) {
                    Some(text) => break (end, text),
                    None if no_summary < NO_SUMMARY_RETRIES => {
                        warn!("a compaction part returned no summary; asking again");
                        no_summary += 1;
                    }
                    None => {
                        return Err(CodexErr::Stream(
                            "a compaction part returned no summary".to_owned(),
                        ));
                    }
                },
                Err(e) if matches!(e.details(), CodexErrorDetails::ContextWindowExceeded) => {
                    budget /= 2;
                    warn!(budget, "a history piece overflowed the window; halving it");
                }
                Err(e) if stream_retries < max_retries => {
                    stream_retries += 1;
                    let Some(delay) = e.retry_delay(stream_retries) else {
                        return Err(e);
                    };
                    warn!(stream_retries, "a compaction part failed ({e}); retrying");
                    tokio::time::sleep(delay).await;
                }
                Err(e) => return Err(e),
            }
        };
        info!(
            piece = pieces,
            from = at,
            to = end,
            "summarized a part of the history"
        );
        summary = Some(text);
        at = end;
    }
    let summary = summary.unwrap_or_default();
    let mut kept = envelopes[kept_from..].to_vec();
    remove_orphan_outputs(&mut kept);
    Ok(PartsCompaction { summary, kept })
}

fn too_long(message: &str) -> CodexErr {
    warn!("{message}");
    CodexErr::ContextWindowExceeded
}

#[cfg(test)]
#[path = "compact_chunked_tests.rs"]
mod tests;
