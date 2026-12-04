# Records optional Ctrl+R integration with an installed fzf.
Output brushx-fzf.gif
Require brushx
Require fzf

Set Shell bash
Set FontFamily "IBM Plex Mono"
Set FontSize 18
Set Theme "Monokai Pro"
Set Width 1080
Set Height 450
Set CursorBlink false

Env HISTFILE ""
Env INPUTRC "/dev/null"

Hide
Type `unset PS1 PROMPT_COMMAND NO_COLOR; brushx --norc --noprofile --no-config`
Enter
Wait+Line /\][#$]/
Type `eval "$(fzf --bash)"`
Enter
Wait+Line /\][#$]/
Ctrl+L
Show

Type `echo brushx-history-one`
Enter
Type `printf '%s\n' brushx-history-two`
Enter
Wait+Screen /(?m)^brushx-history-two\s*$/
Sleep 500ms
Ctrl+R
Sleep 800ms
Type `brushx-history-one`
Sleep 700ms
Enter
Sleep 500ms
Enter
Sleep 800ms
