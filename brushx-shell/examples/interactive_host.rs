//! An embedded BrushX session with live display updates and structured events.

#[cfg(reedline_backend)]
pub(crate) fn main() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

#[cfg(not(reedline_backend))]
fn main() {
    eprintln!("This example requires the Reedline backend.");
}

#[cfg(reedline_backend)]
async fn run() -> anyhow::Result<()> {
    use std::{
        num::NonZeroUsize,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use anyhow::Context as _;

    use brushx_builtins::{BuiltinSet, ShellBuilderExt as _};
    use brushx_core::builtins::HostCommandEntry;
    use brushx_interactive::{
        InteractiveOptions, InteractiveShell, ReedlineInputBackend, ShellRef, UIOptions,
        session::{DisplaySettings, SessionExtensions},
    };

    let shell: ShellRef = Arc::new(tokio::sync::Mutex::new(
        brushx_core::Shell::builder()
            .interactive(true)
            .profile(brushx_core::ProfileLoadBehavior::Skip)
            .rc(brushx_core::RcLoadBehavior::Skip)
            .default_builtins(BuiltinSet::BashMode)
            .build()
            .await?,
    ));
    shell
        .lock()
        .await
        .builtins_mut()
        .register_host_commands(vec![HostCommandEntry {
            name: "host-copy".to_owned(),
            execute: Arc::new(host_copy),
        }])?;
    let mut editor = ReedlineInputBackend::new(
        &UIOptions::builder().disable_highlighting(true).build(),
        &shell,
    )?;
    let extensions = SessionExtensions::new();
    let mut events =
        extensions.subscribe_recording(NonZeroUsize::new(128).context("event queue capacity")?);
    let raw_texts = Arc::new(Mutex::new(Vec::new()));
    let _ = extensions.register(
        extensions.config_version(),
        contributions(raw_texts.clone()),
    )?;

    // Type `false`, then move the cursor left three times. The host updates
    // both the prompt and highlighting without leaving this editing session.
    let mut interactive =
        InteractiveShell::new(&shell, &mut editor, &InteractiveOptions::default())?
            .with_extensions(extensions.clone());
    let display_host = extensions;
    let finished = Arc::new(AtomicBool::new(false));
    let worker_finished = finished.clone();
    let update = tokio::task::spawn_blocking(move || {
        while !display_host
            .edit_snapshot()
            .is_some_and(|edit| edit.text == "false" && edit.cursor == 2)
        {
            if worker_finished.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let mut display = DisplaySettings::default();
        display.prompt.left = Some("updated> ".to_owned());
        display.syntax_highlighting = Some(true);
        display_host.update_display(display_host.config_version(), display);
    });

    let result = interactive.run_interactively().await;
    finished.store(true, Ordering::Relaxed);
    update.await?;
    drop(interactive);
    // The host owns its terminal output. Print the events after editing ends.
    while let Ok(record) = events.try_recv() {
        eprintln!("{:?}", record.event);
    }
    let dropped = events.dropped_events();
    if dropped > 0 {
        eprintln!("recording missed {dropped} session events");
    }
    for text in raw_texts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
    {
        eprintln!("host accepted {text:?}");
    }
    result?;
    Ok(())
}

#[cfg(reedline_backend)]
fn contributions(
    raw_texts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> brushx_interactive::session::SessionContributions {
    use brushx_core::interfaces::{InputFunction, Key, KeySequence, KeyStroke, ReadlineKeymap};
    use brushx_interactive::session::{
        HostKeyAction, HostKeyBinding, HostKeySequenceBinding, InputSource, KeyDecision,
        PromptOverride, SessionContributions, SubmissionDecision,
    };
    use std::sync::Arc;

    let mut contributions = SessionContributions::default();
    contributions.prompts.push(Arc::new(|_| {
        let mut prompt = PromptOverride::default();
        prompt.left = Some("host> ".to_owned());
        Ok(prompt)
    }));
    // Keep all ordinary candidates. For the sample completion rule, filter
    // out one of the two Bash-generated candidates.
    contributions.completions.push(Arc::new(|edit, candidates| {
        Ok(candidates
            .iter()
            .filter(|candidate| {
                !(edit.text.starts_with("echo demo-") && candidate.text.starts_with("demo-hidden"))
            })
            .cloned()
            .collect())
    }));
    // Alt+S explicitly submits the original draft, even with unmatched quotes.
    contributions.keys.push(HostKeyBinding {
        key: KeyStroke {
            alt: true,
            ..KeyStroke::from(Key::Character('s'))
        },
        handler: Arc::new(|_| Ok(KeyDecision::SubmitRaw)),
    });
    // Ctrl-X Ctrl-G moves to the start of the current line in Emacs mode.
    let control = |key| KeyStroke {
        control: true,
        ..KeyStroke::from(Key::Character(key))
    };
    contributions.key_sequences.push(HostKeySequenceBinding {
        sequence: KeySequence::Strokes(vec![control('x'), control('g')]),
        mode: Some(ReadlineKeymap::Emacs),
        action: HostKeyAction::Edit(vec![InputFunction::BeginningOfLine]),
    });
    contributions.submission = Some(Arc::new(move |input| {
        if input.source == InputSource::Raw && input.text.starts_with("ask ") {
            raw_texts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(input.text.clone());
            Ok(SubmissionDecision::Consumed)
        } else {
            Ok(SubmissionDecision::Bash)
        }
    }));
    contributions
}

#[cfg(reedline_backend)]
fn host_copy(
    context: brushx_core::ExecutionContext<'_>,
    args: Vec<brushx_core::CommandArg>,
) -> brushx_core::builtins::BoxFuture<
    '_,
    Result<brushx_core::builtins::HostCommandOutcome, brushx_core::Error>,
> {
    use brushx_core::{ExecutionResult, builtins::HostCommandOutcome};
    use std::io::Write as _;

    Box::pin(async move {
        let prefix = args
            .into_iter()
            .next()
            .map_or_else(String::new, String::from);
        writeln!(context.stderr(), "host-copy received {prefix:?}")?;
        write!(context.stdout(), "{prefix}: ")?;
        std::io::copy(&mut context.stdin(), &mut context.stdout())?;
        Ok(HostCommandOutcome::Completed(ExecutionResult::new(7)))
    })
}
