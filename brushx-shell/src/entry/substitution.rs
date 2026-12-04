//! Launches Unix process substitutions as shell children with inherited descriptors.

use brushx_core::{
    ExecutionContext, ExecutionParameters, Shell, ShellExtensions, ShellFd,
    builtins::Registration,
    commands::{ProgramEnvironment, compose_launch_request},
    extensions::{DefaultProcessLauncher, ProcessLauncher},
    openfiles::OpenFile,
    processes::{ChildProcess, LaunchRequest},
};
use brushx_parser::ast::CompoundList;
use serde::{Deserialize, Serialize};
use std::io::{self, Seek as _};

use super::BrushXShell;

const WORKER_FLAG: &str = "__brushx_process_substitution__";

#[derive(Clone, Default)]
pub(super) struct Launcher;

#[derive(Serialize, Deserialize)]
struct Payload<S, L> {
    shell: S,
    list: L,
    fds: Vec<ShellFd>,
    builtins: Vec<String>,
    disabled: Vec<String>,
}

impl ProcessLauncher for Launcher {
    fn spawn(&self, request: LaunchRequest) -> io::Result<ChildProcess> {
        DefaultProcessLauncher.spawn(request)
    }

    fn exec(&self, request: LaunchRequest) -> io::Error {
        DefaultProcessLauncher.exec(request)
    }

    fn spawn_process_substitution<SE: ShellExtensions>(
        &self,
        subshell: &mut Shell<SE>,
        params: &ExecutionParameters,
        list: &CompoundList,
    ) -> io::Result<Option<ChildProcess>> {
        if params.host_owns_terminal() {
            return Ok(None);
        }

        let fds: Vec<_> = params.iter_fds(subshell).map(|(fd, _)| fd).collect();
        let payload_fd = (3..=ShellFd::MAX)
            .find(|fd| !fds.contains(fd))
            .ok_or_else(|| io::Error::other("no descriptor for process substitution state"))?;
        let builtins = subshell
            .builtins()
            .iter()
            .map(|(name, _)| name.to_owned())
            .collect();
        let disabled = subshell
            .builtins()
            .iter()
            .filter(|(_, registration)| !registration.is_enabled())
            .map(|(name, _)| name.to_owned())
            .collect();
        let payload = Payload {
            shell: &*subshell,
            list,
            fds,
            builtins,
            disabled,
        };

        // The anonymous file transfers private shell state without putting variables
        // in argv, exposing them in a named file, or relying on a pipe buffer's size.
        let mut file = tempfile::tempfile()?;
        if let Err(error) = serde_json::to_writer(&mut file, &payload) {
            // Some shells contain a non-UTF-8 path, which JSON cannot represent.
            // Keep the runtime task for states that can't be transferred.
            return if error.is_io() {
                Err(error.into())
            } else {
                Ok(None)
            };
        }
        file.rewind()?;

        let program = std::env::current_exe()?;
        let context = ExecutionContext::new(subshell, String::new(), params.clone());
        let mut request = compose_launch_request(
            &context,
            &program,
            crate::productinfo::PRODUCT_NAME,
            &[WORKER_FLAG, &payload_fd.to_string()],
            ProgramEnvironment::Exported,
        );
        request.open_files.set_fd(payload_fd, file.into());
        self.spawn(request).map(Some)
    }
}

pub(super) fn maybe_run_worker() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(WORKER_FLAG)) {
        return None;
    }
    let fd = args
        .next()
        .and_then(|fd| fd.to_str()?.parse::<ShellFd>().ok());
    Some(match fd.filter(|_| args.next().is_none()) {
        Some(fd) => match run(fd) {
            Ok(status) => status,
            Err(error) => {
                eprintln!("brushx: process substitution: {error}");
                1
            }
        },
        None => 2,
    })
}

fn run(payload_fd: ShellFd) -> io::Result<i32> {
    let mut message = take_inherited_file(payload_fd)?;
    let Payload {
        mut shell,
        list,
        fds,
        builtins,
        disabled,
    } = serde_json::from_reader::<_, Payload<BrushXShell, CompoundList>>(&mut message)?;
    drop(message);

    // Move inherited descriptors into the shell's owned table. Leaving the original
    // descriptors open could keep the write end of an otherwise closed pipeline alive.
    let mut open_files = Vec::new();
    for fd in fds {
        let file = match fd {
            0 => std::io::stdin().into(),
            1 => std::io::stdout().into(),
            2 => std::io::stderr().into(),
            fd => take_inherited_file(fd)?,
        };
        open_files.push((fd, file));
    }
    shell.replace_open_files(open_files.into_iter());

    install_builtins(&mut shell);
    let registry = std::mem::take(shell.builtins_mut());
    for name in builtins {
        if let Some(mut registration) = registry.get(&name).cloned() {
            registration.set_enabled(!disabled.contains(&name));
            shell.builtins_mut().register(name, registration);
        }
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(shell.run_process_substitution(&list));
    Ok(i32::from(u8::from(result.exit_code)))
}

fn take_inherited_file(fd: ShellFd) -> io::Result<OpenFile> {
    if fd < 3 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = brushx_core::sys::fd::try_get_file_for_open_fd(fd).ok_or(io::ErrorKind::NotFound)?;
    nix::unistd::close(fd)?;
    Ok(file)
}

fn install_builtins(shell: &mut BrushXShell) {
    let set = if shell.options().sh_mode {
        brushx_builtins::BuiltinSet::ShMode
    } else {
        brushx_builtins::BuiltinSet::BashMode
    };
    for (name, registration) in brushx_builtins::default_builtins(set) {
        shell.builtins_mut().register(name, registration);
    }
    for name in ["brushxctl", "brushxinfo"] {
        shell.builtins_mut().register(
            name.to_owned(),
            Registration::of::<crate::brushxctl::BrushXCtlCommand>(),
        );
    }
    #[cfg(feature = "experimental-builtins")]
    for (name, registration) in brushx_experimental_builtins::experimental_builtins() {
        shell.builtins_mut().register(name, registration);
    }
    crate::bundled::register_shims(shell);
}
