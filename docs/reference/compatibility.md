# Bash compatibility

BrushX inherits [Brush](https://github.com/reubeno/brush)'s goal of running
existing Bash scripts and configurations. BrushX implements shell behavior in
Rust. GNU Bash serves as the reference in more than 3,600 compatibility tests
that compare results from both shells. The [end-to-end tests](../../e2e/README.md)
exercise shell integrations such as bash-completion, fzf, Atuin, and Starship.

## Supported feature areas

The suite checks common cases in these areas. The sections below list partial
support and known differences within those areas.

### Shell Syntax & Control Flow

- `if`/`then`/`elif`/`else`/`fi` conditionals
- `for`, `while`, `until` loops
- Arithmetic `for` loops: `for ((i=0; i<10; i++))`
- `case`/`esac` pattern matching
- `&&`, `||` conditional execution
- Subshells `()` and command grouping `{}`
- Pipelines and pipeline negation `!`
- Coprocesses: `coproc { ... }` and `coproc NAME { ... }`

### Expansions

- Brace expansion: `{a,b,c}`, `{1..10}`, `{01..10}`, `{a..z}`
- Parameter expansion: `${var:-default}`, `${var:+set}`, `${var#pattern}`, `${var%pattern}`, `${var//find/replace}`, etc.
- Command substitution: `$(cmd)`, `` `cmd` ``
- Arithmetic expansion: `$((expr))`
- Process substitution: `<(cmd)`, `>(cmd)`
- Tilde expansion: `~`, `~user`
- Globbing: `*`, `?`, `[...]`
- Extended globbing: `?(pat)`, `*(pat)`, `+(pat)`, `@(pat)`, `!(pat)`
- `globstar`: `**` recursive matching

### Builtins (50+)

- **I/O:** `echo`, `printf`, `read`, `mapfile`/`readarray`
- **Variables:** `declare`, `local`, `export`, `unset`, `readonly`, `typeset`
- **Control:** `break`, `continue`, `return`, `exit`, `logout` in a login shell
- **Navigation:** `cd`, `pushd`, `popd`, `dirs`, `pwd`
- **Jobs:** `jobs`, `fg`, `bg`, `wait`, `kill`
- **Completion:** `complete`, `compgen`, `compopt`
- **History:** `history`, `fc`, `HISTSIZE`, `HISTFILESIZE`, `HISTIGNORE`, and `histappend`
- **Testing:** `test`, `[`, `[[`
- **Sourcing & introspection:** `.`, `source`, `eval`, `caller`
- **Misc:** `alias`, `unalias`, `hash`, `type`, `command`, `builtin`, `enable`, `help`, `times`, `ulimit`, `umask`, `trap`, `shopt`, `set`, `shift`, `getopts`

### Arrays

- Indexed arrays: `arr=(a b c)`, `${arr[0]}`, `${arr[@]}`
- Associative arrays: `declare -A map`
- Array slicing: `${arr[@]:start:length}`
- Array operations: `${#arr[@]}`, `${!arr[@]}`, `${!arr[*]}`

### Job Control

- Background execution: `cmd &`
- Suspend/resume: Ctrl+Z, `fg`, `bg`
- Job listing: `jobs`
- Process groups and pipelines
- `wait -n` for the next completion, `wait -p` for its identifier, and
  `wait -f` for termination even when the job stops
- `$!` for the last asynchronous command. Directly launched pipelines use
  native PIDs. In-process shell tasks use shell-local identifiers with `wait`
  and `wait -p`.

### Dynamic Variables

- `RANDOM`, `SRANDOM`
- `LINENO`, `FUNCNAME`, `BASH_SOURCE`, `BASH_ARGV`, `BASH_ARGC`
- `EPOCHSECONDS`, `EPOCHREALTIME`
- `SECONDS`
- `PWD`, `OLDPWD`, `$_`
- `BASH_VERSINFO`, `BASH_VERSION`

### Programmable Completion

- Compatible with [`bash-completion`](https://github.com/scop/bash-completion)
- `complete`, `compgen`, `compopt` builtins

### Redirection

- Standard: `>`, `>>`, `<`, `2>&1`
- Here documents: `<<EOF`, `<<-EOF` (tab-stripped), `<<<` (here strings)
- File descriptor manipulation: `>&n`, `<&n`, `n>&m`
- Process substitution redirects: `>(cmd)`, `<(cmd)`, `&> >(cmd)`, `&>> >(cmd)`.
  The standard Unix CLI can run the consumer after the invoking shell exits.
- Clobber control: `>|`, `set -o noclobber`

## Partially Supported Features 🔷

### Traps

| Status | Feature  |
|--------|----------|
| ✅ | `DEBUG` trap |
| ✅ | `ERR` trap   |
| ✅ | `EXIT` trap  |
| 🔷 | Signal traps (`SIGINT`, `SIGTERM`, etc.) — in progress |

### Key Bindings (`bind`)

| Status | Feature |
|--------|---------|
| ✅ | Basic `bind` support |
| ✅ | `bind -x` for custom key-bound commands |
| 🔷 | Advanced bind features — in progress |

### Shell Options

| Status | Feature |
|--------|---------|
| ✅ | Common options: `errexit`, `pipefail`, `extglob`, `globstar`, `noclobber`, `nounset`, `failglob` |
| 🔷 | Less common options — in progress |

## Not Yet Supported Features 🚧

These features are on our roadmap but not yet implemented:

### `select` Statement

The `select` builtin for creating menu-driven scripts is not yet implemented.

```bash
# Not yet supported
select opt in "Option A" "Option B" "Quit"; do
    case $opt in
        "Option A") echo "A";;
        "Option B") echo "B";;
        "Quit") break;;
    esac
done
```

### `BASH_COMMAND` Variable

The special variable `BASH_COMMAND` that contains the currently executing command is currently only available in trap contexts.

### `disown`

This job control builtin is not yet implemented.

## Known Edge Cases

These areas have known differences from `bash` in edge cases. Most users won't encounter these, but they're documented for completeness.

### IFS (Input Field Separator)

Core `IFS` word splitting and scalar joining match `bash` closely; ~5 known edge cases remain around `declare` compound array assignments, namerefs to `IFS`, and unquoted `$@` inside parameter expansion words.

### `printf` Format Specifiers

Some advanced `printf` format specifiers behave differently (~12 known cases), particularly features not supported by the underlying `uucore` library.

### Arithmetic Expressions

- Division by zero handling may differ in `errexit` mode
- `$(( exit N ))` syntax edge case

### Aliases

Some complex alias expansion scenarios are tracked in upstream Brush issues
[#57](https://github.com/reubeno/brush/issues/57) and
[#286](https://github.com/reubeno/brush/issues/286).

## Test Suite Statistics

- **Total test cases:** 3,600+ (plus a small set of BrushX-specific cases)
- **Known failures:** Marked `known_failure` in the case files. The suite reports when one of those cases starts passing.
- **Largest groups of known failures:** nameref behavior, `declare` edge cases, signal handling, `trap`, CLI/argument edge cases, error handling, `compgen`, and `extdebug`/`functrace`

The test suite runs on every PR and compares behavior against `bash` as an oracle.

## Version Compatibility

BrushX targets compatibility with **`bash` 5.3+**. Behavior may differ from older `bash` versions (3.x, 4.x) in some areas.

## Reporting Compatibility Issues

Found a script that works in `bash` but not in BrushX?

1. **Check existing issues:** [BrushX issues](https://github.com/BryanHeBY/BrushX/issues)
2. **Create a minimal reproducer:** Reduce to the smallest failing script
3. **File an issue** with:
   - The script or command that fails
   - Expected behavior (what `bash` does)
   - Actual behavior (what BrushX does)
   - Your platform (Linux/macOS/etc.)

## Tracking Progress

- **GitHub Issues:** Track specific compatibility work
- **Test Suite:** 3,600+ tests run on every PR
- **This Document:** Updated as features are implemented

## Related Resources

- [`bash` Reference Manual](https://www.gnu.org/software/bash/manual/)
- [POSIX Shell Specification](https://pubs.opengroup.org/onlinepubs/9699919799/)
- [BrushX test cases](../../brushx-shell/tests/cases)
