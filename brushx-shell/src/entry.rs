//! Implements the command-line interface for the `brushx` shell.

use crate::args::CommandLineArgs;
use crate::args::{InputBackendType, StartupOption};
use crate::brushxctl::ShellBuilderBrushXBuiltinExt as _;
use crate::bundled;
use crate::config;
use crate::error_formatter;
use crate::events;
use crate::invocation::{InvocationError as ParseError, ShellInvocation};
use crate::productinfo;
use brushx_builtins::ShellBuilderExt as _;
use brushx_core::namedoptions::{ShellOptionKind, options as named_options};
#[cfg(feature = "experimental-builtins")]
use brushx_experimental_builtins::ShellBuilderExt as _;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::io::Write;
use std::sync::LazyLock;
use std::{path::Path, sync::Arc};
use tokio::sync::Mutex;
use winnow_args::Args as _;

pub(crate) mod argv;
#[cfg(all(unix, feature = "native-process-substitution"))]
mod substitution;

static TRACE_EVENT_CONFIG: LazyLock<Arc<tokio::sync::Mutex<Option<events::TraceEventConfig>>>> =
    LazyLock::new(|| Arc::new(tokio::sync::Mutex::new(None)));

#[cfg(all(unix, feature = "native-process-substitution"))]
type CliLauncher = substitution::Launcher;
#[cfg(not(all(unix, feature = "native-process-substitution")))]
type CliLauncher = brushx_core::extensions::DefaultProcessLauncher;
type BrushXShellExtensions =
    brushx_core::extensions::ShellExtensionsImpl<error_formatter::Formatter, CliLauncher>;
type BrushXShell = brushx_core::Shell<BrushXShellExtensions>;

const DEFAULT_PRIMARY_PROMPT: &str = r"[\u@\h \W]\$ ";
const COLORED_PRIMARY_PROMPT: &str = concat!(
    r"\[\e[90m\][\[\e[0m\]",
    r"\[\e[1;32m\]\u@\h\[\e[0m\] ",
    r"\[\e[1;34m\]\W\[\e[0m\]",
    r"\[\e[90m\]]\[\e[0m\]",
    r"\[\e[1;95m\]\$\[\e[0m\] ",
);

fn parse_words(words: &[OsString]) -> Result<CommandLineArgs, ParseError> {
    CommandLineArgs::parse_words(&winnow_args::words(words)).map_err(|err| render_parse_error(&err))
}

fn render_parse_error(err: &winnow_args::Error) -> ParseError {
    // Help goes to stdout with status 0; every other failure to stderr with 2.
    // Colored when the stream each goes to is a terminal that shows color.
    use std::io::IsTerminal as _;
    use winnow_args::{color::Theme, help::Style};
    const THEME: Theme = Theme::uniform(brushx_winnow_args_adapter::HELP_PALETTE);
    match err.render_help_styled(
        "brushx",
        Style::themed(&THEME, std::io::stdout().is_terminal()),
    ) {
        Some(message) => ParseError {
            message,
            exit_code: 0,
        },
        None => ParseError {
            message: err.render(Style::themed(&THEME, std::io::stderr().is_terminal())),
            exit_code: 2,
        },
    }
}

impl CommandLineArgs {
    /// Parses the shell command line, including brushx's `--` handling.
    pub(crate) fn parse_shell_args<T: Into<OsString>>(
        itr: impl IntoIterator<Item = T>,
    ) -> Result<Self, ParseError> {
        ShellInvocation::parse(itr).map(ShellInvocation::into_args)
    }

    pub(crate) fn parse_normalized(words: &[OsString]) -> Result<Self, ParseError> {
        let mut this = parse_words(words)?;
        for option in &this.startup_options {
            match option {
                StartupOption::Command(on) => this.command_string_mode = *on,
                StartupOption::Interactive(on) => this.interactive = *on,
                StartupOption::Login(on) => this.login = *on,
                StartupOption::Stdin(on) => this.read_commands_from_stdin = *on,
                StartupOption::Posix => this.posix = true,
                StartupOption::Named(on, name) if name == "posix" => this.posix = *on,
                _ => {}
            }
            if let Some((kind, name, _)) = option.setting()
                && name != argv::LIST_OPTIONS
                && named_options(kind).get(name).is_none()
            {
                let diagnostic = if matches!(kind, ShellOptionKind::Shopt) {
                    "invalid shell option name"
                } else {
                    "invalid option name"
                };
                return Err(ParseError {
                    message: format!("brushx: {name}: {diagnostic}"),
                    exit_code: 2,
                });
            }
        }

        if this.version {
            return Err(ParseError {
                message: format!("{} {}", productinfo::PRODUCT_NAME, crate::args::VERSION),
                exit_code: 0,
            });
        }

        // With `-c`, bash takes the command string from the first operand; the
        // operands after it keep their usual meaning, so the next one sets `$0`
        // and the rest become positional parameters.
        if this.command_string_mode {
            if this.script_args.is_empty() {
                return Err(ParseError {
                    message: "brushx: -c: option requires an argument".to_owned(),
                    exit_code: 2,
                });
            }
            this.command =
                Some(
                    this.script_args
                        .remove(0)
                        .into_string()
                        .map_err(|_| ParseError {
                            message: "brushx: the -c command must be valid UTF-8".to_owned(),
                            exit_code: 2,
                        })?,
                );
        }

        let operands = if this.command.is_some() || this.read_commands_from_stdin {
            this.script_args.as_slice()
        } else {
            this.script_args.get(1..).unwrap_or_default()
        };
        if operands.iter().any(|arg| arg.to_str().is_none()) {
            return Err(ParseError {
                message: "brushx: shell positional parameters must be valid UTF-8".to_owned(),
                exit_code: 2,
            });
        }

        Ok(this)
    }
}

/// Main entry point for the `brushx` shell.
pub fn run() {
    //
    // Install the bundled-command registry so it's available both for
    // bundled dispatch (handled next) and for builtin shim registration
    // during shell construction. With no bundled-providing features enabled
    // the registry is empty and both code paths become no-ops.
    //
    bundled::install_default_providers();

    //
    // If we were invoked as `brushx <DISPATCH_FLAG> <name> [args...]`, run the
    // bundled command and exit before doing any shell setup. This is the
    // hot path for in-binary coreutils invocations.
    //
    if let Some(code) = bundled::maybe_dispatch() {
        std::process::exit(code);
    }

    #[cfg(all(unix, feature = "native-process-substitution"))]
    if let Some(code) = substitution::maybe_run_worker() {
        std::process::exit(code);
    }

    //
    // Install panic handlers to clean up on panic.
    //
    install_panic_handlers();

    //
    // Answer a request from a generated completion script (`brushx __complete_word__ ...`)
    // before parsing: it isn't part of the shell's command line.
    //
    let completion_args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(answer) = CommandLineArgs::completion_request(&completion_args) {
        let _ = write!(std::io::stdout(), "{answer}");
        std::process::exit(0);
    }

    //
    // Parse args.
    //
    let args: Vec<_> = std::env::args_os().collect();

    let parsed_args = match CommandLineArgs::parse_shell_args(args.iter().cloned()) {
        Ok(parsed_args) => parsed_args,
        Err(error) => {
            // Help and version requests succeed, so they go to stdout like any
            // other requested output; real failures go to stderr. Help already
            // ends with a newline.
            let message = error.message.trim_end_matches('\n');
            let _ = if error.exit_code == 0 {
                writeln!(std::io::stdout(), "{message}")
            } else {
                writeln!(std::io::stderr(), "{message}")
            };
            std::process::exit(i32::from(error.exit_code));
        }
    };

    #[cfg(unix)]
    if let Err(error) = brushx_core::sys::signal::initialize_sigquit() {
        tracing::error!("failed to initialize SIGQUIT behavior: {error}");
        std::process::exit(1);
    }

    #[cfg(unix)]
    if parsed_args.is_interactive()
        && let Err(error) = brushx_core::sys::signal::initialize_interactive_sigterm()
    {
        tracing::error!("failed to initialize interactive SIGTERM behavior: {error}");
        std::process::exit(1);
    }

    //
    // Run.
    //
    #[cfg(any(unix, windows))]
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    #[cfg(not(any(unix, windows)))]
    let mut builder = tokio::runtime::Builder::new_current_thread();

    let Ok(runtime) = builder.enable_all().build() else {
        tracing::error!("error: failed to create Tokio runtime");
        std::process::exit(1);
    };

    let result = runtime.block_on(run_async(&args, parsed_args));

    let exit_code = match result {
        Ok(code) => code,
        Err(err) => {
            tracing::error!("error: {err:#}");
            1
        }
    };

    std::process::exit(i32::from(exit_code));
}

/// Installs panic handlers to report our panic and cleanly exit on panic.
fn install_panic_handlers() {
    //
    // Set up panic handler. On release builds, it will capture panic details to a
    // temporary .toml file and report a human-readable message to the screen.
    //
    human_panic::setup_panic!(
        human_panic::Metadata::new(productinfo::PRODUCT_NAME, productinfo::PRODUCT_VERSION)
            .homepage(productinfo::PRODUCT_DISPLAY_URI)
            .support(
                "please post a GitHub issue at https://github.com/BryanHeBY/BrushX/issues/new"
            )
    );

    //
    // If stdout is connected to a terminal, then register a new panic handler that
    // resets the terminal and then invokes the previously registered handler. In
    // dev/debug builds, the previously registered handler will be the default
    // handler; in release builds, it will be the one registered by `human_panic`.
    //
    if std::io::stdout().is_terminal() {
        let original_panic_handler = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            // Best-effort attempt to reset the terminal to defaults.
            let _ = try_reset_terminal_to_defaults();

            // Invoke the original handler
            original_panic_handler(panic_info);
        }));
    }
}

/// Run the brushx shell. Returns the exit code.
///
/// # Arguments
///
/// * `cli_args` - The command-line arguments to the shell, in string form.
/// * `args` - The already-parsed command-line arguments.
#[doc(hidden)]
async fn run_async(
    cli_args: &[OsString],
    args: CommandLineArgs,
) -> Result<u8, brushx_interactive::ShellError> {
    // Initializing tracing.
    let mut event_config = TRACE_EVENT_CONFIG.lock().await;
    *event_config = Some(events::TraceEventConfig::init(
        &args.enabled_debug_events,
        &args.disabled_events,
    ));
    drop(event_config);

    // Load configuration file.
    let file_config = config::load_config(args.no_config, args.config_file.as_deref())
        .into_config_or_log()
        .map_err(|e| brushx_interactive::ShellError::IoError(std::io::Error::other(e)))?;

    // Instantiate an appropriately configured shell and wrap it in an `Arc`. Note that we do
    // *not* run any code in the shell yet. We'll delay loading profiles and such until after
    // we've set up everything else (in `run_in_shell`).
    let mut shell: BrushXShell = instantiate_shell(&args, cli_args).await?;
    // Set the presentation and virtual namespace before executing profile or rc commands.
    let opts = shell.options_mut();
    opts.windows_forward_slashes = cfg!(windows)
        && file_config.windows.path_display_separator
            == config::WindowsPathDisplaySeparator::ForwardSlash;
    let virtual_drive_root = cfg!(windows) && file_config.windows.virtual_drive_root(&args);
    opts.windows_virtual_root = virtual_drive_root;
    if virtual_drive_root {
        opts.windows_virtual_root_prompt
            .clone_from(&file_config.windows.virtual_root_prompt);
    }
    let shell = Arc::new(Mutex::new(shell));

    {
        let shell = shell.lock().await;
        if args.write_option_listing(shell.options(), &mut shell.stdout())? {
            return Ok(0);
        }
    }

    // Run with the selected input backend. Each branch instantiates the concrete
    // backend type and calls `run_in_shell`, preserving static dispatch.
    let default_backend = get_default_input_backend_type(&args);
    let selected_backend = args.input_backend.unwrap_or(default_backend);

    // Build UI options by merging config file with CLI args.
    #[allow(unused_variables, reason = "not used when no backend features enabled")]
    let ui_options = file_config.to_ui_options(&args);

    let result = match selected_backend {
        #[cfg(reedline_backend)]
        InputBackendType::Reedline => {
            let mut input_backend =
                brushx_interactive::ReedlineInputBackend::new(&ui_options, &shell)?;
            run_with_editor(&shell, args, &mut input_backend, &ui_options).await
        }
        #[cfg(not(reedline_backend))]
        InputBackendType::Reedline => Err(brushx_interactive::ShellError::InputBackendNotSupported),

        #[cfg(basic_backend)]
        InputBackendType::Basic => {
            let mut input_backend =
                brushx_interactive::VtInputBackend::default().with_basic_style();
            let mut locked_shell = shell.lock().await;
            input_backend.install_key_bindings(&mut locked_shell);
            drop(locked_shell);
            run_with_editor(&shell, args, &mut input_backend, &ui_options).await
        }
        #[cfg(not(basic_backend))]
        InputBackendType::Basic => Err(brushx_interactive::ShellError::InputBackendNotSupported),

        #[cfg(minimal_backend)]
        InputBackendType::Minimal => {
            let mut input_backend = brushx_interactive::MinimalInputBackend;
            run_in_shell(&shell, args, &mut input_backend, &ui_options).await
        }
        #[cfg(not(minimal_backend))]
        InputBackendType::Minimal => Err(brushx_interactive::ShellError::InputBackendNotSupported),

        #[cfg(vt_backend)]
        InputBackendType::Vt => {
            let mut input_backend =
                brushx_interactive::VtInputBackend::default().with_ui_options(&ui_options);
            let mut locked_shell = shell.lock().await;
            input_backend.install_key_bindings(&mut locked_shell);
            drop(locked_shell);
            run_with_editor(&shell, args, &mut input_backend, &ui_options).await
        }
        #[cfg(not(vt_backend))]
        InputBackendType::Vt => Err(brushx_interactive::ShellError::InputBackendNotSupported),
    };

    // Display any error that percolated up.
    let exit_code = match result {
        Ok(code) => code,
        Err(brushx_interactive::ShellError::ShellError(e)) => {
            let shell = shell.lock().await;
            let mut stderr = shell.stderr();
            let _ = shell.display_error(&mut stderr, &e);
            drop(shell);
            1
        }
        Err(err) => {
            tracing::error!("error: {err:#}");
            1
        }
    };

    Ok(exit_code)
}

#[cfg(any(reedline_backend, vt_backend, basic_backend))]
async fn run_with_editor(
    shell: &brushx_interactive::ShellRef<impl brushx_core::ShellExtensions>,
    args: CommandLineArgs,
    editor: &mut impl brushx_interactive::InputBackend,
    ui_options: &brushx_interactive::UIOptions,
) -> Result<u8, brushx_interactive::ShellError> {
    #[cfg(minimal_backend)]
    if args.input_backend.is_none()
        && args.is_interactive()
        && args.will_read_commands_from_stdin()
        && std::io::stdin().is_terminal()
    {
        let mut input = TerminalInput {
            editor,
            tried_inputrc: false,
            last_read_edited: false,
        };
        return run_in_shell(shell, args, &mut input, ui_options).await;
    }
    run_in_shell(shell, args, editor, ui_options).await
}

/// Switches to plain terminal input between prompts when shell options disable editing.
#[cfg(all(minimal_backend, any(reedline_backend, vt_backend, basic_backend)))]
struct TerminalInput<'a, B> {
    editor: &'a mut B,
    tried_inputrc: bool,
    last_read_edited: bool,
}

#[cfg(all(minimal_backend, any(reedline_backend, vt_backend, basic_backend)))]
impl<B: brushx_interactive::InputBackend> brushx_interactive::InputBackend
    for TerminalInput<'_, B>
{
    fn expands_continuation_prompt_lazily(&self) -> bool {
        true
    }

    async fn read_line(
        &mut self,
        shell: &brushx_interactive::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: brushx_interactive::InteractivePrompt,
    ) -> Result<brushx_interactive::ReadResult, brushx_interactive::ShellError> {
        self.read_line_with_continuation(shell, prompt, true).await
    }

    async fn read_line_with_continuation(
        &mut self,
        shell: &brushx_interactive::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: brushx_interactive::InteractivePrompt,
        lazy_continuation: bool,
    ) -> Result<brushx_interactive::ReadResult, brushx_interactive::ShellError> {
        let mut state = shell.lock().await;
        let editing = state.options().emacs_mode || state.options().vi_mode;
        if editing
            && !std::mem::replace(&mut self.tried_inputrc, true)
            && state.readline_options().init_file.is_none()
        {
            brushx_builtins::load_default_inputrc(&mut *state).await;
        }
        drop(state);
        self.last_read_edited = editing;
        if editing {
            self.editor
                .read_line_with_continuation(shell, prompt, lazy_continuation)
                .await
        } else {
            brushx_interactive::MinimalInputBackend
                .read_line_with_continuation(shell, prompt, lazy_continuation)
                .await
        }
    }

    fn get_read_buffer(&self) -> Option<(String, usize)> {
        if self.last_read_edited {
            self.editor.get_read_buffer()
        } else {
            None
        }
    }

    fn set_read_buffer(&mut self, buffer: String, cursor: usize) {
        if self.last_read_edited {
            self.editor.set_read_buffer(buffer, cursor);
        }
    }
}

/// Runs the shell according to the provided command-line arguments.
/// Also responsible for loading profiles and rc files as appropriate.
///
/// # Arguments
///
/// * `shell_ref` - A reference to the shell to run.
/// * `args` - The parsed command-line arguments.
/// * `input_backend` - The input backend to use.
/// * `ui_options` - The user interface options to use.
async fn run_in_shell(
    shell_ref: &brushx_interactive::ShellRef<impl brushx_core::ShellExtensions>,
    args: CommandLineArgs,
    input_backend: &mut impl brushx_interactive::InputBackend,
    ui_options: &brushx_interactive::UIOptions,
) -> Result<u8, brushx_interactive::ShellError> {
    let read_commands_from_stdin = args.will_read_commands_from_stdin();
    let interactive_options: brushx_interactive::InteractiveOptions = ui_options.into();

    // Establish the defaults before startup files can replace them.
    {
        let mut shell = shell_ref.lock().await;
        shell.set_history_write_mode(interactive_options.history_write_mode);
        if read_commands_from_stdin
            && shell.options().interactive
            && !shell.options().posix_mode
            && !shell.options().sh_mode
            && std::io::stdin().is_terminal()
            && std::io::stderr().is_terminal()
        {
            let colored = !args.disable_color
                && std::env::var_os("TERM").as_deref() != Some(std::ffi::OsStr::new("dumb"))
                && std::env::var_os("NO_COLOR")
                    .as_deref()
                    .is_none_or(std::ffi::OsStr::is_empty);
            let default_prompt = if colored {
                COLORED_PRIMARY_PROMPT
            } else {
                DEFAULT_PRIMARY_PROMPT
            };
            shell.set_default_primary_prompt(default_prompt, None)?;
        }
    }

    // Before config files run, so they (and what they source) observe it -- and only for a
    // shell that goes on to read commands interactively below, since only such a shell
    // dispatches hooks.
    if read_commands_from_stdin {
        brushx_interactive::init_zsh_style_hooks(
            &mut *shell_ref.lock().await,
            &interactive_options,
        )?;
    }

    // Load profile and rc files as appropriate.
    if let Some(result) = initialize_shell(shell_ref, &args).await? {
        let mut shell = shell_ref.lock().await;
        shell.set_last_exit_status(result.exit_code.into());
        shell.on_exit().await?;
        return Ok(shell.last_exit_status());
    }

    // If a command was specified via -c, then run that command and then exit. Its result
    // is also the shell's last exit status, which is what's returned below for every mode.
    if let Some(command) = args.command {
        let _ = shell_ref.lock().await.run_dash_c_command(command).await?;

    // Otherwise read commands interactively: -s was given (positional args become parameters;
    // a script named among them is *not* run), or nothing to run was specified.
    } else if read_commands_from_stdin {
        brushx_interactive::InteractiveShell::new(shell_ref, input_backend, &interactive_options)?
            .run_interactively()
            .await?;

    // Otherwise a script path was given; run it. As with -c, its status is returned below.
    } else {
        let mut shell = shell_ref.lock().await;
        let positional = shell.current_shell_args().to_vec();
        let _ = shell
            .run_invoked_script(Path::new(&args.script_args[0]), positional)
            .await?;
        drop(shell);
    }

    // Make sure to return the last result observed in the shell.
    let result = shell_ref.lock().await.last_exit_status();

    Ok(result)
}

/// Initializes a shell by loading profile and rc files as appropriate.
///
/// # Arguments
///
/// * `shell_ref` - A reference to the shell to initialize.
/// * `args` - The parsed command-line arguments.
async fn initialize_shell(
    shell_ref: &brushx_interactive::ShellRef<impl brushx_core::ShellExtensions>,
    args: &CommandLineArgs,
) -> Result<Option<brushx_core::ExecutionResult>, brushx_interactive::ShellError> {
    let mut shell = shell_ref.lock().await;
    // Deliberately load the inputrc *after* the startup files: an rc file may export a new
    // INPUTRC, and the first prompt must use it. A `bind` call inside the rc loads it on
    // demand, before applying the rc's own bindings.
    if let Some(result) = args.load_startup(&mut *shell).await? {
        return Ok(Some(result));
    }
    if shell.options().interactive
        && (shell.options().emacs_mode || shell.options().vi_mode)
        && args.will_read_commands_from_stdin()
        && shell.readline_options().init_file.is_none()
    {
        brushx_builtins::load_default_inputrc(&mut *shell).await;
    }
    drop(shell);

    Ok(None)
}

/// Instantiates a shell from command-line arguments. Does *not* run any code in the shell.
///
/// # Arguments
///
/// * `args` - The parsed command-line arguments.
/// * `cli_args` - The raw command-line arguments.
async fn instantiate_shell(
    args: &CommandLineArgs,
    cli_args: &[OsString],
) -> Result<BrushXShell, brushx_interactive::ShellError> {
    #[cfg(feature = "experimental-load")]
    let mut shell = if let Some(load_file) = &args.load_file {
        instantiate_shell_from_file(load_file.as_path())?
    } else {
        instantiate_shell_from_args(args, cli_args).await?
    };

    #[cfg(not(feature = "experimental-load"))]
    let mut shell = instantiate_shell_from_args(args, cli_args).await?;

    // Register shims for any bundled commands in the installed registry.
    // Done here (not inside the inner instantiators) so both paths are
    // covered from a single site.
    bundled::register_shims(&mut shell);

    Ok(shell)
}

#[cfg(feature = "experimental-load")]
fn instantiate_shell_from_file(
    file_path: &Path,
) -> Result<BrushXShell, brushx_interactive::ShellError> {
    let mut shell: BrushXShell = serde_json::from_reader(std::fs::File::open(file_path)?)
        .map_err(|e| brushx_interactive::ShellError::IoError(std::io::Error::other(e)))?;

    // NOTE: We need to manually register builtins because we can't serialize/deserialize them.
    // TODO(serde): we should consider whether we could/should at least track *which* are enabled.
    let builtin_set = if shell.options().sh_mode {
        brushx_builtins::BuiltinSet::ShMode
    } else {
        brushx_builtins::BuiltinSet::BashMode
    };

    let builtins = brushx_builtins::default_builtins(builtin_set);

    for (builtin_name, builtin) in builtins {
        shell.builtins_mut().register(builtin_name, builtin);
    }

    // Add experimental builtins (if enabled).
    #[cfg(feature = "experimental-builtins")]
    for (builtin_name, builtin) in brushx_experimental_builtins::experimental_builtins() {
        shell.builtins_mut().register(builtin_name, builtin);
    }

    Ok(shell)
}

/// Instantiates a shell from command-line arguments. Does *not* run any code in the shell.
///
/// # Arguments
///
/// * `args` - The parsed command-line arguments.
/// * `cli_args` - The raw command-line arguments.
async fn instantiate_shell_from_args(
    args: &CommandLineArgs,
    cli_args: &[OsString],
) -> Result<BrushXShell, brushx_interactive::ShellError> {
    let argv0 = cli_args.first().map(OsString::as_os_str);
    let login = args.is_login(argv0);
    let read_commands_from_stdin = args.will_read_commands_from_stdin();
    let executable_name = argv0.map(|name| name.to_string_lossy().into_owned());
    let shell_name = args
        .effective_name(argv0)
        .map(|name| name.to_string_lossy().into_owned());
    let shell_args = args
        .positional_args()
        .iter()
        .filter_map(|arg| arg.to_str().map(str::to_owned))
        .collect();

    let builtin_set = if args.sh_mode {
        brushx_builtins::BuiltinSet::ShMode
    } else {
        brushx_builtins::BuiltinSet::BashMode
    };

    // Identify the file descriptors to inherit.
    let fds = args
        .inherited_fds
        .iter()
        .filter_map(|&fd| brushx_core::sys::fd::try_get_file_for_open_fd(fd).map(|file| (fd, file)))
        .collect();

    // Select parser implementation to use.
    #[cfg(feature = "experimental-parser")]
    let parser_impl = if args.experimental_parser {
        brushx_core::parser::ParserImpl::Winnow
    } else {
        brushx_core::parser::ParserImpl::Peg
    };

    #[cfg(not(feature = "experimental-parser"))]
    let parser_impl = brushx_core::parser::ParserImpl::Peg;

    // Set up the shell builder with the requested options.
    // NOTE: We skip loading profile and rc files here; that will be handled later after we've
    // fully instantiated everything we want set before running any code.
    let shell = brushx_core::Shell::builder_with_extensions::<BrushXShellExtensions>()
        .login(login)
        .interactive(args.is_interactive())
        .command_string_mode(args.command.is_some())
        .no_editing(args.no_editing)
        .profile(brushx_core::ProfileLoadBehavior::Skip)
        .rc(brushx_core::RcLoadBehavior::Skip)
        .do_not_inherit_env(args.do_not_inherit_env)
        .fds(fds)
        .shell_args(shell_args)
        .posix(args.posix || args.sh_mode)
        .read_commands_from_stdin(read_commands_from_stdin)
        .maybe_shell_name(shell_name)
        .shell_product_display_str(productinfo::get_product_display_str())
        .sh_mode(args.sh_mode)
        .parser(parser_impl)
        .error_formatter(new_error_behavior(args))
        .shell_version(env!("CARGO_PKG_VERSION").to_string());

    // Add builtins.
    let shell = shell.default_builtins(builtin_set).brushx_builtins();

    // Add experimental builtins (if enabled).
    #[cfg(feature = "experimental-builtins")]
    let shell = shell.experimental_builtins();

    // Build the shell.
    let mut shell = shell
        .build_with_runtime_options(|options| args.apply_options(options))
        .await?;
    if let Some(executable_name) = executable_name {
        shell.set_env_global("BASH", brushx_core::ShellVariable::new(executable_name))?;
    }
    if !shell.options().interactive
        && shell.options().enable_job_control
        && brushx_core::sys::terminal::get_foreground_pid().is_none()
    {
        let _ = writeln!(shell.stderr(), "brushx: no job control in this shell");
        shell.options_mut().enable_job_control = false;
    }

    // Make adjustments.
    if let Some(xtrace_file_path) = &args.xtrace_file_path {
        enable_xtrace_to_file(&mut shell, xtrace_file_path)?;
    }

    Ok(shell)
}

fn enable_xtrace_to_file(
    shell: &mut brushx_core::Shell<impl brushx_core::ShellExtensions>,
    file_path: &Path,
) -> Result<(), brushx_interactive::ShellError> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(file_path)
        .map_err(|e| {
            brushx_interactive::ShellError::FailedToCreateXtraceFile(file_path.to_path_buf(), e)
        })?;

    let file = brushx_core::openfiles::OpenFile::from(file);
    let file_fd = shell.open_files_mut().add(file)?;

    shell.options_mut().print_commands_and_arguments = true;
    shell.set_env_global(
        "BASH_XTRACEFD",
        brushx_core::ShellVariable::new(file_fd.to_string()),
    )?;

    Ok(())
}

const fn new_error_behavior(args: &CommandLineArgs) -> error_formatter::Formatter {
    error_formatter::Formatter {
        use_color: !args.disable_color,
    }
}

// The default input backend must be one this build offers.
#[cfg(not(any(reedline_backend, vt_backend, basic_backend, minimal_backend)))]
compile_error!("no input backend is enabled that works on this target; enable `minimal`");

/// Whether this build offers the given input backend; see `build.rs`.
const fn is_input_backend_available(backend: InputBackendType) -> bool {
    match backend {
        InputBackendType::Reedline => cfg!(reedline_backend),
        InputBackendType::Basic => cfg!(basic_backend),
        InputBackendType::Minimal => cfg!(minimal_backend),
        InputBackendType::Vt => cfg!(vt_backend),
    }
}

fn get_default_input_backend_type(args: &CommandLineArgs) -> InputBackendType {
    default_input_backend_type(
        std::io::stdin().is_terminal() && args.will_read_commands_from_stdin(),
    )
}

/// Returns the input backend to use if none is requested: the first this build
/// offers, of the richest for commands typed at a terminal, or else the simplest.
///
/// # Arguments
///
/// * `at_terminal` - Whether commands are typed at a terminal.
fn default_input_backend_type(at_terminal: bool) -> InputBackendType {
    use InputBackendType as B;

    // If stdin isn't a terminal, then `reedline` doesn't do the right thing
    // (reference: https://github.com/nushell/reedline/issues/509), so it comes last.
    let preferred = if at_terminal {
        [B::Reedline, B::Vt, B::Basic, B::Minimal]
    } else {
        [B::Minimal, B::Vt, B::Basic, B::Reedline]
    };

    // Some backend is always offered (see the `compile_error!` above).
    preferred
        .into_iter()
        .find(|backend| is_input_backend_available(*backend))
        .unwrap_or(B::Minimal)
}

pub(crate) fn get_event_config() -> Arc<tokio::sync::Mutex<Option<events::TraceEventConfig>>> {
    TRACE_EVENT_CONFIG.clone()
}

fn try_reset_terminal_to_defaults() -> Result<(), std::io::Error> {
    #[cfg(any(unix, windows))]
    {
        // Reset the console.
        let exec_result = crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::terminal::EnableLineWrap,
            crossterm::style::ResetColor,
            crossterm::event::DisableMouseCapture,
            crossterm::event::DisableBracketedPaste,
            crossterm::cursor::Show,
            crossterm::cursor::MoveToNextLine(1),
        );

        let raw_result = crossterm::terminal::disable_raw_mode();

        exec_result?;
        raw_result?;
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use anyhow::{Context as _, Result};
    use pretty_assertions::{assert_eq, assert_matches};

    fn args(strs: &[&str]) -> Vec<String> {
        strs.iter().map(|s| s.to_string()).collect()
    }

    fn option_settings(args: &CommandLineArgs) -> Vec<(&str, bool)> {
        args.startup_options
            .iter()
            .filter_map(StartupOption::setting)
            .map(|(_, name, on)| (name, on))
            .collect()
    }

    #[test]
    fn plus_options_are_options_only_before_operands() -> Result<()> {
        let parsed = CommandLineArgs::parse_shell_args(args(&[
            "brushx", "+o", "errexit", "-o", "nounset", "+O", "extglob", "script", "+o", "+Oz",
        ]))?;
        assert_eq!(
            option_settings(&parsed),
            [("errexit", false), ("nounset", true), ("extglob", false)]
        );
        assert_eq!(parsed.script_args, ["script", "+o", "+Oz"]);

        let parsed = CommandLineArgs::parse_shell_args(args(&[
            "brushx", "-xc", "echo", "arg0", "+o", "--", "+o",
        ]))?;
        assert_eq!(parsed.command.as_deref(), Some("echo"));
        assert_eq!(parsed.script_args, ["arg0", "+o", "--", "+o"]);
        Ok(())
    }

    #[test]
    fn parse_empty_args() -> Result<()> {
        let parsed_args = CommandLineArgs::parse_shell_args(args(&["brushx"]))?;
        assert_matches!(parsed_args.script_args.as_slice(), []);
        Ok(())
    }

    #[test]
    fn parse_script_and_args() -> Result<()> {
        let parsed_args = CommandLineArgs::parse_shell_args(args(&[
            "brushx",
            "some-script",
            "-x",
            "1",
            "--option",
        ]))?;
        assert_eq!(
            parsed_args.script_args,
            ["some-script", "-x", "1", "--option"]
        );
        Ok(())
    }

    #[test]
    fn parse_script_and_args_with_double_dash_in_script_args() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "some-script", "--"]))?;
        assert_eq!(parsed_args.script_args, ["some-script", "--"]);
        Ok(())
    }

    #[test]
    fn parse_unknown_args() {
        let result = CommandLineArgs::parse_shell_args(args(&["brushx", "--unknown-option"]));
        assert!(result.is_err());
    }

    #[test]
    fn reports_the_namespace_of_an_unknown_option() -> Result<()> {
        for (flag, diagnostic) in [
            ("-o", "invalid option name"),
            ("+o", "invalid option name"),
            ("-O", "invalid shell option name"),
            ("+O", "invalid shell option name"),
        ] {
            let result = ShellInvocation::parse(["brushx", flag, "missing", "-c", ":"]);
            let error = result
                .err()
                .context("unknown startup option was accepted")?;
            assert_eq!(error.exit_code(), 2);
            assert_eq!(error.to_string(), format!("brushx: missing: {diagnostic}"));
        }
        Ok(())
    }

    #[test]
    fn parse_c_with_double_dash_separator() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "--", "echo hello", "arg0"]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert_eq!(parsed_args.script_args, ["arg0"]);
        Ok(())
    }

    #[test]
    fn parse_c_with_double_dash_no_command() {
        assert!(CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "--"])).is_err());
    }

    #[test]
    fn parse_c_with_double_dash_command_is_double_dash() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "--", "--", "echo", "hi"]))?;
        assert_eq!(parsed_args.command, Some("--".to_string()));
        assert_eq!(parsed_args.script_args, ["echo", "hi"]);
        Ok(())
    }

    #[test]
    fn parse_ec_with_double_dash_separator() -> Result<()> {
        let parsed_args = CommandLineArgs::parse_shell_args(args(&[
            "brushx",
            "-ec",
            "--",
            "echo hello",
            "arg0",
        ]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert!(option_settings(&parsed_args).contains(&("e", true)));
        assert_eq!(parsed_args.script_args, ["arg0"]);
        Ok(())
    }

    #[test]
    fn parse_c_with_value_before_double_dash_unchanged() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "echo hi", "--", "arg0"]))?;
        assert_eq!(parsed_args.command, Some("echo hi".to_string()));
        assert_eq!(parsed_args.script_args, ["--", "arg0"]);
        Ok(())
    }

    #[test]
    fn parse_c_with_option_before_command() -> Result<()> {
        // bash takes -c's command string from the first operand, so options may
        // sit between the two: `bash -c -l 'echo hello' arg0`.
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "-l", "echo hello", "arg0"]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert!(parsed_args.login);
        assert_eq!(parsed_args.script_args, ["arg0"]);
        Ok(())
    }

    #[test]
    fn parse_c_with_value_taking_option_before_command() -> Result<()> {
        // -o consumes its own value, so the first operand is still the command.
        let parsed_args = CommandLineArgs::parse_shell_args(args(&[
            "brushx",
            "-c",
            "-o",
            "errexit",
            "echo hello",
        ]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert!(option_settings(&parsed_args).contains(&("errexit", true)));
        assert_eq!(parsed_args.script_args, Vec::<OsString>::new());
        Ok(())
    }

    #[test]
    fn parse_ec_with_option_before_command() -> Result<()> {
        // Only the `c` leaves the combined group; -e still applies.
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-ec", "-l", "echo hello"]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert!(option_settings(&parsed_args).contains(&("e", true)));
        assert!(parsed_args.login);
        Ok(())
    }

    #[test]
    fn parse_c_with_several_options_before_command() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "-l", "-x", "echo hello"]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert!(parsed_args.login);
        assert!(option_settings(&parsed_args).contains(&("x", true)));
        assert_eq!(parsed_args.script_args, Vec::<OsString>::new());
        Ok(())
    }

    #[test]
    fn parse_c_after_value_taking_option() -> Result<()> {
        // "errexit" is -o's value rather than an operand, so option parsing
        // continues and the command is still the first operand.
        let parsed_args = CommandLineArgs::parse_shell_args(args(&[
            "brushx",
            "-o",
            "errexit",
            "-c",
            "-l",
            "echo hello",
        ]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert!(option_settings(&parsed_args).contains(&("errexit", true)));
        assert!(parsed_args.login);
        Ok(())
    }

    #[test]
    fn parse_c_after_script_stays_a_script_argument() -> Result<()> {
        // Option parsing stops at the first operand, so these reach the script:
        // `bash announce.sh -c -l` passes "-c" and "-l" as $1 and $2.
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "announce.sh", "-c", "-l"]))?;
        assert!(parsed_args.command.is_none());
        assert!(!parsed_args.login);
        assert_eq!(parsed_args.script_args, ["announce.sh", "-c", "-l"]);
        Ok(())
    }

    #[test]
    fn parse_c_with_double_dash_and_option_like_command() -> Result<()> {
        // After `--`, the next token is the command even when it looks like an
        // option: `bash -c -- -l 'echo zero'` runs `-l` with $0 of "echo zero".
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "--", "-l", "echo zero"]))?;
        assert_eq!(parsed_args.command, Some("-l".to_string()));
        assert!(!parsed_args.login);
        assert_eq!(parsed_args.script_args, ["echo zero"]);
        Ok(())
    }

    #[test]
    fn parse_c_with_option_and_no_command() {
        // bash: "-c: option requires an argument", exit 2.
        assert!(CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "-l"])).is_err());
    }

    #[test]
    fn parse_c_with_option_then_double_dash() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "-l", "--", "echo hello"]))?;
        assert_eq!(parsed_args.command, Some("echo hello".to_string()));
        assert!(parsed_args.login);
        assert_eq!(parsed_args.script_args, Vec::<OsString>::new());
        Ok(())
    }

    #[test]
    fn parse_c_with_option_and_doubled_double_dash() -> Result<()> {
        // Only the first `--` terminates options; the second is the command
        // operand, matching `bash -c -l -- -- echo hi`.
        let parsed_args = CommandLineArgs::parse_shell_args(args(&[
            "brushx", "-c", "-l", "--", "--", "echo", "hi",
        ]))?;
        assert_eq!(parsed_args.command, Some("--".to_string()));
        assert_eq!(parsed_args.script_args, ["echo", "hi"]);
        Ok(())
    }

    #[test]
    fn parse_c_combined_with_other_flags() -> Result<()> {
        // `-c` groups with other short flags in any order, as in `brushx -cl "echo hi"`.
        for argv in [
            &["brushx", "-cl", "echo hi", "name"][..],
            &["brushx", "-lc", "echo hi", "name"][..],
            &["brushx", "-c", "-l", "echo hi", "name"][..],
        ] {
            let parsed_args = CommandLineArgs::parse_shell_args(args(argv))?;
            assert!(parsed_args.login, "for {argv:?}");
            assert_eq!(
                parsed_args.command,
                Some("echo hi".to_string()),
                "for {argv:?}"
            );
            assert_eq!(parsed_args.script_args, ["name"], "for {argv:?}");
        }
        Ok(())
    }

    #[test]
    fn parse_c_without_command_string() {
        assert!(CommandLineArgs::parse_shell_args(args(&["brushx", "-c"])).is_err());
    }

    #[test]
    fn parse_c_with_empty_command_string() -> Result<()> {
        let parsed_args = CommandLineArgs::parse_shell_args(args(&["brushx", "-c", ""]))?;
        assert_eq!(parsed_args.command, Some(String::new()));
        Ok(())
    }

    #[test]
    fn parse_o_with_double_dash_is_not_transformed() {
        // Unlike -c, bash's -o consumes -- as its literal value (invalid option
        // name), not as an option terminator.
        let result = CommandLineArgs::parse_shell_args(args(&["brushx", "-o", "--"]));
        // try_parse_known splits at --, so -o ends up
        // without a value and parsing correctly fails. The key assertion is
        // that we MUST NOT reinterpret -- as an option terminator for -o and
        // then take any later argument as its value.
        assert!(result.is_err());
    }

    #[test]
    fn named_option_consumes_the_next_word_in_a_short_bundle() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-oc", "errexit", "echo"]))?;
        assert_eq!(option_settings(&parsed_args), [("errexit", true)]);
        assert_eq!(parsed_args.command.as_deref(), Some("echo"));
        assert!(CommandLineArgs::parse_shell_args(args(&["brushx", "-oc", "--", "echo"])).is_err());
        Ok(())
    }

    #[test]
    fn parse_bool_flag_before_double_dash_not_transformed() -> Result<()> {
        // -e is a boolean flag, not -c. The -- ends the options, so
        // everything after it is positional (including -c).
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-e", "--", "-c", "echo"]))?;
        assert!(parsed_args.command.is_none());
        assert!(option_settings(&parsed_args).contains(&("e", true)));
        assert_eq!(parsed_args.script_args, ["-c", "echo"]);
        Ok(())
    }

    #[test]
    fn parse_s_with_double_dash_separator() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-s", "--", "--", "a"]))?;
        assert!(parsed_args.read_commands_from_stdin);
        assert_eq!(parsed_args.script_args, ["--", "a"]);
        Ok(())
    }

    #[test]
    fn parse_double_dash_before_script() -> Result<()> {
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "--", "script.sh", "--", "x"]))?;
        assert_eq!(parsed_args.script_args, ["script.sh", "--", "x"]);
        Ok(())
    }

    #[test]
    fn parse_c_with_double_dash_and_later_double_dash() -> Result<()> {
        // The second separator is an operand; only the first ends options.
        let parsed_args =
            CommandLineArgs::parse_shell_args(args(&["brushx", "-c", "--", "echo", "--", "more"]))?;
        assert_eq!(parsed_args.command, Some("echo".to_string()));
        assert_eq!(parsed_args.script_args, ["--", "more"]);
        Ok(())
    }

    #[test]
    fn parse_c_flag_group_edge_cases() -> Result<()> {
        // Uppercase `-C` is noclobber, not command-string mode.
        let parsed_args = CommandLineArgs::parse_shell_args(args(&["brushx", "-C", "script.sh"]))?;
        assert!(!parsed_args.command_string_mode);
        assert!(parsed_args.command.is_none());

        assert!(CommandLineArgs::parse_shell_args(args(&["brushx", "-oc", "script.sh"])).is_err());
        Ok(())
    }

    #[test]
    fn defaults_to_an_available_input_backend() {
        for at_terminal in [true, false] {
            let backend = default_input_backend_type(at_terminal);
            assert!(is_input_backend_available(backend), "{backend:?}");
        }
    }

    #[cfg(reedline_backend)]
    #[test]
    fn defaults_to_reedline_at_a_terminal() {
        assert_eq!(default_input_backend_type(true), InputBackendType::Reedline);
    }

    #[cfg(all(not(reedline_backend), vt_backend))]
    #[test]
    fn defaults_to_vt_at_a_terminal_without_reedline() {
        assert_eq!(default_input_backend_type(true), InputBackendType::Vt);
    }

    #[cfg(minimal_backend)]
    #[test]
    fn defaults_to_minimal_away_from_a_terminal() {
        assert_eq!(default_input_backend_type(false), InputBackendType::Minimal);
    }
}
