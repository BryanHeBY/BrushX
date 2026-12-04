# Architecture

This describes how BrushX is split into crates, and the principles that decide which crate
a piece of code belongs in. When a change raises the question "where should this go?",
the answer should follow from here. If it doesn't, this document needs updating.

## Crates

| Crate | Release package | Role |
|---|---|---|
| `brushx-parser` | yes | Tokenizes and parses shell syntax. Knows nothing about a running shell. |
| `brushx-core` | yes | The shell itself: the `Shell` type, expansion, execution, jobs, variables, traps, and programmable completion. Has no line editor or UI of its own. |
| `brushx-clap-adapter` | yes | Implements `brushx-core`'s engine-neutral builtin contract for builtins whose arguments are parsed with clap. |
| `brushx-winnow-args-adapter` | yes | The same, for builtins whose arguments are parsed with [winnow-args](https://github.com/lu-zero/winnow-args). |
| `brushx-builtins` | yes | The standard builtins, registered on a `Shell` through `brushx-core`'s public API. |
| `brushx-experimental-builtins` | yes | Builtins not ready to be standard. |
| `brushx-coreutils-builtins` | yes | Optional builtins wrapping [uutils/coreutils](https://github.com/uutils/coreutils); doesn't depend on the other crates. |
| `brushx-interactive` | yes | The interactive front end: reads input, edits the line (with reedline or a basic line reader), and presents prompts, completions, suggestions, and highlighting. |
| `brushx-reedline` | separately | The in-tree Reedline fork used by `brushx-interactive`. It keeps the library crate name `reedline`, is excluded from the workspace, and must be published before `brushx-interactive` when releasing. |
| `brushx-shell` | yes | The `brushx` binary: its command line, and the wiring of the crates above into a shell. |
| `brushx` | yes | A thin wrapper binary around `brushx-shell`. |
| `brushx-test-harness` | no | Runs the YAML test cases that compare BrushX with bash. |
| `brushx-bundled-tests` | no | Tests the bundled-command shim end to end, against a BrushX with fake bundled commands. |
| `xtask`, `brushx-fuzz` | no | Development tooling. |

Their dependencies run one way, from front end to parser. Each crate's direct dependencies
on the others (not counting dev-dependencies) are:

```text
brushx                        → brushx-shell
brushx-shell                  → brushx-interactive, brushx-builtins, brushx-core,
                               brushx-winnow-args-adapter,
                               brushx-experimental-builtins (optional),
                               brushx-coreutils-builtins (optional)
brushx-interactive            → brushx-core, brushx-parser
brushx-builtins               → brushx-core, brushx-parser, brushx-winnow-args-adapter
brushx-experimental-builtins  → brushx-core, brushx-winnow-args-adapter
brushx-clap-adapter           → brushx-core
brushx-winnow-args-adapter    → brushx-core
brushx-core                   → brushx-parser
brushx-parser                 (none)
brushx-coreutils-builtins     (none)
```

Anything a release package exports is public API, including to people who embed BrushX
without its front end. Keep that in mind when deciding what to export.

## Structure within `brushx-core`

- Shells are built with `Shell::builder()`, a type-safe builder.
- `Shell` is generic over `ShellExtensions`, which lets embedders swap in parts of its
  behavior (today, how errors are formatted, how processes are launched, and how the
  tasks the shell runs concurrently with itself are started) at compile time.
- Platform-specific code lives under the `sys` module, so the rest of the crate stays
  platform-neutral.
- Builtins meet the shell at one contract, `brushx_core::builtins`, which names no
  argument-parsing engine. A builtin is a type that is its own parsed arguments: it
  parses an invocation's words (`ParseArgs`), supplies its help, and runs
  (`Builtin`), and is registered by type (`Registration::of`). Builtins that parse
  with clap implement `ParseArgs` through `brushx-clap-adapter`, and those that parse
  with winnow-args through `brushx-winnow-args-adapter`.
- History is split by responsibility: `History` owns entries, numbering, search, and the
  in-memory limit; the private `history_file` module owns the on-disk format (timestamps and
  complete-record boundaries), file identity, the incremental read cursor, locking, and atomic
  writes; `Shell` interprets `HIST*` and `shopt` settings and coordinates the two. Portable
  writes use a sidecar lock beside the resolved history target; the `bash` write mode bypasses
  the lock and replaces files in place.
- A shell keeps its builtins' registrations, by name, in a `builtins::Registry`
  (`Shell::builtins`, `Shell::builtins_mut`), which is the one way to look them up,
  register them, or enable and disable them. How it stores them is private, so
  that can change (to share them between a shell and its subshells, say) without
  changing the API.
- Hosts can register groups of runtime builtins through the same registry.
  Builtins in a group use one adapter and run with the invocation's
  `ExecutionContext`. The registry checks ownership when replacing or removing a
  group, and subshells get independent copies of registrations.
- State a builtin keeps between invocations (as `getopts`'s place in its arguments)
  lives in the shell, kept by its type (`ExecutionContext::state_mut`), and is cloned
  with the shell, so it follows subshell rules as a variable does. A program embedding
  the shell can set it beforehand (`Shell::set_builtin_state`).
- The job table owns live background pipelines. The shell retains recent wait
  statuses after jobs leave the table and tracks process substitutions separately.
  Directly launched pipelines use native PIDs. In-process shell tasks use a
  shell-local numeric identifier for `$!`, `wait`, and `wait -p`.
- On Unix, the standard CLI can launch process substitutions as independent
  BrushX children. The process launcher transfers the subshell state over an
  anonymous file and inherits the substitution's descriptors. This lets a
  consumer finish after the invoking shell has exited. Embedders can implement
  the same launcher method or use the default runtime task.

## Embedded interactive sessions

The executable and hosts can share argument parsing through
`brushx_shell::invocation::ShellInvocation`. The invocation describes which
source to run and how to configure the shell. Core applies runtime settings
before importing the environment and owns startup and logout execution.

The front end owns the input state and can expose versioned edit snapshots and
accept editor actions on the editing thread. An embedder can opt into
[interactive session extensions](../reference/interactive-host.md) to observe
foreground execution or provide prompt, submission, highlighting, completion,
and key behavior. The front end captures owned shell facts at the relevant
boundaries. Core supplies native process wait observations with execution
parameters. A host can correlate those facts with the terminal bytes it
observes separately.

## Layering principles

These decide where a behavior belongs when more than one crate could plausibly own it.

1. **Meaning vs. presentation.** If getting it wrong changes what the shell does -- what
   command a line runs, or what a script sees -- it generally belongs in `brushx-core`.
   If it only changes what the user sees, or how many keystrokes something takes, it
   belongs to the front end. For example, core composes a prompt from `PS1`, and the
   front end draws it. A front end presents what core produces and chooses among it,
   but doesn't recreate shell semantics on its own.

   Shell semantics that a front end needs are exposed as core APIs rather than
   reimplemented. Helpers that only make sense inside one of core's own operations stay
   private.

2. **Layers own their state.** A feature layered above the interpreter should reach
   `Shell` only through public APIs, and keep its own state. Until `Shell` can hold state
   owned by other crates, such features live in `brushx-core`; don't add new coupling
   between them and the rest of core.
