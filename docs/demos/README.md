# Try BrushX in a terminal

![BrushX running shell commands and highlighting a command as it is typed](brushx-terminal.png)

The screenshot uses BrushX 0.1.0 in a terminal with a sample user and host name.
Follow the [install instructions](../../README.md#get-started). On Linux or
macOS, open a session with the stock prompt and in-memory command history.

```sh
(unset PS1 PROMPT_COMMAND; HISTFILE= INPUTRC=/dev/null brushx --noprofile --norc --no-config)
```

With color enabled in your terminal, the stock prompt shows your user, host,
and current directory. Reedline highlights commands as you type. Your usual
startup files can customize the prompt by assigning `PS1`. See the
[configuration reference](../reference/configuration.md).

## Arrays and pipelines

Run these lines at the BrushX prompt.

```bash
items=(BrushX Bash Rust)
printf '%s\n' "${items[@]}" | tr '[:lower:]' '[:upper:]'
```

```text
BRUSHX
BASH
RUST
```

The same commands work in a script run with `brushx ./script.sh`.

## Completion and history suggestions

Register a small completion list for `printf`.

```bash
complete -W 'brushx bash rust' printf
```

Type `printf bru`, then press **Tab** to complete `brushx`. Press **Ctrl+C** to
clear the test line. To try a history suggestion, run the array and pipeline
above, then begin typing `printf '%s`. Press **Right** when the suggestion
appears to accept it.

## Job control and process substitution

Run `sleep 30`, press **Ctrl+Z** to suspend it, and run `jobs` to see the
stopped job. Use `fg` to resume it in the foreground, then **Ctrl+C** to stop it.
To wait for the next background job explicitly, run the following as one line.

```bash
sleep 1 & wait -n -p completed; printf 'status=%s pid=%s\n' "$?" "$completed"
```

On Unix, this example sends stdout and stderr through a process substitution.
`wait` keeps the printed output together before the next command.

```bash
{ echo stdout; echo stderr >&2; } &> >(tr '[:lower:]' '[:upper:]')
wait "$!"
```

For feature and platform details, see the [compatibility reference](../reference/compatibility.md).

## Record these demos

- [Basic shell demo](demo.tape) shows the prompt, arrays, highlighting, and Tab completion.
- [Optional fzf demo](fzf.tape) shows Ctrl+R integration with an installed `fzf` that supports `fzf --bash`.
- [Recording instructions](../how-to/record-tapes.md) explain how to run either tape.
- [Rust examples](../reference/examples.md) cover embedding BrushX and hosting an interactive session.
