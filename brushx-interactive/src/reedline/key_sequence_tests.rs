//! Hosted input tests for key sequences and native Readline actions.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use brushx_core::{
    ProfileLoadBehavior, RcLoadBehavior, Shell, ShellVariable,
    interfaces::{InputFunction, Key, KeySequence, ReadlineKeymap},
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use super::ReedlineInputBackend;
use crate::{
    InputBackend, InteractiveOptions, InteractiveShell, ShellError, ShellRef, UIOptions,
    session::{
        CompletionCandidate, EditAction, EditRequest, HostError, HostKeyAction,
        HostKeySequenceBinding, HostKeySequenceMatch, InputRoundVariables, InputSource,
        KeyDecision, RestartDraft, SessionContributions, SessionEvent, SessionExtensions,
    },
};

fn sequence(text: &str) -> KeySequence {
    KeySequence::Strokes(text.chars().map(|key| Key::Character(key).into()).collect())
}

fn native(text: &str, actions: Vec<InputFunction>) -> HostKeySequenceBinding {
    HostKeySequenceBinding {
        sequence: sequence(text),
        mode: Some(ReadlineKeymap::Emacs),
        action: HostKeyAction::Edit(actions),
    }
}

fn callback(
    text: &str,
    handler: impl Fn(&HostKeySequenceMatch) -> Result<KeyDecision, HostError> + Send + Sync + 'static,
) -> SessionContributions {
    SessionContributions {
        key_sequences: vec![HostKeySequenceBinding {
            sequence: sequence(text),
            mode: None,
            action: HostKeyAction::Callback(Arc::new(handler)),
        }],
        ..SessionContributions::default()
    }
}

const fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

const fn control(character: char) -> Event {
    Event::Key(KeyEvent::new(
        KeyCode::Char(character),
        KeyModifiers::CONTROL,
    ))
}

async fn shell() -> Result<ShellRef, ShellError> {
    let shell = Shell::builder()
        .interactive(true)
        .do_not_inherit_env(true)
        .profile(ProfileLoadBehavior::Skip)
        .rc(RcLoadBehavior::Skip)
        .var("HISTFILE", ShellVariable::new(""))
        .build()
        .await?;
    Ok(Arc::new(tokio::sync::Mutex::new(shell)))
}

async fn drive(
    shell: &ShellRef,
    extensions: SessionExtensions,
    draft: (&str, usize),
    mut input: impl FnMut() -> io::Result<Option<Event>> + Send + 'static,
) -> Result<(), ShellError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut backend = ReedlineInputBackend::new(&UIOptions::default(), shell)?.with_host_input(
        (80, 24),
        move |_| {
            if Instant::now() > deadline {
                return Err(io::Error::other("hosted key sequence test timed out"));
            }
            input()
        },
    );
    backend.set_read_buffer(draft.0.to_owned(), draft.1);
    InteractiveShell::new_hosted(shell, &mut backend, &InteractiveOptions::default())?
        .with_extensions(extensions)
        .run_interactively()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::panic_in_result_fn,
    reason = "assertions in a hosted editor test"
)]
async fn ordered_native_edits_and_accept_line_use_the_normal_submission_path()
-> Result<(), ShellError> {
    use InputFunction::{AcceptLine, BackwardChar, EndOfLine};

    let shell = shell().await?;
    let extensions = SessionExtensions::with_input_round_snapshots(InputRoundVariables::None);
    extensions
        .register(
            extensions.config_version(),
            SessionContributions {
                key_sequences: vec![
                    native("mn", vec![EndOfLine, BackwardChar, BackwardChar]),
                    native("jk", vec![EndOfLine, AcceptLine]),
                ],
                ..SessionContributions::default()
            },
        )
        .map_err(io::Error::other)?;
    let mut observed = extensions.subscribe(std::num::NonZeroUsize::new(16).unwrap());
    let frames = extensions.watch_editor_frames();
    let initial = "if guard=1; then";
    let continued = "if guard=1; then\n";
    let complete = "if guard=1; then\nanswer=executed; fi";
    let mut inputs = [
        (initial, 0, key(KeyCode::Char('m'))),
        (initial, 0, key(KeyCode::Char('n'))),
        (initial, initial.len() - 2, key(KeyCode::Char('j'))),
        (initial, initial.len() - 2, key(KeyCode::Char('k'))),
        (
            continued,
            continued.len(),
            Event::Paste("answer=executed; fi".to_owned()),
        ),
        (complete, complete.len(), key(KeyCode::Char('j'))),
        (complete, complete.len(), key(KeyCode::Char('k'))),
        ("", 0, control('d')),
    ]
    .into_iter();
    drive(&shell, extensions, (initial, 0), move || {
        let frame = frames.borrow().clone().unwrap();
        let (draft, cursor, event) = inputs
            .next()
            .ok_or_else(|| io::Error::other("too many reads"))?;
        assert_eq!(frame.edit.text, draft);
        assert_eq!(frame.edit.cursor, cursor);
        Ok(Some(event))
    })
    .await?;
    assert_eq!(
        shell.lock().await.env_str("answer").as_deref(),
        Some("executed")
    );
    let submissions: Vec<_> = std::iter::from_fn(|| observed.try_recv().ok())
        .filter(|event| matches!(event.as_ref(), SessionEvent::SubmissionResolved(_)))
        .collect();
    assert!(matches!(
        submissions.as_slice(),
        [event] if matches!(event.as_ref(), SessionEvent::SubmissionResolved(resolved)
            if resolved.submission.source == InputSource::Enter && resolved.command.is_some())
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::panic_in_result_fn,
    reason = "assertions in a hosted editor test"
)]
async fn native_bindings_accept_a_hint_word_undo_complete_and_search() -> Result<(), ShellError> {
    use InputFunction::{BrushXAcceptHintWord, Complete, ReverseSearchHistory, Undo};

    let shell = shell().await?;
    shell.lock().await.add_to_history("run alpha beta")?;
    let extensions = SessionExtensions::with_input_round_snapshots(InputRoundVariables::None);
    extensions
        .register(
            extensions.config_version(),
            SessionContributions {
                key_sequences: vec![
                    native("ha", vec![BrushXAcceptHintWord]),
                    native("un", vec![Undo]),
                    native("cw", vec![Complete]),
                    native("rs", vec![ReverseSearchHistory]),
                ],
                completions: vec![Arc::new(|draft, _| {
                    Ok(vec![CompletionCandidate::new(
                        0..draft.text.len(),
                        "run completed".to_owned(),
                    )])
                })],
                ..SessionContributions::default()
            },
        )
        .map_err(io::Error::other)?;
    let frames = extensions.watch_editor_frames();
    let mut inputs = [
        ("run ", false, key(KeyCode::Char('h'))),
        ("run ", false, key(KeyCode::Char('a'))),
        ("run alpha", false, key(KeyCode::Char('u'))),
        ("run alpha", false, key(KeyCode::Char('n'))),
        ("run ", false, key(KeyCode::Char('c'))),
        ("run ", false, key(KeyCode::Char('w'))),
        ("run completed", false, key(KeyCode::Char('r'))),
        ("run completed", false, key(KeyCode::Char('s'))),
        ("run completed", true, key(KeyCode::Esc)),
        ("run completed", false, control('u')),
        ("", false, control('d')),
    ]
    .into_iter();
    drive(&shell, extensions, ("run ", 4), move || {
        let frame = frames.borrow().clone().unwrap();
        let (draft, search, event) = inputs
            .next()
            .ok_or_else(|| io::Error::other("too many reads"))?;
        assert_eq!(frame.edit.text, draft);
        assert_eq!(frame.display.history_search, search);
        Ok(Some(event))
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::panic_in_result_fn,
    reason = "assertions in a hosted editor test"
)]
async fn pending_sequence_keeps_its_binding_until_the_editor_restarts() -> Result<(), ShellError> {
    let shell = shell().await?;
    let extensions = SessionExtensions::with_input_round_snapshots(InputRoundVariables::None);
    let old_hits = Arc::new(AtomicUsize::new(0));
    let new_hits = Arc::new(AtomicUsize::new(0));
    let callback_shell = shell.clone();
    let actions = extensions.clone();
    let hits = old_hits.clone();
    let id = extensions
        .register(
            extensions.config_version(),
            callback("jk", move |matched| {
                assert!(callback_shell.try_lock().is_ok());
                assert_eq!(matched.sequence, sequence("jk"));
                assert_eq!(matched.mode, ReadlineKeymap::Emacs);
                assert_eq!(matched.edit.text, "seed");
                assert!(matches!(
                    actions.request_edit(
                        actions.active_config_version(),
                        matched.edit.version,
                        EditAction::Replace {
                            text: "edited".to_owned(),
                            cursor: 6,
                        }
                    ),
                    EditRequest::Queued(_)
                ));
                hits.fetch_add(1, Ordering::Relaxed);
                Ok(KeyDecision::Resume)
            }),
        )
        .map_err(io::Error::other)?;

    let frames = extensions.watch_editor_frames();
    let actions = extensions.clone();
    let mut phase = 0;
    drive(&shell, extensions, ("seed", 4), move || {
        let frame = frames.borrow().clone().unwrap();
        let event = match phase {
            0 | 3 | 6 | 9 => key(KeyCode::Char('j')),
            1 => {
                let hits = new_hits.clone();
                actions
                    .replace(
                        actions.config_version(),
                        id,
                        callback("jk", move |_| {
                            hits.fetch_add(1, Ordering::Relaxed);
                            Ok(KeyDecision::Resume)
                        }),
                    )
                    .map_err(io::Error::other)?;
                assert_ne!(actions.active_config_version(), actions.config_version());
                key(KeyCode::Char('k'))
            }
            2 => {
                assert_eq!(old_hits.load(Ordering::Relaxed), 1);
                assert_eq!(new_hits.load(Ordering::Relaxed), 0);
                assert_eq!(frame.edit.text, "edited");
                key(KeyCode::Char('!'))
            }
            4 | 8 => {
                assert!(matches!(
                    actions.request_input_restart(frame.round.unwrap(), RestartDraft::Keep),
                    EditRequest::Queued(_)
                ));
                phase += 1;
                return Ok(None);
            }
            5 => {
                assert_eq!(actions.active_config_version(), actions.config_version());
                assert_eq!(frame.edit.text, "edited!j");
                key(KeyCode::Char('k'))
            }
            7 => {
                assert_eq!(frame.edit.text, "edited!jk");
                actions
                    .unregister(actions.config_version(), id)
                    .map_err(io::Error::other)?;
                assert_ne!(actions.active_config_version(), actions.config_version());
                key(KeyCode::Char('k'))
            }
            10 => key(KeyCode::Char('k')),
            11 => {
                assert_eq!(old_hits.load(Ordering::Relaxed), 1);
                assert_eq!(new_hits.load(Ordering::Relaxed), 1);
                assert_eq!(frame.edit.text, "edited!jkjk");
                control('u')
            }
            12 => control('d'),
            _ => return Err(io::Error::other("too many reads")),
        };
        phase += 1;
        Ok(Some(event))
    })
    .await
}
