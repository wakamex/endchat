# endchat

endchat is a command-line chat that never ends. Every message is logged word for word, a cheap model compresses the log into a binary tree of one-line summaries, and each user message starts a fresh model call whose context is a bounded view of that tree plus the new message. The model reads originals through a `zoom` tool. The design is [Victor Taelin's UniiChat recipe](https://gist.github.com/VictorTaelin/91837951a5ce5b38f341ec1ba1df6449), written in Rust, with every model call and session handled by the [Agent Orchestration Process (AOP)](https://github.com/wakamex/agent-orchestration-process).

The design is in [SPEC.md](SPEC.md). Every decision made while implementing it, with the reasons, is in [decisions.md](decisions.md). How well the model reads its history through zoom, against search tools, a smaller view and the whole history in context, is evaluated in [evals/search-tools](evals/search-tools/README.md).

## Install

```
cargo install --path .
```

endchat needs `aop` on the path and a logged-in harness for it to drive (version 1 ships the Claude adapter). It holds no provider credentials and makes no provider requests itself.

## Use

A profile is one chat. It lives in `~/.endchat/NAME/`, or in any directory when the name contains a `/`.

```
endchat                     # chat with the profile main; endchat chat NAME for another
endchat serve main          # owns the profile: lock, compaction workers, control socket
endchat say main "what did I decide about the staging database?"
endchat status main
endchat zoom main 40 8      # what the model sees for zoom(40, 8)
endchat check main          # log, tree, and views against each other
endchat search main 'vault|safe' -k user -n 5 -C 1   # regex over the log, each message once
endchat sim                 # synthetic chat against a model of the prompt cache
```

`contrib/endchat@.service` is a systemd user unit that runs one `serve` per profile.

`say` prints the reply; `endchat`, or `endchat chat NAME`, does the same for each line typed, with `-v` for tool calls and their results, and works with or without a running server. A message sent while a turn runs is queued and reaches that turn between tool calls; messages still waiting when the turn ends go into the next turn together, in order, each logged on its own, so the reply answers all of them at once. A turn that fails or times out leaves a `note` in the history saying which, with the error, so the next turn knows the steps before it led to no reply. A line ending in `\` continues on the next, and a paste arrives as one message. Through a running server, the chat follows the profile: it shows every message as it is logged, whoever sent it (lines typed elsewhere are marked `»`), and when each turn starts and ends. A turn's steps are logged while AOP runs it, so a long turn shows its tool calls as it makes them, and `state.json` in the profile always says whether a turn is running, since when, at what effort, its last step and how many messages wait for it, for anything that shows the agent as busy or idle; `endchat status` starts with the same. `endchat --version` and the `build` line of `endchat status` name the commit the binary was built from, with "with uncommitted changes" when tracked files differed from it, so a profile's runs can be tied to a build; the server's log names it at startup too.

## Configuration

`~/.endchat/NAME/config.toml` is optional. Every key has a default:

```toml
aop_bin = "aop"
# system_prompt = "/path/to/system.md"   # replaces the built-in prompts/system.md; instructions.md is then not appended

[compactor]
agent = "claude"
model = "haiku"
effort = "medium"
workers = 8          # concurrent AOP calls
accept_bytes = 640   # largest reply taken without a retry; 512 is the gist's strict rule
hard_bytes = 1024    # largest reply kept after the last of 5 attempts
timeout = 120
tree = true          # summarize every message; false needs turn.raw, which then summarizes once per cut

[turn]
agent = "claude"
model = "sonnet"
effort = "medium"
profile = "sealed"   # sealed, edit, review, or host
allow_host = false   # host needs this set to true
workdir = "/path/to/repo"   # where non-sealed profiles run
tools = ""           # built-in harness tools for turns, comma separated
no_web = true
timeout = 900
max_rounds = 40
command_timeout = 300   # seconds a [turn.commands] program may run; it and everything it started are then killed
zoom = true          # answer zoom and date calls; false leaves the model with its commands only
view = true          # send the chat view with each message; false sends the message alone
# tail_note = "..."  # replaces the note sent with every message
raw = false          # send the chat word for word instead of the view (see Raw history below)
stub_chars = 1000    # with raw: longer tool results are stubbed when their turn enters the history
native = false       # run turns as plain Claude Code in workdir: its own system prompt, CLAUDE.md, memory, skills, tools and sessions; needs profile = "host" and workdir, and no_web = false for Bash and web tools
watch_units = false  # tell the chat when a systemd unit its tools started stops
stub_sessions = false   # with native: stub the history in each turn's Claude Code session files when it ends
# claude_settings = { includeGitInstructions = false }   # Claude Code settings for every turn (aop --claude-settings)
# task = "lane-ahc047"   # with a worktree profile such as edit: every turn runs in this one AOP task

[turn.commands]      # extra text tools: a reply line `name(ARG)` or `name ARG` runs `program PROFILE_DIR ARG`;
                     # `name(` may run over several lines when its `)` ends the reply, and one left open is a broken call
# search = "/path/to/search_tool"

[limits]
view_high = 128000
view_low = 64000
compaction_high = 32000
compaction_low = 16000
raw_high = 640000    # with raw: bytes of history that start a cut to summary lines
raw_low = 160000     # what the cut leaves word for word

[hooks]              # see Hooks below; neither is set by default
# gate = "/path/to/gate"     # before a turn: whether the model is called at all
# check = "/path/to/check"   # after a run: accept, reject or replace the reply before it is logged
tries = 3            # runs a turn may make for rejected replies, counting the first
timeout = 30         # seconds each hook call may take
history = 40         # recent messages given to each hook call

[images]             # see Pictures below; off while dirs is empty
dirs = []            # directories attached pictures are loaded from
recent = 3           # pictures from earlier messages each turn still shows
max_bytes = 3750000  # the largest picture file shown
```

`instructions.md` in the profile directory is appended to the system prompt: who you are and how you want work done.

### Raw history

With `raw = true` a turn sends the chat itself, each message as `id|kind: text`, in place of the view. A tool result longer than `stub_chars` is replaced by a one-line stub naming the call as soon as its turn enters the history, and a call that long, such as a command writing a whole script, keeps only its first 200 characters. Each turn is one cache block and the cache mark sits on the last block of the history, so every completed turn enters the prompt in its final form and is cached once as history. When the history passes `raw_high` bytes, its oldest turns are cut off until at most `raw_low` bytes remain, never cutting into the previous turn, and one call to the compactor model summarizes what was cut, together with the summary of any earlier cut, as `prompts/cut.md` asks: intent, decisions, facts to keep, corrections, standing instructions, open threads, and where it left off. The cut and its summary are kept in `raw.json`, so the prefix stays the same until the next cut. A reply without a `<summary>` block, such as a refusal, is never kept: the call is made up to three times, and if none succeeds the history stays whole until a later turn. `endchat cut PROFILE` makes a due cut at once, and `--from FILE` redoes the cuts from the start of the log with FILE as the summary of what came before it. With `compactor.tree = false` nothing else is summarized, so imports need no summaries either. When the model's safeguards refuse a turn, endchat censors the turn's new message: its text in the log becomes a one-line notice, so turns, cut summaries and `endchat search` all see the notice, and the original is kept in `censored.json`, written before the log is rewritten. Then it tries the turn once more; a refused run's error text is never logged as a reply. If that is refused too, it restores the new message and censors instead what entered the history since the last turn that went through, such as that turn's reply. If neither helps, the trigger is further back, so everything is restored and the turn fails with that diagnosis. `endchat censor PROFILE ID...` censors messages by hand, `--release` restores them, and with no IDs it lists them.

With `native = true` as well, turns run as Claude Code does on its own in `workdir`, through `aop --workdir --native-state`, while the run records stay in the profile. Each turn is a Claude Code session of its own whose file holds the whole prompt; `stub_sessions = true` replaces that history with a one-line stub when the turn ends, keeping the new message, replies, tool calls and usage, so the files neither pile up nor repeat the chat in session searches, and usage tools still read every turn. `endchat search` searches the profile's own log instead.

`contrib/claude_session.py SESSION.jsonl > history.json` turns a Claude Code session transcript into a file for `endchat import`, so an existing session's history can continue in endchat. With `--after-compaction summary.md` it keeps only what follows the session's last compaction and saves that compaction's summary, without Claude Code's resume instructions; `endchat import --summary summary.md` then seeds a raw profile with it, so endchat starts from the state the session was in. `contrib/turn_cache.py PROFILE` shows how each turn of a native profile used the prompt cache on its first call: the history size, what it read and wrote, and, for a turn that wrote its history again, whether a gap of over an hour, a cut, the system prompt or tools, or the context Claude Code puts ahead of the history changed since the previous turn.

With `watch_units = true`, a tool result containing `Running as unit: NAME`, which `systemd-run` prints, makes endchat poll that unit and send a `[systemd]` message when it stops, which starts a turn. Watched units are kept in `units.txt` across restarts.

A native turn is a new Claude Code session, which rebuilds everything ahead of endchat's history: system prompt, tools, and the context it puts first in the message (CLAUDE.md, the memory index, git status). When any of that differs from the previous turn, the turn writes its whole history to the prompt cache again; `contrib/turn_cache.py` shows which turns did and why. `turn.claude_settings` gives every turn the same Claude Code settings through `aop --claude-settings`, which can hold such parts still. Native Claude turns always get `cc-plugin-easel@builtin` turned off, merged into those settings unless they name it: Claude Code builds that plugin in and a remote flag switches it on per session, so its line in the system prompt otherwise comes and goes between turns.

`endchat effort PROFILE LEVEL` sets the effort of the profile's turns from the next turn on, overriding `turn.effort` until changed; `--next` sets the next turn only, `--reset` returns to `turn.effort`, and with no level it prints the current setting. The setting is kept in `effort.json`. A turn at a different effort than the one before it misses the prompt cache, so each change costs one uncached prompt. Letting the model change its own effort (`turn.effort_control`) is unfinished and refused at load: it needs a rule for when a change is worth that cost.

### Hooks

`[hooks]` names two optional programs that decide what a turn does, such as for a chat character that should answer only some of the messages in a group and never say certain things. Each is run as `PROGRAM PROFILE_DIR` with one JSON object on standard input, and must print one JSON object on standard output and exit 0. In both, `messages` is the batch that starts the turn, as `[{"text", "date"}]`, and `history` is the last `hooks.history` messages of the log as `[{"i", "kind", "text", "date"}]`.

The gate runs before a turn and gets `{"hook": "gate", "messages", "history"}`, where the history ends before the batch. It prints `{"call": true}` to go on or `{"call": false}` to skip the turn, with an optional `"reason"`. A skipped batch is logged as user messages, so later turns know it was said, and its turn ends in `turns.jsonl` as a success with no model call and no reply.

The check runs after a turn's run, before anything the run did is logged or shown. It gets `{"hook": "check", "draft", "try", "tries", "messages", "history"}`, where the draft is the reply's text and the history ends with the batch. It prints `{"verdict": "accept"}`, `{"verdict": "replace", "text": "..."}` to log that text as the reply instead, or `{"verdict": "reject", "reason": "..."}`. A rejected draft is followed by a new run sent the same prompt, up to `hooks.tries` runs, and when every draft is rejected the turn ends with no reply. A run with no reply text is logged without a check. While a check is set, a turn's steps are logged when its reply is accepted, instead of as they happen.

A hook that cannot run, exits with an error, takes longer than `hooks.timeout` or prints anything else leaves the turn silent: no reply and no note in the history, the error in the server log and as `last_error` in `endchat status`, and the turn marked failed in `turns.jsonl`. A run that fails on its own still leaves its note, as without hooks. With either hook set, a message sent during a turn waits for the next turn, so it goes through the gate.

Every decision, every rejected or replaced draft with its reason, and every draft held when a run failed goes to `hooks.jsonl`. No prompt includes that file, so the model never sees a draft it was not allowed to send.

### Pictures

With `images.dirs` set, a raw profile shows the model the pictures attached to its messages, with no tool. [Panetone](https://github.com/wakamex/panetone) adds one line per attachment to a message, `[attached TYPE: PATH]`. The model never sees such a path: in the history, the new message and zoom results, a picture's line reads `[picture ID.K]`, the Kth picture of message ID, and any other attachment reads `[attached TYPE]`. A `[turn.commands]` program's result is read the same way: each picture line in it is named after the result's message, `[picture ID.K]`, and its pictures go with that result to the model. They are not counted among the `recent` pictures of later turns, which name them only. The log keeps each line as it came.

Each turn's prompt ends with a `<pictures>` section after the new message: the pictures of the turn's messages and the last `images.recent` pictures before them in the history, each named and followed by the image, sent as `{"image": PATH}` parts through `aop --prompt-parts`. PATH is a private copy in the profile's `.tmp` directory of the bytes endchat checked, so AOP sends exactly those bytes, and the copies are removed when the turn's runs are done. Older pictures are only mentioned by name. The section follows the cached history, so a picture leaving it never changes the cached prefix.

A picture is loaded only from a file inside one of `images.dirs` once symlinks are resolved, since anyone in a chat can type a line that looks like an attachment, and only when it is a PNG, JPEG, GIF or WebP file no larger than `images.max_bytes`, judged by its first bytes, with no side over the 8,000 pixels Claude accepts (2,000 when a prompt holds more than 20 pictures). A picture that cannot be loaded is a one-line remark in its place, such as `[picture 7.1] cannot be shown: it is not an attachment this chat received.`, and the turn goes on. With `compactor.tree = true` the compactor also summarizes each message with its path in it, and zoom shows those summaries with attachment lines removed but cannot catch a path a summary rewords, so a picture profile is best run with `compactor.tree = false`.

## Context management compared with Claude Code

This compares a native raw profile with one long Claude Code session doing the same work in the same directory. The Claude Code behavior is read from the source of version 2.1.330, and the measurements come from three 24-hour coding sessions, the trials below, run with Opus at medium effort.

Old tool output: endchat replaces a tool result longer than `stub_chars` with a one-line stub when its turn ends, and the model runs the call again if it needs the result. In Claude Code a tool result stays in the conversation at the size it arrived until compaction. Its two mechanisms for clearing old tool results, one after about 65 minutes idle and one when the API sends a context hint, are both off by server flag, and local flag overrides are disabled. `bashOutputMaxChars` (default 30,000 characters, settable from 4,000 to 128,000) caps a Bash result as it arrives, saving the rest to a file; nothing shortens a result afterwards.

Notes sent with each message: `tail_note` travels with the new message in its `<state>` block and is not kept in the history, so it costs its size once per turn and can change between turns. Claude Code's nearest equivalent, a `UserPromptSubmit` hook, adds its output to the conversation, where it is sent again with every later request until compaction. One 24-hour session with a short style reminder in such a hook held 129 copies of it, about 24,000 characters. A hook can add context but cannot remove or rewrite earlier messages; a `PostToolUse` hook can replace only the result being returned at that moment.

History: endchat decides how much history stays word for word (`raw_high` and `raw_low`), what a cut summary keeps (`prompts/cut.md`) and which model writes it (`compactor.model`), and it adds its own notes, such as the one a failed turn leaves. Claude Code's compaction replaces the conversation with a summary, up to 5 recently read files (at most 5,000 tokens each and 50,000 in all), invoked skills (5,000 each, 25,000 in all), the plan, background task status, and a short tail of recent messages, 3 to 5 messages in the trials. `CLAUDE_CODE_AUTO_COMPACT_WINDOW` sets when it fires, but any window it sets sends compaction through a path that stops trying for the rest of the session after three failures in a row, without saying so on screen or in the transcript.

Cost: the trials are priced at 0.20 USD per million tokens read from the cache, 8 USD per million written to it with a one-hour lifetime, and 20 USD per million output tokens.

| Trial | Setup | Mean context | USD per API call | Cache reads | Cache writes | Output |
| --- | --- | --- | --- | --- | --- | --- |
| 4 | Claude Code, default compaction | 478K | 0.128 | 0.095 | 0.020 | 0.013 |
| 6 | endchat, before raw prompts stubbed results on first entry | 200K | 0.108 | 0.039 | 0.049 | 0.020 |
| 8 | Claude Code, `CLAUDE_CODE_AUTO_COMPACT_WINDOW=333000` | 186K | 0.061 | 0.037 | 0.013 | 0.011 |

The trials did different work: trial 6 started from later and harder problems than trial 4, and its tools returned 3.65 times as many characters. At similar mean context, trials 6 and 8 paid the same for cache reads. Trial 6 paid more for cache writes because each turn's work was written to the cache again in the next two turns' history, once in full and once stubbed. Raw prompts now stub on first entry, which no trial has run yet. It also paid almost twice as much for output per call, for a reason not yet checked. Replaying trial 6's 1,423 API calls with the change predicts that endchat costs about the same as a Claude Code session compacting at the same mean context, while keeping 28 to 34 turns word for word against Claude Code's 5 to 6. Whether that history improves the work has not been measured.

What endchat's design costs:

- Each turn is a new Claude Code session, so its state is rebuilt every turn, and any change ahead of the history, such as an edited CLAUDE.md or memory file, writes the whole history to the cache again. Only the first system prompt block is cached across sessions, so such a turn still reads about 4,000 to 6,000 tokens from the cache.
- Nothing starts a turn between messages: a profile is idle until a message arrives, or a watched unit stops with `watch_units`.
- A stubbed result has to be fetched again when the model needs it, which costs a tool call and the result's tokens.

## What is stored

```
main/YYYY-MM-DD.jsonl   messages, one JSON record per line, edited only to censor or restore one
main.idx                16-byte records locating each message; rebuilt from the log when stale
tree/YYYY-MM-DD.jsonl   summary nodes with the token usage of the calls that built them
tree.idx                the same, keyed by node slot
view.json               the chat view and the compaction view as last saved
raw.json                with raw: where the raw history starts
units.txt               with watch_units: units still being watched
state.json              busy or idle, since when, effort, last step and queued messages
censored.json           the original text of each censored message
effort.json             the effort set by `endchat effort`
hooks.jsonl             with hooks: each gate and check decision, and every draft the check kept out
ledger.jsonl            every AOP call with its usage, for the cache-read ratios
turns.jsonl             one line per finished turn: the log length at its end and whether it succeeded
system-prompt.txt       the system prompt in use
.aop/                   AOP's own run records
```

## Limitations

- Turns call `zoom` and `date` as text lines because AOP cannot yet relay a tool server into a run. See decision 1.
- Only the Claude harness is supported for turns.
- Claude Code tells the model a path inside its sandbox for each picture it receives, such as `/tmp/claude-1000/-workspace/ID/images/1.png`, and the model can repeat it. The attachment's own path never reaches the model.
- The default turn profile is `sealed`: the model can read the chat's memory but touches no files.
- `prompts/system.md` follows the UniiChat prompt and is under the Apache License 2.0. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Development

```
cargo test
ENDCHAT_LIVE_MESSAGES=300 cargo test live -- --ignored --nocapture   # real model, synthetic chat
endchat sim --compare-gist --messages 30000
```

`cargo test` runs the scheduler, view, log, and turn flow against `tests/fake_aop.py`, which checks every `aop run` invocation with the real `aop run --dry-run` when `aop` is installed.

## License

MIT, except `prompts/system.md`, which follows the UniiChat prompt and is under the Apache License 2.0 (`prompts/LICENSE-UniiChat`); see THIRD_PARTY_NOTICES.md.
