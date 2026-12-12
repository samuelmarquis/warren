//! The per-agent daemon: owns the pty running Claude, the embedded terminal
//! (screen + scrollback), agent metadata, and a unix socket serving viewers.
//!
//! Spawned detached by `warren new` (ppid 1); fully independent of the
//! dashboard and of every other agent. Single-threaded `polling` loop over
//! the pty, a SIGCHLD pipe, the listener, and client sockets — and no write
//! anywhere that can block on a peer.
//!
//! The pty is OPTIONAL, and that is the whole of sleep mode: `Sleep` stops
//! claude and drops the pty, the daemon keeps running with a frozen screen,
//! and `Wake` respawns claude with `--resume <session-id>` (learned from the
//! agent's own lifecycle hooks) into the same burrow. The agent — its tab,
//! name, color, slot and last frame — is the daemon, so it survives its
//! process; only the memory goes away.

mod client;
mod term;

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::event::{Event, OnResize, WindowSize};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite, Options, Shell};
use anyhow::{Context, Result, bail};
use polling::{Event as PollEvent, Events, PollMode, Poller};

use crate::kind::Kind;
use crate::proto::{
    self, AgentState, HookState, Meta, MouseKind, MouseProto, Power, ToClient, ToDaemon,
};
use client::Conn;

/// Keys alacritty's Pty hardcodes when registering itself (file, SIGCHLD pipe).
const KEY_PTY: usize = 0;
const KEY_CHILD: usize = 1;
const KEY_LISTENER: usize = 2;
const KEY_FIRST_CLIENT: usize = 3;

/// Damage coalescing: at most ~30 frames/sec to viewers.
const FLUSH_INTERVAL: Duration = Duration::from_millis(33);

/// Lines of scrollback the daemon keeps for an agent.
///
/// A harness that takes the alternate screen (Claude Code) owns its history
/// and never puts a line up here at all, so this costs it nothing. One that
/// streams to the primary screen does the opposite: OMP repaints a live
/// region while it works and flushes the finished turn into the terminal's
/// scrollback — and warren *is* its terminal, so with no history that
/// transcript was being dropped the moment it passed the top of the screen.
///
/// The cost is per agent and a colony has many, hence WARREN_SCROLLBACK.
fn scrollback() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("WARREN_SCROLLBACK")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2000)
    })
}

/// How long a sleeping agent gets to honor SIGTERM before SIGKILL, and again
/// before we stop escalating. Claude Code exits on SIGTERM after running its
/// SessionEnd hooks, which is what leaves a clean transcript behind.
const SLEEP_GRACE: Duration = Duration::from_secs(4);

/// A woken claude that dies inside this window is treated as a failed resume:
/// the agent falls back to asleep (error still on screen) instead of taking
/// its own tab down.
const WAKE_GRACE: Duration = Duration::from_secs(5);

/// How often to look for the agent's session row, and for how long after a
/// spawn to keep looking. OMP writes it at startup; a handful of cheap stats
/// covers a slow one without ever becoming a poll loop.
const SESSION_PROBE_EVERY: Duration = Duration::from_millis(300);
const SESSION_PROBE_FOR: Duration = Duration::from_secs(20);
/// How often an awake agent is checked for work left running after its turn.
const BACKGROUND_EVERY: Duration = Duration::from_secs(3);
/// How long the screen must sit still before a `/rename` is typed: a prompt
/// still being drawn may not be taking keys yet.
const RETITLE_QUIET: Duration = Duration::from_secs(2);
/// The gap between typing `/rename NAME` and pressing Enter.
const RETITLE_ENTER_AFTER: Duration = Duration::from_millis(400);
/// Hold off pasting a `<channel …>` wake while someone is actively typing in
/// the prompt, without letting an old stray keypress deafen the agent forever.
const CHANNEL_TYPING_QUIET: Duration = Duration::from_secs(10);
/// How long a hook has to say it handed a lent batch of chat on before the
/// batch goes back in the queue (Antigravity gives a hook 5s).
const CHANNEL_LEND_FOR: Duration = Duration::from_secs(10);
/// The most Ctrl-U presses a stale draft is cleared with.
const DRAFT_CLEAR_MAX: usize = 512;
/// Claude Code repaints at least every second all through a turn (the
/// spinner and its timer run even while a tool is silent). A "working" hook
/// with the screen this still for this long, and a transcript that ends its
/// turn, is a report that outlived the turn: some hook landed after the Stop.
const STALE_WORKING: Duration = Duration::from_secs(15);

/// A variable a Claude Code session sets for the processes it runs, which
/// an agent must not inherit when warren is started from inside one (a `!`
/// command, a Bash tool): with CLAUDE_CODE_CHILD_SESSION set, claude runs as
/// a child session and saves no transcript, so there would be nothing to
/// resume. Settings someone sets on purpose (CLAUDE_CONFIG_DIR,
/// CLAUDE_CODE_FORCE_SESSION_PERSISTENCE, ...) are left alone.
pub fn inherited_session_var(key: &str) -> bool {
    if matches!(key, "CLAUDECODE" | "CLAUDE_PID" | "CLAUDE_EFFORT") {
        return true;
    }
    let Some(rest) = key.strip_prefix("CLAUDE_CODE_") else {
        return false;
    };
    rest != "FORCE_SESSION_PERSISTENCE"
        && (rest.contains("SESSION")
            || rest.starts_with("MESSAGING_")
            || rest.starts_with("BRIDGE_")
            || matches!(rest, "ENTRYPOINT" | "EXECPATH" | "SSE_PORT"))
}

static DAEMON_STARTED: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
});

/// A duration, or the environment's override of it in ms (tests).
fn tunable(var: &str, default: Duration) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(default)
}

/// CHANNEL_TYPING_QUIET, or WARREN_CHANNEL_TYPING_MS (tests).
fn typing_quiet() -> Duration {
    tunable("WARREN_CHANNEL_TYPING_MS", CHANNEL_TYPING_QUIET)
}

/// CHANNEL_LEND_FOR, or WARREN_CHANNEL_LEND_MS (tests).
fn lend_for() -> Duration {
    tunable("WARREN_CHANNEL_LEND_MS", CHANNEL_LEND_FOR)
}

/// How long a daemon whose agent ended unasked waits for a SIGTERM of its
/// own before it treats the agent as over. A machine going down signals
/// every process at once; this only has to outlast the spread between them.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// SHUTDOWN_GRACE, or WARREN_SHUTDOWN_GRACE_MS (tests).
fn shutdown_grace() -> Duration {
    tunable("WARREN_SHUTDOWN_GRACE_MS", SHUTDOWN_GRACE)
}

/// STALE_WORKING, or WARREN_STALE_WORKING_MS (tests).
fn stale_working() -> Duration {
    std::env::var("WARREN_STALE_WORKING_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(STALE_WORKING)
}

/// Keystrokes buffered for a sleeping agent (typing at one wakes it, and the
/// bytes land in the resumed prompt). Bounded: a stuck wake must not grow a
/// queue forever.
const ASLEEP_INPUT_CAP: usize = 16 * 1024;
/// Pushed `<channel …>` messages buffered while an Antigravity agent is busy
/// or has a draft in its prompt.
const CHANNEL_QUEUE_CAP: usize = 128;

pub struct DaemonArgs {
    pub name: String,
    pub slot: u8,
    pub color: u8,
    /// Which harness this agent runs: claude or omp.
    pub kind: Kind,
    pub mode: String,
    pub dir: String,
    pub sid: Option<String>,
    /// `--system-prompt` for claude (replaces the default).
    pub sys: Option<String>,
    /// Raw extra args appended to the claude command line.
    pub extra: Option<String>,
    /// Come up asleep: a tab with no process, waiting to be woken on the
    /// conversation it names. What `warren restore` brings back after the
    /// machine that was running it stopped.
    pub asleep: bool,
    /// The name someone typed for this agent, as they typed it — `name` is
    /// that made safe for a socket path, or a title warren came up with.
    pub title: Option<String>,
    /// Give the agent Matrix chat (see `crate::matrix`).
    pub matrix: bool,
}

impl DaemonArgs {
    pub fn parse(rest: &[String]) -> Result<Self> {
        let sys = rest
            .iter()
            .find_map(|a| a.strip_prefix("--sys="))
            .map(String::from);
        let extra = rest
            .iter()
            .find_map(|a| a.strip_prefix("--extra="))
            .map(String::from);
        let kind = match rest.iter().find_map(|a| a.strip_prefix("--kind=")) {
            Some(k) => Kind::parse(k).with_context(|| format!("unknown agent kind '{k}'"))?,
            None => Kind::default(),
        };
        let asleep = rest.iter().any(|a| a == "--asleep");
        let matrix = rest.iter().any(|a| a == "--matrix");
        let title = rest
            .iter()
            .find_map(|a| a.strip_prefix("--title="))
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let pos: Vec<&String> = rest.iter().filter(|a| !a.starts_with("--")).collect();
        if pos.len() < 5 {
            bail!(
                "usage: warren __daemon NAME SLOT COLOR MODE DIR [SESSION-ID] [--kind=…] [--sys=…] [--extra=…]"
            );
        }
        Ok(DaemonArgs {
            name: pos[0].clone(),
            slot: pos[1].parse().context("slot")?,
            color: pos[2].parse().context("color")?,
            kind,
            mode: pos[3].clone(),
            dir: pos[4].clone(),
            sid: pos.get(5).map(|s| s.to_string()),
            sys,
            extra,
            asleep,
            title,
            matrix,
        })
    }
}

/// Everything needed to start claude — kept for the life of the daemon so a
/// wake can spawn the identical agent a second time (same cwd, system prompt,
/// extra args and env), differing only in `--resume <session-id>`.
struct Spawn {
    kind: Kind,
    dir: String,
    sys: Option<String>,
    extra: Option<String>,
    /// A name to start the session under, for the first run only: it is
    /// written into the conversation, so a wake resumes into it — and a
    /// later `/rename` is not undone by the next one.
    title: Option<String>,
    /// WARREN_AGENT_CMD (tests and tooling): used verbatim for every spawn,
    /// with no hooks wiring and no resume rewriting.
    custom: Option<String>,
    /// Chat: the agent's own matrix channel, wired in on every start.
    matrix: bool,
    shell: String,
    env: HashMap<String, String>,
}

impl Spawn {
    /// The shell command line for one run of the agent; `Kind` owns what
    /// differs between harnesses.
    fn command(&self, mode: &str, sid: Option<&str>) -> Result<String> {
        if let Some(custom) = &self.custom {
            return Ok(custom.clone());
        }
        let name = self
            .env
            .get("WARREN_AGENT")
            .map(String::as_str)
            .unwrap_or_default();
        let mut cmd = self.kind.base_command(mode, sid);
        if let Some(flag) = self.sys.as_deref().and_then(|s| self.kind.sys_flag(s)) {
            cmd.push(' ');
            cmd.push_str(&flag);
        }
        if let Some(flag) = self.title.as_deref().and_then(|t| self.kind.name_flag(t)) {
            cmd.push(' ');
            cmd.push_str(&flag);
        }
        if let Some(extra) = &self.extra {
            // User-authored args, passed through verbatim.
            cmd.push_str(&format!(" {extra}"));
        }
        if self.matrix {
            // A start that cannot have the chat it was promised fails out
            // loud, rather than come up quietly deaf.
            let flags = crate::matrix::launch_flags(self.kind, name, &self.dir)
                .context("setting up chat (`:set matrix off` starts it without)")?;
            if !flags.is_empty() {
                cmd.push(' ');
                cmd.push_str(&flags);
            }
        } else if matches!(self.kind, Kind::Agy | Kind::Codex) && !name.is_empty() {
            let _ = crate::matrix::set_bridged(name, false);
        }
        // Re-passed on every spawn: a resumed session does NOT inherit the
        // --settings of the run that created it, so the lifecycle hooks (and
        // with them the sidebar states and the session id) must be rewired.
        if let Some(hooks) = self.kind.hooks_flag(self.extra.as_deref())? {
            cmd.push(' ');
            cmd.push_str(&hooks);
        }
        Ok(cmd)
    }

    /// Spawn claude on a fresh pty of the given size.
    fn pty(&self, mode: &str, sid: Option<&str>, cols: u16, rows: u16) -> Result<tty::Pty> {
        // The directory can go away between making an agent and starting it,
        // or while it sleeps. A new conversation can have it back, empty. One
        // being picked up again cannot: both harnesses file a conversation
        // under the directory it ran in, so a resume in a fresh, empty one
        // finds nothing — and the usual reason it is gone is that it was
        // renamed, which only someone who knows the new name can fix. (Not
        // starting at all matters either way: the pty spawn ignores a
        // directory it cannot enter, and the agent would run in `/`.)
        if !std::path::Path::new(&self.dir).is_dir() {
            if mode != "new" {
                bail!(
                    "{} is gone — if it moved, `warren set <name> --dir=<where it is now>`",
                    self.dir
                );
            }
            std::fs::create_dir_all(&self.dir)
                .with_context(|| format!("agent directory {}", self.dir))?;
        }
        let cmd = self.command(mode, sid)?;
        // The machine's variables first, so warren's own (TERM, WARREN_*)
        // win over them.
        let mut env = machine_env()?;
        env.extend(self.env.clone());
        let window_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: 8,
            cell_height: 16,
        };
        let options = Options {
            shell: Some(Shell::new(self.shell.clone(), vec!["-c".into(), cmd])),
            working_directory: Some(self.dir.clone().into()),
            drain_on_exit: false,
            env,
        };
        tty::new(&options, window_size, 0).context("spawning agent pty")
    }
}

/// `~/.warren/env.json`, `{"NAME": "value", ...}`: what every agent on this
/// machine starts with, whatever its harness. Read at each start, so a change
/// reaches an agent the next time it wakes. A file that does not say what it
/// means stops the start, out loud, rather than start the agent without it.
fn machine_env() -> Result<HashMap<String, String>> {
    let path = crate::paths::agent_env_json();
    let body = match std::fs::read(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let vars: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&body)
        .with_context(|| format!("{} is not a JSON object of names to values", path.display()))?;
    vars.into_iter()
        .map(|(name, value)| match value {
            serde_json::Value::String(s) => Ok((name, s)),
            serde_json::Value::Number(n) => Ok((name, n.to_string())),
            other => anyhow::bail!("{}: {name} is {other}, not a string", path.display()),
        })
        .collect()
}

struct Daemon {
    term: term::AgentTerm,
    /// None exactly when the agent is asleep (or on its way there): no
    /// process, no fds, no memory — just the frozen screen above.
    pty: Option<tty::Pty>,
    spawn: Spawn,
    power: Power,
    /// The session to `--resume`: seeded by `warren new … resume SID`, then
    /// kept current by every lifecycle hook the agent fires.
    sid: Option<String>,
    /// A newer id claude has reported but not yet written a transcript for.
    unwritten_sid: Option<String>,
    /// The harness was changed while asleep: the next wake starts a new
    /// conversation, not `--continue` (which would pick whichever of the new
    /// harness's conversations here was last, someone else's included).
    start_fresh: bool,
    /// When the current stop signal stops being polite (SIGTERM -> SIGKILL).
    sleep_deadline: Option<Instant>,
    /// When the last wake spawned, to catch a resume that dies on arrival.
    woke_at: Option<Instant>,
    /// Name of the current pty's slave tty ("ttys004"), which is how OMP keys
    /// the row naming the session it is running.
    tty: Option<String>,
    /// Wall clock of the current spawn, to reject a row left by whoever had
    /// this tty before us.
    pty_started: SystemTime,
    /// Next look for that row, while one is still expected.
    probe_at: Option<Instant>,
    /// Work left running after the turn, last we looked, and when to look
    /// again (None while asleep: there is no harness to look under).
    background: Option<String>,
    background_at: Option<Instant>,
    probe_until: Instant,
    /// Whether the current sleep has already escalated past SIGTERM.
    sigkilled: bool,
    /// A wake that arrived while the sleep was still under way: honored the
    /// moment it completes, rather than dropped for coming a second early
    /// (`warren sleep` returns once the sleep has started).
    wake_after_sleep: bool,
    /// Set by Kill while asleep: no child exit will ever end the loop for us.
    quit: Option<i32>,
    /// Kill was asked for: the next child exit ends the agent, whatever else
    /// the daemon might have made of it.
    killed: bool,
    listener: UnixListener,
    poller: Arc<Poller>,
    conns: HashMap<usize, Conn>,
    next_key: usize,
    meta: Meta,
    hook: Option<HookState>,
    last_output: Instant,
    /// Bytes queued for the application (keyboard input, answer-backs).
    /// Survives a sleep: keys typed at a sleeping agent wake it and land in
    /// the resumed prompt.
    pty_in: Vec<u8>,
    pty_wants_write: bool,
    /// Mode state last broadcast, to detect changes.
    sent_alt: bool,
    sent_mouse: MouseProto,
    dirty: bool,
    log: Option<std::fs::File>,
    started: Instant,
    /// The note last written to disk, so an unchanged one is not rewritten
    /// on every turn of the loop.
    noted: Option<crate::record::Record>,
    /// A name given to the row that Claude Code has not heard yet. It is
    /// typed in as `/rename` once the agent sits idle at an empty prompt, so
    /// the session's own title (its terminal title, the resume picker, every
    /// later resume) says the same as the sidebar.
    retitle: Option<String>,
    /// `/rename …` is typed; the Enter goes in a moment later, apart from the
    /// text, so it reads as a keypress rather than part of a paste.
    retitle_enter_at: Option<Instant>,
    /// Someone typed at the agent since its last turn began: the prompt may
    /// hold a draft, and a `/rename` typed over it would mangle both.
    typed_since_turn: bool,
    /// Last printable keypress from a viewer: holds off idle `<channel …>`
    /// pastes mid-sentence without blocking permanently on stray keys.
    last_typed: Option<Instant>,
    /// Pushed `<channel …>` events from `warren __mcp`, waiting either for an
    /// idle Antigravity prompt (woken via bracketed paste) or for a mid-turn
    /// hook (`PreInvocation` / `PostInvocation` / `Stop`) to drain them.
    channel_queue: VecDeque<String>,
    /// Pasted `<channel …>` text is in the prompt; Enter follows a moment later.
    channel_enter_at: Option<Instant>,
    /// Batches a hook took and has not confirmed yet: (id, events, due back).
    channel_lent: Vec<(u64, Vec<String>, Instant)>,
    next_lend: u64,
    /// Matrix `event_id`s already delivered or returned via `fetch_messages`,
    /// bounded so long-lived agents never grow unbounded memory.
    channel_seen: crate::matrix::SeenEvents,
    /// Lines a viewer has typed or pasted into the prompt since its last
    /// turn began, so a stale draft can be cleared whole.
    draft_lines: usize,
}

pub fn run(args: DaemonArgs) -> Result<()> {
    std::sync::LazyLock::force(&DAEMON_STARTED);
    // A dead viewer's socket must never kill us with SIGPIPE.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    // A SIGTERM must end us where we stand: it is how a shutdown keeps an
    // agent's note (see the end of this function), so it may not arrive
    // ignored from whatever started us.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
    // Still one thread: nothing else is reading the environment yet.
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(inherited_session_var) {
            unsafe { std::env::remove_var(&key) };
        }
    }

    let run_dir = crate::paths::ensure_run_dir()?;
    let sock = run_dir.join(format!("{}.sock", args.name));
    let listener = bind_or_replace(&sock).with_context(|| format!("binding {}", sock.display()))?;
    listener.set_nonblocking(true)?;

    let log = std::env::var("WARREN_LOG")
        .ok()
        .map(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
        })
        .and_then(Result::ok);

    let mut env = HashMap::new();
    // TERM must be xterm-ish, NOT screen-*: Claude detects "screen" and falls
    // back to its alternate-screen renderer (no scrollback at all).
    env.insert(
        "TERM".into(),
        std::env::var("DVTM_TERM").unwrap_or_else(|_| "xterm-256color".into()),
    );
    env.insert("COLORTERM".into(), "truecolor".into());
    env.insert("WARREN_AGENT".into(), args.name.clone());
    env.insert("WARREN_SOCK".into(), sock.display().to_string());

    let spawn = Spawn {
        kind: args.kind,
        dir: args.dir.clone(),
        sys: args.sys.clone(),
        extra: args.extra.clone(),
        title: args.title.clone(),
        custom: std::env::var("WARREN_AGENT_CMD")
            .ok()
            .filter(|c| !c.is_empty()),
        matrix: args.matrix,
        shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()),
        env,
    };
    // A `resume` spawn already knows its session id; anything else learns it
    // from the SessionStart hook a moment from now. A `fork` spawn is given
    // one and must NOT keep it: the id it was forked from belongs to the
    // other agent, and claiming it — even for the second before the hook
    // corrects us — would point a sleep at someone else's conversation.
    let sid = args.sid.clone().filter(|_| args.mode == "resume");
    // Restored agents come up asleep: the burrow, the name and the colour,
    // with no harness running in it until someone types.
    let mut pty = match args.asleep {
        true => None,
        false => Some(spawn.pty(&args.mode, args.sid.as_deref(), 80, 24)?),
    };
    let tty = pty.as_mut().map(slave_tty).unwrap_or_default();

    let poller = Arc::new(Poller::new()?);
    unsafe {
        // Registers the pty fd as KEY_PTY and its SIGCHLD pipe as KEY_CHILD.
        if let Some(pty) = pty.as_mut() {
            pty.register(&poller, PollEvent::readable(KEY_PTY), PollMode::Level)?;
        }
        poller.add_with_mode(
            &listener,
            PollEvent::readable(KEY_LISTENER),
            PollMode::Level,
        )?;
    }

    // Harnesses that name their session on the tty are looked up; the others
    // report it themselves (claude, through its hooks).
    let spawn_probe = spawn.kind.learns_session_from_tty() && spawn.custom.is_none();
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut daemon = Daemon {
        term: term::AgentTerm::new(80, 24, scrollback()),
        pty,
        // The first run has gone out carrying the name; every one after it
        // resumes a conversation that already has it.
        spawn: Spawn {
            title: None,
            ..spawn
        },
        power: if args.asleep {
            Power::Asleep
        } else {
            Power::Awake
        },
        sid,
        unwritten_sid: None,
        start_fresh: false,
        sleep_deadline: None,
        woke_at: None,
        tty,
        pty_started: SystemTime::now(),
        probe_at: (spawn_probe && !args.asleep).then(Instant::now),
        background: None,
        background_at: (!args.asleep).then(Instant::now),
        probe_until: Instant::now() + SESSION_PROBE_FOR,
        sigkilled: false,
        wake_after_sleep: false,
        quit: None,
        killed: false,
        listener,
        poller,
        conns: HashMap::new(),
        next_key: KEY_FIRST_CLIENT,
        meta: Meta {
            name: args.name.clone(),
            // A typed name is the row's from the first frame. Where the
            // harness was told it too, its title will say the same and the
            // row keeps following it, so a `/rename` inside still shows;
            // where it could not be told, the name is held against whatever
            // the harness decides to call itself.
            display: args.title.clone().unwrap_or_else(|| args.name.clone()),
            color: args.color,
            pinned: args
                .title
                .as_deref()
                .is_some_and(|t| args.kind.name_flag(t).is_none()),
            slot: args.slot,
            cwd: args.dir,
            created,
        },
        hook: None,
        last_output: Instant::now(),
        pty_in: Vec::new(),
        pty_wants_write: false,
        sent_alt: false,
        sent_mouse: MouseProto::None,
        dirty: false,
        log,
        started: Instant::now(),
        noted: None,
        retitle: None,
        retitle_enter_at: None,
        typed_since_turn: false,
        last_typed: None,
        channel_queue: VecDeque::new(),
        channel_enter_at: None,
        channel_lent: Vec::new(),
        next_lend: 1,
        channel_seen: crate::matrix::SeenEvents::default(),
        draft_lines: 0,
    };

    // Up: anything said on stderr from here on is not a reason it failed to
    // start, and the dashboard reads a non-empty file as exactly that.
    let _ = std::fs::remove_file(crate::paths::spawn_err(&args.name));
    if args.matrix {
        crate::matrix::watch_for_claim(args.name.clone());
    }
    let status = daemon.event_loop()?;
    daemon.logf(&format!("agent exited with status {status}"));

    // Drain any final output, tell viewers, give their queues a moment.
    daemon.read_pty();
    daemon.flush_frame();
    daemon.broadcast(&ToClient::Exited { status });
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && daemon.conns.values().any(|c| c.wants_write()) {
        for conn in daemon.conns.values_mut() {
            conn.flush();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_file(&sock);
    // Not asked to end, and not plainly killed (stopped_by_signal is caught
    // before here): the agent may still have been stopped by its machine
    // going down. Antigravity answers SIGTERM and SIGHUP by exiting 0, which
    // is also how it quits, so the status cannot tell. Our own SIGTERM is
    // what can: a shutdown sends it to every process at once, and it ends
    // this daemon (default action) during the wait, before anything is
    // forgotten. The notes lock keeps a restore from reading the note
    // meanwhile; it is let go however this process ends.
    let _waited = if daemon.killed || daemon.quit.is_some() {
        None
    } else {
        let lock = crate::record::lock();
        daemon.logf("agent ended unasked: waiting in case the machine is going down");
        std::thread::sleep(shutdown_grace());
        lock
    };
    // Ending on purpose is the difference between "this agent is over" and
    // "this machine stopped": only the first leaves nothing behind. A daemon
    // killed with its machine never reaches here, which is exactly what
    // makes the leftover notes mean what they mean.
    crate::record::forget(&args.name);
    crate::matrix::retire(&args.name);
    Ok(())
}

/// Did the agent die of a signal, rather than choose to exit? A process the
/// signal killed outright has no exit code (-1 here); a shell or a claude
/// that catches it exits 128+signal (SIGTERM 143, SIGHUP 129).
fn stopped_by_signal(status: i32) -> bool {
    status < 0 || status > 128
}

/// Bind the agent socket; replace it only if it's stale (nothing listening).
fn bind_or_replace(sock: &std::path::Path) -> Result<UnixListener> {
    match UnixListener::bind(sock) {
        Ok(l) => Ok(l),
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            if UnixStream::connect(sock).is_ok() {
                bail!("an agent is already running on {}", sock.display());
            }
            std::fs::remove_file(sock)?;
            Ok(UnixListener::bind(sock)?)
        }
        Err(e) => Err(e.into()),
    }
}

impl Daemon {
    fn logf(&mut self, msg: &str) {
        if let Some(f) = &mut self.log {
            let t = self.started.elapsed();
            let _ = writeln!(
                f,
                "[{}] {:>9.3}ms {}",
                self.meta.name,
                t.as_secs_f64() * 1000.0,
                msg
            );
        }
    }

    /// Runs until the agent process exits; returns its exit status.
    fn event_loop(&mut self) -> Result<i32> {
        let mut events = Events::new();
        let mut flush_at: Option<Instant> = None;

        loop {
            // Wake for whichever comes first: the damage timer, or a stop
            // signal that needs escalating.
            let mut timeout = flush_at.map(|at| at.saturating_duration_since(Instant::now()));
            let settle_at = (!self.channel_queue.is_empty() || self.retitle.is_some())
                .then(|| self.last_output + RETITLE_QUIET)
                .filter(|&at| at > Instant::now());
            let typing_at = (!self.channel_queue.is_empty())
                .then(|| self.last_typed.map(|t| t + typing_quiet()))
                .flatten()
                .filter(|&at| at > Instant::now());
            for at in [
                self.sleep_deadline,
                self.probe_at,
                self.background_at,
                self.retitle_enter_at,
                self.channel_enter_at,
                settle_at,
                typing_at,
                self.channel_lent.iter().map(|l| l.2).min(),
            ]
            .into_iter()
            .flatten()
            {
                let until = at.saturating_duration_since(Instant::now());
                timeout = Some(timeout.map_or(until, |t: Duration| t.min(until)));
            }
            events.clear();
            match self.poller.wait(&mut events, timeout) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }

            // Timeout-only wakes are logged when a flush is due (the damage
            // timer firing); event wakes always.
            if self.log.is_some() && (events.iter().next().is_some() || self.dirty) {
                let keys: Vec<String> = events
                    .iter()
                    .map(|e| {
                        format!(
                            "{}{}{}",
                            e.key,
                            if e.readable { "r" } else { "" },
                            if e.writable { "w" } else { "" }
                        )
                    })
                    .collect();
                let msg = format!(
                    "wake: [{}] dirty={} flush_at={:?}",
                    keys.join(","),
                    self.dirty,
                    flush_at.map(|a| a.saturating_duration_since(Instant::now()))
                );
                self.logf(&msg);
            }

            let mut exited: Option<i32> = None;
            for ev in events.iter() {
                match ev.key {
                    KEY_PTY => {
                        if ev.readable {
                            self.read_pty();
                        }
                        if ev.writable {
                            self.write_pty();
                        }
                    }
                    KEY_CHILD => {
                        let mut child_exit: Option<i32> = None;
                        if let Some(pty) = self.pty.as_mut() {
                            while let Some(ChildEvent::Exited(status)) = pty.next_child_event() {
                                child_exit = Some(status.and_then(|s| s.code()).unwrap_or(-1));
                            }
                        }
                        // A sleep's child exit is the sleep completing, not
                        // the agent ending; only a real one ends the loop.
                        if let Some(status) = child_exit {
                            exited = self.on_child_exit(status);
                        }
                    }
                    KEY_LISTENER => self.accept_clients(),
                    key => {
                        if ev.readable {
                            self.read_client(key);
                        }
                        if ev.writable {
                            if let Some(conn) = self.conns.get_mut(&key) {
                                conn.flush();
                            }
                        }
                    }
                }
            }

            self.drain_term_events();
            self.reclaim_lent();
            self.deliver_retitle();
            self.deliver_channel();
            self.write_pty();
            self.update_pty_interest()?;
            self.escalate_sleep();
            self.poll_session();
            self.poll_background();
            self.remember();

            // Damage coalescing: first dirtying event arms the timer; the
            // frame goes out when it expires.
            let pending = self.dirty || self.conns.values().any(|c| c.scroll_dirty);
            match (pending, flush_at) {
                (true, None) => flush_at = Some(Instant::now() + FLUSH_INTERVAL),
                (true, Some(at)) if Instant::now() >= at => {
                    self.flush_frame();
                    self.flush_scrolled();
                    flush_at = None;
                }
                (false, Some(_)) => flush_at = None,
                _ => {}
            }

            // Reap + reflect write interest LAST, after anything above may
            // have queued outbound bytes. A frame bigger than the socket
            // buffer (8KiB on macOS) leaves a tail in the conn queue; if the
            // poller isn't watching writability when we go to sleep, that
            // tail waits for the next unrelated event — the dashboard renders
            // one redraw behind, "unstuck" by each keypress.
            self.reap_dead_conns();

            // `x` / `warren kill` on a SLEEPING agent has no child to reap,
            // so the request itself ends the daemon.
            if let Some(status) = exited.or(self.quit) {
                return Ok(status);
            }
        }
    }

    /// Route a child exit: a sleep completing, a resume that died on arrival,
    /// or the agent genuinely ending (the only case that stops the daemon).
    fn on_child_exit(&mut self, status: i32) -> Option<i32> {
        self.read_pty(); // last words, before the pty goes away
        let woke_recently = self
            .woke_at
            .map(|t| t.elapsed() < WAKE_GRACE)
            .unwrap_or(false);
        match self.power {
            // Closing the agent means closing it — never mistake a kill for a
            // sleep, or for a resume that failed.
            _ if self.killed => Some(status),
            Power::Sleeping => {
                self.logf(&format!("slept: child exited with status {status}"));
                self.finish_sleep();
                if std::mem::take(&mut self.wake_after_sleep) {
                    self.wake();
                }
                None
            }
            // A resume claude refuses (session id gone, claude off PATH)
            // must not take the tab down with it — the whole point of sleep
            // is that the agent outlives its process. Stay asleep, with
            // claude's own error frozen on screen to explain why. The cost is
            // that quitting an agent by hand within seconds of waking it
            // leaves the tab behind too; `x` closes it.
            _ if woke_recently => {
                self.logf(&format!("wake failed: child exited with status {status}"));
                self.finish_sleep();
                None
            }
            // Stopped from outside, not ended: a machine shutting down sends
            // every process SIGTERM at once, and claude answers it by exiting
            // cleanly with 128+signal — often before its daemon has taken
            // its own SIGTERM. Ending here would forget the note, and with
            // it the agent, which is exactly what a restart must not cost.
            // `/exit` exits 0; a kill we were asked for is caught above.
            _ if stopped_by_signal(status) => {
                self.logf(&format!(
                    "stopped from outside: child exited with status {status}"
                ));
                self.finish_sleep();
                None
            }
            _ => Some(status),
        }
    }

    fn read_pty(&mut self) {
        // Whether this wake began a turn, and how much history it pushed up:
        // decided inside the loop, acted on once the pty borrow is done.
        let mut began_turn = false;
        let mut grew = 0usize;
        let Some(pty) = self.pty.as_mut() else { return };
        let mut buf = [0u8; 65536];
        let mut total = 0;
        let log_total = self.log.is_some();
        let mut preview = String::new();
        loop {
            match pty.reader().read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if log_total && preview.len() < 160 {
                        preview.push_str(&escape_bytes(&buf[..n.min(160)]));
                    }
                    // Output after a quiet spell is a turn beginning.
                    began_turn |=
                        (self.last_output.elapsed().as_millis() as u64) >= proto::BUSY_QUIET_MS;
                    let history_was = self.term.history_len();
                    self.term.advance(&buf[..n]);
                    grew += self.term.history_len().saturating_sub(history_was);
                    self.last_output = Instant::now();
                    self.dirty = true;
                    total += n;
                    // Bound one loop iteration so client traffic stays live
                    // under a firehose of output.
                    if total >= 1 << 20 {
                        break;
                    }
                }
                // A dead pty master reads 0 on macOS and EIO on Linux; both
                // just mean "no more output" — SIGCHLD owns exit detection.
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        // There is no scrolling while it works, so a turn beginning takes
        // every viewer back to the live screen. Short of that, a viewer
        // already reading history keeps the lines it is on while the ones
        // above it pile up.
        if began_turn {
            self.unscroll_all();
        } else if grew > 0 {
            self.pin_scrolled(grew);
        }
        // First paint after a resume: the agent is properly back. `woke_at`
        // stays set — it's the grace window, and a claude that prints
        // "Failed to resume the conversation" and quits has painted too.
        if total > 0 && self.power == Power::Waking {
            self.power = Power::Awake;
            let update = ToClient::StateChanged(self.state());
            self.broadcast(&update);
        }
        if log_total {
            let msg = format!("read_pty: {total} bytes  «{preview}»");
            self.logf(&msg);
        }
    }

    fn write_pty(&mut self) {
        // Asleep: hold the keystrokes. They go in the moment claude is back.
        if self.pty.is_none() || self.pty_in.is_empty() {
            return;
        }
        if self.log.is_some() {
            let msg = format!(
                "write_pty: {} bytes  «{}»",
                self.pty_in.len(),
                escape_bytes(&self.pty_in[..self.pty_in.len().min(160)])
            );
            self.logf(&msg);
        }
        let pty = self.pty.as_mut().unwrap();
        while !self.pty_in.is_empty() {
            match pty.writer().write(&self.pty_in) {
                Ok(0) => break,
                Ok(n) => {
                    self.pty_in.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.pty_in.clear();
                    break;
                }
            }
        }
    }

    /// Re-register the pty for writability only while input is queued.
    fn update_pty_interest(&mut self) -> Result<()> {
        let want = !self.pty_in.is_empty();
        let Some(pty) = self.pty.as_mut() else {
            self.pty_wants_write = false; // nothing registered while asleep
            return Ok(());
        };
        if want != self.pty_wants_write {
            let ev = PollEvent::new(KEY_PTY, true, want);
            pty.reregister(&self.poller, ev, PollMode::Level)?;
            self.pty_wants_write = want;
        }
        Ok(())
    }

    /// Look for the session row this agent's harness leaves on its tty, while
    /// one is still plausibly coming.
    fn poll_session(&mut self) {
        let Some(at) = self.probe_at else { return };
        if Instant::now() < at {
            return;
        }
        self.probe_session();
        self.probe_at = (self.sid.is_none() && Instant::now() < self.probe_until)
            .then(|| Instant::now() + SESSION_PROBE_EVERY);
    }

    /// Read that row now. OMP writes `<cwd>\n<session file>\n…` keyed by the
    /// tty it is talking to, and the daemon owns that pty — so this is the
    /// agent's own session, even with several agents in one directory.
    /// Whatever it yields goes in `sid`, exactly where claude's hooks put
    /// theirs, and means the same thing: what a wake will `--resume`.
    fn probe_session(&mut self) {
        let Some(tty) = self.tty.clone() else { return };
        let cwd = self.meta.cwd.clone();
        let Some(session) = self.spawn.kind.live_session(&tty, &cwd, self.pty_started) else {
            return;
        };
        if self.sid.as_deref() == Some(session.as_str()) {
            return;
        }
        self.logf(&format!("session: {session}"));
        self.sid = Some(session);
        let update = ToClient::StateChanged(self.state());
        self.broadcast(&update);
    }

    // ------------------------------------------------------------ sleep/wake

    /// Stop claude, keep the agent. SIGTERM the whole process group: claude
    /// spawns tool children and MCP servers, and reclaiming *their* memory is
    /// the point. Claude Code exits on SIGTERM after running its SessionEnd
    /// hooks, which is what leaves a transcript `--resume` is happy with.
    ///
    /// The daemon does not second-guess the caller about whether the agent is
    /// busy — viewers own that policy (the dashboard refuses mid-turn).
    fn start_sleep(&mut self) {
        if self.power.is_down() {
            // Sleep, wake, sleep again before the first one finished: the
            // last word is sleep.
            self.wake_after_sleep = false;
            return;
        }
        // Last chance to notice the agent moved itself to another session.
        self.probe_session();
        let Some(pty) = self.pty.as_ref() else { return };
        let pid = pty.child().id() as i32;
        unsafe { libc::kill(-pid, libc::SIGTERM) };
        self.logf(&format!("sleep: SIGTERM to process group {pid}"));
        self.power = Power::Sleeping;
        self.sigkilled = false;
        self.sleep_deadline = Some(Instant::now() + SLEEP_GRACE);
        let update = ToClient::StateChanged(self.state());
        self.broadcast(&update);
    }

    /// A claude that won't take SIGTERM gets one SIGKILL, then we stop
    /// signalling: escalating forever is how a daemon spins.
    fn escalate_sleep(&mut self) {
        let Some(deadline) = self.sleep_deadline else {
            return;
        };
        if Instant::now() < deadline || self.power != Power::Sleeping {
            return;
        }
        match (self.pty.as_ref(), self.sigkilled) {
            (Some(pty), false) => {
                let pid = pty.child().id() as i32;
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                self.logf(&format!("sleep: SIGTERM ignored, SIGKILL to group {pid}"));
                self.sigkilled = true;
                self.sleep_deadline = Some(Instant::now() + SLEEP_GRACE);
            }
            _ => {
                self.logf("sleep: process survived SIGKILL — giving up on escalation");
                self.sleep_deadline = None;
            }
        }
    }

    /// The child is gone: drop the pty (closing its fds and unregistering its
    /// SIGCHLD pipe) and settle into asleep with the last frame frozen.
    fn finish_sleep(&mut self) {
        if let Some(mut pty) = self.pty.take() {
            let _ = pty.deregister(&self.poller);
            drop(pty); // reaps; the child is already dead, so this is instant
        }
        self.pty_wants_write = false;
        self.sleep_deadline = None;
        self.woke_at = None;
        self.sigkilled = false;
        self.retitle_enter_at = None;
        self.channel_enter_at = None;
        self.typed_since_turn = !self.pty_in.is_empty();
        self.last_typed = None;
        self.draft_lines = 0;
        self.hook = None; // no process, no lifecycle state
        self.power = Power::Asleep;
        self.flush_frame(); // the frozen screen is the agent's last word
        let update = ToClient::StateChanged(self.state());
        self.broadcast(&update);
    }

    /// Respawn claude on the same conversation, in a fresh pty at the current
    /// size. Failing here leaves the agent asleep and the tab alive.
    fn wake(&mut self) {
        if self.pty.is_some() || self.power != Power::Asleep {
            return;
        }
        self.background_at = Some(Instant::now());
        // With an id we resume exactly this conversation; without one (only
        // reachable via WARREN_AGENT_CMD or a hookless agent) `--continue`
        // is the best available guess.
        let (mode, sid) = match self.sid.clone() {
            None if self.start_fresh => ("new", None),
            // OMP names its session file as it starts but writes it only at
            // the first message, so an agent slept before anyone spoke to it
            // has nothing to resume — and nothing to lose by starting over.
            // `--resume` on it would just fail. The tty row names the new one.
            Some(sid)
                if self.spawn.kind.learns_session_from_tty()
                    && sid.starts_with('/')
                    && !std::path::Path::new(&sid).exists() =>
            {
                ("new", None)
            }
            Some(sid) => ("resume", Some(sid)),
            None => ("continue", None),
        };
        if mode == "new" {
            // Forget the file that was never written, so the probe goes on
            // looking until the new run's row turns up.
            self.sid = None;
        }
        let (cols, rows) = (self.term.cols, self.term.rows);
        let mut pty = match self.spawn.pty(mode, sid.as_deref(), cols, rows) {
            Ok(pty) => pty,
            Err(e) => {
                self.logf(&format!("wake failed to spawn: {e:#}"));
                // Said where whoever typed at it is looking: a keystroke that
                // wakes nothing, with no reason given, reads as a hang.
                let said = format!("\r\n\x1b[1mwarren: could not wake — {e:#}\x1b[0m\r\n");
                self.term.advance(said.as_bytes());
                self.dirty = true;
                self.flush_frame();
                return;
            }
        };
        let ev = PollEvent::readable(KEY_PTY);
        if let Err(e) = unsafe { pty.register(&self.poller, ev, PollMode::Level) } {
            self.logf(&format!("wake failed to register pty: {e}"));
            return; // pty drops here: SIGHUP + reap, still asleep
        }
        self.logf(&format!(
            "wake: {mode} {}",
            sid.as_deref().unwrap_or("(no session id)")
        ));
        self.start_fresh = false;
        self.tty = slave_tty(&mut pty);
        self.pty = Some(pty);
        self.pty_wants_write = false;
        self.power = Power::Waking;
        self.woke_at = Some(Instant::now());
        // A new pty means a new tty, so the session row has to be found again.
        self.pty_started = SystemTime::now();
        if self.spawn.kind.learns_session_from_tty() && self.spawn.custom.is_none() {
            self.probe_at = Some(Instant::now());
            self.probe_until = Instant::now() + SESSION_PROBE_FOR;
        }
        // Claude repaints from scratch; start it on a clean screen so no
        // frozen cells from the old process survive underneath.
        self.term = term::AgentTerm::new(cols, rows, scrollback());
        self.sent_alt = false;
        self.sent_mouse = MouseProto::None;
        let snapshot = self.snapshot();
        self.broadcast(&snapshot);
        self.term.term.reset_damage();
        self.dirty = false;
    }

    fn accept_clients(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let key = self.next_key;
                    self.next_key += 1;
                    unsafe {
                        if self
                            .poller
                            .add_with_mode(&stream, PollEvent::readable(key), PollMode::Level)
                            .is_err()
                        {
                            continue;
                        }
                    }
                    self.conns.insert(key, Conn::new(stream));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn read_client(&mut self, key: usize) {
        let Some(conn) = self.conns.get_mut(&key) else {
            return;
        };
        // On EOF, still process what's buffered first: one-shot peers
        // (hooks, Query scripts) write their frame and close immediately.
        let eof = !conn.fill();
        loop {
            let msg = match self.conns.get_mut(&key).unwrap().decoder.next::<ToDaemon>() {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(_) => {
                    self.conns.get_mut(&key).unwrap().dead = true;
                    break;
                }
            };
            self.handle_msg(key, msg);
        }
        if eof {
            if let Some(conn) = self.conns.get_mut(&key) {
                conn.dead = true;
            }
        }
    }

    fn handle_msg(&mut self, key: usize, msg: ToDaemon) {
        match msg {
            ToDaemon::Attach { cols, rows } => {
                // Settle pending damage for current viewers, then hand the
                // newcomer an authoritative snapshot and reset the damage
                // state so the next output flushes as a partial frame.
                self.flush_frame();
                self.resize_to(cols, rows);
                let snapshot = self.snapshot();
                self.term.term.reset_damage();
                self.dirty = false;
                let conn = self.conns.get_mut(&key).unwrap();
                conn.attached = true;
                send_to(conn, &snapshot);
            }
            ToDaemon::Input(b64) => {
                if let Ok(bytes) = proto::b64_decode(&b64) {
                    // While asleep these queue up for the resumed claude; the
                    // cap keeps a wake that never lands from growing a heap.
                    if self.pty.is_some() || self.pty_in.len() + bytes.len() <= ASLEEP_INPUT_CAP {
                        self.pty_in.extend_from_slice(&bytes);
                        self.typed_since_turn = true;
                        // A draft is whatever a viewer typed or pasted since
                        // the turn began: printable keys, a paste, a newline
                        // put in with ctrl+j or alt+enter. Only the turn
                        // starting ends it — Enter may be `\`+Enter (a
                        // newline), ctrl+c does not clear Antigravity's
                        // prompt, and ctrl+u clears one line of it.
                        let paste = bytes.starts_with(b"\x1b[200~");
                        let newline = matches!(&bytes[..], b"\n" | b"\x1b\r" | b"\x1b\n");
                        let printable = !bytes.starts_with(b"\x1b")
                            && bytes.iter().any(|&b| b >= 0x20 || b == b'\t');
                        if paste || newline || printable {
                            self.last_typed = Some(Instant::now());
                            self.draft_lines +=
                                bytes.iter().filter(|&&b| b == b'\n' || b == b'\r').count();
                        }
                    }
                }
                self.unscroll(key);
            }
            ToDaemon::Resize { cols, rows } => self.resize_to(cols, rows),
            ToDaemon::Mouse {
                kind,
                col,
                row,
                mods,
            } => {
                // No process to click on: a stray event must not queue up
                // and land in the resumed prompt. The wheel still works,
                // because scrolling what the agent left behind asks nothing
                // of the process that left it.
                if self.pty.is_some() {
                    if let Some(bytes) = self.encode_mouse(kind, col, row, mods) {
                        self.pty_in.extend_from_slice(&bytes);
                        return;
                    }
                } else if self.term.mouse_proto() != MouseProto::None {
                    return;
                }
                // Nothing subscribed to the mouse, so the wheel is warren's:
                // scroll this viewer through the agent's own scrollback, the
                // way the terminal underneath would have.
                let lines = match kind {
                    MouseKind::WheelUp => 3,
                    MouseKind::WheelDown => -3,
                    _ => return,
                };
                self.scroll_conn(key, lines);
            }
            ToDaemon::SetMeta {
                name,
                color,
                pinned,
                slot,
                retitle,
            } => {
                if let Some(n) = name {
                    // Claude Code, Antigravity and Codex can be told; OMP
                    // has no `/rename`, and the pinned row is all it gets.
                    if retitle && self.spawn.kind.can_retitle() {
                        self.retitle = Some(n.clone());
                    }
                    self.meta.display = n;
                }
                if let Some(c) = color {
                    self.meta.color = c;
                }
                if let Some(p) = pinned {
                    self.meta.pinned = p;
                }
                if let Some(s) = slot {
                    self.meta.slot = s;
                }
                let update = ToClient::MetaChanged(self.meta.clone());
                self.broadcast(&update);
            }
            ToDaemon::SetLaunch {
                dir,
                extra,
                sys,
                matrix,
                kind,
            } => {
                let given = |v: String| Some(v).filter(|v| !v.trim().is_empty());
                match kind.as_deref().map(|k| (k, Kind::parse(k))) {
                    None => {}
                    Some((k, None)) => self.logf(&format!("harness: '{k}' is not one")),
                    Some((_, Some(k))) if k == self.spawn.kind => {}
                    // The running harness cannot become another one.
                    Some((_, Some(_))) if self.pty.is_some() || self.power != Power::Asleep => {
                        self.logf("harness: not changed, the agent is not asleep");
                    }
                    Some((_, Some(k))) => {
                        self.logf(&format!(
                            "harness: {} -> {} (a new conversation from the next wake)",
                            self.spawn.kind.as_str(),
                            k.as_str()
                        ));
                        // One harness cannot open another's conversation.
                        // The note keeps the old one until the new harness
                        // names its own: an agent is written down only with
                        // a conversation to come back to.
                        self.spawn.kind = k;
                        self.sid = None;
                        self.unwritten_sid = None;
                        self.channel_seen.clear();
                        self.hook = None;
                        self.start_fresh = true;
                        let update = ToClient::StateChanged(self.state());
                        self.broadcast(&update);
                    }
                }
                if let Some(dir) = dir {
                    self.logf(&format!("launch dir: {dir}"));
                    self.spawn.dir = dir.clone();
                    self.meta.cwd = dir;
                    let update = ToClient::MetaChanged(self.meta.clone());
                    self.broadcast(&update);
                }
                if let Some(extra) = extra {
                    self.spawn.extra = given(extra);
                }
                if let Some(sys) = sys {
                    self.spawn.sys = given(sys);
                }
                if let Some(on) = matrix {
                    self.logf(&format!("chat: {}", if on { "on" } else { "off" }));
                    self.spawn.matrix = on;
                    if on {
                        crate::matrix::watch_for_claim(self.meta.name.clone());
                    }
                }
                // Now, not at the end of the turn: this is the note a restart
                // brings the agent back from, and it is the reason to ask.
                self.remember();
            }
            ToDaemon::HookState(state) => {
                self.hook = Some(state);
                if state == HookState::Working {
                    // Whatever was typed went in with the prompt.
                    self.typed_since_turn = false;
                    self.last_typed = None;
                    self.draft_lines = 0;
                }
                // A turn just ended or began: look now, not in a few seconds.
                if self.background_at.is_some() {
                    self.background_at = Some(Instant::now());
                }
                let update = ToClient::StateChanged(self.state());
                self.broadcast(&update);
            }
            // Every hook event carries the agent's session id, so this is how
            // a `new`/`continue` agent becomes resumable — and how the id
            // stays right if claude ever moves the conversation.
            ToDaemon::Session(sid) => {
                // A harness can name a new session before writing a byte of
                // it. While the new one has no transcript and the current one
                // does, keep the current one: a sleep now would otherwise
                // resume a file that doesn't exist and lose the conversation.
                let unwritten = |id: &str| !crate::procs::has_transcript(self.spawn.kind, id);
                if !sid.is_empty()
                    && self.sid.as_deref() != Some(sid.as_str())
                    && matches!(
                        self.spawn.kind,
                        crate::kind::Kind::Claude
                            | crate::kind::Kind::Agy
                            | crate::kind::Kind::Codex
                    )
                    && unwritten(&sid)
                    && self.sid.as_deref().is_some_and(|cur| !unwritten(cur))
                {
                    if self.unwritten_sid.as_deref() != Some(sid.as_str()) {
                        self.logf(&format!(
                            "session id: {sid} (keeping the current one until it is written)"
                        ));
                        self.unwritten_sid = Some(sid);
                    }
                } else if !sid.is_empty() && self.sid.as_deref() != Some(sid.as_str()) {
                    self.logf(&format!("session id: {sid}"));
                    if self.sid.is_some() {
                        self.channel_seen.clear();
                    }
                    self.sid = Some(sid);
                    let update = ToClient::StateChanged(self.state());
                    self.broadcast(&update);
                }
            }
            ToDaemon::Sleep => self.start_sleep(),
            ToDaemon::Wake if self.power == Power::Sleeping => self.wake_after_sleep = true,
            ToDaemon::Wake => self.wake(),
            ToDaemon::Query => {
                let meta = ToClient::MetaChanged(self.meta.clone());
                let state = ToClient::StateChanged(self.state());
                let conn = self.conns.get_mut(&key).unwrap();
                send_to(conn, &meta);
                send_to(conn, &state);
                conn.close_after_write = true;
                conn.flush();
            }
            ToDaemon::Kill => match self.pty.as_ref() {
                // SIGHUP the agent's process group (it ran setsid, so its pid
                // leads the group); exit follows via SIGCHLD.
                Some(pty) => {
                    let pid = pty.child().id() as i32;
                    self.killed = true;
                    unsafe { libc::kill(-pid, libc::SIGHUP) };
                }
                // Asleep: there is no child whose death could end the loop,
                // so closing the tab has to end the daemon directly.
                None => self.quit = Some(0),
            },
            ToDaemon::ChannelPush(xml) => {
                if !xml.is_empty()
                    && xml.len() <= 256 * 1024
                    && self.channel_queue.len() < CHANNEL_QUEUE_CAP
                {
                    let eid = crate::matrix::channel_event_id(&xml);
                    if eid
                        .as_deref()
                        .is_some_and(|id| self.channel_seen.contains(id))
                    {
                        self.logf("channel push skipped (already seen)");
                    } else if eid.as_deref().is_some_and(|id| {
                        self.channel_queue
                            .iter()
                            .chain(self.channel_lent.iter().flat_map(|(_, b, _)| b.iter()))
                            .any(|queued| {
                                crate::matrix::channel_event_id(queued).as_deref() == Some(id)
                            })
                    }) {
                        self.logf("channel push skipped (already queued)");
                    } else {
                        self.logf(&format!("channel push queued ({} bytes)", xml.len()));
                        self.channel_queue.push_back(xml);
                    }
                }
            }
            ToDaemon::TakeChannel => {
                self.reclaim_lent();
                let batch: Vec<String> = self.channel_queue.drain(..).collect();
                let id = if batch.is_empty() {
                    0
                } else {
                    let id = self.next_lend;
                    self.next_lend += 1;
                    self.logf(&format!("channel lent ({} messages, #{id})", batch.len()));
                    self.channel_lent
                        .push((id, batch.clone(), Instant::now() + lend_for()));
                    id
                };
                let reply = ToClient::ChannelLent { id, batch };
                let conn = self.conns.get_mut(&key).unwrap();
                send_to(conn, &reply);
                conn.close_after_write = true;
                conn.flush();
            }
            ToDaemon::AckChannel(id) => {
                let mut acked = false;
                for (lid, batch, _) in &self.channel_lent {
                    if *lid == id {
                        acked = true;
                        for xml in batch {
                            if let Some(eid) = crate::matrix::channel_event_id(xml) {
                                self.channel_seen.insert(eid);
                            }
                        }
                    }
                }
                self.channel_lent.retain(|l| l.0 != id);
                if acked {
                    self.logf(&format!("channel #{id} delivered"));
                }
            }
            ToDaemon::DrainChannel => {
                let batch: Vec<String> = self.channel_queue.drain(..).collect();
                if !batch.is_empty() {
                    for xml in &batch {
                        if let Some(eid) = crate::matrix::channel_event_id(xml) {
                            self.channel_seen.insert(eid);
                        }
                    }
                    self.logf(&format!("channel drained ({} messages)", batch.len()));
                }
                let reply = ToClient::ChannelBatch(batch);
                let conn = self.conns.get_mut(&key).unwrap();
                send_to(conn, &reply);
                conn.close_after_write = true;
                conn.flush();
            }
            ToDaemon::ChannelSeen(ids) => {
                let mut dropped = 0usize;
                for id in ids {
                    if id.len() <= 512 {
                        self.channel_seen.insert(id);
                    }
                }
                self.channel_queue.retain(|xml| {
                    let seen = crate::matrix::channel_event_id(xml)
                        .is_some_and(|id| self.channel_seen.contains(&id));
                    if seen {
                        dropped += 1;
                    }
                    !seen
                });
                for (_, batch, _) in &mut self.channel_lent {
                    batch.retain(|xml| {
                        let seen = crate::matrix::channel_event_id(xml)
                            .is_some_and(|id| self.channel_seen.contains(&id));
                        if seen {
                            dropped += 1;
                        }
                        !seen
                    });
                }
                self.channel_lent.retain(|(_, batch, _)| !batch.is_empty());
                if dropped > 0 {
                    self.logf(&format!(
                        "channel seen: dropped {dropped} queued message(s) already returned by fetch_messages"
                    ));
                }
                if let Some(conn) = self.conns.get_mut(&key) {
                    conn.dead = true;
                }
            }
        }
    }

    /// Is a turn in flight? Hook state when the harness reports one, and
    /// otherwise the same "output lately" heuristic the sidebar draws its
    /// badge from — they have to agree about what working means.
    fn busy(&self) -> bool {
        if self.power != Power::Awake {
            return false; // nothing is running; its last screen is all there is
        }
        match self.hook {
            Some(HookState::Working) => true,
            Some(HookState::Waiting) => false,
            _ => (self.last_output.elapsed().as_millis() as u64) < proto::BUSY_QUIET_MS,
        }
    }

    /// Move one viewer through the scrollback and hand it the view it asked
    /// for. Everyone else's view is untouched.
    fn scroll_conn(&mut self, key: usize, lines: i32) {
        // Not while it works: mid-turn a harness repaints a live region, so
        // what went past the top is not in the scrollback yet — there would
        // be nothing up there to find, and the turn's own repaints would
        // drag the view back down anyway.
        if self.busy() {
            return;
        }
        let max = self.term.history_len() as i32;
        let (attached, offset) = match self.conns.get(&key) {
            Some(conn) => (conn.attached, conn.offset),
            None => return,
        };
        if !attached {
            return;
        }
        let next = (offset as i32 + lines).clamp(0, max) as usize;
        if next == offset {
            return;
        }
        if let Some(conn) = self.conns.get_mut(&key) {
            conn.offset = next;
            conn.scroll_dirty = true;
        }
    }

    /// One frame for each viewer whose offset moved, at most once per flush
    /// interval — the same coalescing output gets, for the same reason.
    fn flush_scrolled(&mut self) {
        let moved: Vec<usize> = self
            .conns
            .iter()
            .filter(|(_, c)| c.scroll_dirty && c.attached)
            .map(|(k, _)| *k)
            .collect();
        for key in moved {
            let Some(offset) = self.conns.get(&key).map(|c| c.offset) else {
                continue;
            };
            let frame = self.snapshot_at(offset);
            let Ok(encoded) = proto::encode_frame(&frame) else {
                continue;
            };
            if let Some(conn) = self.conns.get_mut(&key) {
                conn.scroll_dirty = false;
                conn.send(&encoded);
            }
        }
        // A viewer that stopped being attached keeps no debt.
        for conn in self.conns.values_mut() {
            conn.scroll_dirty = false;
        }
    }

    /// Put one viewer back on the live screen, if it had wandered off it.
    fn unscroll(&mut self, key: usize) {
        if self.conns.get(&key).map(|c| c.offset) == Some(0) {
            return;
        }
        let frame = self.snapshot_at(0);
        let Ok(encoded) = proto::encode_frame(&frame) else {
            return;
        };
        if let Some(conn) = self.conns.get_mut(&key) {
            conn.offset = 0;
            conn.scroll_dirty = false;
            if conn.attached {
                conn.send(&encoded);
            }
        }
    }

    /// Everyone back to the live screen: a turn started, or the geometry
    /// changed under them.
    fn unscroll_all(&mut self) {
        if self.conns.values().all(|c| c.offset == 0) {
            return;
        }
        let frame = self.snapshot_at(0);
        let Ok(encoded) = proto::encode_frame(&frame) else {
            return;
        };
        for conn in self.conns.values_mut() {
            if conn.offset != 0 {
                conn.offset = 0;
                conn.scroll_dirty = false;
                if conn.attached {
                    conn.send(&encoded);
                }
            }
        }
    }

    /// History grew under a viewer that is reading it: hold the lines it is
    /// looking at still, rather than letting them slide up out from under it.
    fn pin_scrolled(&mut self, grown: usize) {
        let max = self.term.history_len();
        for conn in self.conns.values_mut() {
            if conn.offset != 0 {
                conn.offset = (conn.offset + grown).min(max);
            }
        }
    }

    /// This agent, as much of it as can outlive the process. An agent with
    /// no session id is not written down: there would be nothing to come
    /// back to but a name and a colour.
    fn note(&self) -> Option<crate::record::Record> {
        Some(crate::record::Record {
            name: self.meta.name.clone(),
            display: self.meta.display.clone(),
            color: self.meta.color,
            pinned: self.meta.pinned,
            slot: self.meta.slot,
            cwd: self.meta.cwd.clone(),
            kind: self.spawn.kind.as_str().to_string(),
            sys: self.spawn.sys.clone(),
            extra: self.spawn.extra.clone(),
            matrix: self.spawn.matrix,
            session: self.sid.clone()?,
        })
    }

    /// Keep the note current. Checked once a turn rather than hooked into
    /// every place a title or a colour can change, so nothing can quietly
    /// stop being written down by growing a new way to be renamed.
    fn remember(&mut self) {
        let Some(note) = self.note() else { return };
        if self.noted.as_ref() == Some(&note) {
            return;
        }
        crate::record::save(&note);
        self.noted = Some(note);
    }

    /// Every few seconds while awake: is anything still running under the
    /// harness? Viewers hear only when the answer changes.
    fn poll_background(&mut self) {
        let Some(at) = self.background_at else { return };
        if Instant::now() < at {
            return;
        }
        // Only with the transcript's word that the turn is over: a turn
        // waiting on a permission prompt or a question is still too.
        if self.hook == Some(HookState::Working)
            && self.last_output.elapsed() >= stale_working()
            && self
                .sid
                .as_deref()
                .is_some_and(|s| crate::procs::turn_ended(self.spawn.kind, s))
        {
            self.logf("hook: working, but the screen has been still; taking the turn as over");
            self.hook = Some(HookState::Waiting);
            let update = ToClient::StateChanged(self.state());
            self.broadcast(&update);
        }
        // Waking counts: a woken agent is Waking until it first paints, and
        // giving up then would leave it unwatched for good.
        let now = match self.power {
            Power::Awake | Power::Waking if self.pty.is_some() => {
                self.background_at = Some(Instant::now() + BACKGROUND_EVERY);
                crate::procs::background_work(std::process::id() as i32, self.sid.as_deref())
            }
            _ => {
                self.background_at = None;
                None
            }
        };
        if now != self.background {
            self.background = now;
            let update = ToClient::StateChanged(self.state());
            self.broadcast(&update);
        }
    }

    fn state(&self) -> AgentState {
        AgentState {
            hook: self.hook,
            ms_since_output: self.last_output.elapsed().as_millis() as u64,
            power: self.power,
            session: self.sid.clone(),
            resumable: self.sid.is_some() || self.spawn.custom.is_some() || self.start_fresh,
            background: self.background.clone(),
            daemon_started: *DAEMON_STARTED,
            kind: Some(self.spawn.kind.as_str().to_string()),
        }
    }

    fn snapshot(&self) -> ToClient {
        self.snapshot_at(0)
    }

    /// The screen as one viewer sees it: `back` lines up its own scrollback.
    /// A scrolled viewer is shown no cursor, because the cursor is down on
    /// the live screen where that viewer is not looking.
    fn snapshot_at(&self, back: usize) -> ToClient {
        ToClient::Snapshot {
            cols: self.term.cols,
            rows: self.term.rows,
            screen: self.term.snapshot_screen_at(back),
            cursor: self.term.cursor(),
            cursor_visible: back == 0 && self.term.cursor_visible(),
            alt_screen: self.term.alt_screen(),
            mouse: self.term.mouse_proto(),
            meta: self.meta.clone(),
            state: self.state(),
        }
    }

    /// Last-writer-wins resize: reflow the Term, set the pty winsize (kernel
    /// delivers SIGWINCH), and re-snapshot every attached viewer.
    fn resize_to(&mut self, cols: u16, rows: u16) {
        if cols == 0 || rows == 0 || (cols == self.term.cols && rows == self.term.rows) {
            return;
        }
        self.term.resize(cols, rows);
        // Reflow moved every line that was being read, so nobody is where
        // they think they are: back to the live screen for all of them.
        self.unscroll_all();
        // Asleep, the emulator resizes alone: the frozen screen keeps filling
        // the pane, and the size is what the next wake spawns at.
        if let Some(pty) = self.pty.as_mut() {
            pty.on_resize(WindowSize {
                num_lines: rows,
                num_cols: cols,
                cell_width: 8,
                cell_height: 16,
            });
        }
        let snapshot = self.snapshot();
        self.broadcast(&snapshot);
        self.term.term.reset_damage();
        self.dirty = false;
    }

    /// Send coalesced damage to all attached viewers.
    fn flush_frame(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;

        let alt = self.term.alt_screen();
        let mouse = self.term.mouse_proto();
        if alt != self.sent_alt || mouse != self.sent_mouse {
            self.sent_alt = alt;
            self.sent_mouse = mouse;
            let update = ToClient::ModeChanged {
                alt_screen: alt,
                mouse,
            };
            self.broadcast(&update);
        }

        let frame = match self.term.take_damage() {
            Some(lines) => ToClient::Damage {
                lines,
                cursor: self.term.cursor(),
                cursor_visible: self.term.cursor_visible(),
            },
            None => self.snapshot(),
        };
        let encoded = match proto::encode_frame(&frame) {
            Ok(e) => e,
            Err(_) => return,
        };
        if self.log.is_some() {
            let msg = format!("flush_frame: {} bytes", encoded.len());
            self.logf(&msg);
        }
        for conn in self.conns.values_mut() {
            // A viewer reading history is looking at lines this frame says
            // nothing about; it stays as it is until it comes back down.
            if conn.attached && conn.offset == 0 {
                conn.send(&encoded);
            }
        }
    }

    fn broadcast(&mut self, msg: &ToClient) {
        let Ok(encoded) = proto::encode_frame(msg) else {
            return;
        };
        for conn in self.conns.values_mut() {
            if conn.attached {
                conn.send(&encoded);
            }
        }
    }

    /// Handle events the emulator emitted (titles, answer-backs, OSC 52).
    fn drain_term_events(&mut self) {
        let events: Vec<Event> = self.term.proxy.0.borrow_mut().drain(..).collect();
        for event in events {
            match event {
                Event::Title(title) => self.sync_title(&title),
                Event::ResetTitle => {
                    if !self.meta.pinned && self.meta.display != self.meta.name {
                        self.meta.display = self.meta.name.clone();
                        let update = ToClient::MetaChanged(self.meta.clone());
                        self.broadcast(&update);
                    }
                }
                Event::PtyWrite(text) => self.pty_in.extend_from_slice(text.as_bytes()),
                Event::ClipboardStore(_, data) => {
                    let msg = ToClient::Clipboard(proto::b64_encode(data.as_bytes()));
                    self.broadcast(&msg);
                }
                Event::ClipboardLoad(_, formatter) => {
                    // No host clipboard here; answer with empty content.
                    self.pty_in.extend_from_slice(formatter("").as_bytes());
                }
                Event::ColorRequest(index, formatter) => {
                    let rgb = self.term.term.colors()[index].unwrap_or_else(|| {
                        let (r, g, b) = if index < 256 {
                            crate::spans::xterm256_to_rgb(index as u8)
                        } else if index == 257 {
                            (0, 0, 0) // background
                        } else {
                            (229, 229, 229) // foreground-ish
                        };
                        alacritty_terminal::vte::ansi::Rgb { r, g, b }
                    });
                    self.pty_in.extend_from_slice(formatter(rgb).as_bytes());
                }
                Event::TextAreaSizeRequest(formatter) => {
                    let ws = WindowSize {
                        num_lines: self.term.rows,
                        num_cols: self.term.cols,
                        cell_width: 8,
                        cell_height: 16,
                    };
                    self.pty_in.extend_from_slice(formatter(ws).as_bytes());
                }
                _ => {}
            }
        }
    }

    /// Type a pending `/rename` into Claude Code, when that cannot land in
    /// the middle of anything: awake, idle by the hooks' word, the screen
    /// settled, and nothing typed since the last prompt went in.
    fn deliver_retitle(&mut self) {
        if let Some(at) = self.retitle_enter_at {
            if Instant::now() >= at {
                self.retitle_enter_at = None;
                if self.pty.is_some() {
                    self.pty_in.push(b'\r');
                    // Our own keys, not a draft of someone's.
                    self.typed_since_turn = false;
                }
            }
            return;
        }
        if self.retitle.is_none()
            || self.channel_enter_at.is_some()
            || self.pty.is_none()
            || self.power != Power::Awake
            || !self.at_idle_prompt()
            || (self.spawn.kind.retitle_needs_session() && self.sid.is_none())
            || self.typed_since_turn
            || self.last_output.elapsed() < RETITLE_QUIET
        {
            return;
        }
        let Some(name) = self.retitle.take() else {
            return;
        };
        let name: String = name.chars().filter(|c| !c.is_control()).collect();
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        self.logf(&format!("retitle: /rename {name}"));
        self.pty_in
            .extend_from_slice(format!("/rename {name}").as_bytes());
        self.retitle_enter_at = Some(Instant::now() + RETITLE_ENTER_AFTER);
    }

    /// Is the harness sitting at its prompt? Its hooks say so; before any
    /// hook has (Codex runs none until the first prompt, even on a resumed
    /// conversation), a prompt taking bracketed paste is the best sign.
    fn at_idle_prompt(&self) -> bool {
        self.hook == Some(HookState::Waiting)
            || (self.hook.is_none() && self.term.bracketed_paste())
    }

    /// Wake an idle Antigravity prompt with queued `<channel …>` pushes from
    /// Matrix or sidecars. Mid-turn (or when someone has typed a draft in the
    /// prompt), the queue stays untouched so `PostInvocation`, `Stop`, or
    /// `PreInvocation` drains it cleanly as injected turn steps instead.
    fn deliver_channel(&mut self) {
        if let Some(at) = self.channel_enter_at {
            if Instant::now() >= at {
                self.channel_enter_at = None;
                if self.pty.is_some() {
                    self.pty_in.push(b'\r');
                    self.typed_since_turn = false;
                    self.last_typed = None;
                    self.draft_lines = 0;
                }
            }
            return;
        }
        let idle_prompt = self.at_idle_prompt();
        if self.channel_queue.is_empty()
            || self.retitle.is_some()
            || self.retitle_enter_at.is_some()
            || self.pty.is_none()
            || self.power != Power::Awake
            || !idle_prompt
            || self
                .last_typed
                .is_some_and(|t| t.elapsed() < typing_quiet())
            || self.last_output.elapsed() < RETITLE_QUIET
        {
            return;
        }
        if self.last_typed.is_some() {
            // A draft left alone this long is a stray, not a message being
            // written: clear it, so the chat goes in on its own instead of
            // glued to it. End, then Ctrl-U line by line (each press clears
            // to the start of a line, or joins it to the one above); spare
            // presses on an empty prompt do nothing. The repaint holds the
            // paste back until the prompt settles.
            let presses = (2 * (self.draft_lines + 1)).min(DRAFT_CLEAR_MAX);
            self.logf(&format!(
                "channel wake: clearing a stale draft ({presses} x ctrl-u)"
            ));
            self.pty_in.extend_from_slice(b"\x1b[F");
            self.pty_in.extend(std::iter::repeat_n(0x15u8, presses));
            self.last_typed = None;
            self.draft_lines = 0;
            self.last_output = Instant::now();
            return;
        }
        let batch: Vec<String> = self.channel_queue.drain(..).collect();
        // Strip raw terminal control bytes (notably ESC) so untrusted chat
        // text can never smuggle escape sequences into the TUI.
        let body: String = batch
            .join("\n\n")
            .chars()
            .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
            .collect();
        if body.trim().is_empty() {
            return;
        }
        for xml in &batch {
            if let Some(eid) = crate::matrix::channel_event_id(xml) {
                self.channel_seen.insert(eid);
            }
        }
        self.logf(&format!("channel wake: pasting {} bytes", body.len()));
        if self.term.bracketed_paste() {
            self.pty_in.extend_from_slice(b"\x1b[200~");
            self.pty_in.extend_from_slice(body.as_bytes());
            self.pty_in.extend_from_slice(b"\x1b[201~");
        } else {
            let flat = body.replace('\n', " ");
            self.pty_in.extend_from_slice(flat.as_bytes());
        }
        // Mark working immediately so a second push arriving during the Enter
        // gap waits in `channel_queue` for `PostInvocation` instead of pasting
        // over this one.
        self.hook = Some(HookState::Working);
        self.channel_enter_at = Some(Instant::now() + RETITLE_ENTER_AFTER);
        let update = ToClient::StateChanged(self.state());
        self.broadcast(&update);
    }

    /// Lent chat a hook never confirmed goes back to the front of the queue,
    /// in the order it came, to be pasted or taken again.
    fn reclaim_lent(&mut self) {
        let now = Instant::now();
        if !self.channel_lent.iter().any(|l| l.2 <= now) {
            return;
        }
        let (due, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.channel_lent)
            .into_iter()
            .partition(|l| l.2 <= now);
        self.channel_lent = kept;
        let mut back: Vec<String> = Vec::new();
        for (id, batch, _) in due {
            self.logf(&format!(
                "channel #{id} not confirmed; {} back in the queue",
                batch.len()
            ));
            back.extend(batch);
        }
        for msg in back.into_iter().rev() {
            self.channel_queue.push_front(msg);
        }
    }

    /// v0 dvtm's warren_sync_name: mirror Claude's terminal title into the
    /// sidebar name. Skip leading control/space/non-ASCII bytes (spinner
    /// glyphs); manual renames are pinned; the idle title is noise.
    fn sync_title(&mut self, title: &str) {
        let stripped = title
            .as_bytes()
            .iter()
            .position(|&b| (0x21..0x80).contains(&b))
            .map(|i| &title[i..])
            .unwrap_or("");
        if self.meta.pinned
            || stripped.is_empty()
            || matches!(stripped, "Claude Code" | "Antigravity" | "agy")
            || stripped == self.meta.display
        {
            return;
        }
        self.meta.display = stripped.to_string();
        let update = ToClient::MetaChanged(self.meta.clone());
        self.broadcast(&update);
    }

    /// Encode a semantic mouse event for the application, iff it subscribed
    /// (and in the encoding it asked for). col/row are 0-based cells.
    fn encode_mouse(&self, kind: MouseKind, col: u16, row: u16, mods: u8) -> Option<Vec<u8>> {
        let proto = self.term.mouse_proto();
        let button = match (kind, proto) {
            (_, MouseProto::None) => return None,
            (MouseKind::Down(b), _) => b as u32,
            (MouseKind::Up(b), _) => b as u32,
            (MouseKind::Drag(b), MouseProto::Drag | MouseProto::Motion) => 32 + b as u32,
            (MouseKind::Drag(_), _) => return None,
            (MouseKind::Moved, MouseProto::Motion) => 32 + 3,
            (MouseKind::Moved, _) => return None,
            (MouseKind::WheelUp, _) => 64,
            (MouseKind::WheelDown, _) => 65,
        };
        let button = button + mods as u32 % 32; // shift=4 alt=8 ctrl=16
        let release = matches!(kind, MouseKind::Up(_));
        if self.term.sgr_mouse() {
            let suffix = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{};{};{}{}", button, col + 1, row + 1, suffix).into_bytes())
        } else {
            // Legacy X10: printable range only.
            let b = if release { 3 } else { button } as u8;
            let cx = (col + 1).min(222) as u8 + 32;
            let cy = (row + 1).min(222) as u8 + 32;
            Some(vec![0x1b, b'[', b'M', 32 + b, cx, cy])
        }
    }

    fn reap_dead_conns(&mut self) {
        let dead: Vec<usize> = self
            .conns
            .iter()
            .filter(|(_, c)| c.dead)
            .map(|(k, _)| *k)
            .collect();
        for key in dead {
            if let Some(conn) = self.conns.remove(&key) {
                let _ = self.poller.delete(&conn.stream);
            }
        }
        // Reflect outbound-queue interest for the living.
        let mut queued: Vec<String> = Vec::new();
        for (key, conn) in &self.conns {
            let ev = PollEvent::new(*key, true, conn.wants_write());
            let r = self
                .poller
                .modify_with_mode(&conn.stream, ev, PollMode::Level);
            if self.log.is_some() && (conn.wants_write() || r.is_err()) {
                queued.push(format!(
                    "{key}:pending={}{}",
                    conn.pending(),
                    if r.is_err() { ",modify-ERR" } else { "" }
                ));
            }
        }
        if !queued.is_empty() {
            let msg = format!("  conns awaiting writability: [{}]", queued.join(" "));
            self.logf(&msg);
        }
    }
}

/// The pty's slave tty, by the short name a harness would key a file with
/// ("ttys004", or "3" for a Linux "/dev/pts/3").
fn slave_tty(pty: &mut tty::Pty) -> Option<String> {
    let name = rustix::pty::ptsname(pty.reader().as_fd(), Vec::new()).ok()?;
    let name = name.to_string_lossy().rsplit('/').next()?.to_string();
    (!name.is_empty()).then_some(name)
}

fn send_to(conn: &mut Conn, msg: &ToClient) {
    if let Ok(encoded) = proto::encode_frame(msg) {
        conn.send(&encoded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_for(kind: Kind) -> Spawn {
        Spawn {
            kind,
            dir: "/w".into(),
            sys: None,
            extra: None,
            title: None,
            custom: None,
            matrix: false,
            shell: "/bin/sh".into(),
            env: HashMap::new(),
        }
    }

    #[test]
    fn the_command_line_one_run_gets() {
        // OMP takes the same mode flags as claude and wants no hooks wiring.
        let omp = spawn_for(Kind::Omp);
        assert_eq!(omp.command("new", None).unwrap(), "omp");
        assert_eq!(omp.command("continue", None).unwrap(), "omp --continue");
        assert_eq!(
            omp.command("resume", Some("01a0-ab")).unwrap(),
            "omp --resume 01a0-ab"
        );

        let mut dressed = spawn_for(Kind::Omp);
        dressed.sys = Some("be brief".into());
        dressed.extra = Some("--model opus".into());
        assert_eq!(
            dressed.command("new", None).unwrap(),
            "omp --system-prompt 'be brief' --model opus"
        );

        // A quote in the system prompt stays inside one shell word.
        let mut quoted = spawn_for(Kind::Omp);
        quoted.sys = Some("don't stop".into());
        assert_eq!(
            quoted.command("new", None).unwrap(),
            r"omp --system-prompt 'don'\''t stop'"
        );

        // A typed name starts the session under it where the harness can be
        // told, as one shell word whatever was typed. OMP cannot be told.
        assert_eq!(
            Kind::Claude.name_flag("Sam's EQ").as_deref(),
            Some(r"-n 'Sam'\''s EQ'")
        );
        let mut named = spawn_for(Kind::Omp);
        named.title = Some("EQ".into());
        assert_eq!(named.command("new", None).unwrap(), "omp");

        // WARREN_AGENT_CMD wins verbatim, for tests and tooling — and a wake
        // reruns exactly it, which is why such agents sleep without a session.
        let mut custom = spawn_for(Kind::Claude);
        custom.custom = Some("cat".into());
        assert_eq!(custom.command("resume", Some("x")).unwrap(), "cat");
    }
}

/// Printable-escape bytes for WARREN_LOG diagnostics.
fn escape_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x20..=0x7e => (b as char).to_string(),
            0x1b => "\\e".to_string(),
            b'\r' => "\\r".to_string(),
            b'\n' => "\\n".to_string(),
            _ => format!("\\x{b:02x}"),
        })
        .collect()
}

#[cfg(test)]
mod env_tests {
    use super::inherited_session_var;

    #[test]
    fn a_claude_session_s_own_variables_are_not_passed_on() {
        for k in [
            "CLAUDECODE",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_BRIDGE_SESSION_ID",
            "CLAUDE_PID",
        ] {
            assert!(inherited_session_var(k), "{k}");
        }
        for k in [
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_FORCE_SESSION_PERSISTENCE",
            "CLAUDE_CODE_USE_BEDROCK",
            "HOME",
        ] {
            assert!(!inherited_session_var(k), "{k}");
        }
    }
}
