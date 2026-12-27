use crate::context::UserGoalUpdate;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use crate::Prompt;
use crate::client::ModelClientSession;
use crate::client::SamplingOptions;
use crate::client_common::ResponseEvent;
use crate::client_common::SamplingEvent;
use crate::compact_pending_input::is_retained_pending_mail;
use crate::compact_remote_v2::retained_client_items;
use crate::context::BaseInstructionsFragment;
use crate::context::CompactionSummary;
use crate::context::ContextualUserFragment;
use crate::context::world_state::ActiveInputContext;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::context::world_state::split_prefix_updates;
use crate::context_manager::ContextManager;
use crate::context_manager::updates::merge_world_state_updates;
use crate::hook_runtime::PostCompactHookOutcome;
use crate::hook_runtime::PreCompactHookOutcome;
use crate::hook_runtime::run_post_compact_hooks;
use crate::hook_runtime::run_pre_compact_hooks;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_response_stream_error;
use crate::responses_retry::terminal_error_event;
use crate::session::FileAudioDurations;
use crate::session::RequestEffortUsage;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::get_last_assistant_message_from_turn;
use crate::session::turn_context::TurnContext;
use crate::state::AutoCompactWindowIds;
use codex_analytics::CodexCompactionEvent;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionStatus;
use codex_analytics::CompactionStrategy;
use codex_analytics::CompactionTrigger;
use codex_analytics::now_unix_seconds;
use codex_async_utils::OrCancelExt;
use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::truncate_annotated_text;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TokenUsage;
use codex_rollout_trace::InferenceTraceContext;
use codex_user_input::LocalImagePreparation;
use codex_user_input::ResolvedUserInput;
use codex_utils_output_truncation::approx_token_count;
use tracing::error;

pub use codex_prompts::SUMMARIZATION_PROMPT;
pub use codex_prompts::SUMMARY_PREFIX;
const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 20_000;

/// Thread-local policy that preserves inherited context without changing model or skill budgets.
/// Insert into `StartThreadOptions::thread_extension_init` to disable automatic compaction.
pub struct AutoCompactionDisabled;

/// Metadata for a new compaction checkpoint, kept separate from its replacement history.
///
/// `Session::replace_compacted_history` assigns missing item IDs before constructing the persisted
/// `CompactedItem`, ensuring the live and persisted histories remain identical.
pub(crate) struct CompactedHistoryMetadata {
    pub(crate) input_goal_ids: HashSet<ResponseItemId>,
    pub(crate) message: String,
    pub(crate) window_number: u64,
    pub(crate) window_ids: AutoCompactWindowIds,
    pub(crate) compaction_response_id: Option<String>,
    pub(crate) compaction_model_hash: Option<String>,
    pub(crate) reviewer_compaction_hash: Option<String>,
}

/// Renders the window prefix and ordinary context with their comparison baseline.
pub(crate) async fn build_compaction_replacement_history(
    sess: &Session,
    step_context: &StepContext,
    world_state: &WorldState,
    compacted_history: Vec<ResponseItemEnvelope>,
) -> (Vec<ResponseItemEnvelope>, WorldStateSnapshot) {
    let (updates, snapshot) = sess
        .build_initial_context_with_world_state(step_context, world_state)
        .await;
    let (prefix, context) = split_prefix_updates(updates);
    let context = merge_world_state_updates(context);
    (
        assemble_compaction_history(compacted_history, prefix, context),
        snapshot,
    )
}

fn assemble_compaction_history(
    compacted_history: Vec<ResponseItemEnvelope>,
    prefix: Vec<ResponseItem>,
    context: Vec<ResponseItem>,
) -> Vec<ResponseItemEnvelope> {
    let history = insert_initial_context_before_last_real_user_or_summary(
        compacted_history,
        context.into_iter().map(ResponseItemEnvelope::new).collect(),
    );
    prefix
        .into_iter()
        .map(ResponseItemEnvelope::new)
        .chain(history)
        .collect()
}

pub(crate) async fn run_inline_auto_compact_task(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
    reason: CompactionReason,
    phase: CompactionPhase,
) -> CodexResult<bool> {
    let prompt = step_context
        .turn
        .config
        .compact_prompt
        .as_deref()
        .unwrap_or(SUMMARIZATION_PROMPT)
        .to_string();
    let input = vec![ResolvedUserInput::text(prompt)];

    run_compact_task_inner(
        sess,
        step_context,
        replacement_step_context,
        input,
        world_state,
        CompactionTurnMetadata::new(
            CompactionTrigger::Auto,
            reason,
            CompactionImplementation::Responses,
            phase,
        ),
    )
    .await
}

pub(crate) async fn run_compact_task(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
    input: Vec<ResolvedUserInput>,
) -> CodexResult<()> {
    run_compact_task_inner(
        sess.clone(),
        Arc::clone(&step_context),
        step_context,
        input,
        world_state,
        CompactionTurnMetadata::new(
            CompactionTrigger::Manual,
            CompactionReason::UserRequested,
            CompactionImplementation::Responses,
            CompactionPhase::StandaloneTurn,
        ),
    )
    .await?;
    Ok(())
}

async fn run_compact_task_inner(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    input: Vec<ResolvedUserInput>,
    world_state: Arc<WorldState>,
    compaction_metadata: CompactionTurnMetadata,
) -> CodexResult<bool> {
    let turn_context = Arc::clone(&step_context.turn);
    let trigger = compaction_metadata.trigger();
    let reason = compaction_metadata.reason();
    let phase = compaction_metadata.phase();
    let attempt = CompactionAnalyticsAttempt::begin(
        sess.as_ref(),
        turn_context.as_ref(),
        trigger,
        reason,
        CompactionImplementation::Responses,
        phase,
    )
    .await;
    let pre_compact_outcome = run_pre_compact_hooks(&sess, &turn_context, trigger).await;
    match pre_compact_outcome {
        PreCompactHookOutcome::Continue => {}
        PreCompactHookOutcome::Stopped => {
            let error = CodexErr::TurnAborted;
            attempt
                .track(
                    sess.as_ref(),
                    CompactionStatus::Interrupted,
                    Some(&error),
                    CompactionAnalyticsDetails::default(),
                )
                .await;
            return Err(error);
        }
    }
    let result = run_compact_task_inner_impl(
        Arc::clone(&sess),
        step_context,
        replacement_step_context,
        input,
        world_state,
        compaction_metadata,
    )
    .await;
    let status = compaction_status_from_result(&result);
    let codex_error = result.as_ref().err();
    if result.is_ok() {
        let post_compact_outcome = run_post_compact_hooks(&sess, &turn_context, trigger).await;
        if let PostCompactHookOutcome::Stopped = post_compact_outcome {
            attempt
                .track(
                    sess.as_ref(),
                    status,
                    codex_error,
                    CompactionAnalyticsDetails::default(),
                )
                .await;
            return Err(CodexErr::TurnAborted);
        }
    }
    attempt
        .track(
            sess.as_ref(),
            status,
            codex_error,
            CompactionAnalyticsDetails::default(),
        )
        .await;
    // Keep an installed checkpoint and its analytics. An inline stop hands control
    // back to the root if the deadline permits its final answer.
    let result = sess.finish_compaction(&turn_context, phase, result.map(|_| true));
    if let Err(err) = &result
        && !matches!(phase, CompactionPhase::PostTurn)
        && !matches!(err.details(), CodexErrorDetails::Interrupted)
        && !crate::tasks::ends_turn_as_interrupted(err)
    {
        sess.track_turn_codex_error(turn_context.as_ref(), err);
        // Pre-turn failures are reported after preserving the incoming prompt.
        if !matches!(phase, CompactionPhase::PreTurn) {
            let event = EventMsg::Error(terminal_error_event(err, /*message_prefix*/ None));
            sess.send_event(&turn_context, event).await;
        }
    }
    result
}

async fn run_compact_task_inner_impl(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    input: Vec<ResolvedUserInput>,
    world_state: Arc<WorldState>,
    compaction_metadata: CompactionTurnMetadata,
) -> CodexResult<String> {
    let turn_context = Arc::clone(&step_context.turn);
    let mut request = crate::hook_runtime::sampling::SamplingRequest::new(
        codex_hooks::SamplingKind::ForegroundCompaction,
    );
    let compaction_item = TurnItem::ContextCompaction(ContextCompactionItem::new());
    let defer_start = sess.defer_compaction_start(&turn_context, compaction_metadata.phase());
    if !defer_start {
        sess.emit_turn_item_started(&turn_context, &compaction_item)
            .await;
    }
    let (initial_input_for_turn, _) =
        ResolvedUserInput::into_message(&input, LocalImagePreparation::Process);
    let cache_shaped = crate::compact_chunked::applies(&step_context);
    let compact_prompt_text = input_text_only(&input);

    let mut history = sess.clone_history().await;
    let input_goal_ids = UserGoalUpdate::message_ids(history.raw_items());
    // AstrBot: the history as it is, before the compaction prompt (the parts
    // of an oversized one are replayed from it).
    let history_before_prompt = history.clone();
    let compaction_input: ResponseItem = match (cache_shaped, compact_prompt_text.as_deref()) {
        // The prompt continues the history as a developer message (on the
        // chat wire a user message in a `<system>` tag), not as the user's.
        (true, Some(text)) => crate::compact_chunked::compaction_instruction(text),
        _ => initial_input_for_turn.into(),
    };
    history.record_items(
        &[compaction_input],
        turn_context.model_info().truncation_policy.into(),
    );
    let mut fallback_instructions = sess.get_prompt_base_instructions().await;
    if let Some(text) = history
        .raw_items()
        .find_map(BaseInstructionsFragment::text_from_item)
    {
        fallback_instructions.text = text.to_owned();
    } else if history.has_tool_declarations() {
        // An incremental window has no recorded base item when its instructions are empty.
        fallback_instructions.text.clear();
    }
    // AstrBot: the request the last sampling request was, continued (same
    // tools, instructions and effort), so a prefix cache covers all of it.
    let shape = if cache_shaped {
        crate::compact_chunked::RequestShape::of_sampling(&sess, &step_context).await
    } else {
        crate::compact_chunked::RequestShape::upstream()
    };
    let window = step_context
        .settings
        .model_info
        .usable_context_window()
        .filter(|w| *w > 0);
    let history_tokens = sess.get_total_token_usage().await.max(
        history
            .estimate_token_count_with_base_instructions(&fallback_instructions)
            .unwrap_or(0),
    );

    let mut retry_state = ResponsesStreamRetryState::default();
    let mut audio_retries = 0;
    let budget_audio =
        crate::compact_audio::applies(&turn_context, &turn_context.model_info().input_modalities);
    let mut no_summary = 0usize;
    // Reuse one client session so turn-scoped state (sticky routing and websocket incremental
    // request tracking) survives retries within this compact turn.
    let mut client_session = sess.services.model_client.new_session();
    let mut in_parts = cache_shaped
        && window.is_some_and(|w| !crate::compact_chunked::fits_one_request(history_tokens, w));
    let compaction_response = loop {
        if in_parts {
            break None;
        }
        // Clone is required because of the loop
        let (turn_input, mut metadata) =
            compaction_prompt_input(&sess, &step_context, &history, budget_audio).await;
        let turn_input_len = turn_input.len();
        // The last resort for a model that keeps calling a tool: no tools.
        let last_resort;
        let prompt_shape = if no_summary >= crate::compact_chunked::NO_SUMMARY_RETRIES {
            last_resort = shape.without_tools();
            &last_resort
        } else {
            &shape
        };
        let prompt = compaction_prompt(
            &step_context,
            turn_input,
            &fallback_instructions,
            prompt_shape,
        );
        let responses_metadata = sess
            .compaction_responses_metadata(&step_context, compaction_metadata)
            .await;
        let mut prompt = Arc::new(prompt);
        let attempt_result = loop {
            let result = drain_to_completed(
                &mut request,
                &sess,
                &step_context,
                &mut client_session,
                &responses_metadata,
                &prompt,
                compaction_metadata.phase(),
                cache_shaped,
            )
            .await;
            if budget_audio
                && let Err(error) = &result
                && crate::compact_audio::retry_compaction(
                    error.details(),
                    &mut audio_retries,
                    turn_context.history_sequence_at_start,
                    &mut Arc::make_mut(&mut prompt).input,
                    &mut metadata,
                )
            {
                client_session.discard_websocket_continuation("audio_retry");
                continue;
            }
            break result;
        };

        match attempt_result {
            Ok(response) => {
                // With the tools offered, a model may call one instead of
                // summarizing; the same request again hits the cache.
                let summarized = crate::compact_chunked::summary_of(&response.output).is_some();
                if cache_shaped && !summarized {
                    if no_summary < crate::compact_chunked::NO_SUMMARY_RETRIES {
                        tracing::warn!("compaction returned no summary; asking again");
                        no_summary += 1;
                        continue;
                    }
                    // Never an earlier answer of the history as the summary.
                    return Err(CodexErr::Stream(
                        "compaction completed without a summary".to_string(),
                    ));
                }
                break Some(response);
            }
            Err(e) if matches!(e.details(), CodexErrorDetails::ContextWindowExceeded) => {
                if cache_shaped && window.is_some() {
                    // AstrBot: the oldest part is summarized, the newest kept.
                    tracing::warn!("compaction request exceeded the window; compacting in parts");
                    in_parts = true;
                    continue;
                }
                if turn_input_len > 1 {
                    // Trim from the beginning to preserve cache (prefix-based) and keep recent messages intact.
                    error!(
                        "Context window exceeded while compacting; removing oldest history item. Error: {e}"
                    );
                    history.remove_first_item();
                    retry_state = ResponsesStreamRetryState::default();
                    continue;
                }
                sess.set_total_tokens_full(turn_context.as_ref()).await;
                return Err(e);
            }
            Err(e) => {
                handle_response_stream_error(
                    &mut retry_state,
                    e,
                    &mut client_session,
                    &sess,
                    &step_context,
                    ResponsesStreamRequest::LocalCompaction(compaction_metadata.phase()),
                )
                .or_cancel(&step_context.turn_cancellation)
                .await??;
            }
        }
    };

    let (summary_suffix, new_history, compaction_response_id) = match compaction_response {
        Some(compaction_response) => {
            let history_snapshot = sess.clone_history().await;
            let summary_suffix = if matches!(compaction_metadata.phase(), CompactionPhase::PostTurn)
            {
                crate::compact_chunked::summary_of(&compaction_response.output).ok_or_else(
                    || {
                        CodexErr::Stream(
                            "Post-turn compaction completed without an assistant summary"
                                .to_string(),
                        )
                    },
                )?
            } else if cache_shaped {
                // The reply's own summary (checked above), never an older answer.
                crate::compact_chunked::summary_of(&compaction_response.output).unwrap_or_default()
            } else {
                get_last_assistant_message_from_turn(history_snapshot.raw_items())
                    .unwrap_or_default()
            };
            let summary_text = format!("{SUMMARY_PREFIX}\n{summary_suffix}");
            let new_history = replacement_from_summary(
                &history,
                &history_snapshot,
                &summary_text,
                &turn_context,
            )?;
            (
                summary_suffix,
                new_history,
                Some(compaction_response.response_id),
            )
        }
        None => {
            let responses_metadata = sess
                .compaction_responses_metadata(&step_context, compaction_metadata)
                .await;
            let compact_prompt =
                compact_prompt_text.unwrap_or_else(|| SUMMARIZATION_PROMPT.to_owned());
            let parts = crate::compact_chunked::compact_in_parts(
                &mut request,
                &sess,
                &step_context,
                &mut client_session,
                &responses_metadata,
                crate::compact_chunked::PartsRequest {
                    history: &history_before_prompt,
                    fallback_instructions: &fallback_instructions,
                    shape: &shape,
                    compact_prompt: &compact_prompt,
                    window: window.unwrap_or_default(),
                    keep_window: replacement_step_context
                        .settings
                        .model_info
                        .usable_context_window()
                        .filter(|w| *w > 0)
                        .or(window)
                        .unwrap_or_default(),
                    history_tokens,
                },
            )
            .await;
            let parts = match parts {
                Ok(parts) => parts,
                Err(e) => {
                    if matches!(e.details(), CodexErrorDetails::ContextWindowExceeded) {
                        sess.set_total_tokens_full(turn_context.as_ref()).await;
                    }
                    return Err(e);
                }
            };
            let summary_text = format!("{SUMMARY_PREFIX}\n{}", parts.summary);
            let mut summary_item = ResponseItemEnvelope::new(ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText { text: summary_text }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            });
            summary_item.set_turn_id_if_missing(&turn_context.sub_id);
            // The summary, then the newest part as it was: not compacted again.
            let mut new_history = vec![summary_item];
            new_history.extend(parts.kept);
            // Anything the session recorded while the parts were summarized.
            let recorded = sess.clone_history().await;
            let before = history_before_prompt.annotated_items().len();
            if let Some(since) = recorded.annotated_items().get(before..) {
                new_history.extend_from_slice(since);
            }
            (parts.summary, new_history, None)
        }
    };
    let summary_text = format!("{SUMMARY_PREFIX}\n{summary_suffix}");
    let rendered = world_state.render_full_with_host_roster().await;
    let (window_number, window_ids) = sess.advance_auto_compact_window().await;
    let (updates, world_state_baseline) = sess
        .assemble_initial_context(&replacement_step_context, rendered)
        .await;
    let (prefix, context) = split_prefix_updates(updates);
    let new_history =
        assemble_compaction_history(new_history, prefix, merge_world_state_updates(context));
    if defer_start {
        sess.emit_turn_item_started(&turn_context, &compaction_item)
            .await;
    }
    sess.replace_compacted_history(
        new_history,
        replacement_step_context.to_turn_context_item(),
        world_state_baseline,
        /*rejected_audio_file_ids*/ Default::default(),
        CompactedHistoryMetadata {
            input_goal_ids,
            message: summary_text,
            window_number,
            window_ids,
            compaction_response_id,
            compaction_model_hash: turn_context.model_info().comp_hash.clone(),
            reviewer_compaction_hash: None,
        },
    )
    .await;
    sess.recompute_token_usage(&replacement_step_context.turn)
        .await;

    sess.emit_turn_item_completed(&turn_context, compaction_item)
        .await;
    Ok(summary_suffix)
}

/// Upstream's replacement history: the user messages and the summary
/// (pending mail placed by its sequence).
fn replacement_from_summary(
    history: &ContextManager,
    history_snapshot: &ContextManager,
    summary_text: &str,
    turn_context: &TurnContext,
) -> CodexResult<Vec<ResponseItemEnvelope>> {
    let mut new_history = build_compacted_history(history_snapshot, summary_text);
    if let Some(summary_item) = new_history.last_mut() {
        // This replacement history skips `record_conversation_items`; only the appended summary
        // belongs to this compaction turn.
        summary_item.set_turn_id_if_missing(&turn_context.sub_id);
    }
    // Use the final compactor input, so an overflow retry cannot restore discarded input.
    let pending_sequence =
        crate::compact_pending_input::pending_mail_sequence(history.annotated_items());
    if let Some(first) = pending_sequence {
        let summary = new_history
            .pop()
            .ok_or_else(|| CodexErr::Fatal("local compaction summary is missing".to_string()))?;
        // A client may also have explicitly retained this mail. Use the final
        // compactor input for pending mail so each delivery appears once.
        new_history.retain(|item| !is_retained_pending_mail(item, first));
        new_history.extend(
            history
                .annotated_items()
                .iter()
                .filter(|envelope| is_retained_pending_mail(envelope, first))
                .cloned(),
        );
        new_history.sort_by_key(|envelope| {
            envelope
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.history_sequence)
        });
        new_history = crate::compact_remote_v2::truncate_retained_messages_for_remote_compaction(
            &ActiveInputContext::from_history(history_snapshot),
            new_history,
            COMPACT_USER_MESSAGE_MAX_TOKENS,
            &history.file_audio_durations,
        );
        new_history =
            crate::compact_pending_input::insert_summary(new_history, summary, pending_sequence);
    }
    Ok(new_history)
}

/// AstrBot: the text of a compaction input that is text only.
fn input_text_only(input: &[ResolvedUserInput]) -> Option<String> {
    let mut texts = Vec::new();
    for item in input {
        texts.push(item.as_text()?.to_owned());
    }
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

/// The input items of a compaction request over `history`, prepared as
/// sampling prepares its own.
pub(crate) async fn compaction_prompt_input(
    sess: &Session,
    step_context: &StepContext,
    history: &ContextManager,
    budget_audio: bool,
) -> (Vec<ResponseItem>, Vec<Option<CodexHarnessMetadata>>) {
    let mut prompt_history = history.clone();
    // AstrBot: as for sampling, no other identity's encrypted history.
    prompt_history.strip_foreign_encrypted_content(&sess.encryption_provenance().await);
    let mut turn_input = prompt_history
        .for_prompt_annotated(
            &step_context.settings.model_info.input_modalities,
            sess.services.image_store.as_ref(),
        )
        .await;
    if budget_audio {
        crate::compact_audio::trim_request(&mut turn_input, &history.file_audio_durations);
    }
    let (mut turn_input, metadata): (Vec<_>, Vec<_>) = turn_input
        .into_iter()
        .map(|entry| (entry.item, entry.metadata))
        .unzip();
    sess.services
        .executed_tool_calls
        .attach_to_compaction_prompt(&mut turn_input);
    (turn_input, metadata)
}

/// A compaction request over `input`.
pub(crate) fn compaction_prompt(
    step_context: &StepContext,
    input: Vec<ResponseItem>,
    fallback_instructions: &BaseInstructions,
    shape: &crate::compact_chunked::RequestShape,
) -> Prompt {
    let base_instructions = if input
        .iter()
        .any(|item| BaseInstructionsFragment::text_from_item(item).is_some())
    {
        BaseInstructions {
            text: String::new(),
            provenance: None,
        }
    } else {
        fallback_instructions.clone()
    };
    Prompt {
        input,
        tools: Arc::clone(&shape.tools),
        parallel_tool_calls: shape.parallel_tool_calls,
        base_instructions,
        prompt_cache_ttl: step_context.turn.prompt_cache_ttl,
        cyber_access_program: step_context.turn.cyber_access_program,
        max_output_tokens: shape.max_output_tokens,
        ..Default::default()
    }
}

pub(crate) struct CompactionAnalyticsAttempt {
    thread_id: String,
    turn_id: String,
    trigger: CompactionTrigger,
    reason: CompactionReason,
    implementation: CompactionImplementation,
    phase: CompactionPhase,
    active_context_tokens_before: i64,
    started_at: u64,
    start_instant: Instant,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CompactionAnalyticsDetails {
    pub(crate) active_context_tokens_before: Option<i64>,
    pub(crate) retained_image_count: Option<usize>,
    pub(crate) compaction_summary_tokens: Option<i64>,
    pub(crate) cached_input_tokens: Option<i64>,
    pub(crate) cache_write_input_tokens: Option<i64>,
}

impl CompactionAnalyticsAttempt {
    pub(crate) async fn begin(
        sess: &Session,
        turn_context: &TurnContext,
        trigger: CompactionTrigger,
        reason: CompactionReason,
        implementation: CompactionImplementation,
        phase: CompactionPhase,
    ) -> Self {
        let active_context_tokens_before = sess.get_total_token_usage().await;
        Self {
            thread_id: sess.thread_id.to_string(),
            turn_id: turn_context.sub_id.clone(),
            trigger,
            reason,
            implementation,
            phase,
            active_context_tokens_before,
            started_at: now_unix_seconds(),
            start_instant: Instant::now(),
        }
    }

    pub(crate) async fn track(
        self,
        sess: &Session,
        status: CompactionStatus,
        codex_error: Option<&CodexErr>,
        details: CompactionAnalyticsDetails,
    ) {
        let CompactionAnalyticsDetails {
            active_context_tokens_before,
            retained_image_count,
            compaction_summary_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
        } = details;
        let active_context_tokens_before =
            active_context_tokens_before.unwrap_or(self.active_context_tokens_before);
        let active_context_tokens_after = sess.get_total_token_usage().await;
        sess.services
            .analytics_events_client
            .track_compaction(CodexCompactionEvent {
                thread_id: self.thread_id,
                turn_id: self.turn_id,
                trigger: self.trigger,
                reason: self.reason,
                implementation: self.implementation,
                phase: self.phase,
                strategy: CompactionStrategy::Memento,
                status,
                codex_error_kind: codex_error.map(Into::into),
                codex_error_http_status_code: codex_error
                    .and_then(CodexErr::http_status_code_value),
                usage_limit_window_minutes: codex_error.and_then(|error| match error.details() {
                    CodexErrorDetails::UsageLimitReached(error) => error.limit_window_minutes,
                    _ => None,
                }),
                active_context_tokens_before,
                active_context_tokens_after,
                retained_image_count,
                compaction_summary_tokens,
                cached_input_tokens,
                cache_write_input_tokens,
                started_at: self.started_at,
                completed_at: now_unix_seconds(),
                duration_ms: Some(
                    u64::try_from(self.start_instant.elapsed().as_millis()).unwrap_or(u64::MAX),
                ),
            });
    }
}

pub(crate) fn compaction_status_from_result<T>(result: &CodexResult<T>) -> CompactionStatus {
    match result {
        Ok(_) => CompactionStatus::Completed,
        Err(err)
            if matches!(
                err.details(),
                CodexErrorDetails::Interrupted | CodexErrorDetails::SessionBudgetExceeded
            ) || crate::tasks::ends_turn_as_interrupted(err) =>
        {
            CompactionStatus::Interrupted
        }
        Err(_) => CompactionStatus::Failed,
    }
}

pub fn content_items_to_text(content: &[ContentItem]) -> Option<String> {
    let mut pieces = Vec::new();
    for item in content {
        match item {
            ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                if !text.is_empty() {
                    pieces.push(text.as_str());
                }
            }
            ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => {}
        }
    }
    if pieces.is_empty() {
        None
    } else {
        Some(pieces.join("\n"))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CompactedUserMessage<'a> {
    // Flattened text is only for budgeting and recognizing summaries. The
    // output is built from original parts, never reconstructed from this text.
    // Borrow from the history snapshot until selected output is materialized.
    message: String,
    original: &'a ResponseItem,
    harness_metadata: Option<&'a CodexHarnessMetadata>,
}

#[cfg(test)]
pub(crate) fn collect_user_messages(items: &[ResponseItem]) -> Vec<CompactedUserMessage<'_>> {
    items
        .iter()
        .filter_map(|item| compacted_user_message(item, /*harness_metadata*/ None))
        .collect()
}

fn annotated_user_messages(
    items: &[ResponseItemEnvelope],
) -> impl DoubleEndedIterator<Item = (usize, CompactedUserMessage<'_>)> {
    items.iter().enumerate().filter_map(|(position, envelope)| {
        let message = compacted_user_message(&envelope.item, envelope.metadata.as_ref())?;
        Some((position, message))
    })
}

fn compacted_user_message<'a>(
    item: &'a ResponseItem,
    harness_metadata: Option<&'a CodexHarnessMetadata>,
) -> Option<CompactedUserMessage<'a>> {
    let Some(TurnItem::UserMessage(user)) = crate::event_mapping::parse_turn_item(item) else {
        return None;
    };
    let message = user.message();
    if is_summary_message(&message) {
        return None;
    }
    Some(CompactedUserMessage {
        message,
        original: item,
        harness_metadata,
    })
}

pub(crate) fn is_summary_message(message: &str) -> bool {
    message.starts_with(format!("{SUMMARY_PREFIX}\n").as_str())
}

pub(crate) fn is_real_user_or_agent_message(item: &ResponseItem) -> bool {
    if let ResponseItem::AgentMessage { content, .. } = item {
        return !matches!(
            content.first(),
            Some(AgentMessageInputContent::InputText { text })
                if text.starts_with("Message Type: FINAL_ANSWER\n")
        );
    }
    matches!(item, ResponseItem::Message { role, .. } if role == "user")
        && matches!(
            crate::event_mapping::parse_turn_item(item),
            Some(TurnItem::UserMessage(user)) if !is_summary_message(&user.message())
        )
}

/// Inserts canonical initial context into compacted replacement history at the
/// model-expected boundary.
///
/// Placement rules:
/// - Prefer immediately before the last real user, agent message, or retained standalone output.
/// - If no real user messages remain, insert before the compaction summary so
///   the summary stays last.
/// - If there are no user messages, insert before the last compaction item so
///   that item remains last (remote compaction may return only compaction items).
/// - If there are no user messages or compaction items, append the context.
pub(crate) fn insert_initial_context_before_last_real_user_or_summary(
    mut compacted_history: Vec<ResponseItemEnvelope>,
    initial_context: Vec<ResponseItemEnvelope>,
) -> Vec<ResponseItemEnvelope> {
    let mut last_user_or_summary_index = None;
    let mut last_real_user_index = None;
    for (i, item) in compacted_history.iter().enumerate().rev() {
        if crate::compact_retained_tool_outputs::is_retained_tool_output(item)
            || is_real_user_or_agent_message(&item.item)
        {
            last_real_user_index = Some(i);
            break;
        }
        // Compaction summaries are encoded as user messages, so track both:
        // the last real user message (preferred insertion point) and the last
        // user-message-like item (fallback summary insertion point).
        if matches!(
            crate::event_mapping::parse_turn_item(&item.item),
            Some(TurnItem::UserMessage(_))
        ) {
            last_user_or_summary_index.get_or_insert(i);
        }
    }
    let last_compaction_index = compacted_history
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, item)| {
            matches!(
                &item.item,
                ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
            )
            .then_some(i)
        });
    let insertion_index = last_real_user_index
        .or(last_user_or_summary_index)
        .or(last_compaction_index);

    // Re-inject canonical context from the current session since we stripped it
    // from the pre-compaction history. Prefer placing it before the last real
    // user message; if there is no real user message left, place it before the
    // summary or compaction item so the compaction item remains last.
    if let Some(insertion_index) = insertion_index {
        compacted_history.splice(insertion_index..insertion_index, initial_context);
    } else {
        compacted_history.extend(initial_context);
    }

    compacted_history
}

pub(crate) fn build_compacted_history(
    history: &ContextManager,
    summary_text: &str,
) -> Vec<ResponseItemEnvelope> {
    build_compacted_history_with_limit(
        &ActiveInputContext::from_history(history),
        history.annotated_items(),
        summary_text,
        COMPACT_USER_MESSAGE_MAX_TOKENS,
        &history.file_audio_durations,
    )
}

fn build_compacted_history_with_limit(
    active: &ActiveInputContext<'_>,
    items: &[ResponseItemEnvelope],
    summary_text: &str,
    max_tokens: usize,
    audio_durations: &FileAudioDurations,
) -> Vec<ResponseItemEnvelope> {
    // An injected user message can qualify under both budgets. Its position
    // identifies the occurrence even if another message has the same client ID.
    let mut selected = retained_client_items(
        items,
        audio_durations,
        ResponseItemEnvelope::is_always_retained,
        /*window_features*/ None,
    );
    if max_tokens > 0 {
        let mut remaining = max_tokens;
        for (position, message) in annotated_user_messages(items).rev() {
            if remaining == 0 {
                break;
            }
            let tokens = approx_token_count(&message.message);
            let ResponseItem::Message {
                id,
                content,
                internal_chat_message_metadata_passthrough,
                ..
            } = message.original
            else {
                continue;
            };
            // A user already selected by retained_client_items is explicitly pinned.
            if selected.contains_key(&position) {
                continue;
            }
            let mut harness_metadata = message.harness_metadata.cloned();
            if let Some(metadata) = &mut harness_metadata {
                metadata.file_audio_transcripts.clear();
                metadata.inline_audio_transcripts.clear();
            }
            let preserve_content = tokens <= remaining
                && content
                    .iter()
                    .all(|part| matches!(part, ContentItem::InputText { .. }));
            let mut item = ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: id.clone(),
                role: "user".to_owned(),
                content: if preserve_content {
                    content.clone()
                } else {
                    Vec::new()
                },
                phase: None,
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.clone(),
            };
            if !preserve_content {
                // Select text and its annotations by the same source index.
                // Do not clone discarded images/audio or infer their text's source.
                let metadata = internal_chat_message_metadata_passthrough.as_ref();
                let mut parts: Vec<_> = crate::event_mapping::user_input_parts(content)
                    .filter_map(|(index, part)| {
                        let ContentItem::InputText { text } = part else {
                            return None;
                        };
                        let kind = metadata
                            .and_then(|metadata| metadata.content_item_kinds.as_ref())
                            .and_then(|kinds| kinds.get(index))
                            .cloned()
                            .unwrap_or_else(|| ContentItemKind("unknown".to_string()));
                        let source = metadata
                            .and_then(|metadata| metadata.content_item_metadata.as_ref())
                            .and_then(|sources| sources.get(index))
                            .cloned()
                            .unwrap_or_default();
                        Some(AnnotatedContent::text(text, kind, source))
                    })
                    .collect();
                if parts.is_empty() {
                    // Preserve the existing empty-text fallback for media-only input.
                    parts.push(AnnotatedContent::new(
                        ContentItem::InputText {
                            text: String::new(),
                        },
                        ContentItemKind("unknown".to_string()),
                    ));
                }
                set_annotated_content(&mut item, truncate_annotated_text(parts, remaining));
            }
            if tokens > remaining
                && let Some(metadata) = &mut harness_metadata
            {
                metadata.mark_retained_sources_incomplete();
            }
            selected.insert(
                position,
                ResponseItemEnvelope {
                    item,
                    metadata: harness_metadata,
                },
            );
            remaining = remaining.saturating_sub(tokens);
        }
    }
    active.retain(items, &mut selected);
    let mut history: Vec<_> = selected.into_values().collect();

    let summary_text = if summary_text.is_empty() {
        "(no summary available)".to_string()
    } else {
        summary_text.to_string()
    };

    history.push(ResponseItemEnvelope::new(ContextualUserFragment::into(
        CompactionSummary::new(summary_text),
    )));

    history
}

struct CompactionResponse {
    response_id: String,
    output: Vec<ResponseItem>,
}

#[allow(clippy::too_many_arguments)]
async fn drain_to_completed(
    request: &mut crate::hook_runtime::sampling::SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    responses_metadata: &CodexResponsesMetadata,
    prompt: &Arc<Prompt>,
    phase: CompactionPhase,
    cache_shaped: bool,
) -> CodexResult<CompactionResponse> {
    let turn_context = step_context.turn.as_ref();
    let mut includes_reasoning = turn_context.model_info().use_responses_lite;
    let cancellation = &step_context.turn_cancellation;
    let mut stream = request
        .open(
            sess,
            step_context,
            &turn_context.model_info().slug,
            cancellation,
            // The step's settings, as its sampling requests use them: the
            // effort is part of the prompt, so it must not change.
            client_session.open_model_response(
                prompt,
                &step_context.settings.model_info,
                &step_context.session_telemetry,
                SamplingOptions {
                    reasoning_effort: sess
                        .reasoning_effort_for_request(
                            &step_context.settings,
                            RequestEffortUsage::Compaction,
                        )
                        .await,
                    reasoning_summary: step_context.settings.reasoning_summary,
                    service_tier: step_context.settings.service_tier.clone(),
                },
                responses_metadata,
                // Rollout tracing currently models remote compaction only; local compaction streams
                // are left untraced until the reducer has a first-class local compaction lifecycle.
                &InferenceTraceContext::disabled(),
            ),
        )
        .or_cancel(cancellation)
        .await??;
    let mut output = Vec::new();
    loop {
        let Some(SamplingEvent { event, hook_output }) = stream.next_for_turn(cancellation).await
        else {
            return Err(CodexErr::Stream(
                "stream closed before response.completed".into(),
            ));
        };
        match event {
            // Keep each attempt isolated until the response completes successfully.
            Ok(ResponseEvent::OutputItemDone(item)) => output.push(item),
            Ok(ResponseEvent::ServerReasoningIncluded(included)) => {
                includes_reasoning = included;
            }
            Ok(ResponseEvent::RateLimits(snapshot)) => {
                sess.update_rate_limits(turn_context, snapshot).await;
            }
            Ok(ResponseEvent::Completed {
                response_id,
                token_usage,
                usage_metadata,
                ..
            }) => {
                // AstrBot: the output is also returned. A reply that called a
                // tool is never recorded (its call would stay without an
                // output); one shaped for the cache only with its summary (a
                // reply without one is asked again, and must not stay in the
                // history should compaction fail). Upstream's records the rest.
                let record = if cache_shaped {
                    crate::compact_chunked::summary_of(&output).is_some()
                } else {
                    !crate::compact_chunked::calls_a_tool(&output)
                };
                if !matches!(phase, CompactionPhase::PostTurn) && record {
                    for item in output.iter().cloned() {
                        sess.record_annotated_conversation_items(
                            turn_context,
                            turn_context.model_info(),
                            vec![ResponseItemEnvelope {
                                item,
                                metadata: Some(CodexHarnessMetadata {
                                    compaction_output: true,
                                    ..Default::default()
                                }),
                            }],
                        )
                        .await;
                    }
                }
                sess.record_observed_response_completed(
                    turn_context,
                    /*sampling_settings*/ None,
                    &response_id,
                    token_usage.as_ref(),
                    usage_metadata.as_ref(),
                )
                .await;
                sess.update_token_usage_info(
                    turn_context,
                    crate::client_common::SamplingUsage {
                        provider: token_usage,
                        charge: hook_output,
                    },
                    includes_reasoning,
                )
                .await?;
                return Ok(CompactionResponse {
                    response_id,
                    output,
                });
            }
            Ok(_) => continue,
            Err(e) => {
                if let CodexErrorDetails::ResponseIncomplete(incomplete) = e.details() {
                    sess.record_incomplete_response_usage(
                        turn_context,
                        /*sampling_settings*/ None,
                        incomplete,
                        hook_output,
                    )
                    .await;
                    sess.send_token_count_event(turn_context).await;
                }
                return Err(e);
            }
        }
    }
}

/// AstrBot: streams one request and returns its output and reported usage
/// without recording anything in the session (no history items, no token
/// usage): a partial summary of an oversized history belongs only to the
/// final compaction prompt (`compact_chunked`), and a cache warm-up to
/// nothing (`prompt_cache_warm`).
pub(crate) async fn drain_unrecorded(
    request: &mut crate::hook_runtime::sampling::SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    responses_metadata: &CodexResponsesMetadata,
    prompt: &Arc<Prompt>,
) -> CodexResult<(Vec<ResponseItem>, Option<TokenUsage>)> {
    let turn_context = step_context.turn.as_ref();
    let cancellation = &step_context.turn_cancellation;
    let mut stream = request
        .open(
            sess,
            step_context,
            &turn_context.model_info().slug,
            cancellation,
            // The step's settings, as its sampling requests use them: the
            // effort is part of the prompt, so it must not change.
            client_session.open_model_response(
                prompt,
                &step_context.settings.model_info,
                &step_context.session_telemetry,
                SamplingOptions {
                    reasoning_effort: sess
                        .reasoning_effort_for_request(
                            &step_context.settings,
                            RequestEffortUsage::Compaction,
                        )
                        .await,
                    reasoning_summary: step_context.settings.reasoning_summary,
                    service_tier: step_context.settings.service_tier.clone(),
                },
                responses_metadata,
                &InferenceTraceContext::disabled(),
            ),
        )
        .or_cancel(cancellation)
        .await??;
    let mut output = Vec::new();
    loop {
        let Some(SamplingEvent { event, .. }) = stream.next_for_turn(cancellation).await else {
            return Err(CodexErr::Stream(
                "stream closed before response.completed".into(),
            ));
        };
        match event {
            Ok(ResponseEvent::OutputItemDone(item)) => output.push(item),
            Ok(ResponseEvent::RateLimits(snapshot)) => {
                sess.update_rate_limits(turn_context, snapshot).await;
            }
            Ok(ResponseEvent::Completed { token_usage, .. }) => return Ok((output, token_usage)),
            Ok(_) => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;
