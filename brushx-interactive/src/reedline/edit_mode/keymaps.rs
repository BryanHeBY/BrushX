//! Resolves Readline keymaps, chords, and fallback host bindings for Reedline.

use brushx_core::interfaces::{
    InputFunction, Key, KeyAction, KeyBindings, KeySequence, KeyStroke, ReadlineKeymap,
};
use crossterm::event::{Event, KeyEvent};
use reedline::{
    EditCommand, EditMode, EventStatus, PromptEditMode, PromptViMode, ReedlineEvent,
    ReedlineRawEvent,
};

use radix_trie::TrieCommon as _;

use super::super::terminal_input::{byte_key, raw_byte, raw_stroke, stroke_bytes};
use crate::session::{
    ConfigVersion, HostKeyAction, HostKeySequenceBinding, HostKeySequenceHandler, KeyBindingSource,
    KeySequenceConflict, KeySequenceStatus, SessionExtensions,
};

use super::keyboard_macro::{Command, KeyboardMacro};
use super::{
    UpdatableBindings, equivalent_host_sequences, normalize_host_sequence, normalized_stroke_bytes,
    translate_action_to_reedline_event, translate_input_function_to_reedline_event,
    translate_key_sequence_to_reedline, translate_reedline_keycode,
};

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) const QUOTED_INSERT: &str = "\0brushx-quoted-insert";

pub(crate) struct BindingMaps {
    emacs: UpdatableBindings,
    vi_insert: UpdatableBindings,
    vi_command: UpdatableBindings,
    vi: reedline::Vi,
    selected: ReadlineKeymap,
    vi_enabled: bool,
    reported_mode: PromptEditMode,
    last_shell_vi: bool,
    rebuild_vi: bool,
    chord: Vec<KeyStroke>,
    chord_updated_at: Option<Instant>,
    chord_timeout: Duration,
    chord_mode: ReadlineKeymap,
    chord_host_map: Option<Arc<HostMap>>,
    host_map: Option<Arc<HostMap>>,
    held_keys: Vec<KeyEvent>,
    deferred_binding: Option<(usize, SequenceAction)>,
    replay: VecDeque<(Event, bool, usize)>,
    replay_already_recorded: bool,
    native_actions: VecDeque<ReedlineEvent>,
    native_actions_queued_at: Option<Instant>,
    keyboard_macro: KeyboardMacro,
    trigger_len: usize,
    argument_count: Option<usize>,
    terminal_keys: Vec<(u8, Option<InputFunction>)>,
    quote_next: bool,
    byte_oriented: bool,
    extensions: Option<SessionExtensions>,
    host_handler: Option<(ConfigVersion, crate::session::KeyHandler)>,
    host_sequence_handler: Option<(
        ConfigVersion,
        HostKeySequenceHandler,
        KeySequence,
        ReadlineKeymap,
    )>,
}

struct HostMap {
    version: ConfigVersion,
    bindings: Vec<CompiledHostBinding>,
}

struct CompiledHostBinding {
    binding: HostKeySequenceBinding,
    matcher: EncodedSequence,
}

/// Stroke boundaries distinguish Escape followed by a key from a single Alt key.
/// Raw Readline sequences still match the bytes seen by the terminal decoder.
enum EncodedSequence {
    Strokes(Vec<Vec<u8>>),
    Bytes(Vec<u8>),
}

impl EncodedSequence {
    fn new(sequence: &KeySequence) -> Self {
        match sequence {
            KeySequence::Strokes(strokes) => {
                Self::Strokes(strokes.iter().map(normalized_stroke_bytes).collect())
            }
            KeySequence::Bytes(parts) => Self::Bytes(parts.iter().flatten().copied().collect()),
        }
    }

    fn compare(&self, strokes: &[Vec<u8>], bytes: &[u8]) -> SequenceMatch {
        match self {
            Self::Strokes(expected) if expected == strokes => SequenceMatch::Exact,
            Self::Strokes(expected) if expected.starts_with(strokes) => SequenceMatch::Prefix,
            Self::Bytes(expected) if expected == bytes => SequenceMatch::Exact,
            Self::Bytes(expected) if expected.starts_with(bytes) => SequenceMatch::Prefix,
            _ => SequenceMatch::Neither,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SequenceMatch {
    Exact,
    Prefix,
    Neither,
}

#[derive(Clone)]
enum SequenceAction {
    Edit(ReedlineEvent),
    Macro(KeySequence),
    Host(ConfigVersion, HostKeySequenceBinding),
}

#[derive(Default)]
struct SequenceLookup {
    exact: Option<SequenceAction>,
    prefix: bool,
}

impl HostMap {
    fn capture(extensions: &SessionExtensions) -> Self {
        let (version, bundles) = extensions.contributions();
        let bindings = bundles
            .iter()
            .flat_map(|bundle| &bundle.key_sequences)
            .map(|binding| CompiledHostBinding {
                binding: binding.clone(),
                matcher: EncodedSequence::new(&binding.sequence),
            })
            .collect();
        Self { version, bindings }
    }

    fn in_mode(&self, mode: ReadlineKeymap) -> impl Iterator<Item = &CompiledHostBinding> {
        self.bindings
            .iter()
            .filter(move |binding| binding.binding.mode.is_none_or(|value| value == mode))
    }

    fn lookup(&self, mode: ReadlineKeymap, strokes: &[Vec<u8>], bytes: &[u8]) -> SequenceLookup {
        let mut result = SequenceLookup::default();
        for binding in self.in_mode(mode) {
            match binding.matcher.compare(strokes, bytes) {
                SequenceMatch::Exact => {
                    result.exact =
                        Some(SequenceAction::Host(self.version, binding.binding.clone()));
                }
                SequenceMatch::Prefix => result.prefix = true,
                SequenceMatch::Neither => {}
            }
        }
        result
    }
}

impl BindingMaps {
    pub(super) fn new(emacs: reedline::Keybindings) -> Self {
        let mut emacs = UpdatableBindings::new(emacs);
        emacs.sequences.insert(
            vec![
                control_x(),
                KeyStroke {
                    control: true,
                    ..KeyStroke::from(Key::Character('r'))
                },
            ],
            KeyAction::DoInputFunction(InputFunction::ReReadInitFile),
        );
        for (character, command) in [
            ('(', Command::Start),
            (')', Command::End),
            ('e', Command::Call),
        ] {
            emacs.sequences.insert(
                vec![control_x(), KeyStroke::from(Key::Character(character))],
                KeyAction::DoInputFunction(command.function()),
            );
        }
        Self {
            emacs,
            vi_insert: UpdatableBindings::new(reedline::default_vi_insert_keybindings()),
            vi_command: UpdatableBindings::new(reedline::default_vi_normal_keybindings()),
            vi: reedline::Vi::default(),
            selected: ReadlineKeymap::Emacs,
            vi_enabled: false,
            reported_mode: PromptEditMode::Emacs,
            last_shell_vi: false,
            rebuild_vi: false,
            chord: Vec::new(),
            chord_updated_at: None,
            chord_timeout: Duration::from_millis(500),
            chord_mode: ReadlineKeymap::Emacs,
            chord_host_map: None,
            host_map: None,
            held_keys: Vec::new(),
            deferred_binding: None,
            replay: VecDeque::new(),
            replay_already_recorded: false,
            native_actions: VecDeque::new(),
            native_actions_queued_at: None,
            keyboard_macro: KeyboardMacro::default(),
            trigger_len: 1,
            argument_count: None,
            terminal_keys: Vec::new(),
            quote_next: false,
            byte_oriented: false,
            extensions: None,
            host_handler: None,
            host_sequence_handler: None,
        }
    }

    pub(crate) fn set_session_extensions(&mut self, extensions: Option<SessionExtensions>) {
        self.extensions = extensions;
        self.host_map = None;
        self.reset_input(false);
    }

    pub(crate) fn take_host_handler(
        &mut self,
    ) -> Option<(crate::session::ConfigVersion, crate::session::KeyHandler)> {
        self.host_handler.take()
    }

    pub(crate) fn take_host_sequence(
        &mut self,
    ) -> Option<(
        ConfigVersion,
        HostKeySequenceHandler,
        KeySequence,
        ReadlineKeymap,
    )> {
        self.host_sequence_handler.take()
    }

    pub(super) const fn finish_replay_input(&mut self) {
        self.replay_already_recorded = false;
    }

    pub(super) fn sync_vi_editing(&mut self, enabled: bool) {
        if self.vi_enabled != enabled {
            self.change_mode(enabled);
        }
    }

    pub(crate) fn sync_shell_mode(&mut self, enabled: bool) {
        if self.last_shell_vi != enabled {
            self.last_shell_vi = enabled;
            self.sync_vi_editing(enabled);
        }
    }

    pub(crate) const fn set_chord_timeout(&mut self, millis: u64) {
        self.chord_timeout = Duration::from_millis(millis);
    }

    fn change_mode(&mut self, enabled: bool) {
        if self.vi_enabled != enabled {
            self.vi_enabled = enabled;
            self.rebuild_vi = enabled;
            self.clear_chord();
            self.reported_mode = if enabled {
                PromptEditMode::Vi(PromptViMode::Insert)
            } else {
                PromptEditMode::Emacs
            };
        }
        self.selected = if enabled {
            ReadlineKeymap::ViInsert
        } else {
            ReadlineKeymap::Emacs
        };
    }

    const fn selected(&self) -> &UpdatableBindings {
        self.map(self.selected)
    }

    const fn map(&self, map: ReadlineKeymap) -> &UpdatableBindings {
        match map {
            ReadlineKeymap::ViCommand => &self.vi_command,
            ReadlineKeymap::ViInsert => &self.vi_insert,
            _ => &self.emacs,
        }
    }

    fn active_mode(&self) -> ReadlineKeymap {
        if self.vi_enabled {
            if self.vi.edit_mode() == PromptEditMode::Vi(PromptViMode::Insert) {
                ReadlineKeymap::ViInsert
            } else {
                ReadlineKeymap::ViCommand
            }
        } else {
            ReadlineKeymap::Emacs
        }
    }

    fn clear_chord(&mut self) {
        self.chord.clear();
        self.chord_updated_at = None;
        self.chord_host_map = None;
        self.held_keys.clear();
        self.deferred_binding = None;
    }

    fn host_map(&mut self) -> Option<&Arc<HostMap>> {
        let extensions = self.extensions.as_ref()?;
        let version = extensions.active_config_version();
        if self
            .host_map
            .as_ref()
            .is_none_or(|map| map.version != version)
        {
            self.host_map = Some(Arc::new(HostMap::capture(extensions)));
        }
        self.host_map
            .as_ref()
            .filter(|map| !map.bindings.is_empty())
    }

    const fn selected_mut(&mut self) -> &mut UpdatableBindings {
        match self.selected {
            ReadlineKeymap::ViCommand => {
                self.rebuild_vi = true;
                &mut self.vi_command
            }
            ReadlineKeymap::ViInsert => {
                self.rebuild_vi = true;
                &mut self.vi_insert
            }
            _ => &mut self.emacs,
        }
    }

    pub(crate) fn set_terminal_options(&mut self, options: &brushx_core::ReadlineOptions) -> bool {
        self.terminal_keys = brushx_core::sys::input::readline_terminal_keys();
        if !options.bind_tty_special_chars {
            self.terminal_keys
                .retain(|(_, function)| function.is_none());
        }
        self.byte_oriented = options.byte_oriented;
        let host_bytes = self.host_map().is_some_and(|map| {
            map.bindings
                .iter()
                .any(|binding| matches!(binding.matcher, EncodedSequence::Bytes(_)))
        });
        self.byte_oriented
            || host_bytes
            || [&self.emacs, &self.vi_insert, &self.vi_command]
                .into_iter()
                .any(|bindings| bindings.has_byte_chords())
    }

    pub(super) const fn take_macro_output(&mut self) -> Option<String> {
        self.keyboard_macro.output.take()
    }

    pub(super) fn take_macro_bell(&mut self) -> bool {
        std::mem::take(&mut self.keyboard_macro.bell_requested)
    }

    fn chord_event(
        &mut self,
        event: &Event,
        now: Instant,
        already_recorded: bool,
    ) -> Option<ReedlineEvent> {
        let Event::Key(key) = event else {
            return None;
        };
        let (stroke, raw) = stroke_for_key(*key)?;
        if !already_recorded {
            self.keyboard_macro.record(&stroke);
        }
        let mode = self.active_mode();
        if self.chord_mode != mode {
            self.clear_chord();
            self.chord_mode = mode;
        }
        let bytes = stroke_bytes(&stroke);
        if std::mem::take(&mut self.quote_next) {
            return Some(ReedlineEvent::Edit(vec![EditCommand::InsertString(
                String::from_utf8_lossy(&bytes).into_owned(),
            )]));
        }
        if self.chord.is_empty() {
            self.chord_host_map = self.host_map().cloned();
        }
        if self.is_interrupt(&bytes) {
            self.clear_chord();
            self.replay.clear();
            self.native_actions.clear();
            self.native_actions_queued_at = None;
            return Some(ReedlineEvent::CtrlC);
        }
        let bindings = self.map(mode);
        let stroke_is_unconfigured =
            !bindings.is_configured(&stroke, self.chord_host_map.is_some());
        if stroke_is_unconfigured
            && self.chord.is_empty()
            && let Some((_, Some(function))) =
                self.terminal_keys.iter().find(|(byte, _)| bytes == [*byte])
        {
            return translate_input_function_to_reedline_event(function);
        }
        self.chord_updated_at = Some(now);
        self.chord.push(stroke);
        self.trigger_len = self.chord.len();
        if let Some(resolution) = self.resolve_host_chord(*key, mode, now) {
            return Some(resolution);
        }
        if stroke_is_unconfigured
            && let [stroke] = self.chord.as_slice()
            && mode == ReadlineKeymap::Emacs
            && let Some(count) = digit_argument(stroke, self.argument_count)
        {
            self.clear_chord();
            self.argument_count = Some(count);
            return Some(ReedlineEvent::None);
        }
        match self.map(mode).match_chord(&self.chord) {
            ChordMatch::Macro(sequence) => {
                let sequence = sequence.clone();
                self.clear_chord();
                return Some(self.apply_sequence_action(SequenceAction::Macro(sequence), now));
            }
            ChordMatch::Action(action) => {
                let event = translate_action_to_reedline_event(action);
                self.clear_chord();
                return event;
            }
            ChordMatch::Prefix => return Some(ReedlineEvent::None),
            ChordMatch::Unbound => {}
        }
        let host_stroke = if stroke_is_unconfigured && self.chord.len() == 1 {
            self.chord.pop()
        } else {
            None
        };
        self.clear_chord();
        self.trigger_len = 1;
        if host_stroke.is_some_and(|stroke| self.queue_host_key(&stroke)) {
            Some(ReedlineEvent::None)
        } else {
            raw.map(|byte| self.unbound_terminal_byte(byte))
        }
    }

    fn resolve_host_chord(
        &mut self,
        key: KeyEvent,
        mode: ReadlineKeymap,
        now: Instant,
    ) -> Option<ReedlineEvent> {
        let host_map = self.chord_host_map.as_ref()?;
        let strokes = self
            .chord
            .iter()
            .map(normalized_stroke_bytes)
            .collect::<Vec<_>>();
        let bytes = strokes.iter().flatten().copied().collect::<Vec<_>>();
        let host = host_map.lookup(mode, &strokes, &bytes);
        if self.held_keys.is_empty() && !host.prefix && host.exact.is_none() {
            return None;
        }
        let bindings = self.map(mode);
        let readline = bindings.lookup_explicit(&strokes, &bytes);
        if let Some(exact) = readline.exact {
            self.clear_chord();
            return Some(self.apply_sequence_action(exact, now));
        }
        let defaults = bindings.match_chord(&self.chord);
        let wait = readline.prefix
            || host.prefix
            || (host.exact.is_none() && matches!(defaults, ChordMatch::Prefix));
        let exact = host.exact.or_else(|| defaults.into_sequence_action());
        self.held_keys.push(key);
        if wait {
            if let Some(exact) = exact {
                self.deferred_binding = Some((self.chord.len(), exact));
            }
            Some(ReedlineEvent::None)
        } else if let Some(exact) = exact {
            self.clear_chord();
            Some(self.apply_sequence_action(exact, now))
        } else {
            Some(self.resolve_held_keys(now))
        }
    }

    fn resolve_held_keys(&mut self, now: Instant) -> ReedlineEvent {
        let keys = std::mem::take(&mut self.held_keys);
        let deferred_binding = self.deferred_binding.take();
        let mode = self.chord_mode;
        self.clear_chord();
        if let Some((consumed, action)) = deferred_binding {
            self.push_replay(keys.into_iter().skip(consumed).map(Event::Key), true);
            self.trigger_len = consumed;
            self.apply_sequence_action(action, now)
        } else if let Some((&first, remaining)) = keys.split_first() {
            self.push_replay(remaining.iter().copied().map(Event::Key), true);
            self.trigger_len = 1;
            if let Some((stroke, raw)) = stroke_for_key(first) {
                if !self.map(mode).is_configured(&stroke, true) {
                    // An unmatched host prefix gives its first key back to the default editor.
                    if mode == ReadlineKeymap::Emacs
                        && let Some(count) = digit_argument(&stroke, self.argument_count)
                    {
                        self.argument_count = Some(count);
                        return ReedlineEvent::None;
                    }
                    if self.queue_host_key(&stroke) {
                        return ReedlineEvent::None;
                    }
                }
                if let Some(byte) = raw {
                    return self.unbound_terminal_byte(byte);
                }
            }
            self.editor_event(Event::Key(first))
        } else {
            ReedlineEvent::None
        }
    }

    fn push_replay(
        &mut self,
        events: impl DoubleEndedIterator<Item = Event>,
        already_recorded: bool,
    ) {
        let macro_depth = self.keyboard_macro.replay_depth();
        for event in events.rev() {
            self.replay
                .push_front((event, already_recorded, macro_depth));
        }
    }

    fn apply_sequence_action(&mut self, action: SequenceAction, now: Instant) -> ReedlineEvent {
        match action {
            SequenceAction::Edit(event) => event,
            SequenceAction::Macro(sequence) => {
                self.keyboard_macro.replay_sequence(&sequence);
                self.argument_count = None;
                ReedlineEvent::None
            }
            SequenceAction::Host(version, binding) => match binding.action {
                HostKeyAction::Callback(handler) => {
                    self.host_sequence_handler =
                        Some((version, handler, binding.sequence, self.chord_mode));
                    ReedlineEvent::None
                }
                HostKeyAction::Edit(actions) => {
                    let mut events = actions
                        .iter()
                        .filter_map(translate_input_function_to_reedline_event);
                    let first = events.next().unwrap_or(ReedlineEvent::None);
                    self.native_actions.extend(events);
                    if !self.native_actions.is_empty() {
                        self.native_actions_queued_at = Some(now);
                    }
                    first
                }
            },
        }
    }

    fn is_interrupt(&self, bytes: &[u8]) -> bool {
        self.terminal_interrupts(self.chord_host_map.is_some())
            .any(|byte| bytes == [byte])
    }

    fn terminal_interrupts(&self, host_sequences: bool) -> impl Iterator<Item = u8> + '_ {
        // Keep Ctrl+C ahead of host sequences when the backend has no TTY key map.
        let fallback = (self.terminal_keys.is_empty() && host_sequences).then_some(3);
        self.terminal_keys
            .iter()
            .filter_map(|(byte, function)| function.is_none().then_some(*byte))
            .chain(fallback)
    }

    fn editor_event(&mut self, event: Event) -> ReedlineEvent {
        event.try_into().ok().map_or(ReedlineEvent::None, |event| {
            if self.vi_enabled {
                self.vi.parse_event(event)
            } else {
                self.emacs.parse_event(event)
            }
        })
    }

    fn queue_host_key(&mut self, stroke: &KeyStroke) -> bool {
        let Some(extensions) = &self.extensions else {
            return false;
        };
        let (version, bundles) = extensions.contributions();
        let binding = bundles
            .iter()
            .flat_map(|bundle| &bundle.keys)
            .find(|binding| &binding.key == stroke);
        if let Some(binding) = binding {
            self.host_handler = Some((version, binding.handler.clone()));
        }
        binding.is_some()
    }

    pub(crate) fn key_sequence_status(
        &self,
        mode: ReadlineKeymap,
        sequence: &KeySequence,
    ) -> KeySequenceStatus {
        let mut status = KeySequenceStatus::default();
        let Some(bytes) = normalize_host_sequence(sequence) else {
            return status;
        };
        let bindings = self.map(mode);
        let explicit = bindings
            .configured
            .iter()
            .map(|sequence| KeySequenceConflict {
                sequence: sequence.clone(),
                source: KeyBindingSource::Readline,
            });
        let bundles = self
            .extensions
            .as_ref()
            .map_or_else(Vec::new, |extensions| extensions.contributions().1);
        let host_sequences = bundles
            .iter()
            .any(|bundle| !bundle.key_sequences.is_empty());
        let interrupts = self
            .terminal_interrupts(host_sequences)
            .map(terminal_binding);
        let terminal_edits = self.terminal_keys.iter().filter_map(|(byte, function)| {
            function.as_ref()?;
            // Readline can override terminal editing functions such as VKILL.
            let configured = decode_single_stroke(&[*byte])
                .is_some_and(|stroke| bindings.is_configured(&stroke, host_sequences));
            (!configured).then(|| terminal_binding(*byte))
        });
        let host_bindings = bundles
            .iter()
            .flat_map(|bundle| &bundle.key_sequences)
            .filter(|binding| binding.mode.is_none_or(|value| value == mode));
        let host = host_bindings.clone().map(|binding| KeySequenceConflict {
            sequence: binding.sequence.clone(),
            source: KeyBindingSource::Host,
        });
        let legacy_host = bundles
            .iter()
            .flat_map(|bundle| &bundle.keys)
            .filter(|binding| {
                bindings.can_fall_back_to_host(&binding.key, mode, host_bindings.clone())
            })
            .map(|binding| KeySequenceConflict {
                sequence: binding.key.clone().into(),
                source: KeyBindingSource::HostFallback,
            });
        let current = bindings.get_current();
        let defaults = current.into_keys().map(|sequence| KeySequenceConflict {
            sequence,
            source: KeyBindingSource::EditorDefault,
        });

        for binding in interrupts
            .chain(explicit)
            .chain(terminal_edits)
            .chain(host)
            .chain(legacy_host)
            .chain(defaults)
        {
            let Some(other) = normalize_host_sequence(&binding.sequence) else {
                continue;
            };
            if equivalent_host_sequences(sequence, &binding.sequence) {
                status.source.get_or_insert(binding.source);
            } else if share_first_key(sequence, &binding.sequence, &bytes, &other)
                && !status.shared_prefixes.iter().any(|previous| {
                    equivalent_host_sequences(&previous.sequence, &binding.sequence)
                })
            {
                if matches!(
                    binding.source,
                    KeyBindingSource::Readline | KeyBindingSource::TerminalControl
                ) && starts_with_sequence(sequence, &binding.sequence, &bytes, &other)
                    && status.blocking_prefix.as_ref().is_none_or(|prefix| {
                        normalize_host_sequence(&prefix.sequence)
                            .is_some_and(|previous| other.len() < previous.len())
                    })
                {
                    status.blocking_prefix = Some(binding.clone());
                }
                status.shared_prefixes.push(binding);
            }
        }

        if status.source.is_none() && has_default_key(sequence, &bytes, mode) {
            status.source = Some(KeyBindingSource::EditorDefault);
        }
        status.shared_prefixes.sort_by_key(|binding| {
            let priority = match binding.source {
                KeyBindingSource::TerminalControl => 0,
                KeyBindingSource::Readline => 1,
                KeyBindingSource::Host => 2,
                KeyBindingSource::HostFallback => 3,
                KeyBindingSource::EditorDefault => 4,
            };
            (priority, binding.sequence.to_string())
        });
        status
    }

    fn unbound_terminal_byte(&self, byte: u8) -> ReedlineEvent {
        if byte.is_ascii() {
            return ReedlineEvent::None;
        }
        let character = if self.byte_oriented {
            byte_key(byte)
        } else {
            char::REPLACEMENT_CHARACTER
        };
        ReedlineEvent::Edit(vec![reedline::EditCommand::InsertChar(character)])
    }
}

fn digit_argument(stroke: &KeyStroke, count: Option<usize>) -> Option<usize> {
    if !stroke.control
        && (stroke.alt || count.is_some())
        && let Key::Character(character) = stroke.key
        && let Some(digit) = character.to_digit(10)
    {
        Some((count.unwrap_or_default() * 10 + digit as usize).min(65_536))
    } else {
        None
    }
}

fn decode_single_stroke(bytes: &[u8]) -> Option<KeyStroke> {
    let (stroke, length) = crate::terminal_keys::decode(bytes, false)?;
    stroke.filter(|_| length == bytes.len())
}

fn has_default_key(sequence: &KeySequence, bytes: &[u8], mode: ReadlineKeymap) -> bool {
    let is_default = |key: &KeyStroke| {
        ordinary_character(key).is_some()
            || (mode == ReadlineKeymap::Emacs && digit_argument(key, None).is_some())
    };
    match sequence {
        KeySequence::Strokes(keys) => matches!(keys.as_slice(), [key] if is_default(key)),
        KeySequence::Bytes(_) => decode_single_stroke(bytes).as_ref().is_some_and(is_default),
    }
}

fn terminal_binding(byte: u8) -> KeySequenceConflict {
    KeySequenceConflict {
        sequence: KeySequence::Bytes(vec![vec![byte]]),
        source: KeyBindingSource::TerminalControl,
    }
}

enum ChordMatch<'a> {
    Macro(&'a KeySequence),
    Action(&'a KeyAction),
    Prefix,
    Unbound,
}

impl ChordMatch<'_> {
    fn into_sequence_action(self) -> Option<SequenceAction> {
        match self {
            Self::Macro(sequence) => Some(SequenceAction::Macro(sequence.clone())),
            Self::Action(action) => {
                translate_action_to_reedline_event(action).map(SequenceAction::Edit)
            }
            Self::Prefix | Self::Unbound => None,
        }
    }
}

fn stroke_for_key(key: KeyEvent) -> Option<(KeyStroke, Option<u8>)> {
    let mapped = translate_reedline_keycode(key.code)?;
    let raw = raw_byte(key);
    let stroke = raw.map_or_else(
        || KeyStroke {
            alt: key.modifiers.contains(reedline::KeyModifiers::ALT),
            control: key.modifiers.contains(reedline::KeyModifiers::CONTROL),
            shift: !matches!(mapped, Key::Character(_) | Key::BackTab)
                && key.modifiers.contains(reedline::KeyModifiers::SHIFT),
            key: mapped,
        },
        raw_stroke,
    );
    Some((stroke, raw))
}

fn ordinary_character(stroke: &KeyStroke) -> Option<char> {
    match stroke {
        KeyStroke {
            key: Key::Character(character),
            alt: false,
            control: false,
            ..
        } if !character.is_control()
            && super::super::terminal_input::stroke_raw_byte(stroke).is_none() =>
        {
            Some(*character)
        }
        _ => None,
    }
}

fn starts_with_sequence(
    left: &KeySequence,
    right: &KeySequence,
    bytes: &[u8],
    other: &[u8],
) -> bool {
    match (left, right) {
        (KeySequence::Strokes(left), KeySequence::Strokes(right)) => {
            left.len() >= right.len()
                && left
                    .iter()
                    .map(normalized_stroke_bytes)
                    .take(right.len())
                    .eq(right.iter().map(normalized_stroke_bytes))
        }
        _ => bytes.starts_with(other),
    }
}

fn share_first_key(left: &KeySequence, right: &KeySequence, bytes: &[u8], other: &[u8]) -> bool {
    let first = |sequence: &KeySequence, bytes: &[u8]| match sequence {
        KeySequence::Strokes(keys) => keys.first().map(normalized_stroke_bytes),
        KeySequence::Bytes(_) => crate::terminal_keys::decode(bytes, false)
            .and_then(|(_, length)| bytes.get(..length))
            .map(<[u8]>::to_vec),
    };
    first(left, bytes) == first(right, other)
}

impl UpdatableBindings {
    fn can_fall_back_to_host<'a>(
        &self,
        key: &KeyStroke,
        mode: ReadlineKeymap,
        mut host_bindings: impl Iterator<Item = &'a HostKeySequenceBinding>,
    ) -> bool {
        let bytes = normalized_stroke_bytes(key);
        // Legacy callbacks match the decoded stroke directly. For example,
        // a terminal sends a Tab stroke for the byte produced by Ctrl-I.
        if (mode == ReadlineKeymap::Emacs && digit_argument(key, None).is_some())
            || decode_single_stroke(&bytes).is_some_and(|stroke| stroke != *key)
        {
            return false;
        }
        match self.match_chord(std::slice::from_ref(key)) {
            ChordMatch::Unbound => true,
            // A host sequence can return its first stroke to the fallback on replay.
            ChordMatch::Prefix => host_bindings.any(|binding| {
                EncodedSequence::new(&binding.sequence)
                    .compare(std::slice::from_ref(&bytes), &bytes)
                    == SequenceMatch::Prefix
            }),
            _ => false,
        }
    }

    fn has_byte_chords(&self) -> bool {
        !self.raw_mappings.is_empty()
            || self
                .macros
                .keys()
                .any(|seq| matches!(seq, KeySequence::Bytes(_)))
    }

    fn is_configured(&self, stroke: &KeyStroke, normalize: bool) -> bool {
        let key = KeySequence::from(stroke.clone());
        if self.configured.contains(&key) {
            return true;
        }
        if !normalize || self.configured.is_empty() {
            return false;
        }
        let bytes = normalized_stroke_bytes(stroke);
        self.configured.iter().any(|binding| {
            EncodedSequence::new(binding).compare(std::slice::from_ref(&bytes), &bytes)
                == SequenceMatch::Exact
        })
    }

    fn lookup_explicit(&self, strokes: &[Vec<u8>], bytes: &[u8]) -> SequenceLookup {
        let mut result = SequenceLookup::default();
        for sequence in &self.configured {
            match EncodedSequence::new(sequence).compare(strokes, bytes) {
                SequenceMatch::Exact => {
                    result.exact = Some(self.configured_action(sequence));
                }
                SequenceMatch::Prefix => result.prefix = true,
                SequenceMatch::Neither => {}
            }
        }
        result
    }

    fn configured_action(&self, sequence: &KeySequence) -> SequenceAction {
        if let Some(target) = self.macros.get(sequence) {
            return SequenceAction::Macro(target.clone());
        }
        let event = match sequence {
            KeySequence::Strokes(strokes) => {
                if let Some((modifiers, code)) = translate_key_sequence_to_reedline(sequence) {
                    self.bindings.find_binding(modifiers, code)
                } else {
                    self.sequences
                        .get(strokes)
                        .and_then(translate_action_to_reedline_event)
                }
            }
            KeySequence::Bytes(parts) => {
                let bytes = parts.iter().flatten().copied().collect::<Vec<_>>();
                self.raw_mappings
                    .get(&bytes)
                    .and_then(translate_action_to_reedline_event)
            }
        };
        // A configured sequence without an action is an explicit unbinding.
        SequenceAction::Edit(event.unwrap_or(ReedlineEvent::None))
    }

    fn match_chord(&self, strokes: &[KeyStroke]) -> ChordMatch<'_> {
        let bytes = if self.has_byte_chords() {
            strokes.iter().flat_map(stroke_bytes).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut found_prefix = false;
        for (sequence, target) in &self.macros {
            match sequence {
                KeySequence::Strokes(keys) => {
                    if keys == strokes {
                        return ChordMatch::Macro(target);
                    }
                    found_prefix |= keys.starts_with(strokes);
                }
                KeySequence::Bytes(items) => {
                    let mut keys = items.iter().flatten().copied();
                    if !bytes.is_empty()
                        && keys.by_ref().take(bytes.len()).eq(bytes.iter().copied())
                    {
                        if keys.next().is_none() {
                            return ChordMatch::Macro(target);
                        }
                        found_prefix = true;
                    }
                }
            }
        }
        if let Some(action) = self
            .sequences
            .get(strokes)
            .or_else(|| self.raw_mappings.get(&bytes))
        {
            return ChordMatch::Action(action);
        }
        if found_prefix
            || self.sequences.keys().any(|seq| seq.starts_with(strokes))
            || (!bytes.is_empty() && self.raw_mappings.get_raw_descendant(&bytes).is_some())
        {
            ChordMatch::Prefix
        } else {
            ChordMatch::Unbound
        }
    }
}

impl BindingMaps {
    fn actual_edit_mode(&self) -> PromptEditMode {
        if self.vi_enabled {
            self.vi.edit_mode()
        } else {
            PromptEditMode::Emacs
        }
    }

    fn parse_event_at(&mut self, event: ReedlineRawEvent, now: Instant) -> ReedlineEvent {
        self.trigger_len = 1;
        if self.vi_enabled && self.rebuild_vi {
            self.vi = reedline::Vi::new(
                self.vi_insert.bindings.clone(),
                self.vi_command.bindings.clone(),
                reedline::default_vi_visual_keybindings(),
            );
            self.rebuild_vi = false;
        }

        let before = self.actual_edit_mode();
        let already_recorded = std::mem::take(&mut self.replay_already_recorded);
        let mut event: Event = event.into();
        // Crossterm folds C-\, C-], C-^ and C-_ into C-4 through C-7.
        // Normalize those bytes before both chord matching and editor dispatch.
        if let Event::Key(key) = &mut event
            && key.modifiers.contains(reedline::KeyModifiers::CONTROL)
            && let reedline::KeyCode::Char(c @ '4'..='7') = key.code
        {
            key.code = reedline::KeyCode::Char(char::from(b'\\' + (c as u8 - b'4')));
        }
        let interrupt = matches!(&event, Event::Key(key)
            if stroke_for_key(*key).is_some_and(|(stroke, _)| self.is_interrupt(&stroke_bytes(&stroke))));
        let replay_count = self.replay.len();
        let replay_depth = self.keyboard_macro.replay_depth();
        if !interrupt
            && !self.quote_next
            && matches!(event, Event::Key(_) | Event::Paste(_))
            && let Some(resolved) = self.handle_input_timeout(now)
        {
            self.replay.insert(
                self.replay.len().saturating_sub(replay_count),
                (event, already_recorded, replay_depth),
            );
            return resolved;
        }
        if let Event::Paste(text) = &event {
            if !self.held_keys.is_empty() {
                let resolved = self.resolve_held_keys(now);
                self.replay.insert(
                    self.replay.len().saturating_sub(replay_count),
                    (event, already_recorded, replay_depth),
                );
                return self.finish_event(&before, resolved);
            }
            self.clear_chord();
            self.keyboard_macro.record_paste(text);
        }
        let result = self
            .chord_event(&event, now, already_recorded)
            .unwrap_or_else(|| self.editor_event(event));
        self.finish_event(&before, result)
    }

    fn finish_event(&mut self, before: &PromptEditMode, result: ReedlineEvent) -> ReedlineEvent {
        if matches!(&result, ReedlineEvent::ExecuteHostCommand(marker) if marker == QUOTED_INSERT) {
            self.quote_next = true;
            return ReedlineEvent::None;
        }
        if let Some(command) = Command::from_event(&result) {
            let repeat = self.argument_count.take().unwrap_or(1);
            self.keyboard_macro
                .execute(command, self.trigger_len, repeat);
            return ReedlineEvent::Repaint;
        }
        if result == ReedlineEvent::CtrlC {
            self.keyboard_macro.interrupt();
        }
        if result != ReedlineEvent::None {
            self.argument_count = None;
        }
        if let ReedlineEvent::SwitchMode(mode @ (PromptEditMode::Emacs | PromptEditMode::Vi(_))) =
            &result
        {
            let reported_mode = self.reported_mode.clone();
            self.sync_vi_editing(matches!(mode, PromptEditMode::Vi(_)));
            self.reported_mode = reported_mode;
            if self.vi_enabled && !self.rebuild_vi {
                self.vi.handle_mode_specific_event(result.clone());
            }
            return result;
        }
        if self.vi_enabled {
            let after = self.vi.edit_mode();
            if before != &after {
                self.clear_chord();
                // Apply the Vi mode change at the same point as the key's edit.
                return ReedlineEvent::Multiple(vec![ReedlineEvent::SwitchMode(after), result]);
            }
        }
        result
    }
}

impl EditMode for BindingMaps {
    fn next_replay_event(&mut self) -> Option<ReedlineRawEvent> {
        if let Some((_, _, depth)) = self.replay.front() {
            if let Some(event) = self.keyboard_macro.next_event_above(*depth) {
                return Some(event);
            }
        }
        if let Some((event, already_recorded, _)) = self.replay.pop_front() {
            self.replay_already_recorded = already_recorded;
            return event.try_into().ok();
        }
        self.keyboard_macro.next_event()
    }

    fn input_deadline(&self) -> Option<Instant> {
        self.native_actions_queued_at.or_else(|| {
            if self.chord_timeout.is_zero() {
                None
            } else {
                self.chord_updated_at?.checked_add(self.chord_timeout)
            }
        })
    }

    fn handle_input_timeout(&mut self, now: Instant) -> Option<ReedlineEvent> {
        if self.input_deadline()? > now {
            return None;
        }
        let before = self.actual_edit_mode();
        if let Some(event) = self.native_actions.pop_front() {
            if self.native_actions.is_empty() {
                self.native_actions_queued_at = None;
            }
            return Some(self.finish_event(&before, event));
        }
        if self.held_keys.is_empty() {
            self.clear_chord();
            return None;
        }
        let event = self.resolve_held_keys(now);
        Some(self.finish_event(&before, event))
    }

    fn reset_input(&mut self, preserve_pending_text: bool) -> Vec<EditCommand> {
        let can_insert = matches!(
            self.active_mode(),
            ReadlineKeymap::Emacs | ReadlineKeymap::ViInsert
        );
        let pending = if preserve_pending_text && can_insert {
            let held = self.held_keys.iter().copied();
            let replay = self.replay.iter().filter_map(|(event, _, _)| match event {
                Event::Key(key) => Some(*key),
                _ => None,
            });
            held.chain(replay)
                .filter_map(stroke_for_key)
                .filter_map(|(stroke, _)| ordinary_character(&stroke))
                .map(EditCommand::InsertChar)
                .collect()
        } else {
            Vec::new()
        };
        self.clear_chord();
        self.host_handler = None;
        self.host_sequence_handler = None;
        self.native_actions.clear();
        self.native_actions_queued_at = None;
        self.replay.clear();
        self.replay_already_recorded = false;
        self.quote_next = false;
        self.argument_count = None;
        pending
    }

    fn parse_event(&mut self, event: ReedlineRawEvent) -> ReedlineEvent {
        self.parse_event_at(event, Instant::now())
    }

    fn edit_mode(&self) -> PromptEditMode {
        self.reported_mode.clone()
    }

    fn handle_mode_specific_event(&mut self, event: ReedlineEvent) -> EventStatus {
        if let ReedlineEvent::SwitchMode(mode @ (PromptEditMode::Emacs | PromptEditMode::Vi(_))) =
            event
        {
            if self.reported_mode != mode {
                self.clear_chord();
            }
            self.reported_mode = mode;
            EventStatus::Handled
        } else {
            EventStatus::Inapplicable
        }
    }
}

impl KeyBindings for BindingMaps {
    fn vi_editing(&self) -> Option<bool> {
        Some(self.vi_enabled)
    }

    fn keymap(&self) -> ReadlineKeymap {
        self.selected
    }

    fn select_keymap(&mut self, map: ReadlineKeymap) -> Result<(), std::io::Error> {
        self.selected = map;
        Ok(())
    }

    fn set_vi_editing(&mut self, enabled: bool) -> Result<(), std::io::Error> {
        self.change_mode(enabled);
        Ok(())
    }

    fn get_current(&self) -> HashMap<KeySequence, KeyAction> {
        self.selected()
            .get_current()
            .into_iter()
            .filter_map(|(key, action)| {
                from_backend_key(self.selected, key).map(|key| (key, action))
            })
            .collect()
    }

    fn get_untranslated(&self, bytes: &[u8]) -> Option<&KeyAction> {
        self.selected().get_untranslated(bytes)
    }

    fn bind(&mut self, seq: KeySequence, action: KeyAction) -> Result<(), std::io::Error> {
        let seq = to_backend_key(self.selected, seq);
        self.selected_mut().bind(seq, action)
    }

    fn try_unbind(&mut self, seq: KeySequence) -> bool {
        let seq = to_backend_key(self.selected, seq);
        self.selected_mut().try_unbind(seq)
    }

    fn define_macro(
        &mut self,
        seq: KeySequence,
        target: KeySequence,
    ) -> Result<(), std::io::Error> {
        let seq = to_backend_key(self.selected, seq);
        self.selected_mut().define_macro(seq, target)
    }

    fn get_macros(&self) -> HashMap<KeySequence, KeySequence> {
        self.selected()
            .get_macros()
            .into_iter()
            .filter_map(|(key, action)| {
                from_backend_key(self.selected, key).map(|key| (key, action))
            })
            .collect()
    }
}

fn control_x() -> KeyStroke {
    KeyStroke {
        control: true,
        ..KeyStroke::from(Key::Character('x'))
    }
}

fn to_backend_key(map: ReadlineKeymap, key: KeySequence) -> KeySequence {
    let KeySequence::Strokes(mut strokes) = key else {
        return key;
    };
    match map {
        ReadlineKeymap::EmacsMeta => {
            if let Some(first) = strokes.first_mut() {
                first.alt = true;
            }
        }
        ReadlineKeymap::EmacsCtlx => strokes.insert(0, control_x()),
        _ => {}
    }
    KeySequence::Strokes(strokes)
}

fn from_backend_key(map: ReadlineKeymap, key: KeySequence) -> Option<KeySequence> {
    let KeySequence::Strokes(mut strokes) = key else {
        return (!matches!(map, ReadlineKeymap::EmacsMeta | ReadlineKeymap::EmacsCtlx))
            .then_some(key);
    };
    match map {
        ReadlineKeymap::EmacsMeta => {
            let first = strokes.first_mut().filter(|stroke| stroke.alt)?;
            first.alt = false;
        }
        ReadlineKeymap::EmacsCtlx => {
            strokes = strokes.strip_prefix(&[control_x()])?.to_vec();
            if strokes.is_empty() {
                return None;
            }
        }
        _ => {}
    }
    Some(KeySequence::Strokes(strokes))
}

#[cfg(test)]
mod tests {
    use super::super::super::terminal_input::event_for_stroke;
    use super::*;
    use crate::session::{HostKeyBinding, KeyDecision, SessionContributions};

    fn char_key(character: char) -> KeyStroke {
        KeyStroke::from(Key::Character(character))
    }

    fn control(character: char) -> KeyStroke {
        KeyStroke {
            control: true,
            ..char_key(character)
        }
    }

    fn alt(character: char) -> KeyStroke {
        KeyStroke {
            alt: true,
            ..char_key(character)
        }
    }

    fn raw_event(event: Event) -> Result<ReedlineRawEvent, std::io::Error> {
        event
            .try_into()
            .map_err(|()| std::io::Error::other("unsupported test input event"))
    }

    fn key_event(stroke: &KeyStroke) -> Result<ReedlineRawEvent, std::io::Error> {
        raw_event(event_for_stroke(stroke))
    }

    fn host_binding(
        sequence: Vec<KeyStroke>,
        mode: Option<ReadlineKeymap>,
    ) -> HostKeySequenceBinding {
        HostKeySequenceBinding {
            sequence: KeySequence::Strokes(sequence),
            mode,
            action: HostKeyAction::Callback(Arc::new(|_| Ok(KeyDecision::Resume))),
        }
    }

    fn hosted_maps(
        bindings: Vec<HostKeySequenceBinding>,
    ) -> Result<BindingMaps, Box<dyn std::error::Error>> {
        let extensions = SessionExtensions::new();
        extensions.register(
            extensions.config_version(),
            SessionContributions {
                key_sequences: bindings,
                ..SessionContributions::default()
            },
        )?;
        let mut maps = BindingMaps::new(reedline::default_emacs_keybindings());
        maps.set_session_extensions(Some(extensions));
        maps.set_chord_timeout(100);
        Ok(maps)
    }

    fn inserts(character: char) -> ReedlineEvent {
        ReedlineEvent::Edit(vec![EditCommand::InsertChar(character)])
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn host_sequences_take_precedence_over_emacs_digit_arguments()
    -> Result<(), Box<dyn std::error::Error>> {
        let one = alt('1');
        let two = alt('2');
        let x = char_key('x');
        let short = KeySequence::from(one.clone());
        let long = KeySequence::Strokes(vec![two.clone(), x.clone()]);
        let mut maps = hosted_maps(vec![
            host_binding(vec![one.clone()], None),
            host_binding(vec![two.clone(), x.clone()], None),
        ])?;
        let start = Instant::now();
        let deadline = start + Duration::from_millis(100);

        assert_eq!(
            maps.parse_event_at(key_event(&one)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.take_host_sequence().ok_or("missing Alt+1 callback")?.2,
            short
        );
        assert_eq!(maps.argument_count, None);

        assert_eq!(
            maps.parse_event_at(key_event(&two)?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.input_deadline(), Some(deadline));
        assert_eq!(
            maps.parse_event_at(key_event(&x)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.take_host_sequence()
                .ok_or("missing Alt+2 x callback")?
                .2,
            long
        );
        assert_eq!(maps.argument_count, None);

        assert_eq!(
            maps.parse_event_at(key_event(&two)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.handle_input_timeout(deadline),
            Some(ReedlineEvent::None)
        );
        assert_eq!(maps.argument_count, Some(2));
        assert!(maps.take_host_sequence().is_none());
        assert_eq!(maps.parse_event_at(key_event(&x)?, deadline), inserts('x'));

        assert_eq!(
            maps.parse_event_at(key_event(&two)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.parse_event_at(key_event(&char_key('3'))?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.argument_count, Some(2));
        let replayed = maps
            .next_replay_event()
            .ok_or("missing digit after prefix mismatch")?;
        assert_eq!(maps.parse_event_at(replayed, start), ReedlineEvent::None);
        assert_eq!(maps.argument_count, Some(23));
        assert_eq!(maps.parse_event_at(key_event(&x)?, start), inserts('x'));
        assert!(maps.take_host_sequence().is_none());

        assert_eq!(
            maps.parse_event_at(key_event(&alt('4'))?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.input_deadline(), None);
        assert_eq!(maps.argument_count, Some(4));
        assert_eq!(
            maps.parse_event_at(key_event(&char_key('5'))?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.argument_count, Some(45));
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn without_host_sequences_a_terminal_without_tty_keys_keeps_its_ctrl_c_binding()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut maps = BindingMaps::new(reedline::default_emacs_keybindings());
        let key = control('c');
        maps.bind(
            key.clone().into(),
            KeyAction::ShellCommand("configured-interrupt".into()),
        )?;
        assert_eq!(
            maps.key_sequence_status(ReadlineKeymap::Emacs, &key.clone().into())
                .source,
            Some(KeyBindingSource::Readline)
        );
        assert_eq!(
            maps.parse_event(key_event(&key)?),
            ReedlineEvent::ExecuteHostCommand("configured-interrupt".into()),
        );
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn key_status_reports_terminal_interrupt_and_its_blocking_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let mode = ReadlineKeymap::Emacs;
        let c = control('c');
        let g = control('g');
        let x = char_key('x');
        let chord = KeySequence::Strokes(vec![c.clone(), x.clone()]);
        let mut maps = hosted_maps(vec![
            host_binding(vec![c.clone()], None),
            host_binding(vec![g.clone()], None),
            host_binding(vec![c.clone(), x], None),
        ])?;

        for terminal_keys in [vec![], vec![(3, None)]] {
            maps.terminal_keys = terminal_keys;
            for key in [
                KeySequence::from(c.clone()),
                KeySequence::Bytes(vec![vec![3]]),
            ] {
                assert_eq!(
                    maps.key_sequence_status(mode, &key).source,
                    Some(KeyBindingSource::TerminalControl)
                );
            }
            let status = maps.key_sequence_status(mode, &chord);
            assert_eq!(status.source, Some(KeyBindingSource::Host));
            let blocker = status
                .blocking_prefix
                .ok_or("missing terminal interrupt prefix")?;
            assert_eq!(blocker.source, KeyBindingSource::TerminalControl);
            assert!(equivalent_host_sequences(
                &blocker.sequence,
                &c.clone().into()
            ));
            assert_eq!(maps.parse_event(key_event(&c)?), ReedlineEvent::CtrlC);
            assert!(maps.take_host_sequence().is_none());
        }

        maps.terminal_keys = vec![(7, None)];
        assert_eq!(
            maps.key_sequence_status(mode, &c.into()).source,
            Some(KeyBindingSource::Host)
        );
        maps.bind(
            g.clone().into(),
            KeyAction::ShellCommand("user-action".into()),
        )?;
        assert_eq!(
            maps.key_sequence_status(mode, &g.clone().into()).source,
            Some(KeyBindingSource::TerminalControl)
        );
        assert_eq!(maps.parse_event(key_event(&g)?), ReedlineEvent::CtrlC);
        assert!(maps.take_host_sequence().is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn key_status_respects_readline_overrides_of_terminal_edit_bindings()
    -> Result<(), Box<dyn std::error::Error>> {
        let mode = ReadlineKeymap::Emacs;
        let u = control('u');
        let mut maps = hosted_maps(vec![host_binding(vec![u.clone()], None)])?;
        maps.terminal_keys = vec![(21, Some(InputFunction::UnixLineDiscard))];
        let sequence = KeySequence::from(u.clone());
        assert_eq!(
            maps.key_sequence_status(mode, &sequence).source,
            Some(KeyBindingSource::TerminalControl)
        );
        assert_ne!(maps.parse_event(key_event(&u)?), ReedlineEvent::None);
        assert!(maps.take_host_sequence().is_none());

        maps.bind(
            sequence.clone(),
            KeyAction::ShellCommand("user-action".into()),
        )?;
        assert_eq!(
            maps.key_sequence_status(mode, &sequence).source,
            Some(KeyBindingSource::Readline)
        );
        assert_eq!(
            maps.parse_event(key_event(&u)?),
            ReedlineEvent::ExecuteHostCommand("user-action".into())
        );
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn host_sequence_matches_or_replays_in_order() -> Result<(), Box<dyn std::error::Error>> {
        let j = char_key('j');
        let k = char_key('k');
        let x = char_key('x');
        let start = Instant::now();
        let before = start + Duration::from_millis(99);
        let deadline = start + Duration::from_millis(100);
        let mut maps = hosted_maps(vec![host_binding(vec![char_key('j'), char_key('k')], None)])?;

        assert_eq!(
            maps.parse_event_at(key_event(&j)?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.input_deadline(), Some(deadline));
        assert_eq!(maps.handle_input_timeout(before), None);
        assert_eq!(maps.handle_input_timeout(deadline), Some(inserts('j')));
        assert_eq!(maps.input_deadline(), None);
        assert!(maps.take_host_sequence().is_none());

        assert_eq!(
            maps.parse_event_at(key_event(&j)?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.parse_event_at(key_event(&x)?, before), inserts('j'));
        let replayed = maps
            .next_replay_event()
            .ok_or("missing replayed mismatch")?;
        assert_eq!(maps.parse_event_at(replayed, before), inserts('x'));
        assert!(maps.next_replay_event().is_none());

        assert_eq!(
            maps.parse_event_at(key_event(&j)?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.parse_event_at(key_event(&x)?, deadline), inserts('j'));
        let replayed = maps
            .next_replay_event()
            .ok_or("missing key after deadline")?;
        assert_eq!(maps.parse_event_at(replayed, deadline), inserts('x'));

        assert_eq!(
            maps.parse_event_at(key_event(&j)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.parse_event_at(key_event(&k)?, before),
            ReedlineEvent::None
        );
        assert!(maps.take_host_sequence().is_some());
        assert!(maps.take_host_sequence().is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn short_host_binding_waits_and_readline_exact_has_priority()
    -> Result<(), Box<dyn std::error::Error>> {
        let start = Instant::now();
        let before = start + Duration::from_millis(1);
        let deadline = start + Duration::from_millis(100);
        let x = control('x');
        let r = control('r');
        let g = control('g');
        let host_long = KeySequence::Strokes(vec![x.clone(), g.clone()]);
        let mut maps = hosted_maps(vec![
            host_binding(vec![x.clone()], None),
            host_binding(vec![x.clone(), g.clone()], None),
        ])?;
        maps.bind(
            KeySequence::Strokes(vec![x.clone(), r.clone()]),
            KeyAction::ShellCommand("readline-long".into()),
        )?;

        assert_eq!(
            maps.parse_event_at(key_event(&x)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.handle_input_timeout(deadline),
            Some(ReedlineEvent::None)
        );
        assert_eq!(
            maps.take_host_sequence().ok_or("missing short callback")?.2,
            KeySequence::from(x.clone())
        );

        assert_eq!(
            maps.parse_event_at(key_event(&x)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.parse_event_at(key_event(&r)?, before),
            ReedlineEvent::ExecuteHostCommand("readline-long".into())
        );
        assert!(maps.take_host_sequence().is_none());

        assert_eq!(
            maps.parse_event_at(key_event(&x)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.parse_event_at(key_event(&g)?, before),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.take_host_sequence().ok_or("missing long callback")?.2,
            host_long
        );

        maps.bind(
            x.clone().into(),
            KeyAction::ShellCommand("readline-short".into()),
        )?;
        assert_eq!(
            maps.parse_event_at(key_event(&x)?, start),
            ReedlineEvent::ExecuteHostCommand("readline-short".into())
        );
        assert_eq!(maps.input_deadline(), None);
        let status = maps.key_sequence_status(ReadlineKeymap::Emacs, &host_long);
        assert_eq!(status.source, Some(KeyBindingSource::Host));
        let blocking = status.blocking_prefix.ok_or("missing blocking prefix")?;
        assert_eq!(blocking.sequence, KeySequence::from(x));
        assert_eq!(blocking.source, KeyBindingSource::Readline);
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn terminal_aliases_and_explicit_unbinding_hide_host_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let tab = KeyStroke::from(Key::Tab);
        let i = control('i');
        let mut maps = hosted_maps(vec![host_binding(vec![i.clone()], None)])?;
        assert_eq!(maps.parse_event(key_event(&tab)?), ReedlineEvent::None);
        assert!(maps.take_host_sequence().is_some());

        maps.bind(
            tab.clone().into(),
            KeyAction::ShellCommand("user-tab".into()),
        )?;
        assert_eq!(
            maps.key_sequence_status(ReadlineKeymap::Emacs, &i.clone().into())
                .source,
            Some(KeyBindingSource::Readline)
        );
        assert_eq!(
            maps.parse_event(key_event(&tab)?),
            ReedlineEvent::ExecuteHostCommand("user-tab".into())
        );
        maps.bind(i.into(), KeyAction::ShellCommand("user-control-i".into()))?;
        assert_eq!(
            maps.parse_event(key_event(&tab)?),
            ReedlineEvent::ExecuteHostCommand("user-control-i".into())
        );
        assert!(maps.try_unbind(tab.clone().into()));
        assert_eq!(maps.parse_event(key_event(&tab)?), ReedlineEvent::None);
        assert!(maps.take_host_sequence().is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn native_actions_and_replay_yield_between_input_events()
    -> Result<(), Box<dyn std::error::Error>> {
        let j = char_key('j');
        let start = Instant::now();
        let mut maps = hosted_maps(vec![
            HostKeySequenceBinding {
                sequence: char_key('s').into(),
                mode: None,
                action: HostKeyAction::Edit(vec![InputFunction::Undo, InputFunction::AcceptLine]),
            },
            host_binding(vec![j.clone(), char_key('k')], None),
        ])?;
        assert_eq!(
            maps.parse_event_at(key_event(&char_key('s'))?, start),
            ReedlineEvent::Edit(vec![EditCommand::Undo])
        );
        assert_eq!(maps.input_deadline(), Some(start));
        assert_eq!(maps.handle_input_timeout(start), Some(ReedlineEvent::Enter));
        assert_eq!(maps.input_deadline(), None);

        maps.define_macro(
            char_key('q').into(),
            KeySequence::Strokes(vec![j, char_key('x'), char_key('y')]),
        )?;
        maps.define_macro(
            char_key('x').into(),
            KeySequence::Strokes(vec![char_key('a'), char_key('b')]),
        )?;
        assert_eq!(
            maps.parse_event_at(key_event(&char_key('q'))?, start),
            ReedlineEvent::None
        );
        for expected in [
            ReedlineEvent::None,
            inserts('j'),
            ReedlineEvent::None,
            inserts('a'),
            inserts('b'),
            inserts('y'),
        ] {
            let replayed = maps.next_replay_event().ok_or("missing scheduled key")?;
            assert_eq!(maps.parse_event_at(replayed, start), expected);
        }
        assert!(maps.next_replay_event().is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn pending_keys_are_scoped_to_modes_and_reads() -> Result<(), Box<dyn std::error::Error>> {
        let start = Instant::now();
        let j = char_key('j');
        let q = char_key('q');
        let mut maps = hosted_maps(vec![
            host_binding(vec![q.clone()], Some(ReadlineKeymap::Emacs)),
            host_binding(vec![q.clone()], Some(ReadlineKeymap::ViInsert)),
            host_binding(vec![q.clone()], Some(ReadlineKeymap::ViCommand)),
            host_binding(vec![j.clone(), char_key('k')], None),
        ])?;
        let sequence_mode = |maps: &mut BindingMaps| -> Result<_, Box<dyn std::error::Error>> {
            assert_eq!(
                maps.parse_event_at(key_event(&q)?, start),
                ReedlineEvent::None
            );
            Ok(maps.take_host_sequence().ok_or("missing mode callback")?.3)
        };
        assert_eq!(sequence_mode(&mut maps)?, ReadlineKeymap::Emacs);
        assert_eq!(
            maps.parse_event_at(key_event(&j)?, start),
            ReedlineEvent::None
        );
        assert_eq!(maps.reset_input(true), vec![EditCommand::InsertChar('j')]);
        assert_eq!(maps.input_deadline(), None);
        maps.sync_shell_mode(true);
        assert_eq!(sequence_mode(&mut maps)?, ReadlineKeymap::ViInsert);
        let _ = maps.parse_event_at(key_event(&KeyStroke::from(Key::Escape))?, start);
        assert_eq!(sequence_mode(&mut maps)?, ReadlineKeymap::ViCommand);

        assert_eq!(
            maps.parse_event_at(key_event(&j)?, start),
            ReedlineEvent::None
        );
        assert_eq!(
            maps.parse_event_at(key_event(&control('c'))?, start),
            ReedlineEvent::CtrlC
        );
        assert_eq!(maps.input_deadline(), None);
        assert!(maps.take_host_sequence().is_none());
        maps.sync_shell_mode(false);
        assert_eq!(
            maps.parse_event_at(raw_event(Event::Paste("jk".into()))?, start),
            ReedlineEvent::Edit(vec![EditCommand::InsertString("jk".into())])
        );
        assert!(maps.take_host_sequence().is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn host_key_removal_waits_for_the_next_input() -> Result<(), Box<dyn std::error::Error>> {
        let extensions = SessionExtensions::with_input_config_snapshots();
        let key = alt('s');
        let sequence = KeySequence::from(key.clone());
        let mode = ReadlineKeymap::Emacs;
        let registration = extensions.register(
            extensions.config_version(),
            SessionContributions {
                keys: vec![HostKeyBinding {
                    key: key.clone(),
                    handler: std::sync::Arc::new(|_| Ok(KeyDecision::SubmitRaw)),
                }],
                ..SessionContributions::default()
            },
        )?;
        let mut maps = BindingMaps::new(reedline::default_emacs_keybindings());
        maps.set_session_extensions(Some(extensions.clone()));
        let first = extensions.begin_input_config()?;
        let next_version = extensions.unregister(extensions.config_version(), registration)?;
        assert_eq!(
            maps.key_sequence_status(mode, &sequence).source,
            Some(KeyBindingSource::HostFallback)
        );
        assert_eq!(maps.parse_event(key_event(&key)?), ReedlineEvent::None);
        let (version, _) = maps
            .take_host_handler()
            .ok_or_else(|| std::io::Error::other("missing host key handler"))?;
        assert_eq!(version, extensions.active_config_version());
        assert_ne!(version, next_version);
        drop(first);

        let _second = extensions.begin_input_config()?;
        assert_ne!(
            maps.key_sequence_status(mode, &sequence).source,
            Some(KeyBindingSource::HostFallback)
        );
        let _ = maps.parse_event(key_event(&key)?);
        assert!(maps.take_host_handler().is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn unloading_a_host_key_keeps_the_users_later_binding() -> Result<(), Box<dyn std::error::Error>>
    {
        let extensions = SessionExtensions::new();
        let stroke = control('b');
        let sequence = KeySequence::from(stroke.clone());
        let mode = ReadlineKeymap::Emacs;
        let registration = extensions.register(
            extensions.config_version(),
            SessionContributions {
                keys: vec![HostKeyBinding {
                    key: stroke.clone(),
                    handler: std::sync::Arc::new(|_| Ok(KeyDecision::SubmitRaw)),
                }],
                ..SessionContributions::default()
            },
        )?;
        let mut maps = BindingMaps::new(reedline::default_emacs_keybindings());
        maps.set_session_extensions(Some(extensions.clone()));
        assert_eq!(
            maps.key_sequence_status(mode, &sequence).source,
            Some(KeyBindingSource::HostFallback)
        );
        assert_eq!(maps.parse_event(key_event(&stroke)?), ReedlineEvent::None);
        assert!(maps.take_host_handler().is_some());

        let user_binding = KeyAction::ShellCommand("echo bound".to_owned());
        maps.bind(sequence.clone(), user_binding.clone())?;
        assert_eq!(
            maps.key_sequence_status(mode, &sequence).source,
            Some(KeyBindingSource::Readline)
        );
        assert_eq!(
            maps.parse_event(key_event(&stroke)?),
            ReedlineEvent::ExecuteHostCommand("echo bound".into())
        );
        assert!(maps.take_host_handler().is_none());
        extensions.unregister(extensions.config_version(), registration)?;
        assert_eq!(
            maps.key_sequence_status(mode, &sequence).source,
            Some(KeyBindingSource::Readline)
        );
        assert_eq!(maps.get_current().get(&sequence), Some(&user_binding));
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn key_status_distinguishes_legacy_fallbacks_and_mode_specific_host_sequences()
    -> Result<(), Box<dyn std::error::Error>> {
        let emacs = ReadlineKeymap::Emacs;
        let vi_insert = ReadlineKeymap::ViInsert;
        let tab = KeyStroke::from(Key::Tab);
        let i = control('i');
        let one = alt('1');
        let mut maps = hosted_maps(vec![host_binding(vec![i.clone()], Some(emacs))])?;
        let extensions = maps.extensions.clone().ok_or("missing host extensions")?;
        let legacy_key = |key| HostKeyBinding {
            key,
            handler: Arc::new(|_| Ok(KeyDecision::Resume)),
        };
        extensions.register(
            extensions.config_version(),
            SessionContributions {
                keys: vec![legacy_key(i.clone()), legacy_key(one.clone())],
                ..SessionContributions::default()
            },
        )?;
        let sequence = KeySequence::from(i);
        assert_eq!(
            maps.key_sequence_status(emacs, &sequence).source,
            Some(KeyBindingSource::Host)
        );
        assert_ne!(
            maps.key_sequence_status(vi_insert, &sequence).source,
            Some(KeyBindingSource::HostFallback)
        );
        assert_eq!(
            maps.key_sequence_status(emacs, &one.clone().into()).source,
            Some(KeyBindingSource::EditorDefault)
        );
        assert_eq!(
            maps.key_sequence_status(emacs, &KeySequence::Bytes(vec![b"\x1b1".to_vec()]))
                .source,
            Some(KeyBindingSource::EditorDefault)
        );
        assert_eq!(maps.parse_event(key_event(&one)?), ReedlineEvent::None);
        assert!(maps.take_host_handler().is_none());

        extensions.register(
            extensions.config_version(),
            SessionContributions {
                keys: vec![legacy_key(tab.clone())],
                ..SessionContributions::default()
            },
        )?;
        assert_eq!(
            maps.key_sequence_status(vi_insert, &sequence).source,
            Some(KeyBindingSource::HostFallback)
        );
        assert_eq!(maps.parse_event(key_event(&tab)?), ReedlineEvent::None);
        assert!(maps.take_host_sequence().is_some());
        assert!(maps.take_host_handler().is_none());

        maps.sync_shell_mode(true);
        assert_eq!(maps.parse_event(key_event(&tab)?), ReedlineEvent::None);
        assert!(maps.take_host_sequence().is_none());
        assert!(maps.take_host_handler().is_some());
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn legacy_fallback_can_handle_a_nonmatching_host_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let x = control('x');
        let start = Instant::now();
        let sequence = KeySequence::from(x.clone());
        let mut maps = hosted_maps(vec![host_binding(vec![x.clone(), control('g')], None)])?;
        let extensions = maps.extensions.clone().ok_or("missing host extensions")?;
        extensions.register(
            extensions.config_version(),
            SessionContributions {
                keys: vec![HostKeyBinding {
                    key: x.clone(),
                    handler: Arc::new(|_| Ok(KeyDecision::Resume)),
                }],
                ..SessionContributions::default()
            },
        )?;
        assert_eq!(
            maps.key_sequence_status(ReadlineKeymap::Emacs, &sequence)
                .source,
            Some(KeyBindingSource::HostFallback)
        );
        assert_eq!(
            maps.parse_event_at(key_event(&x)?, start),
            ReedlineEvent::None
        );
        assert!(maps.take_host_handler().is_none());
        let deadline = maps
            .input_deadline()
            .ok_or("missing host prefix deadline")?;
        assert_eq!(
            maps.handle_input_timeout(deadline),
            Some(ReedlineEvent::None)
        );
        assert!(maps.take_host_sequence().is_none());
        assert!(maps.take_host_handler().is_some());
        Ok(())
    }
}
