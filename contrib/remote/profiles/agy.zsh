# Engine profile: Antigravity CLI (agy). Inline by default.
launch_env=''
launch_args=''
scroll_up_key=PPage
scroll_down_key=NPage
scroll_bottom_key=End
interrupt_key=Escape
# the engine's input area: a rule line (─────) followed by a line starting with this
input_prompt='>'
# text below the input rule that is worth checking in the engine's own view (regex)
hidden_markers='[0-9]+ background (tasks?|shells?)|subagents?'
# what the box shows, read from the engine's own footer below its input (footer: ? for shortcuts      auto · tx (Gemini 4 Neon · high)  /agents;
# older versions end the line with Gemini 4 Neon · high; no context size shown):
# named groups model, effort (a name or tx's tier 1-5) and context
# the model alone: the family name (Gemini) is left out, as Claude's statusline leaves out Claude
status_pattern='(?:Gemini )?(?P<model>[^\s·()]+(?: [^\s·()]+)*) · (?P<effort>minimal|low|medium|high|xhigh|max)(?:\)| *$)'
engine_command='agy'   # the engine's program (launch_env and launch_args make it inline)
