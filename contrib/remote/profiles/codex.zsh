# Engine profile: Codex CLI.
launch_env=''
launch_args='--no-alt-screen'   # inline: "preserving terminal scrollback history"
scroll_up_key=PPage
scroll_down_key=NPage
scroll_bottom_key=End
interrupt_key=Escape
# the engine's input area: a rule line (─────) followed by a line starting with this
input_prompt='›'
# text below the input rule that is worth checking in the engine's own view (regex)
hidden_markers='[0-9]+ background terminals?|agents? running'
# what the box shows, read from the engine's own footer below its input (footer: GPT-6-Astra · high · composer-proto · Context 6% used):
# named groups model, effort (a name or tx's tier 1-5) and context
status_pattern='(?P<model>[^\s·]+(?: [^\s·]+)*) · (?P<effort>minimal|low|medium|high|xhigh|max) ·[^\n]*?Context (?P<context>[0-9]+%)'
engine_command='codex'   # the engine's program (launch_env and launch_args make it inline)
# clears unsent text in the engine's input (tested: a non-empty input only; never sent when empty)
clear_input_key='C-c'
