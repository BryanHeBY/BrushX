# Records BrushX's prompt, shell commands, and programmable completion.
Output brushx-demo.gif
Require brushx

Set Shell bash
Set FontFamily "IBM Plex Mono"
Set FontSize 18
Set Theme "Monokai Pro"
Set Width 1240
Set Height 410
Set CursorBlink false

Env HISTFILE ""
Env INPUTRC "/dev/null"

Hide
Type `unset PS1 PROMPT_COMMAND NO_COLOR; brushx --norc --noprofile --no-config`
Enter
Wait+Line /\][#$]/
Ctrl+L
Show

Type `items=(BrushX Bash Rust)`
Enter
Type `printf '%s\n' "${items[@]}" | tr '[:lower:]' '[:upper:]'`
Enter
Wait+Screen /BRUSHX/
Sleep 750ms

Type `complete -W 'brushx bash rust' printf`
Enter
Type `printf bru`
Tab
Wait+Line /printf brushx/
Sleep 1.5s
Ctrl+C
