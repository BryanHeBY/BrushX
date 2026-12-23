# Configuration File

BrushX supports an optional TOML configuration file that allows you to customize shell behavior without command-line arguments.

## File Location

See [Moving from Brush to BrushX](../how-to/migrate-from-brush.md#move-the-configuration-you-want-to-keep)
for the corresponding upstream Brush paths.

`brushx` looks for the configuration file at:

- **Linux/macOS**: `${XDG_CONFIG_HOME}/brushx/config.toml`, or `~/.config/brushx/config.toml` if unset.
- **Windows**: an absolute `XDG_CONFIG_HOME` is used first, otherwise `~/.config`. If
  `brushx/config.toml` doesn't exist there, BrushX falls back to `%APPDATA%\brushx\config.toml`.
  An unreadable or invalid preferred file is reported, not replaced by the legacy file.

You can override this location with the `--config` flag:

```bash
brushx --config /path/to/custom/config.toml
```

To disable configuration file loading entirely, use:

```bash
brushx --no-config
```

## Configuration Priority

Settings are applied in the following order (later values override earlier ones):

1. **Defaults** - Built-in default values
2. **Configuration file** - Values from `config.toml`
3. **Command-line arguments** - Flags passed to BrushX

## File Format

The configuration file uses [TOML](https://toml.io/) format. All settings are optional; BrushX uses sensible defaults for any unspecified values.

### Example Configuration

```toml
[ui]
syntax-highlighting = true

[history]
append-immediately = true

[experimental]
zsh-hooks = true
terminal-shell-integration = true
```

## Available Settings

### `[ui]` Section

User interface settings.

| Setting               | Type    | Default | CLI flag                | Description                                  |
|-----------------------|---------|---------|-------------------------|----------------------------------------------|
| `syntax-highlighting` | boolean | `true` | `--enable-highlighting` | Enable syntax highlighting in the input line |
| `italics` | boolean | `false` | | Allow italics in syntax highlighting and Reedline history suggestions |
| `history-suggestion-navigation` | boolean | `false` | | Browse visible history suggestions with Up and Down and accept with Right in the `reedline` backend |
| `history-navigation-dedup` | `"unique"`, `"adjacent"`, or `"prefix_adjacent"` | `"unique"` | | Duplicate handling for Up/Down history traversal and explicit prefix searches in Reedline |

Set `syntax-highlighting = false` to turn highlighting off. The
`--enable-highlighting` flag overrides that setting for the current invocation.

Syntax highlighting is supported by the `reedline` and `vt` input backends.
The `--disable-color` flag also disables syntax highlighting.
Options such as `-l` and `--color` are orange (`#FFB178`). Set `italics = true` to
also use italics for options, shell keywords, operators, and Reedline history
suggestions. This setting does not alter your prompt or Tab completion menu.

When BrushX opens an interactive terminal with the built-in `PS1`, the prompt
looks like `[user@host project]$ `. It uses gray brackets, a green user and host,
a blue directory name, and a purple `$` or `#`. The default `PS1` contains ANSI
color sequences wrapped in Bash-style `\[` and `\]` nonprinting markers.
`--disable-color`, a nonempty `NO_COLOR`, and `TERM=dumb` select the plain
template. An explicit `PS1`, including an empty one, takes precedence. POSIX
and `sh` invocations keep their compatibility defaults.

`history-suggestion-navigation` lets Up and Down preview older or newer
history matches at the end of an input line. The entire draft is the prefix,
including spaces, and stays editable even when there is no match. An empty
line uses the configured history bindings. Right accepts the displayed
suggestion. In Emacs editing mode, Ctrl+Right accepts up to the start of the
next word, including any separators crossed, or moves by word when there is
no suggestion.

With suggestion navigation off, Reedline Up/Down use prefix history when not
moving between input lines. The explicit `history-search-backward` and
`history-search-forward` bindings also match the text before the cursor.
Editing text starts a new search at the newest match. Moving only the cursor
keeps the current search. An explicit forward search stops at the newest match.
The default Down arrow restores the original draft and cursor after the last
match. Readline settings for
marking or reverting edits to recalled commands keep their existing history
behavior.

History navigation with `"unique"` visits only the newest occurrence of each
exact command line in the current history, in either direction. `"adjacent"`
skips consecutive identical matches in the active search, but allows
duplicates separated by a different match. `"prefix_adjacent"` keeps duplicates
in unfiltered traversal and skips consecutive duplicates when traversing a nonempty prefix.
Case and whitespace remain significant for duplicate handling, even when a
prefix search is case-insensitive. This does not affect Ctrl+R, suggestions,
or commands saved to the history file.

### `[windows]` Section

Windows-specific shell path settings (ignored on other platforms):

```toml
[windows]
path-display-separator = '/'
virtual-drive-root = true
# Optional: override the primary prompt only at the virtual root.
virtual-root-prompt = 'brushx:\w\$ '
```

- `path-display-separator` accepts `"/"` (the default) or `"\\"` (a single backslash). It
  affects the native paths displayed by the prompt and `pwd`. The filesystem still receives
  native paths.
- `virtual-drive-root` defaults to true for ordinary BrushX and false when invoked with `--sh`
  or `--posix` (an explicit value can override this). It exposes the available drives as
  lowercase directories under `/`. For example, `cd /`, `ls`, then `cd c` enters `C:\`.
  At `/c`, `cd ..` goes back to `/`. In a real directory, `pwd` and BrushX's
  built-in prompt display a drive-letter or UNC path (with home abbreviation
  in the prompt as usual). At the virtual drive picker, they show `/`.
  Path completion and globbing still honor explicitly typed virtual paths;
  native drive and UNC inputs remain available.
- `virtual-root-prompt` is optional. It uses the same prompt escapes as `PS1`
  (for example, `\w` renders `/`). Use a TOML single-quoted string so
  backslashes are passed through. It is ignored outside the virtual root and
  when `virtual-drive-root = false`. At the virtual root, an external prompt
  helper cannot run without a native working directory. Without an override,
  BrushX uses `PS1`, including an explicitly empty value.
- Windows processes still use a real working directory inside a drive. The virtual root itself
  is not a Windows directory; enter a drive before running a program that needs one.
  Arguments to external programs are not automatically rewritten from virtual paths.

### `[history]` Section

Command history settings.

| Setting               | Type    | Default | Description                                              |
|-----------------------|---------|---------|----------------------------------------------------------|
| `append-immediately`  | boolean | `false` | Append each command to the history file as it finishes   |
| `share`               | boolean | `true`  | Import other sessions' new entries and append this session's |
| `write-mode` | string | `"locked_atomic_replace"` | Choose `"locked_atomic_replace"` or `"unlocked_in_place"` for file writes |

The interactive BrushX CLI shares history by default when attached to a terminal. Sharing defaults
to off without a terminal (including piped `-i`) or in `--sh` or `--posix` mode.
Set `share = false` explicitly to disable cross-session imports.
If neither setting is enabled, BrushX appends history at session exit, including after a terminal
hangup. Bash defaults to overwriting on exit unless `histappend` is enabled.

With `share = false` and `append-immediately = true`, BrushX appends the command right after it finishes instead
of waiting for the session to end. zsh's `INC_APPEND_HISTORY` and `SHARE_HISTORY` write while
the command is running; BrushX's timing is closer to `INC_APPEND_HISTORY_TIME` and is
intentionally kept.

`write-mode` controls only file writes, not the history list's semantics:

- `"locked_atomic_replace"` (default) serializes writers with a sidecar lock next to the
  history file. It appends under the lock and rewrites through a private temporary file plus
  an atomic rename. It preserves the target's
  permission bits and group on Unix, the discretionary ACL and its inheritance protection on
  Windows, and follows an existing history symlink. The directory must be writable.
- `"unlocked_in_place"` writes directly to the history file without a lock or temporary
  copy. Append opens the file for append,
  and an overwrite truncates it in place. This is the closest match to Bash's documented file
  behavior and accepts the same concurrent-write races. It also works when the history
  directory is not writable but the file itself is.

Both modes create a new history file with mode 0600 on Unix; on Windows a new file inherits
the containing directory's access rules. Both write modes keep an existing file's access rules
as described above.

The lock is a BrushX extension; Bash documents no cross-process history lock. Different `TMPDIR`
values do not affect the lock because it lives next to the resolved history target.

`share = true` is the zsh `SHARE_HISTORY` style: before each prompt BrushX imports entries
other sessions appended to the file, and after each command it appends this session's new
entries. It implies immediate appending even when `append-immediately = false`. Only entries added since the last read are imported,
so repeated identical commands are preserved; normal prompts read only the newly appended
tail of the history file.

The history file is `$HISTFILE`, which defaults to `~/.brushx_history`. Setting `HISTFILE` to
an empty string keeps history in memory but disables reading and writing the file.

BrushX appends to the file by default, so several sessions can share it. `shopt -u histappend`
selects Bash's overwrite-on-exit behavior instead. `HISTSIZE` caps the in-memory history and
`HISTFILESIZE` caps the file. An empty, non-numeric, or negative value explicitly disables
that limit. If `HISTFILESIZE` is unset it follows `HISTSIZE`; if both are unset BrushX keeps
history unbounded rather than inventing Bash's default 500. `HISTIGNORE` patterns (including
`&` for the previous command) are not recorded in interactive shells, and `HISTCONTROL`
still applies.

The shell paints the `error:` prefix red when the error's destination is a
terminal, taking command and persistent redirections into account.
`--disable-color`, a nonempty `NO_COLOR`, and `TERM=dumb` suppress this color.

### `[experimental]` Section

Experimental features that may change or be removed in future versions.
Each setting has an equivalent command-line flag; CLI flags take
precedence over the configuration file. See the
[experimental features reference](experimental.md) for details on each
feature.

| Setting                      | Type    | Default | CLI flag                         | Description                           |
|------------------------------|---------|---------|----------------------------------|---------------------------------------|
| `zsh-hooks`                  | boolean | `false` | `--enable-zsh-hooks`             | Enable zsh-style preexec/precmd hooks |
| `terminal-shell-integration` | boolean | `false` | `--enable-terminal-integration`  | Enable terminal shell integration     |

## JSON Schema

A JSON Schema for the configuration file is available at [`schemas/config.schema.json`](../../schemas/config.schema.json). This can be used with editors that support schema-based validation and autocompletion for TOML files.

### Using the Schema with VS Code

To enable schema validation in VS Code with the [Even Better TOML](https://marketplace.visualstudio.com/items?itemName=tamasfe.even-better-toml) extension, add this to your `config.toml`:

```toml
#:schema https://raw.githubusercontent.com/BryanHeBY/BrushX/main/schemas/config.schema.json

[ui]
syntax-highlighting = true
```

The `#:schema` directive tells the editor where to find the schema for validation and autocompletion.

### Using the Schema with Other Editors

Many editors support JSON Schema for TOML files. Consult your editor's documentation for how to associate a schema with a file. You can reference the schema via:

- **URL**: `https://raw.githubusercontent.com/BryanHeBY/BrushX/main/schemas/config.schema.json`
- **Local path**: Point to `schemas/config.schema.json` in your BrushX source checkout

## Sample Configuration

A sample configuration file is available at [`samples/config.toml`](../../samples/config.toml) in the BrushX repository. You can copy this file to get started:

```bash
# Linux/macOS
mkdir -p ~/.config/brushx
cp samples/config.toml ~/.config/brushx/config.toml
```

## Forward Compatibility

BrushX ignores unknown settings in the configuration file. This allows configuration files to be shared across different versions of BrushX without causing errors.

## Error Handling

If the configuration file cannot be read or parsed, BrushX logs an error message and continues with default settings. The shell will still start normally.
