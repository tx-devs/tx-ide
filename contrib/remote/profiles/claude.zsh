# Engine profile: Claude Code. What the tx input box needs to know about this engine.
# Keys are tmux key names, sent to the engine's pane as if pressed there.
launch_env='CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1'   # inline: Claude's own output fills the scrollback
launch_args=''
scroll_up_key=PPage
scroll_down_key=NPage
scroll_bottom_key=C-End
interrupt_key=Escape
# the engine's input area: a rule line (─────) followed by a line starting with this
input_prompt='❯'
# text below the input rule that is worth checking in the engine's own view (regex)
hidden_markers='^ *(❯ )?[●◯] |[0-9]+ (shell|shells|background tasks?)|to manage|to select'
# what the box shows, read from the engine's own footer below its input (tx statusline: Haiku 5.5 effort:2 57.8K …):
# named groups model, effort (a name or tx's tier 1-5) and context
status_pattern='^ *(?P<model>[^\n]*?) effort:(?P<effort>\d)(?: (?P<context>[0-9.]+[KM]))?'
engine_command='claude'   # the engine's program (launch_env and launch_args make it inline)
# clears unsent text in the engine's input (tested: a non-empty input only; never sent when empty)
clear_input_key='C-c'
