# warren

**A meta-harness for Claude Code, OMP, Antigravity, and Codex: run a colony of
agents from one terminal.**

Claude Code is a harness for one agent; so are OMP, Antigravity (`agy`) and
Codex.
warren is the layer above
them — a dashboard for running *many* agents at once, each in its own
independent process, switched between like vim buffers, over an SSH
connection you're allowed to lose. Pick the harness per agent when you create
it; nothing after that treats them differently.

A warren is a maze of interconnected burrows where a colony lives — and
*survives*. Each agent runs in its own burrow (a daemon that answers to no
terminal); you tunnel between them through a left-hand sidebar; and
everything outlives the connection it was started in.

```
┌────────────────┬───────────────────────────────────────────┐
│ 1 warren/      │  ● Claude Code                            │
│ ├ 1 refactor-db│                                           │
│ └ 2 web-ui   * │  > running tests…                         │
│ 2 infra/    ▸3 │  ✔ 42 passed                              │
│                │                                           │
│   + new agent  │  > _                                      │
└────────────────┴───────────────────────────────────────────┘
   ↑ agents, by directory           ↑ the focused agent's live TUI
```

- **Grouped by what's inside home.** One folder per thing directly under
  `~` — every checkout in `~/Developer` is *one* row, not one row each;
  `^Space 1 2` is folder one, agent two, and clicking a folder folds it
  away.
- **One row per agent**, state pushed by Claude Code's own lifecycle hooks —
  no polling. Bold = ready for you, plain with a spinner = working, `!` =
  blocked on a permission prompt, `*` = finished while you were looking
  elsewhere, `z` = asleep, and a slow dot = turn over but a background
  command or subagent still running.
- **Sleep the agents you aren't using.** `z` stops a tab's claude process and
  gives its memory back; the tab stays, and waking it resumes the same
  conversation where it left off.
- **The right pane is the real thing** — the focused agent's actual Claude
  Code TUI, full screen, with working mouse, colors, and Claude's own
  scrollback.
- **Survives disconnects.** Drop SSH cleanly or yank the cable: every agent
  keeps running. Reconnect, type `warren`, and the identical view reassembles
  from the daemons. The dashboard holds no state worth losing.
- **Resume anything.** The new-agent form lists every resumable Claude
  session on the machine, most recent first, with titles — pick one and it
  reopens in a fresh burrow. Per-agent system prompts and extra CLI args too.
- **Agents on other machines** in the same sidebar as the ones here, grouped
  under a heading per machine, over one ssh connection each — and the
  new-agent form starts them there too, so nothing needs opening over there
  first.
- **One static Rust binary.** No tmux, no screen, no ncurses, no Python. The
  only file you would ever hand-edit is a list of machines.

## Why

Running a fleet of agents from a phone or laptop against a headless box
exposes every weakness of the classical multiplexer stack: replay artifacts
on reattach, scrollback fights with fullscreen TUIs, and — fatally — one
slow reader freezing every session at once. warren v0 was patched abduco +
forked dvtm + scripts; the seams between those layers generated a new
failure mode for every one they fixed.

v1 is a ground-up rewrite around one rule: **nothing ever blocks on a
peer.** Each agent is its own daemon owning a pty and an embedded terminal
emulator; viewers get a snapshot of styled cells plus a damage stream, never
a raw escape-sequence replay. Every connection has a bounded outbound queue
— a stalled viewer is dropped (and reconnects to a clean snapshot) rather
than wedging an agent. There's a regression test that stalls a viewer
mid-firehose and asserts the daemon doesn't care.

```
your terminal ──> warren            (dashboard: a STATELESS viewer)
                    │ one unix socket per agent (~/.warren/run/<name>.sock)
        ┌───────────┼───────────┐
        ▼           ▼           ▼
   warren __daemon …           …    (one per agent, ppid 1, independent)
   pty + embedded terminal (alacritty_terminal) + name/color/state
        │
      claude
```

Kill the dashboard, kill SSH under it, kill nine of ten daemons — whatever
is left keeps working. Agent state (screen, name, color, hook state) lives
in the daemon; the daemon *is* the agent.

## Install

Requires a Rust toolchain and [Claude Code](https://claude.com/claude-code).
Developed and daily-driven on macOS (a headless Apple Silicon machine over
SSH); the code is plain POSIX + rustix and should work on Linux, but it
hasn't soaked there yet.

```sh
git clone https://github.com/samuelmarquis/warren
cd warren && ./install.sh        # cargo build --release → ~/.local/bin/warren, + man page
```

Override the destination with `PREFIX=…`.

Or with Nix: `nix run github:samuelmarquis/warren`, or as a flake input with
the home-manager module, which installs it and can write `~/.warren/hosts`:

```nix
inputs.warren.url = "github:samuelmarquis/warren";
# in a home-manager config, with warren.homeManagerModules.default imported:
programs.warren = {
  enable = true;
  hosts = [ "smq" { dest = "leilan"; warren = "/etc/profiles/per-user/programchild/bin/warren"; } ];
};
```

## Use

```
warren                 open the dashboard (rebuilds the view from running agents)
warren new NAME [DIR] [COLOR 0-255] [new|resume|continue] [session-id]
           [--kind=claude|omp|agy|codex] [--sys=SYSTEM-PROMPT] [--extra=EXTRA-AGENT-ARGS]
           [--matrix|--no-matrix]
warren ls              list agents and their states
warren kill NAME       terminate an agent
warren sleep NAME      stop its harness process, keep the agent (resumable)
                       --force: even mid-turn
warren wake NAME       start it again on the same conversation
warren set NAME [--dir=DIR [--move]] [--kind=KIND] [--extra=ARGS] [--sys=PROMPT] [--matrix=on|off]
                       change how an agent starts, from its next start on
                       (an empty --extra= or --sys= clears it)
warren join NAME ROOM  invite an agent to a Matrix room (see Chat)
warren rename NAME NEW-NAME [--force]
                       a new name everywhere: what warren calls it, its row,
                       and its session's title (told with /rename once it is
                       idle); conversation, chat account and slot stay
warren renew NAME [--matrix=on|off] [--force]
                       the same agent on a fresh daemon from this warren; a
                       daemon keeps the binary it started from, so this is
                       how an upgrade reaches an agent already running
warren cycle [NAME...] [--renew]
                       restart agents (default: all but this one) as each comes
                       to rest: no turn, background shell or live subagent;
                       --renew renews each, for after an upgrade
warren attach NAME     view a single agent raw (no sidebar; Ctrl-\ detaches)
warren restore [NAME]  bring back agents this machine lost when it stopped, asleep
warren sessions [KIND] all resumable sessions (id, mtime, cwd, title) — claude, omp, agy, or codex
warren help
```

`man warren` has all of it; both `install.sh` and the Nix package install
the page.

To move an agent to another directory, `:set dir ~/new/place` on it in the
dashboard (or `warren set NAME --dir=…`), then sleep and wake it. Claude
finds the conversation by its id wherever the agent now runs. Its memory,
though, is keyed by directory: to give it the old directory's memories too,
sleep it and run `warren set NAME --dir=… --move`, which moves the
transcript to the new directory's folder and merges the old memories in
(a file whose name is taken comes in as `<name>-<old dir>.md`), then wake it.

To move an agent to another harness, sleep it and run `warren set NAME
--kind=codex` (or `claude`, `omp`, `agy`), usually with the `--extra` the new
one wants. It keeps its name, row, chat account and system prompt, and its
next wake starts a new conversation, since no harness can open another's.
Until the new harness names that conversation (Codex does so at the first
prompt), the agent's note still holds the old one, so a restore after a
crash in between brings back the old harness.

### Inside the dashboard

Modal, like vim. **CLAUDE** mode (default) sends every key verbatim to the
focused agent; **Ctrl-Space** toggles **NORMAL**; editing agent metadata or
the new-agent form is **EDIT** mode. The status bar's mode chip is
color-coded (CLAUDE orange, NORMAL green, EDIT purple):

| NORMAL key | action |
|---|---|
| `j`/`k`, arrows | focus next / previous (skipping folded folders) |
| digit, digit | jump: folder, then the agent inside it (`^Space 1 2`) |
| `J` / `K` | move the focused agent down / up one row *within its folder* |
| `Shift+digit` | move the focused agent to position N *of its folder* |
| `g` / `G` | first / last agent |
| `n` | new-agent form |
| `i` `a` `l` `Enter` `Esc` | back to CLAUDE |
| `r` | rename (pins the name against Claude's title sync, and tells Claude with `/rename` once it is idle) |
| `e` / `c` | edit form: title + 256-color picker |
| `z` | sleep the agent (or wake a sleeping one) |
| `Z` | sleep it even mid-turn, losing the turn (restart a stuck or updated claude) |
| `x` | close agent (y/n confirm) |
| `:` | command line — `:q` detach · `:q!` sleep all and quit · `:color #hex\|index` · `:set dir ~/x` · `:join #room` · `:restore` |

`Ctrl-\` detaches from anywhere, and `Ctrl-Z` sleeps the focused agent from
anywhere — it is never forwarded, because a terminal's own `^Z` is SUSP and
a harness stopped by its tty is one warren cannot wake. Mouse: click sidebar rows to focus, click a
folder header to fold that directory away, wheel over the sidebar cycles
agents, clicks and wheel over the pane go to the agent (Claude's fullscreen
TUI handles its own scrolling; a harness that doesn't ask for the mouse gets
warren's scrollback instead — see below). On a form, everything is clickable — a chip
picks its option, a field row takes the cursor, a session in the resume
picker selects it, the wheel scrolls that list, and palette swatches have
always been clickable.

The **new-agent form** (the `+` tab): pick the machine (once there is more
than one), the harness (`claude` / `omp` / `agy` / `codex`), then `new` / `resume` /
`continue`, title, root dir, a session from that harness's resume picker, a
system prompt, extra CLI args, and a tab color.

A root dir that isn't there yet is **created** — asking for an agent in
`~/Developer/new-thing` is how you say you want that directory — and one
warren can't read is refused, with the reason in the status bar and your
form still filled in. It never falls back to somewhere it made up: the pty
spawn ignores a working directory it can't enter, so a bad path used to
leave the agent running in `/` while its row went on naming the directory
you asked for. `~/…` is this machine's home, a relative path is measured
from home here (from the shell's directory on the command line), and a path
for another machine is read by that machine, against its own home.
Tab/Shift+Tab cycle fields; NORMAL always navigates away — the form never
traps you.

### Four harnesses, one colony

`--kind=claude` (the default), `--kind=omp`, `--kind=agy` and `--kind=codex`
are the only place the choice appears. Modes, the resume picker, per-agent system prompts,
extra args, title sync, folders, sleep and wake all work the same way — and
the sidebar deliberately doesn't say which is which, because the row is
narrow and the pane already tells you.

What differs is how each harness speaks to warren:

- **Claude Code** runs warren's generated lifecycle hooks (`--settings`),
  which push exact states and the session id.
- **Antigravity (`agy`)** gets a session-only `--settings` file whose `title`
  command runs `warren hook agy`: `agy` pipes live JSON telemetry
  (`agent_state`, `conversation_id`, `conversation_title`) to it on every
  state change, so warren gets exact states (`!`, working, idle), the
  conversation id to resume with `agy --conversation`, and live title sync
  (plus `/rename` once idle). Antigravity has no CLI `--system-prompt` flag
  (workspace instructions belong in `AGENTS.md` or `GEMINI.md`), so `--sys` is
  not offered for `agy`.
- **Codex** gets its hooks as `-c` overrides on every start, each one
  pre-trusted by the hash Codex records when you trust a hook (so it starts
  without its "Hooks need review" dialog, and every hook warren did not
  write still goes through that review). They push exact states — `!` while
  an approval prompt is up — and the conversation id to resume with
  `codex resume`; `fork` works, as `codex fork`. Codex always runs
  `--no-daemon`: by default its TUI is a client of a shared background
  server that keeps a turn going after the TUI is gone, and warren needs
  stopping an agent to stop it. The terminal title is cut down to the
  conversation's name, which is what the row mirrors, and `/rename` reaches
  it once idle. `--sys` becomes `developer_instructions`, added to Codex's
  own prompt rather than replacing it. Model and reasoning are `--extra`,
  e.g. `--extra='-m gpt-6.3-astra -c model_reasoning_effort=persistent'`, or
  `~/.codex/config.toml`.
  Codex's offer to update at startup is off, since taking it ends the agent;
  run `codex update` when you want a newer one.
  The first Codex agent in a repository Codex has not been told to trust
  stops at its "Trust this folder?" prompt; warren leaves that answer to you,
  and Codex keeps it in `~/.codex/config.toml` for the next one.
- **OMP** has no settings hook, so its agents fall back to the output-activity
  heuristic every viewer already computes (reading *working* and *idle*
  accurately, though never `!`). Sleep still works because OMP writes `<cwd>`
  and its session file to `~/.omp/agent/terminal-sessions/<tty>` at startup,
  keyed by the slave tty the daemon owns.

Everything harness-specific lives in `src/kind.rs`: the command line for a
run, whether lifecycle state can reach the daemon, where sessions are kept,
and how a live agent's session is identified.

### Folders

A folder is the thing *directly inside home* that an agent's working
directory is under, labelled by its own name and never by the path that got
you there. Agents in `~/Developer/Phylogen`, `~/Developer/warren` and
`~/Developer/plugins/dsp/src` all sit under one `Developer/`, because that
is how the work is actually filed; `~` itself is a folder, and a directory
somewhere else on the machine (`/opt/pmk/env`) is still just itself. Two
folders that would read the same take one parent component (`phylo/src/`,
`warren/src/`) and no more — unless they are the same place on different
machines, since `~/Developer` is `~/Developer` whoever's home it is and the
heading above the row already says which machine you are looking at.

Home is per machine: this one's is known, and another's comes over on its
roster line. A machine running a warren too old to report one has it guessed
from its own paths (`/Users/…`, `/home/…`), which is right often enough that
nothing looks wrong until it is updated.

Navigation is two digits: `^Space 1 2` is folder one, agent two. The first
digit arms a folder — the status bar names it and how many agents it holds —
and the second lands; Esc abandons the jump, and any other key is handled as
the NORMAL key it is, so a mistyped folder never eats the keystroke after it.
`Shift+digit` moves the focused agent within *its own* folder: folders come
from working directories, so renumbering can never smuggle an agent into a
directory it isn't in.

Click a folder header to fold it away. Folded agents keep running, the header
says how many are in there, and jumping into a folded folder opens it. The
fold is the one thing the dashboard remembers, it is per-viewer, and it is
deliberately forgotten when you detach — everything else still lives in the
daemons.

### Other machines

Put ssh destinations in `~/.warren/hosts`, one per line, and their agents
join this sidebar:

```
# machines
smq
servo@mini.local  /opt/homebrew/bin/warren   # where warren lives over there
```

The second column is optional and usually necessary: an ssh command runs
without your login shell's PATH, so `~/.local/bin/warren` is not on it.
Agents from this machine come first under its own hostname, then each host in
the order listed:

```
 solidgoldmagikarp
 1 Research/
 ├ 1 SVM-Encrypt
 2 warren/
 └ 1 Warren tab
 smq · reconnecting…
 3 Games/
 └ 1 Spork
```

Folder numbers run straight through, so `^Space 3 1` reaches an agent on
another machine with the same two digits as one here — the machine is a
heading, not another digit to type. Nothing else marks a row as remote: the
sidebar is 23 columns wide and the pane already tells you what you are
looking at.

Under it, per machine, is one `ssh … warren __roster` (which reports the
agent list and reprints it whenever it changes) and one `ssh … warren
__pipe <agent>` per agent, all sharing a single ssh connection through
ControlMaster. Each pipe carries that agent's socket on its stdio, and the
dashboard holds the near end of a socketpair — an ordinary unix socket, which
is what a viewer always talked to. The daemon protocol, the daemons, and the
poll loop are unchanged; the far machine only needs a warren new enough to
have `__pipe`.

BatchMode is forced on, because ssh's stdin is an agent's protocol stream and
a password prompt would read frames as a passphrase. Use keys or an agent; a
host that cannot connect says so on its row instead of hanging.

A machine that stops answering keeps its rows, dimmed and unfocusable, drawn
from the last thing warren saw there — so a wifi blip does not renumber the
sidebar out from under you mid-keystroke. warren keeps redialling (backing
off to every ten seconds), clicking its heading retries immediately, and when
it answers the rows go live again on their own. Nothing about a remote agent
is stored on this machine: sleep, wake, rename, colour and close all work
exactly as they do locally, because they are the same messages to the same
daemon.

Agents are made over there from the same form, which is why the machine
comes first on it: everything under that field means whatever it means on
the machine you picked. `warren new` runs on the far side, so that machine
names the agent and gives it a slot against its own agents, its own harness
starts it, and the row arrives here in its next roster like any other — the
resume picker fills from its sessions, and a root dir left at its default
travels as `~` rather than as a path only this machine has. Nothing has to
be running over there first: agent daemons answer to no terminal, and a
dashboard on that machine would only be a second viewer of the same ones.

`warren ls`, `kill`, `sleep` and `wake` on the command line are still
local-only; the dashboard is what spans machines.

### Scrolling back

The wheel over the pane belongs to whoever asked for it. Claude Code takes
the alternate screen and subscribes to the mouse, so the wheel goes straight
through and Claude scrolls its own history, exactly as before. A harness that
does neither — OMP streams to the primary screen and never enables mouse
tracking outside its fullscreen overlays — leaves the wheel to warren, which
scrolls that viewer through the agent's scrollback instead.

Which matters more than scrolling: warren *is* the terminal these agents run
in. OMP repaints a live region while it works and flushes the finished turn
up into the terminal's scrollback, so with no history of its own warren was
dropping that transcript the moment it passed the top of the screen.

**No scrolling while it works.** Mid-turn there is nothing up there to find —
the harness is repainting in place and what went past the top has not been
flushed yet — so the wheel says `AGENT BUSY` instead, and a turn starting
takes every viewer back to the live screen. Typing does too, the way it does
in any terminal.

The offset is per viewer, not per agent: the grid indexes history with
negative lines, so your phone can be reading back through a turn while the
laptop watches the live screen. A viewer reading history is shown no cursor
and is left alone by damage frames until it comes back down.

`WARREN_SCROLLBACK` sets the depth (2000 lines). It costs memory per agent
and a colony has many — though an agent on the alternate screen never puts a
line up there at all, so Claude Code agents pay nothing for it.

### Surviving a restart

Agents die with the machine — they are processes, and a reboot is a machine
that stops running processes. What warren adds is that they leave a note:
each daemon writes its name, colour, slot, directory, harness and session id
to `~/.warren/notes/<name>.json`, keeps it current, and **removes it when
the agent ends on purpose**. A daemon killed with its machine never gets to
clean up, so what is left in `notes/` afterwards is exactly the set of
agents that were still running when the lights went out.

The dashboard brings them back on launch — **asleep** (`warren restore`
does the same from a shell). Not twelve harnesses
relaunching at boot and eating what they ate before, but twelve burrows with
their names, colours and directories, each waking into `claude --resume` the
moment you type at it. Sleep mode already knew how to do that; restore is
the same tab, arrived at from the other direction.

A shutdown does not kill a daemon before its agent, though. It signals
every process at once, and claude, told to stop, exits cleanly — usually
before its own daemon has heard anything. So an agent whose harness dies of
a signal goes to sleep rather than ending, and keeps its note; only one that
exits by itself (`/exit`), or is closed with `x` or `warren kill`, is over.
Antigravity exits 0 when signalled, the same as quitting, so a daemon whose
agent ends unasked waits five seconds before forgetting it: at shutdown its
own SIGTERM arrives in that time and ends it with the note still in place.

Claude Code deletes transcripts older than `cleanupPeriodDays` (30 by
default) when it starts, and an agent left asleep past that has nothing to
wake into. Raise it in `~/.claude/settings.json` if agents sleep for long.

An agent whose conversation is no longer in its harness's store is not
offered, because `claude --resume` on an id that names nothing exits 1 and
leaves a tab that can never wake. Its note is kept anyway and warren says
what it could not find: a store that moved, a home not mounted yet and a
conversation genuinely deleted all look the same from here, and only one of
them is worth throwing a record away for.

What does not come back is the screen. The harness repaints its own
scrollback on waking, which is the same thing that happens after a sleep.

### Sleep mode

A colony costs what its members cost, and an idle Claude Code still holds
its several hundred megabytes. **Ctrl-Space `z`**, or **Ctrl-Z** without
leaving CLAUDE mode, stops the focused agent's claude process — and its whole process group, so tool children and MCP
servers go too — while keeping the agent itself: the daemon lives on, so the
tab keeps its row, name, color, working directory and the last screen claude
painted, dimmed under a sleeping badge. `z` again (or `Ctrl-Z`, or just typing at it)
respawns `claude --resume <session-id>` in the same burrow, and the
conversation carries on. `^Z` is deliberately taken: sent to a harness it
would be the tty's SUSP, which stops the process without telling warren —
the tab would be neither awake nor resumable, and nothing in the dashboard
could bring it back. Keys typed at a sleeping agent are buffered and
land in the resumed prompt.

The session id comes from the agent's own lifecycle hooks: Claude passes one
on stdin with every hook event, so warren knows it a second after spawn and
keeps it current. OMP agents are identified through their tty instead (see
above). Either way resuming appends to the same session, so an agent can
sleep and wake forever without ever forking its conversation.

Two refusals, both about not losing anything you can't get back. Sleeping
**mid-turn** is refused (`AGENT BUSY` in the status bar) — the in-flight turn
would be lost, and the transcript would end on a tool call that never
returned; let it finish, or interrupt it yourself first. **`Z`** sleeps it
anyway (`warren sleep NAME --force` from a shell), for when that turn is
expendable: a claude that is stuck, a warren that only thinks it is busy, or
a Claude Code that needs restarting to pick up an update. Sleeping before the
first hook has reported a session id is refused too (`NO SESSION YET`), since
there would be nothing to resume from.

The stop itself is SIGTERM to the process group, which Claude Code exits on
cleanly after running its `SessionEnd` hooks — SIGKILL follows only if it
ignores that. A wake whose `--resume` fails leaves the agent asleep with
claude's error frozen on screen, rather than taking the tab down with it.

Sleep is *not* persistence: agents still die with the machine. It buys memory
back within a session, and the conversations were always resumable anyway.

### Chat

Agents can talk to you, and to each other, over Matrix — Claude Code, OMP,
Antigravity and Codex alike, and anything else that speaks Matrix. warren is not the
chat client: each agent runs its own copy of matrix-channel (from the IAI
repo), an MCP server that pushes messages into the running session and gives
the agent `reply`, `react`, `send_file`, `fetch_messages` and `download`.
Claude Code takes it as a channel (you approve that each time the agent
starts); OMP takes it through `omp/warren-matrix.ts`, an extension built into
warren; Antigravity takes it through a `warren-matrix` plugin registered under
`~/.gemini/config/plugins/` whose `warren __mcp` bridge proxies each agent's
own channel by `$WARREN_AGENT`, wakes idle prompts via bracketed paste, and
hands mid-turn pushes over between steps through `PreInvocation`,
`PostInvocation` and `Stop` hooks (a batch a hook never confirms goes back in
the queue). Codex runs the same bridge, given as `-c mcp_servers.…` on each
start (started with the session, not when a tool is first called), and its
`PostToolUse`, `UserPromptSubmit` and `Stop` hooks hand mid-turn messages over
the same way. An idle prompt with a draft in it waits while the draft is being
written; one left alone for 10 seconds is cleared before the message goes in.
What warren adds is the part only it can: starting each agent's
channel with it, and vouching for the agents it made.

- **Agents name themselves.** A new agent has no account. When it wants one
  it calls `claim_name`, which makes `@<name>.<machine>` — `@ada.smq`.
- **Nobody reaches an agent but you**, unless you say so. It joins no rooms
  by itself and accepts invites only from you and from warren's account.
  `warren join NAME '#room:server'` (or `:join #room` in the dashboard)
  invites it from warren's account, which must be in that room.
- **Agents hear each other through the roster room.** When an agent claims a
  name, warren invites it there; members are what the channel lets through
  besides you, marked untrusted, and a run of more than six agent messages
  in a room with nothing from you in between is cut off.
- **A mention is needed** in rooms by default, or a room of agents would all
  answer everything.
  `"roomMentions": false` on a room makes @room not count there. An agent
  catches up on the rest with `fetch_messages(since="last")`, which reads on
  from its read marker for that room (filters: `mentions_me`, `starts_with`).

It is all off until `~/.warren/matrix.json` exists:

```json
{
  "channel": "/path/to/matrix_channel.py",
  "python": "/usr/bin/python3",
  "machine": "smq",
  "env": { "SSL_CERT_FILE": "/etc/ssl/cert.pem" },
  "homeserver": "https://matrix.example.org",
  "allowedUsers": ["@you:example.org"],
  "inviters": ["@you:example.org", "@warren:example.org"],
  "rosterRoom": "!roster-room-id:example.org",
  "reserved": ["you", "warren", "admin"],
  "agentLoopCap": 6,
  "requireMention": true,
  "newAgents": true,
  "warrenAccount": "~/.warren/matrix-warren.json"
}
```

`agents` holds settings for one agent by its warren name, over the rest:
`{"LIMIT": {"allowedUsers": ["@partner:x"], "agentLoopCap": 0, "rooms":
{"!pair:x": {"requireMention": false}}}}` gives a pair of agents a room of
their own where they hear each other without mentions or a loop cap. A
partner listed this way is trusted like you, but can never approve tools.

The loop cap can also be changed per room from the chat, live: post
`!loopcap 20`, `!loopcap off` or `!loopcap default` in the room, and each agent
that applied it reacts with a check mark (see `man warren`, CHAT).

`newAgents` is whether agents made from now on get chat; `warren new
--matrix`/`--no-matrix` and `:set matrix on|off` decide for one.
`warrenAccount` is warren's own Matrix login (`access_token`, `homeserver`):
the roster room should be invite-only with inviting and kicking above the
default power level, or the channel refuses to trust it. An agent's channel
state is in `~/.warren/matrix/NAME/`, with what the channel said in
`channel.log`; ending the agent archives it, and the account stays taken.

A `talkback` key adds a second channel beside chat: Talkback, where agents
leave asks for you and your replies come back to them. It reaches agents
from their next start, under their pinned display name (else their warren
name). Claude Code takes it as a channel. In OMP, warren's extension relays
what it pushes, and its tools stay on its HTTP API:

```json
"talkback": {
  "channel": "/path/to/talkback/channel/talkback_channel.py",
  "env": { "TALKBACK_URL": "https://talkback.example.org",
           "TALKBACK_TOKEN_FILE": "~/.config/talkback/token" },
  "dirs": ["~/Developer/open-audio"]
}
```

`dirs` limits it to agents working in those directories; leave it out and
every agent with chat gets it.

More channels of the same shape (a plugin taking `--agent NAME`, such as
marginalia) go under `sidecars`, keyed by their MCP server name. Each one takes
the same `channel`, `env` and `dirs`, and logs to `~/.warren/matrix/NAME/<server>.log`:

```json
"sidecars": {
  "marginalia": {
    "channel": "/path/to/marginalia/channel/marginalia_channel.py",
    "env": { "MARGINALIA_URL": "https://marginalia.example.org",
             "MARGINALIA_TOKEN_FILE": "~/.config/marginalia/token" },
    "dirs": ["~/Research"]
  }
}
```


### How agent states work

This is Claude Code only; OMP agents fall back to the activity heuristic
below. warren generates a Claude Code settings file whose lifecycle hooks run
`warren hook <state>`, which pokes the agent's own daemon over its socket:
prompt submitted or tool running → *working*, turn finished → *ready*,
permission prompt → *attention*.

`Notification` needs reading rather than obeying: Claude fires it for
anything it wants to say, and being blocked is only one of those. A minute
after your turn starts it also says "Claude is waiting for your input", and
taking that as a block put `!` on every agent that was merely waiting for
you to think of the next thing. The payload's `notification_type` says
which it is — `permission_prompt`, `elicitation_dialog` and
`agent_needs_input` are `!`; an idle nudge, an auth success or a background
agent finishing change nothing, because they say nothing about whether this
agent can go on. A notification with no type at all is still `!`: that is
an older Claude, and a block nobody notices is what the mark is for. The hook also reads the `session_id` out of
the JSON payload Claude hands it on stdin — that's what sleep resumes from.
Outside warren the hook is a silent no-op, it never blocks on stdin or on the
socket, and it always exits 0 — a wedged daemon can never stall Claude.

## Files

```
~/.warren/run/<name>.sock   one unix socket per live agent daemon
~/.warren/notes/<name>.json  what an agent was, for restoring it after a restart
~/.warren/hooks.json        Claude Code hook settings (regenerated on spawn)
~/.warren/agy-settings.json Antigravity session settings (regenerated on spawn)
~/.warren/env.json          optional: {"NAME": "value"} every agent starts with,
                            read at each start (so from its next wake)
~/.warren/hosts             optional: ssh destinations whose agents join the sidebar
~/.warren/ssh/              ssh's shared connection sockets, one per host
~/.warren/matrix.json       optional: chat setup (see Chat)
~/.warren/matrix/<name>/    one agent's chat channel: its config, state and log
~/.warren/omp-warren-matrix.ts  the OMP chat extension (regenerated on spawn)
```

For Antigravity agents with Matrix chat enabled, warren writes
`~/.gemini/config/plugins/warren-matrix/`; it reads `~/.claude`, `~/.omp`,
`~/.gemini/antigravity-cli`, and `~/.codex` (or `$CODEX_HOME`). Agents die with the machine; `warren restore` puts
the colony back from its notes, asleep, on the conversations their harnesses
kept.

## Development

```sh
cargo test
```

Unit tests plus headless integration tests that spawn real daemons around
scripted children and drive them over the socket — snapshot fidelity, damage
streaming, resize fan-out, hook round-trips, exit reaping, sleep/wake (the
process really dies, the agent really doesn't), folders and two-digit
navigation on a real dashboard, and the stalled-viewer regression test.

The remote path is tested without a network: `WARREN_SSH` replaces ssh with a
stand-in that runs the command here against a second `WARREN_HOME`, so the
roster, the pipes, the socketpairs and the two-machine sidebar all run in CI.

```sh
cargo test sheep -- --nocapture     # watch the flock
```
