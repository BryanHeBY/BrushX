use std::time::Instant;

use crate::{
    EditCommand, PromptEditMode,
    enums::{EventStatus, ReedlineEvent, ReedlineRawEvent},
};

/// Define the style of parsing for the edit events
/// Available default options:
/// - Emacs
/// - Vi
/// - Helix
pub trait EditMode: Send {
    /// Translate the given user input event into what the `LineEditor` understands
    fn parse_event(&mut self, event: ReedlineRawEvent) -> ReedlineEvent;

    /// Returns the next synthetic input event, if any, before reading the terminal.
    ///
    /// Ordered input dispatch delivers one event at a time to the editor, so a
    /// key can queue input that runs before any already buffered physical key.
    /// Unread synthetic input stays with the mode when a line is submitted.
    fn next_replay_event(&mut self) -> Option<ReedlineRawEvent> {
        None
    }

    /// The deadline of an input sequence waiting for another key.
    ///
    /// Reedline will wake for this deadline even if no key arrives.
    fn input_deadline(&self) -> Option<Instant> {
        None
    }

    /// Resolve the pending sequence when its deadline expires.
    ///
    /// Consume the expired deadline before returning. The returned event, if
    /// any, is applied before the next queued input. Return `Some` when a host
    /// edit hook must run before the next input, even for [`ReedlineEvent::None`].
    fn handle_input_timeout(&mut self, _now: Instant) -> Option<ReedlineEvent> {
        None
    }

    /// Discard input that belongs only to the current read.
    ///
    /// When `preserve_pending_text` is true, return ordinary pending text as
    /// edit commands to apply to the draft before restarting. Do not replay a
    /// pending binding or a callback. Macro replay can stay queued across reads.
    fn reset_input(&mut self, _preserve_pending_text: bool) -> Vec<EditCommand> {
        Vec::new()
    }

    /// What to display in the prompt indicator
    fn edit_mode(&self) -> PromptEditMode;

    /// Handles events that apply only to specific edit modes.
    ///
    /// This is also how a [`ReedlineEvent::SwitchMode`] finds its machine. The
    /// engine offers the target to the active mode and then to every standby
    /// registered with `Reedline::with_additional_edit_mode`, and activates the
    /// first one to answer `EventStatus::Handled`. So a mode has to:
    ///
    /// - answer `Handled` for every [`PromptEditMode`] it can report from
    ///   [`edit_mode`](Self::edit_mode), moving into that state and dropping
    ///   any half-typed sequence, or no binding can ever reach it;
    /// - answer `Inapplicable` for everything else *without changing state*,
    ///   since a standby that declines stays a standby and would otherwise be
    ///   left altered by a switch that went elsewhere.
    ///
    /// The engine never asks about the state the active machine already
    /// reports: that switch is declined up front as not a move. A machine
    /// still answers `Handled` for it, since as a standby it may be asked for
    /// the very state it rests in.
    ///
    /// The default declines everything, which suits a mode that is only ever
    /// the active one.
    ///
    /// Only the machine's own state changes here. Any cursor repair the flip
    /// implies is the engine's job, stated over the rest policy the mode maps
    /// to — see `Reedline::change_edit_mode`.
    fn handle_mode_specific_event(&mut self, _event: ReedlineEvent) -> EventStatus {
        EventStatus::Inapplicable
    }
}
