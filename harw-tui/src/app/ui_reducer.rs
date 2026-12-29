//! Presentation changes shared by the foreground and parked-turn loops.
//! The caller supplies clock readings. Reduction has no terminal, model,
//! approval or cancellation side effects. Dispatch performs the returned
//! effect after the state transition, before accepting another input.

use super::*;

pub(super) enum UiEvent<'a> {
    Start(CancelToken, ModelRetryProgress),
    Finish { failed: bool },
    Interrupt(Instant),
    CancelAndArmExit(Instant),
    Preview(Preview<'a>),
    ClearTranscript,
    OpenOverlay(Box<dyn OverlayView>),
}

pub(super) enum Preview<'a> {
    Text(&'a str),
    Reasoning(&'a str),
    ReasoningCommitted,
}

enum Effect {
    None,
    Cancel(CancelToken),
    RefreshOverlay,
}

impl ChatApp {
    pub(super) fn dispatch_ui(&mut self, event: UiEvent<'_>) {
        match self.reduce_ui(event) {
            Effect::None => {}
            Effect::Cancel(token) => token.cancel(CancelReason::User),
            Effect::RefreshOverlay => self.queue_overlay_refresh(),
        }
    }

    fn reduce_ui(&mut self, event: UiEvent<'_>) -> Effect {
        match event {
            UiEvent::Start(token, retry) => {
                self.turn_ui.start(token, retry);
                turn_safety::begin_turn(self);
                let label = self.admitted_root_label(self.session_id.as_str());
                self.monitoring.agent_monitor.begin_surface_root(
                    self.session_id.as_str(),
                    label.as_deref().unwrap_or("assistant"),
                );
            }
            UiEvent::Finish { failed } => {
                let cancelled = self.turn_ui.cancel_requested_at.is_some();
                self.monitoring.agent_monitor.finish_surface_root(
                    self.session_id.as_str(),
                    cancelled,
                    failed && !cancelled,
                );
                self.conversation.reasoning_feed.push_finished(
                    self.session_id.as_str(),
                    "assistant",
                    !cancelled && !failed,
                );
                // Capture the reason for a late TurnAborted before releasing
                // the handle. Preserve queued input across every outcome.
                turn_safety::end_turn(self);
                self.turn_ui.finish();
            }
            UiEvent::Interrupt(at) => return self.turn_ui.interrupt(at, false),
            UiEvent::CancelAndArmExit(at) => {
                self.session_ui.pending_quit = Some(QuitArm {
                    label: "Ctrl+C",
                    at,
                });
                return self.turn_ui.interrupt(at, true);
            }
            UiEvent::Preview(delta) => {
                self.conversation.preview(self.session_id.as_str(), delta);
                self.monitoring
                    .show_stream(self.session_id.as_str(), &self.conversation);
            }
            UiEvent::ClearTranscript => {
                self.conversation.clear_visible_history();
                self.clear_live_slot_cells();
                self.interaction.ctrl_o_expand_last_armed = false;
                self.viewport.scroll.force_follow();
            }
            UiEvent::OpenOverlay(view) => {
                self.session_ui.open_view(view);
                return Effect::RefreshOverlay;
            }
        }
        Effect::None
    }
}

impl TurnUi {
    fn start(&mut self, token: CancelToken, retry: ModelRetryProgress) {
        self.active_cancel = Some(token);
        self.provider_retry = Some(retry);
        self.cancel_requested_at = None;
        self.queue_kept_at = None;
    }

    fn finish(&mut self) {
        self.active_cancel = None;
        self.provider_retry = None;
        self.cancel_requested_at = None;
        self.queue_kept_at = None;
    }

    fn interrupt(&mut self, at: Instant, exiting: bool) -> Effect {
        let Some(token) = self.active_cancel.clone() else {
            return Effect::None;
        };
        if !exiting {
            self.cancel_requested_at = Some(at);
        }
        if !self.deferred_input.is_empty() || !self.pending_turns.is_empty() {
            self.queue_kept_at = Some(at);
        }
        Effect::Cancel(token)
    }
}

impl ConversationUi {
    fn preview(&mut self, session: &str, delta: Preview<'_>) {
        match delta {
            Preview::Text(text) => self.live_stream.push_str(text),
            Preview::ReasoningCommitted => self.live_reasoning.clear(),
            Preview::Reasoning(text) => {
                self.reasoning_feed
                    .push_reasoning(session, "assistant", text);
                self.live_reasoning.push_str(text);
                // Keep a character-aligned tail, even for one oversized chunk.
                if let Some((offset, last)) = self
                    .live_reasoning
                    .char_indices()
                    .rev()
                    .nth(LIVE_REASONING_MAX_CHARS)
                {
                    self.live_reasoning.drain(..offset + last.len_utf8());
                }
            }
        }
    }

    fn clear_visible_history(&mut self) {
        self.projection = Default::default();
        self.cells.clear();
        self.tool_cells.clear();
        self.open_tool_group = None;
        self.activity = activity_glue::ActivityGlue::default();
        self.last_shown_plan = None;
        self.live_stream.clear();
        self.live_reasoning.clear();
        self.reasoning_feed.clear();
    }
}

impl MonitoringUi {
    fn show_stream(&mut self, session: &str, conversation: &ConversationUi) {
        self.agent_monitor.sync_surface_root_stream(
            session,
            "assistant",
            &conversation.live_reasoning,
            &conversation.live_stream,
        );
    }
}

impl InteractionUi {
    pub(super) fn dismiss_popups(&mut self) {
        self.command_popup = None;
        self.mention_popup = None;
    }
}

impl SessionUi {
    fn open_view(&mut self, view: Box<dyn OverlayView>) {
        self.overlay_generation = self.overlay_generation.wrapping_add(1);
        self.overlay = Some(Overlay::View(view));
    }
}

impl ViewportRenderer {
    pub(super) fn measure_history(&self, lines: usize, rows: u16, width: u16) -> usize {
        self.last_history_total_lines.set(lines);
        self.last_history_visible_rows.set(rows);
        self.scroll.sync_layout(lines, rows.into(), width)
    }
}

impl ApprovalUi {
    /// The prompt and its visible choices always belong to the same request.
    pub(super) fn replace_host_permit(
        &mut self,
        prompt: HostPermitPrompt,
        dialog: ChoiceDialog,
    ) -> Option<HostPermitPrompt> {
        self.pending_host_permit_dialog = Some(dialog);
        self.pending_host_permit.replace(prompt)
    }

    pub(super) fn take_host_permit(&mut self) -> Option<HostPermitPrompt> {
        self.pending_host_permit_dialog = None;
        self.pending_host_permit.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduction_keeps_queue_and_dispatch_cancels_only_the_current_turn() {
        let mut app = ChatApp::hosted(SessionId::new(), "fixture".into());
        let token = CancelToken::new();
        app.dispatch_ui(UiEvent::Start(token.clone(), ModelRetryProgress::default()));
        app.turn_ui.pending_turns.push_back("next".into());
        let now = Instant::now();
        let effect = app.reduce_ui(UiEvent::Interrupt(now));
        assert!(matches!(effect, Effect::Cancel(_)));
        assert!(token.reason().is_none());
        assert_eq!(app.turn_ui.queue_kept_at, Some(now));
        app.dispatch_ui(UiEvent::Interrupt(now));
        assert_eq!(token.reason(), Some(CancelReason::User));
        app.dispatch_ui(UiEvent::Finish { failed: true });
        assert!(app.turn_ui.active_cancel.is_none());
        assert!(app.turn_ui.provider_retry.is_none());
        assert!(app.turn_ui.queue_kept_at.is_none());
        assert!(app.turn_ui.cancel_requested_at.is_none());
        assert_eq!(
            app.turn_ui.pending_turns.pop_front().as_deref(),
            Some("next")
        );
        assert!(matches!(
            app.reduce_ui(UiEvent::Interrupt(now)),
            Effect::None
        ));
    }

    #[test]
    fn preview_keeps_unicode_tail_and_drops_only_committed_reasoning() {
        let mut app = ChatApp::hosted(SessionId::new(), "fixture".into());
        let tail = "界".repeat(LIVE_REASONING_MAX_CHARS);
        app.dispatch_ui(UiEvent::Preview(Preview::Text("one")));
        app.dispatch_ui(UiEvent::Preview(Preview::Reasoning(&format!("Ä🙂{tail}"))));
        assert_eq!(app.conversation.live_reasoning, tail);
        app.dispatch_ui(UiEvent::Preview(Preview::ReasoningCommitted));
        assert!(app.conversation.live_reasoning.is_empty());
        assert_eq!(app.conversation.live_stream, "one");
        app.dispatch_ui(UiEvent::ClearTranscript);
        assert!(app.conversation.live_stream.is_empty());
    }
}
