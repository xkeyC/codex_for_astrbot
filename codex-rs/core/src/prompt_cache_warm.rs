//! AstrBot: fills a chat provider's prefix cache with an idle thread's
//! history, so the thread's next turn only processes what it adds.
//!
//! A local server drops a thread's cached state in time, and a changed
//! system prompt makes all of it useless. The request is the next sampling
//! request without its new input: the same instructions, tools and reasoning
//! effort and the history as it is. Nothing is appended, because a server
//! that keeps its state at the end of a prompt can then resume exactly
//! there. The answer is one token long and thrown away: neither the history
//! nor the thread's token usage changes, and no turn is started.

use std::sync::Arc;

use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_hooks::SamplingKind;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::TokenUsage;
use tokio_util::sync::CancellationToken;

use crate::compact::compaction_prompt;
use crate::compact::compaction_prompt_input;
use crate::compact::drain_unrecorded;
use crate::compact_chunked::RequestShape;
use crate::context::BaseInstructionsFragment;
use crate::hook_runtime::sampling::SamplingRequest;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::session::session::Session;

impl Session {
    /// Sends the thread's history once for the provider to cache, and returns
    /// the usage the provider reported (`None`: nothing to send yet).
    ///
    /// The caller keeps turns from starting meanwhile; one that does start is
    /// unaffected, but then shares the server with this request.
    pub(crate) async fn warm_prompt_cache(self: &Arc<Self>) -> CodexResult<Option<TokenUsage>> {
        // Its task, not the slot: a turn (a compaction) reports its end a moment
        // before the slot is free.
        let running = self
            .active_turn
            .lock()
            .await
            .as_ref()
            .is_some_and(|turn| turn.task.is_some());
        if running {
            return Err(CodexErr::InvalidRequest(
                "the thread is running a turn".to_string(),
            ));
        }
        let history = self.clone_history().await;
        if history.raw_items().len() == 0 {
            return Ok(None);
        }
        let cancellation = CancellationToken::new();
        // Dropping this future (the host gave up) ends the request too.
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let turn = self
            .new_startup_prewarm_turn_with_sub_id(uuid::Uuid::now_v7().to_string())
            .await;
        // Only the chat wire takes an output limit; elsewhere this would be a
        // whole answer, paid for and thrown away.
        if crate::provider_compaction::chat_wire_options(&turn.config).is_none() {
            return Err(CodexErr::InvalidRequest(
                "only a provider on the chat wire has a prompt cache to warm".to_string(),
            ));
        }
        let step = self.capture_step_context(turn, &cancellation).await?;
        let mut instructions = self.get_prompt_base_instructions().await;
        if history
            .raw_items()
            .find_map(BaseInstructionsFragment::text_from_item)
            .is_none()
            && history.has_tool_declarations()
        {
            instructions.text.clear();
        }
        let shape = RequestShape {
            max_output_tokens: Some(1),
            ..RequestShape::of_sampling(self, &step).await
        };
        let (input, _) =
            compaction_prompt_input(self, &step, &history, /*budget_audio*/ false).await;
        let prompt = Arc::new(compaction_prompt(&step, input, &instructions, &shape));
        let metadata = self
            .compaction_responses_metadata(
                &step,
                CompactionTurnMetadata::new(
                    CompactionTrigger::Manual,
                    CompactionReason::UserRequested,
                    CompactionImplementation::Responses,
                    CompactionPhase::StandaloneTurn,
                ),
            )
            .await;
        let mut client_session = self.services.model_client.new_session();
        let (_, usage) = drain_unrecorded(
            &mut SamplingRequest::new(SamplingKind::ForegroundCompaction),
            self,
            &step,
            &mut client_session,
            &metadata,
            &prompt,
        )
        .await?;
        Ok(usage)
    }
}
