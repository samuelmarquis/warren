//! Short-lived CLI roles: new / ls / kill / attach.
//! Each is a small unix-socket client of one or more agent daemons.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::kind::Kind;
use crate::proto::{self, AgentState, FrameDecoder, HookState, Meta, Power, ToClient, ToDaemon};

// ------------------------------------------------------------------ discovery

pub struct Agent {
    pub meta: Meta,
    pub state: AgentState,
}

/// Query every socket in the run dir; unlink stale ones (nothing listening).
pub fn discover() -> Vec<Agent> {
    let mut agents = Vec::new();
    let Ok(entries) = std::fs::read_dir(crate::paths::run_dir()) else {
        return agents;
    };
    for entry in entries.flatten() {
        let sock = entry.path();
        if sock.extension().and_then(|e| e.to_str()) != Some("sock") {
            continue;
        }
        match query_agent(&sock) {
            Some((meta, state)) => agents.push(Agent { meta, state }),
            None => {
                // Stale socket from a crashed daemon — clean it up.
                let _ = std::fs::remove_file(&sock);
            }
        }
    }
    agents.sort_by_key(|a| (a.meta.slot, a.meta.created));
    agents
}

/// One-shot Query against a daemon socket.
pub(crate) fn query_agent(sock: &Path) -> Option<(Meta, AgentState)> {
    let mut stream = UnixStream::connect(sock).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    let frame = proto::encode_frame(&ToDaemon::Query).ok()?;
    stream.write_all(&frame).ok()?;

    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let mut meta: Option<Meta> = None;
    let mut state: Option<AgentState> = None;
    loop {
        if let (Some(m), Some(s)) = (&meta, &state) {
            return Some((m.clone(), s.clone()));
        }
        match decoder.next::<ToClient>() {
            Ok(Some(ToClient::MetaChanged(m))) => {
                meta = Some(m);
                continue;
            }
            Ok(Some(ToClient::StateChanged(s))) => {
                state = Some(s);
                continue;
            }
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(_) => return None,
        }
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => decoder.push(&buf[..n]),
            Err(_) => return None,
        }
    }
}

// ------------------------------------------------------------------------ new

pub fn cmd_new(args: &[String]) -> Result<()> {
    // Flag-style options can appear anywhere; the rest are positional.
    let sys = args.iter().find_map(|a| a.strip_prefix("--sys="));
    let extra = args.iter().find_map(|a| a.strip_prefix("--extra="));
    let title = args.iter().find_map(|a| a.strip_prefix("--title="));
    // Neither: whatever this machine's chat setup says new agents get.
    let matrix = if args.iter().any(|a| a == "--matrix") {
        Some(true)
    } else if args.iter().any(|a| a == "--no-matrix") {
        Some(false)
    } else {
        None
    };
    let kind = match args.iter().find_map(|a| a.strip_prefix("--kind=")) {
        Some(k) => Kind::parse(k).with_context(|| format!("unknown agent kind '{k}'"))?,
        None => Kind::default(),
    };
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    let Some(raw) = pos.first() else {
        bail!(
            "usage: warren new NAME [DIR] [COLOR 0-255] [new|resume|continue|fork] [session-id] \
             [--kind=claude|omp|agy|codex] [--title=SESSION-NAME] [--sys=SYSTEM-PROMPT] \
             [--extra=EXTRA-AGENT-ARGS] [--matrix|--no-matrix]"
        );
    };
    let base = crate::names::sanitize(raw);
    if base.is_empty() {
        bail!("empty name");
    }
    let dir = resolve_dir(pos.get(1).map(|s| s.as_str()), &shell_dir())?;
    let color: u8 = pos
        .get(2)
        .map(|c| c.parse())
        .transpose()
        .context("COLOR must be 0-255")?
        .unwrap_or(0);
    let mode = pos
        .get(3)
        .cloned()
        .cloned()
        .unwrap_or_else(|| "new".to_string());
    if !matches!(mode.as_str(), "new" | "resume" | "continue" | "fork") {
        bail!("mode must be new, resume, continue, or fork");
    }
    if mode == "fork" && !kind.can_fork() {
        bail!(
            "{} cannot fork a conversation — resume it instead",
            kind.as_str()
        );
    }
    if sys.is_some_and(|s| !s.trim().is_empty()) && !kind.has_sys() {
        bail!(
            "{} has no --sys flag — put workspace instructions in AGENTS.md or GEMINI.md instead",
            kind.as_str()
        );
    }
    let sid = pos.get(4).map(|s| s.to_string());

    // Live agents give us both name collisions and used slots; discover()
    // also garbage-collects stale sockets so dead names become reusable.
    let live: Vec<(String, u8)> = discover()
        .into_iter()
        .map(|a| (a.meta.name, a.meta.slot))
        .collect();
    let name = launch_agent(
        &NewAgent {
            base: &base,
            dir: &dir,
            color,
            kind,
            mode: &mode,
            sid: sid.as_deref(),
            sys,
            extra,
            asleep: false,
            title,
            matrix,
        },
        &live,
    )?;

    // Wait for the daemon's socket to come up so failures surface here.
    let sock = crate::paths::sock_path(&name);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if query_agent(&sock).is_some() {
            println!("warren: created agent '{name}'");
            return Ok(());
        }
        if let Some(why) = start_failure(&name) {
            bail!("agent '{name}' did not start: {why}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    bail!("agent '{name}' did not come up (set WARREN_LOG=/tmp/warren.log and retry to debug)");
}

/// What to start, before a name and a slot are picked for it.
pub struct NewAgent<'a> {
    pub base: &'a str,
    pub dir: &'a str,
    pub color: u8,
    /// Which harness: claude, omp, agy or codex.
    pub kind: Kind,
    pub mode: &'a str,
    pub sid: Option<&'a str>,
    pub sys: Option<&'a str>,
    pub extra: Option<&'a str>,
    /// Come up asleep, with no harness running: how a restored agent waits
    /// for you to want it.
    pub asleep: bool,
    /// The name as someone typed it, when someone did: the session starts
    /// under it rather than under whatever the harness would call itself.
    pub title: Option<&'a str>,
    /// Chat on or off; None leaves it to this machine's setup.
    pub matrix: Option<bool>,
}

/// Pick a unique name and free slot against `live` (name, slot) pairs and
/// spawn the daemon. Shared by the CLI and the dashboard's new-agent form.
pub fn launch_agent(spec: &NewAgent, live: &[(String, u8)]) -> Result<String> {
    let name = crate::names::unique(spec.base, live.iter().map(|(n, _)| n.as_str()));
    let slot = (1..=u8::MAX)
        .find(|s| !live.iter().any(|(_, used)| used == s))
        .unwrap_or(0);
    spawn_daemon(&name, slot, spec)?;
    Ok(name)
}

/// Spawn `warren __daemon` fully detached: new session, no stdio, no cwd tie.
/// We exit immediately after, so it reparents to init (ppid 1).
fn spawn_daemon(name: &str, slot: u8, spec: &NewAgent) -> Result<()> {
    let NewAgent {
        dir,
        color,
        kind,
        mode,
        sid,
        sys,
        extra,
        ..
    } = *spec;
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__daemon")
        .arg(name)
        .arg(slot.to_string())
        .arg(color.to_string())
        .arg(mode)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(start_log(name))
        .current_dir("/");
    // The daemon drops these itself too; an older one would not.
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(crate::daemon::inherited_session_var)
        {
            cmd.env_remove(&key);
        }
    }
    if let Some(sid) = sid {
        cmd.arg(sid);
    }
    cmd.arg(format!("--kind={}", kind.as_str()));
    if spec.asleep {
        cmd.arg("--asleep");
    }
    if let Some(sys) = sys {
        cmd.arg(format!("--sys={sys}"));
    }
    if let Some(extra) = extra {
        cmd.arg(format!("--extra={extra}"));
    }
    if let Some(title) = spec.title {
        cmd.arg(format!("--title={title}"));
    }
    if spec.matrix.unwrap_or_else(crate::matrix::on_by_default) {
        cmd.arg("--matrix");
    }
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // And out from under whatever ran this: the daemon is a
            // grandchild, so a supervisor that kills our process tree on
            // its way out (a Claude Code task being stopped) leaves it be.
            // The middle process goes at once; the daemon goes on to exec.
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    let mut child = cmd.spawn().context("spawning agent daemon")?;
    let _ = child.wait(); // the middle process, gone already
    Ok(())
}

/// Somewhere for a daemon to say why it could not start. It removes the file
/// once its socket is up, so a file with words in it means a daemon that died.
fn start_log(name: &str) -> std::process::Stdio {
    let made = crate::paths::ensure_run_dir()
        .and_then(|_| Ok(std::fs::File::create(crate::paths::spawn_err(name))?));
    match made {
        Ok(file) => file.into(),
        Err(_) => std::process::Stdio::null(),
    }
}

/// Why the daemon for `name` died before its socket came up, if it did. The
/// reason is read once: the file goes with it.
pub fn start_failure(name: &str) -> Option<String> {
    let path = crate::paths::spawn_err(name);
    let said = std::fs::read_to_string(&path).ok()?;
    let why = said.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let why = why.strip_prefix("warren: ").unwrap_or(why).to_string();
    let _ = std::fs::remove_file(&path);
    Some(why)
}

/// What someone typed, as the absolute path it means here: `~` and `~/…` are
/// this machine's home, and a relative path is relative to `base`. Says
/// nothing about whether it exists.
fn typed_path(arg: Option<&str>, base: &str) -> Result<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let typed = arg.unwrap_or("").trim();
    let path = match typed {
        "" => PathBuf::from(base),
        "~" | "~/" => {
            if home.is_empty() {
                bail!("no $HOME to read '~' against");
            }
            PathBuf::from(&home)
        }
        d if d.starts_with("~/") => {
            if home.is_empty() {
                bail!("no $HOME to read '~' against");
            }
            PathBuf::from(&home).join(d.trim_start_matches("~/"))
        }
        // `~someone` is another person's home and warren has no business
        // guessing where it is.
        d if d.starts_with('~') => {
            bail!("don't know whose home '{d}' is — use ~/ or a full path")
        }
        d if d.starts_with('/') => PathBuf::from(d),
        d => PathBuf::from(base).join(d),
    };
    if !path.is_absolute() {
        bail!(
            "'{}' is not a directory an agent can run in",
            path.display()
        );
    }
    Ok(path)
}

/// Turn what someone typed into a directory an agent can actually run in.
///
/// `~` and `~/…` are this machine's home, and a relative path is relative to
/// `base` — the shell's working directory on the command line, home on the
/// dashboard's form, which has no meaningful one of its own. A directory
/// that isn't there yet is created: asking for an agent in
/// `~/Developer/new-thing` is how you say you want that directory.
///
/// What it will not do is invent something. A path it cannot make sense of
/// is an error, because the alternative on the way in here was to hand the
/// agent a directory it could not enter — which left it running in `/` while
/// every row in the sidebar went on reporting the path that was asked for.
pub fn resolve_dir(arg: Option<&str>, base: &str) -> Result<String> {
    let path = typed_path(arg, base)?;
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!("{} is a file, not a directory", path.display()),
        Err(_) => std::fs::create_dir_all(&path)
            .with_context(|| format!("creating {}", path.display()))?,
    }
    // Canonical, so the sidebar groups it under where it really is.
    let real = std::fs::canonicalize(&path).unwrap_or(path);
    Ok(real.to_string_lossy().into_owned())
}

/// The agent someone is asking for, by the name it actually has.
///
/// Checked, never rewritten: `sanitize` is for *making* a name, and running
/// it over one you were handed to look up maps distinct agents onto one —
/// which is exactly how a 34-character name came to resolve to its
/// 32-character neighbour's socket.
fn named(raw: &str) -> Result<&str> {
    if !crate::names::valid(raw) {
        bail!("'{raw}' is not an agent name");
    }
    Ok(raw)
}

/// Where a relative path is measured from on the command line.
pub fn shell_dir() -> String {
    std::env::var("PWD")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| std::env::var("HOME").ok())
        .unwrap_or_default()
}

// -------------------------------------------------------------------- restore

/// Bring back what this machine was running when it stopped.
///
/// Agents die with the machine; their conversations do not, and neither does
/// the note each daemon keeps of what it was. What is left in the notes
/// directory is what never got to clean up after itself — so restoring is
/// offering those back, not guessing.
///
/// They come back **asleep**: the row, the name, the colour and the
/// directory, with no harness running until you type at one. A colony of
/// twelve costs nothing until you want it, and waking is the same
/// `--resume` it has always been.
pub fn cmd_restore(args: &[String]) -> Result<()> {
    let live: std::collections::HashSet<String> =
        discover().into_iter().map(|a| a.meta.name).collect();
    let wanted: Option<&String> = args.iter().find(|a| !a.starts_with('-'));
    let mut found = restorable(&live);
    if let Some(name) = wanted {
        let name = named(name)?;
        found.ready.retain(|n| n.name == name);
        found.orphaned.retain(|n| n.name == name);
        if found.ready.is_empty() && found.orphaned.is_empty() {
            bail!("nothing to restore called '{name}'");
        }
    }
    // A note whose conversation is not in the harness's store would only
    // produce a tab that can never wake, so it is not offered — but it is
    // kept. "I cannot find it" is not "it is not there": a store that moved,
    // a harness mid-write or a home that is not mounted yet all look the
    // same from here, and throwing away the only record of an agent on that
    // reading is not a mistake you can undo.
    for note in &found.orphaned {
        eprintln!(
            "warren: '{}' names a conversation {} cannot find — leaving its note alone",
            note.display, note.kind
        );
    }
    let notes = found.ready;
    if notes.is_empty() {
        println!("warren: nothing to restore");
        return Ok(());
    }
    if args.iter().any(|a| a == "--list" || a == "-l") {
        println!(
            "agents to restore (from {}):",
            crate::record::dir().display()
        );
        for n in &notes {
            println!("{:>3}  {:<32}  {}", n.slot, n.display, n.cwd);
        }
        return Ok(());
    }
    let restored = restore_waiting(wanted.map(String::as_str));
    for (note, outcome) in &restored {
        match outcome {
            Ok(()) => println!("warren: restored '{}' (asleep)", note.display),
            Err(e) => eprintln!("warren: could not restore '{}': {e:#}", note.name),
        }
    }
    let back = restored.iter().filter(|(_, r)| r.is_ok()).count();
    if back > 0 {
        println!("warren: {back} back and asleep — type at one to resume it");
    }
    Ok(())
}

/// Restore every agent that is waiting (or just the one named), asleep.
///
/// Under the notes lock, and with what is live read again once it is held:
/// whoever held it before may have just brought these same notes back, and
/// a list made before waiting for it would restore them a second time.
pub fn restore_waiting(only: Option<&str>) -> Vec<(crate::record::Record, Result<()>)> {
    let _lock = crate::record::lock();
    let live: std::collections::HashSet<String> =
        discover().into_iter().map(|a| a.meta.name).collect();
    restorable(&live)
        .ready
        .into_iter()
        .filter(|n| only.is_none_or(|name| n.name == name))
        .map(|note| {
            let outcome = restore_agent(&note).map(|_| ());
            (note, outcome)
        })
        .collect()
}

/// What a restore would bring back, and what it cannot.
pub struct Restorable {
    /// Not running, and its conversation is still there to resume.
    pub ready: Vec<crate::record::Record>,
    /// Not running, and its conversation is gone — an agent that never got
    /// a turn in before the machine stopped, or a transcript since deleted.
    pub orphaned: Vec<crate::record::Record>,
}

/// Sort the notes into the ones worth offering and the ones that would only
/// produce a tab that can never wake: `claude --resume` on a session id that
/// names nothing exits 1, and warren would be left holding a sleeping agent
/// with no way back.
pub fn restorable(live: &std::collections::HashSet<String>) -> Restorable {
    use std::collections::{HashMap, HashSet};
    let mut known: HashMap<String, HashSet<String>> = HashMap::new();
    let mut out = Restorable {
        ready: Vec::new(),
        orphaned: Vec::new(),
    };
    for note in crate::record::restorable(live) {
        let kind = Kind::parse(&note.kind).unwrap_or_default();
        let ids = known
            .entry(note.kind.clone())
            .or_insert_with(|| kind.sessions().into_iter().map(|s| s.id).collect());
        // An empty store is "cannot tell" rather than "nothing is there":
        // an unreadable ~/.claude must not throw a colony away. OMP names a
        // live agent's session by its file — that is what its tty row says,
        // and so what the note keeps — while the store lists ids; either
        // one still being there is the conversation still being there.
        let on_disk = || {
            Path::new(&note.session).is_file() || crate::procs::has_transcript(kind, &note.session)
        };
        if ids.is_empty() || ids.contains(&note.session) || on_disk() {
            out.ready.push(note);
        } else {
            out.orphaned.push(note);
        }
    }
    out
}

/// Put one agent back where it was, asleep, with the name it had.
pub fn restore_agent(note: &crate::record::Record) -> Result<String> {
    let kind = Kind::parse(&note.kind).unwrap_or_default();
    let spec = NewAgent {
        base: &note.name,
        dir: &note.cwd,
        color: note.color,
        kind,
        mode: "resume",
        sid: Some(&note.session),
        sys: note.sys.as_deref(),
        extra: note.extra.as_deref(),
        asleep: true,
        // Its name is already in the conversation it resumes.
        title: None,
        matrix: Some(note.matrix),
    };
    // Its own name and its own slot: a restored colony comes back in the
    // order it was in, not in the order the notes were read.
    spawn_daemon(&note.name, note.slot, &spec)?;
    let sock = crate::paths::sock_path(&note.name);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if query_agent(&sock).is_some() {
            if note.display != note.name {
                let _ = rename_to(&sock, &note.display, note.pinned, false);
            }
            return Ok(note.name.clone());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    bail!("agent '{}' did not come up", note.name)
}

/// The label the row had, handed back to the daemon that now owns it — or,
/// with `retitle`, a new name, which Claude Code is told as well.
fn rename_to(sock: &Path, display: &str, pinned: bool, retitle: bool) -> Result<()> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    let frame = proto::encode_frame(&ToDaemon::SetMeta {
        name: Some(display.to_string()),
        color: None,
        pinned: Some(pinned),
        slot: None,
        retitle,
    })?;
    stream.write_all(&frame)?;
    Ok(())
}

// ------------------------------------------------------------------------- ls

pub fn cmd_ls() -> Result<()> {
    let agents = discover();
    if agents.is_empty() {
        println!(
            "no agents running (in {})",
            crate::paths::run_dir().display()
        );
        return Ok(());
    }
    println!("agents (in {}):", crate::paths::run_dir().display());
    for a in &agents {
        let state = match a.state.power {
            Power::Awake => match a.state.hook {
                Some(h) => format!("{h:?}").to_lowercase(),
                None if a.state.ms_since_output < 1500 => "working".to_string(),
                None => "idle".to_string(),
            },
            power => format!("{power:?}").to_lowercase(),
        };
        let state = match &a.state.background {
            Some(b) if !a.state.power.is_down() => format!("{state} ({b})"),
            _ => state,
        };
        let label = if a.meta.display != a.meta.name {
            format!("{} ({})", a.meta.name, a.meta.display)
        } else {
            a.meta.name.clone()
        };
        println!(
            "{:>3}  {:<32}  {:<9}  {}",
            a.meta.slot, label, state, a.meta.cwd
        );
    }
    Ok(())
}

// ----------------------------------------------------------------------- kill

pub fn cmd_kill(args: &[String]) -> Result<()> {
    let Some(raw) = args.first() else {
        bail!("usage: warren kill NAME");
    };
    let name = named(raw)?;
    let sock = crate::paths::sock_path(name);
    let mut stream =
        UnixStream::connect(&sock).with_context(|| format!("no live agent named '{name}'"))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    stream.write_all(&proto::encode_frame(&ToDaemon::Kill)?)?;
    drop(stream);

    // The daemon unlinks its socket on the way out.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !sock.exists() {
            println!("warren: killed agent '{name}'");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("warren: kill sent to '{name}' (still shutting down)");
    Ok(())
}

// ---------------------------------------------------------------- sleep/wake

/// Is this agent mid-turn? The daemon reports the same two signals the
/// dashboard's sidebar reads: the hook state, else recent pty output.
pub(crate) fn agent_busy(state: &AgentState) -> bool {
    match state.hook {
        Some(HookState::Working) => true,
        Some(HookState::Waiting) => false,
        _ => state.ms_since_output < 1500,
    }
}

/// `warren sleep NAME` / `warren wake NAME`: stop the agent's claude process
/// to give its memory back, and start it again on the same conversation.
pub fn cmd_power(args: &[String], wake: bool) -> Result<()> {
    let verb = if wake { "wake" } else { "sleep" };
    let force = !wake && args.iter().any(|a| a == "--force");
    let Some(raw) = args.iter().find(|a| !a.starts_with("--")) else {
        bail!(
            "usage: warren {verb} NAME{}",
            if wake { "" } else { " [--force]" }
        );
    };
    let name = named(raw)?;
    let sock = crate::paths::sock_path(name);
    let (meta, state) =
        query_agent(&sock).with_context(|| format!("no live agent named '{name}'"))?;

    if wake {
        if !state.power.is_down() {
            println!("warren: '{name}' is already awake");
            return Ok(());
        }
        // The daemon refuses this too, but on the agent's own screen; here
        // there is someone to tell directly.
        if !Path::new(&meta.cwd).is_dir() {
            bail!(
                "{} is gone, and '{name}' would resume into nothing — if it moved: \
                 warren set {name} --dir=<where it is now>",
                meta.cwd
            );
        }
    } else {
        if state.power.is_down() {
            println!("warren: '{name}' is already asleep");
            return Ok(());
        }
        // The two things sleep can't take back: an unfinished turn, and a
        // conversation with no id to resume it by.
        if agent_busy(&state) && !force {
            bail!(
                "'{name}' is busy — let the turn finish, or `warren sleep {name} --force` to lose it"
            );
        }
        if !state.resumable {
            bail!("'{name}' has no session id yet — nothing to resume it from");
        }
    }

    let mut stream = UnixStream::connect(&sock)?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    let msg = if wake {
        ToDaemon::Wake
    } else {
        ToDaemon::Sleep
    };
    stream.write_all(&proto::encode_frame(&msg)?)?;
    drop(stream);

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        match query_agent(&sock) {
            Some((_, s)) if s.power.is_down() != wake => {
                println!(
                    "warren: '{name}' is {}",
                    format!("{:?}", s.power).to_lowercase()
                );
                return Ok(());
            }
            Some(_) => continue,
            None => bail!("agent '{name}' went away"),
        }
    }
    println!("warren: {verb} sent to '{name}' (still in progress)");
    Ok(())
}

// ------------------------------------------------------------------------ set

/// `warren set NAME [--dir=DIR] [--extra=ARGS] [--sys=PROMPT]`: change how an
/// agent starts, from its next start on.
///
/// The daemon holds these, not the note: it is what a wake runs and what
/// rewrites the note, so a note edited by hand is put back the next time
/// the agent so much as changes its title. This is the way in. Nothing is
/// restarted — a running agent goes on as it is and picks the change up
/// when it next wakes, which is also when it would matter.
///
/// `--dir` must already exist. Claude resumes a conversation by its id from
/// any directory, but files it, and keys the agent's memory, by directory:
/// `--move` (asleep only) moves the transcript to the new directory's folder
/// and merges the old directory's memories into the new one's.
pub fn cmd_set(args: &[String]) -> Result<()> {
    let usage = "usage: warren set NAME [--dir=DIR [--move]] [--kind=KIND] [--extra=ARGS] [--sys=PROMPT] \
                 [--matrix=on|off]  (an empty --extra= or --sys= clears it)";
    let Some(raw) = args.iter().find(|a| !a.starts_with("--")) else {
        bail!(usage)
    };
    let name = named(raw)?;
    let flag = |f: &str| {
        args.iter()
            .find_map(|a| a.strip_prefix(f))
            .map(str::to_string)
    };
    let (dir, extra, sys) = (flag("--dir="), flag("--extra="), flag("--sys="));
    let kind =
        match flag("--kind=") {
            None => None,
            Some(k) => Some(Kind::parse(&k).with_context(|| {
                format!("unknown agent kind '{k}' (claude, omp, agy, or codex)")
            })?),
        };
    let carry = args.iter().any(|a| a == "--move");
    if carry && dir.is_none() {
        bail!("--move goes with --dir: it carries the conversation to the new directory");
    }
    let matrix = match flag("--matrix=").as_deref().map(str::trim) {
        None => None,
        Some("on" | "yes" | "true" | "1") => Some(true),
        Some("off" | "no" | "false" | "0") => Some(false),
        Some(other) => bail!("--matrix is on or off, not '{other}'"),
    };
    if dir.is_none() && extra.is_none() && sys.is_none() && matrix.is_none() && kind.is_none() {
        bail!(usage);
    }
    if matrix == Some(true) && crate::matrix::config()?.is_none() {
        bail!(
            "chat is not set up on this machine: no {}",
            crate::matrix::config_path().display()
        );
    }
    let dir = match dir {
        None => None,
        Some(typed) => {
            let path = typed_path(Some(&typed), &shell_dir())?;
            if !path.is_dir() {
                bail!("{} is not a directory here", path.display());
            }
            let real = std::fs::canonicalize(&path).unwrap_or(path);
            Some(real.to_string_lossy().into_owned())
        }
    };

    let sock = crate::paths::sock_path(name);
    let (meta, mut state) =
        query_agent(&sock).with_context(|| format!("no live agent named '{name}'"))?;
    let was = state.kind.as_deref().and_then(Kind::parse).or_else(|| {
        crate::record::all()
            .into_iter()
            .find(|n| n.name == name)
            .and_then(|n| Kind::parse(&n.kind))
    });
    // A new harness cannot pick up the old one's conversation, so this
    // starts a new one; and a running harness cannot become another, so only
    // while asleep.
    if let Some(k) = kind
        && Some(k) == was
        && dir.is_none()
        && extra.is_none()
        && sys.is_none()
        && matrix.is_none()
    {
        println!("warren: '{name}' already runs {}", k.as_str());
        return Ok(());
    }
    let kind = kind.filter(|k| Some(*k) != was);
    if kind.is_some() {
        // One still falling asleep gets a moment to finish.
        let deadline = Instant::now() + Duration::from_secs(30);
        while state.power == Power::Sleeping && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            state = query_agent(&sock).map_or(state, |(_, s)| s);
        }
        if state.power != Power::Asleep {
            bail!(
                "'{name}' is running; `warren sleep {name}` first, then --kind (its next wake starts a new conversation)"
            );
        }
    }
    if sys.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        let kind = kind.or(was);
        if kind.is_some_and(|k| !k.has_sys()) {
            bail!(
                "{} has no --sys flag — put workspace instructions in AGENTS.md or GEMINI.md instead",
                kind.unwrap().as_str()
            );
        }
    }
    // A Claude conversation is filed by the directory it ran in, so --move
    // carries it (and the old directory's memories, as a copy) to the new one.
    // Only while asleep: a running claude is still writing the transcript.
    let carried = match (&dir, carry) {
        (Some(new), true) => {
            let kind = crate::record::all()
                .into_iter()
                .find(|n| n.name == name)
                .map(|n| n.kind);
            if kind.as_deref().is_some_and(|k| k != "claude") {
                println!(
                    "warren: (--move: '{name}' is not a Claude agent; its sessions are not filed by directory)"
                );
                None
            } else {
                // One still falling asleep gets a moment to finish.
                let deadline = Instant::now() + Duration::from_secs(30);
                let mut power = state.power;
                while power == Power::Sleeping && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(250));
                    power = query_agent(&sock).map_or(power, |(_, s)| s.power);
                }
                if power != Power::Asleep {
                    bail!(
                        "'{name}' is running; `warren sleep {name}` first, then --move, then `warren wake {name}`"
                    );
                }
                let session = state
                    .session
                    .clone()
                    .with_context(|| format!("'{name}' has no conversation to move"))?;
                Some(crate::procs::move_conversation(
                    &session,
                    Path::new(&meta.cwd),
                    Path::new(new),
                )?)
            }
        }
        _ => None,
    };
    let mut stream = UnixStream::connect(&sock)?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    let msg = ToDaemon::SetLaunch {
        dir: dir.clone(),
        extra: extra.clone(),
        sys: sys.clone(),
        matrix,
        kind: kind.map(|k| k.as_str().to_string()),
    };
    stream.write_all(&proto::encode_frame(&msg)?)?;
    drop(stream);

    // Read it back. A daemon older than this message drops the connection
    // without a word and carries on as it was, and "set" with nothing set
    // is the one outcome worth refusing to report as success.
    let given = |v: &Option<String>| v.clone().filter(|v| !v.trim().is_empty());
    let deadline = Instant::now() + Duration::from_secs(2);
    let landed = loop {
        let cwd_ok = match &dir {
            None => true,
            Some(d) => query_agent(&sock).is_some_and(|(m, _)| &m.cwd == d),
        };
        // A new harness has no conversation yet, so its note stays as it
        // was until it does: what it runs is asked of the daemon instead,
        // which an older one cannot answer.
        let kind_ok = kind.is_none_or(|k| {
            query_agent(&sock).is_some_and(|(_, s)| s.kind.as_deref() == Some(k.as_str()))
        });
        if kind.is_some() {
            if kind_ok {
                break true;
            }
            if Instant::now() >= deadline {
                bail!(
                    "'{name}' did not take --kind — its daemon predates it; \
                     `warren renew {name}` first, then set it again"
                );
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        // Its note says the rest, once it has one: an agent with no
        // conversation yet is not written down.
        let note = crate::record::all().into_iter().find(|n| n.name == name);
        let note_ok = note.as_ref().is_none_or(|n| {
            dir.as_ref().is_none_or(|d| &n.cwd == d)
                && (extra.is_none() || n.extra == given(&extra))
                && (sys.is_none() || n.sys == given(&sys))
                && matrix.is_none_or(|m| n.matrix == m)
        });
        if cwd_ok && note_ok {
            break note.is_some() || dir.is_some();
        }
        if Instant::now() >= deadline {
            bail!(
                "'{name}' did not take it — its daemon may predate `warren set`; \
                 kill it and make it again with `warren new`"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let what: Vec<String> = [
        kind.map(|k| format!("runs {} (a new conversation)", k.as_str())),
        dir.as_ref().map(|d| format!("runs in {d}")),
        extra.as_ref().map(|e| match given(&Some(e.clone())) {
            Some(e) => format!("extra args: {e}"),
            None => "no extra args".to_string(),
        }),
        sys.as_ref().map(|s| match given(&Some(s.clone())) {
            Some(_) => "a new system prompt".to_string(),
            None => "no system prompt".to_string(),
        }),
        matrix.map(|m| {
            if m {
                "chat on".to_string()
            } else {
                "chat off".to_string()
            }
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let when = if state.power.is_down() {
        "from its next wake"
    } else {
        "from its next start (it is running now; sleep and wake it to apply)"
    };
    println!("warren: '{name}' {} — {when}", what.join(", "));
    if let Some(note) = carried {
        println!("warren: {note}");
    }
    if !landed {
        println!("warren: (sent; '{name}' has no conversation yet, so there was no note to check)");
    }
    Ok(())
}

// --------------------------------------------------------------------- attach
// Raw single-agent viewer: no sidebar, full terminal. Primarily a debugging
// and testing tool; Ctrl-\ detaches. The dashboard supersedes it for daily use.

pub fn cmd_attach(args: &[String]) -> Result<()> {
    let Some(raw) = args.first() else {
        bail!("usage: warren attach NAME");
    };
    let name = named(raw)?;
    let sock = crate::paths::sock_path(name);
    let mut stream =
        UnixStream::connect(&sock).with_context(|| format!("no live agent named '{name}'"))?;
    stream.set_nonblocking(true)?;

    let stdin = std::io::stdin();
    let winsize = rustix::termios::tcgetwinsize(std::io::stdout())?;
    let saved = rustix::termios::tcgetattr(&stdin)?;
    let mut raw_tio = saved.clone();
    raw_tio.make_raw();
    rustix::termios::tcsetattr(&stdin, rustix::termios::OptionalActions::Now, &raw_tio)?;
    // Alternate screen + reset, restored on the way out.
    print!("\x1b[?1049h\x1b[2J");
    let _ = std::io::stdout().flush();

    let result = attach_loop(&mut stream, winsize.ws_col, winsize.ws_row);

    print!("\x1b[0m\x1b[?1049l");
    let _ = std::io::stdout().flush();
    rustix::termios::tcsetattr(&stdin, rustix::termios::OptionalActions::Now, &saved)?;
    match result {
        Ok(reason) => {
            println!("warren: {reason}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn attach_loop(stream: &mut UnixStream, cols: u16, rows: u16) -> Result<String> {
    use polling::{Event as PollEvent, Events, PollMode, Poller};

    let mut out_q: Vec<u8> = proto::encode_frame(&ToDaemon::Attach { cols, rows })?;
    let stdin = std::io::stdin();

    let poller = Poller::new()?;
    unsafe {
        // Readable interest only: a level-triggered writable socket would
        // wake the loop continuously. Writes are flushed inline below.
        poller.add_with_mode(&stdin, PollEvent::readable(0), PollMode::Level)?;
        poller.add_with_mode(&*stream, PollEvent::readable(1), PollMode::Level)?;
    }

    let mut decoder = FrameDecoder::new();
    let mut events = Events::new();
    let stdout = std::io::stdout();

    loop {
        // Drain queued writes BEFORE waiting: the very first frame (Attach)
        // must reach the daemon or it will never send us anything to wake on.
        let mut stalls = 0;
        while !out_q.is_empty() {
            match (&*stream).write(&out_q) {
                Ok(0) => return Ok("daemon closed the connection".into()),
                Ok(n) => {
                    out_q.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    stalls += 1;
                    if stalls > 200 {
                        return Ok("daemon stopped accepting input".into());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }

        events.clear();
        poller.wait(&mut events, None)?;
        for ev in events.iter() {
            if ev.key == 0 && ev.readable {
                let mut buf = [0u8; 4096];
                let n = read_nb(&stdin, &mut buf)?;
                if buf[..n].contains(&0x1c) {
                    return Ok("detached (agent keeps running)".into());
                }
                if n > 0 {
                    let msg = ToDaemon::Input(proto::b64_encode(&buf[..n]));
                    out_q.extend_from_slice(&proto::encode_frame(&msg)?);
                }
            }
            if ev.key == 1 {
                if ev.readable {
                    let mut buf = [0u8; 65536];
                    let n = read_nb(&*stream, &mut buf)?;
                    if n == 0 {
                        return Ok("daemon closed the connection".into());
                    }
                    decoder.push(&buf[..n]);
                }
            }
        }

        let mut painter = stdout.lock();
        while let Some(msg) = decoder.next::<ToClient>()? {
            match msg {
                ToClient::Snapshot {
                    screen,
                    cursor,
                    cursor_visible,
                    ..
                } => {
                    write!(painter, "\x1b[2J")?;
                    for (row, line) in screen.iter().enumerate() {
                        draw_line(&mut painter, row as u16, line)?;
                    }
                    place_cursor(&mut painter, cursor, cursor_visible)?;
                }
                ToClient::Damage {
                    lines,
                    cursor,
                    cursor_visible,
                    ..
                } => {
                    for (row, line) in &lines {
                        draw_line(&mut painter, *row, line)?;
                    }
                    place_cursor(&mut painter, cursor, cursor_visible)?;
                }
                ToClient::Exited { status } => {
                    return Ok(format!("agent exited with status {status}"));
                }
                _ => {}
            }
        }
        painter.flush()?;
    }
}

fn read_nb(mut src: impl Read, buf: &mut [u8]) -> Result<usize> {
    match src.read(buf) {
        Ok(n) => Ok(n),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
        Err(e) => Err(e.into()),
    }
}

fn draw_line(out: &mut impl Write, row: u16, line: &crate::spans::LineSpans) -> Result<()> {
    write!(out, "\x1b[{};1H\x1b[2K", row + 1)?;
    for span in &line.0 {
        write!(out, "{}{}", crate::spans::sgr_sequence(span), span.text)?;
    }
    write!(out, "\x1b[0m")?;
    Ok(())
}

fn place_cursor(out: &mut impl Write, cursor: (u16, u16), visible: bool) -> Result<()> {
    write!(out, "\x1b[{};{}H", cursor.0 + 1, cursor.1 + 1)?;
    write!(out, "{}", if visible { "\x1b[?25h" } else { "\x1b[?25l" })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_is_made_when_it_is_asked_for_and_never_invented() {
        let tmp = std::env::temp_dir().join(format!("warren-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let base = tmp.to_string_lossy().to_string();
        let canon = |p: &std::path::Path| {
            std::fs::canonicalize(p)
                .unwrap()
                .to_string_lossy()
                .to_string()
        };

        // The point of the whole thing: a new project directory, made by
        // asking for an agent in it.
        let made = resolve_dir(Some("Developer/brand-new"), &base).unwrap();
        assert!(Path::new(&made).is_dir(), "{made}");
        assert!(made.ends_with("Developer/brand-new"), "{made}");
        // Several levels at once, absolute this time.
        let deep = tmp.join("a/b/c");
        assert!(Path::new(&resolve_dir(Some(deep.to_str().unwrap()), &base).unwrap()).is_dir());

        // Nothing typed is wherever you are.
        assert_eq!(resolve_dir(None, &base).unwrap(), canon(&tmp));
        assert_eq!(resolve_dir(Some("  "), &base).unwrap(), canon(&tmp));

        // `~` is this machine's home. `~someone` is a guess, and a path that
        // only looks like one is not a path: neither becomes `/`.
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            resolve_dir(Some("~"), &base).unwrap(),
            canon(Path::new(&home))
        );
        assert!(resolve_dir(Some("~~nonsense//path"), &base).is_err());
        assert!(resolve_dir(Some("~bob/code"), &base).is_err());

        // A file is not a directory to run in, and saying so beats making a
        // sibling of it up.
        let file = tmp.join("notes.md");
        std::fs::write(&file, "x").unwrap();
        assert!(resolve_dir(Some(file.to_str().unwrap()), &base).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

// ----------------------------------------------------------------------- join

/// `warren join NAME ROOM`: invite the agent to a chat room, from warren's
/// own account. The agent must have claimed a name first.
pub fn cmd_join(args: &[String]) -> Result<()> {
    let (Some(raw), Some(room)) = (args.first(), args.get(1)) else {
        bail!("usage: warren join NAME ROOM  (a #alias:server or a !room-id)");
    };
    let name = named(raw)?;
    println!("warren: {}", crate::matrix::join(name, room.trim())?);
    Ok(())
}

// --------------------------------------------------------------------- rename

/// `warren rename OLD NEW`: give an agent a new name — the one `warren` takes
/// on the command line, its row's label, and its Claude Code session's title.
/// The conversation, directory, colour, slot and chat account all stay; what
/// is keyed by the name (the note, the chat profile directory, the socket)
/// moves to the new one. It is renew's stop and restore, under the new name.
pub fn cmd_rename(args: &[String]) -> Result<()> {
    let usage = "usage: warren rename NAME NEW-NAME [--force]";
    let names: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let [old, new] = names.as_slice() else {
        bail!(usage)
    };
    let force = args.iter().any(|a| a == "--force");
    let (old, new) = (named(old)?, named(new)?);
    if old == new {
        bail!("'{old}' is its name already");
    }
    let new_sock = crate::paths::sock_path(new);
    if query_agent(&new_sock).is_some() {
        bail!("there is an agent named '{new}' already");
    }
    if crate::record::get(new).is_some() {
        bail!(
            "'{new}' has a note from an agent this machine lost — `warren restore {new}` or remove it first"
        );
    }
    let (old_chat, new_chat) = (crate::matrix::agent_dir(old), crate::matrix::agent_dir(new));
    if old_chat != new_chat && new_chat.exists() {
        bail!("{} exists already; nothing was changed", new_chat.display());
    }
    if crate::matrix::config()?.is_some_and(|c| c.agents.contains_key(old)) {
        eprintln!(
            "warren: note: ~/.warren/matrix.json has settings under agents.\"{old}\" — rename that key to \"{new}\" by hand"
        );
    }

    let (note, was_awake, _lock) = stop_keeping_note(old, force)?;
    let moved_chat = old_chat != new_chat && old_chat.exists();
    let renamed = crate::record::Record {
        name: new.to_string(),
        display: new.to_string(),
        pinned: true,
        ..note.clone()
    };
    let up = (|| -> Result<()> {
        if moved_chat {
            std::fs::rename(&old_chat, &new_chat)
                .with_context(|| format!("moving {}", old_chat.display()))?;
        }
        crate::record::save(&renamed);
        restore_agent(&renamed)?;
        Ok(())
    })();
    if let Err(e) = up {
        // Put it back the way it was, under the old name.
        crate::record::forget(new);
        let _ = std::fs::remove_file(&new_sock);
        if moved_chat && new_chat.exists() && !old_chat.exists() {
            let _ = std::fs::rename(&new_chat, &old_chat);
        }
        crate::record::save(&note);
        let back = restore_agent(&note);
        bail!(
            "could not bring it up as '{new}': {e:#}; {}",
            match back {
                Ok(_) => format!("it is back as '{old}' (asleep)"),
                Err(e2) => format!("and not as '{old}' either ({e2:#}): `warren restore {old}`"),
            }
        );
    }
    crate::record::forget(old);
    // The conversation still calls itself by the old name: have Claude Code
    // take the new one when it is next idle.
    let _ = rename_to(&new_sock, new, true, true);
    drop(_lock);
    if was_awake {
        cmd_power(&[new.to_string()], true)?;
    }
    println!(
        "warren: '{old}' is now '{new}'{}",
        if moved_chat {
            ", with its chat profile"
        } else {
            ""
        }
    );
    Ok(())
}

// ---------------------------------------------------------------------- renew

/// `warren renew NAME [--matrix=on|off] [--force]`: the same agent, on this
/// warren. A daemon runs the binary it was started from for as long as it
/// lives, so an upgrade reaches an agent only when its daemon is made again;
/// this does that without losing it. The agent goes to sleep, the old daemon
/// is stopped the way a shutdown stops it — which leaves its note — and the
/// note is restored by the current binary, with any change asked for. An
/// agent that was awake is woken again.
pub fn cmd_renew(args: &[String]) -> Result<()> {
    let usage = "usage: warren renew NAME [--matrix=on|off] [--force]";
    let Some(raw) = args.iter().find(|a| !a.starts_with("--")) else {
        bail!(usage)
    };
    let name = named(raw)?;
    let force = args.iter().any(|a| a == "--force");
    let matrix = match args
        .iter()
        .find_map(|a| a.strip_prefix("--matrix="))
        .map(str::trim)
    {
        None => None,
        Some("on" | "yes" | "true" | "1") => Some(true),
        Some("off" | "no" | "false" | "0") => Some(false),
        Some(other) => bail!("--matrix is on or off, not '{other}'"),
    };
    if matrix == Some(true) && crate::matrix::config()?.is_none() {
        bail!(
            "chat is not set up on this machine: no {}",
            crate::matrix::config_path().display()
        );
    }

    let (mut note, was_awake, _lock) = stop_keeping_note(name, force)?;

    if let Some(on) = matrix {
        note.matrix = on;
        crate::record::save(&note);
    }
    restore_agent(&note)?;
    if was_awake {
        cmd_power(&[name.to_string()], true)?;
    }
    println!(
        "warren: renewed '{name}'{}",
        match matrix {
            Some(true) => ", with chat",
            Some(false) => ", without chat",
            None => "",
        }
    );
    Ok(())
}

/// Put the agent to sleep if it is awake (refusing mid-turn unless forced),
/// then stop its daemon the way a shutdown would, so its note stays. Hands
/// back the note to restore it from, whether it was awake, and the notes
/// lock, which the caller holds until the agent is up again: a dashboard
/// opening in between would otherwise restore the note as well.
fn stop_keeping_note(
    name: &str,
    force: bool,
) -> Result<(crate::record::Record, bool, Option<std::fs::File>)> {
    let sock = crate::paths::sock_path(name);
    let (_, state) = query_agent(&sock).with_context(|| format!("no live agent named '{name}'"))?;
    let was_awake = !state.power.is_down();
    if was_awake {
        if agent_busy(&state) && !force {
            bail!("'{name}' is busy — let the turn finish, or `--force` to lose it");
        }
        if !state.resumable {
            bail!("'{name}' has no session id yet — nothing to bring it back on");
        }
        let mut stream = UnixStream::connect(&sock)?;
        stream.set_write_timeout(Some(Duration::from_millis(500)))?;
        stream.write_all(&proto::encode_frame(&ToDaemon::Sleep)?)?;
        drop(stream);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match query_agent(&sock) {
                Some((_, s)) if s.power == proto::Power::Asleep => break,
                Some(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                Some(_) => bail!("'{name}' did not fall asleep; nothing was changed"),
                None => bail!("'{name}' went away"),
            }
        }
    }

    // What it will come back from. An asleep agent with a session has one;
    // if it is missing, stop here, while the agent is still whole.
    let deadline = Instant::now() + Duration::from_secs(5);
    let note = loop {
        let session = query_agent(&sock).and_then(|(_, s)| s.session);
        let found = crate::record::all().into_iter().find(|n| n.name == name);
        match (found, session) {
            (Some(n), Some(sid)) if n.session == sid => break n,
            _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => bail!("'{name}' has no up-to-date note to come back from; nothing was changed"),
        }
    };

    let lock = crate::record::lock();
    let pid =
        daemon_pid(&sock).with_context(|| format!("could not find the process behind '{name}'"))?;
    // SIGKILL, as a shutdown would: the daemon gets no chance to treat this
    // as the agent ending, so its note stays.
    if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
        bail!(
            "could not stop the old daemon (pid {pid}): {}",
            std::io::Error::last_os_error()
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&sock).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(&sock);
    Ok((note, was_awake, lock))
}

/// The process listening on an agent's socket: its daemon.
pub(crate) fn daemon_pid(sock: &Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let stream = UnixStream::connect(sock).ok()?;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let ok = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut len,
            )
        };
        (ok == 0 && pid > 0).then_some(pid)
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let ok = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &mut len,
            )
        };
        (ok == 0 && cred.pid > 0).then_some(cred.pid)
    }
}
