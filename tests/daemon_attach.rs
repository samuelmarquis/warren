//! Headless integration tests: drive the real `warren` binary, spawning real
//! agent daemons around scripted children (no Claude, no tty on our side).

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

// The crate isn't a library, so pull the protocol modules in directly
// (their `crate::spans` paths resolve against this test crate's root).
#[allow(dead_code)]
#[path = "../src/proto.rs"]
mod proto;
#[allow(dead_code)]
#[path = "../src/spans.rs"]
mod spans;
use proto::{FrameDecoder, HookState, MouseKind, Power, ToClient, ToDaemon};

const BIN: &str = env!("CARGO_BIN_EXE_warren");

struct TestHome {
    dir: PathBuf,
}

impl TestHome {
    fn new(tag: &str) -> Self {
        // Keep it short: macOS $TMPDIR is long enough to overflow sun_path,
        // which would (correctly) divert sockets to the fallback run dir.
        let dir = PathBuf::from(format!("/tmp/warren-it-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TestHome { dir }
    }

    fn warren(&self, agent_cmd: &str) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env("WARREN_HOME", &self.dir)
            .env("WARREN_AGENT_CMD", agent_cmd)
            .env("WARREN_OUT_CAP", "65536");
        cmd
    }

    fn sock(&self, name: &str) -> PathBuf {
        self.dir.join("run").join(format!("{name}.sock"))
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        // Kill any daemons still around, then remove the tree.
        if let Ok(entries) = std::fs::read_dir(self.dir.join("run")) {
            for entry in entries.flatten() {
                let _ = kill_via_socket(&entry.path());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn kill_via_socket(sock: &Path) -> std::io::Result<()> {
    let mut s = UnixStream::connect(sock)?;
    s.write_all(&proto::encode_frame(&ToDaemon::Kill).unwrap())?;
    Ok(())
}

/// A test viewer: blocking socket + decoder + helpers to await frames.
struct Viewer {
    stream: UnixStream,
    decoder: FrameDecoder,
}

impl Viewer {
    fn connect(sock: &Path) -> Viewer {
        let stream = UnixStream::connect(sock).expect("connect to daemon");
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        Viewer {
            stream,
            decoder: FrameDecoder::new(),
        }
    }

    fn send(&mut self, msg: &ToDaemon) {
        self.stream
            .write_all(&proto::encode_frame(msg).unwrap())
            .unwrap();
    }

    fn attach(sock: &Path, cols: u16, rows: u16) -> (Viewer, ToClient) {
        let mut v = Viewer::connect(sock);
        v.send(&ToDaemon::Attach { cols, rows });
        let snap = v
            .await_frame(5_000, |m| matches!(m, ToClient::Snapshot { .. }))
            .expect("snapshot after attach");
        (v, snap)
    }

    /// Read frames until one matches, with an overall deadline in ms.
    fn await_frame(&mut self, ms: u64, pred: impl Fn(&ToClient) -> bool) -> Option<ToClient> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut buf = [0u8; 65536];
        loop {
            while let Some(msg) = self.decoder.next::<ToClient>().expect("valid frame") {
                if std::env::var("WARREN_TEST_TRACE").is_ok() {
                    eprintln!("frame: {msg:?}");
                }
                if pred(&msg) {
                    return Some(msg);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            match self.stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => {
                    if std::env::var("WARREN_TEST_TRACE").is_ok() {
                        eprintln!("viewer read: {n} bytes");
                    }
                    self.decoder.push(&buf[..n]);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                    if std::env::var("WARREN_TEST_TRACE").is_ok() {
                        eprintln!("viewer read: timeout");
                    }
                }
                Err(e) => panic!("viewer read: {e}"),
            }
        }
    }
}

fn screen_text(screen: &[spans::LineSpans]) -> String {
    screen
        .iter()
        .map(|l| l.0.iter().map(|s| s.text.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `warren new NAME DIR` — the working directory is what groups the sidebar.
fn new_agent_in(home: &TestHome, name: &str, dir: &Path, agent_cmd: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let out = home
        .warren(agent_cmd)
        .args(["new", name, dir.to_str().unwrap()])
        .output()
        .expect("run warren new");
    assert!(
        out.status.success(),
        "warren new failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn new_agent(home: &TestHome, name: &str, agent_cmd: &str) {
    let out = home
        .warren(agent_cmd)
        .args(["new", name])
        .output()
        .expect("run warren new");
    assert!(
        out.status.success(),
        "warren new failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// ssh, for the purposes of a test: drop the destination and run the rest
/// here against the far machine's home. Everything but the network.
fn fake_ssh(near: &TestHome, far: &TestHome) -> PathBuf {
    let shim = near.dir.join("fake-ssh");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nshift\nexec env WARREN_HOME={} WARREN_AGENT_CMD='sleep 300' \"$@\"\n",
            far.dir.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    shim
}

/// Keep a screen up to date from snapshots and damage, the way a terminal
/// would, so a test can read what the dashboard is showing.
fn apply_frame(grid: &std::cell::RefCell<Vec<String>>, m: &ToClient) {
    let mut g = grid.borrow_mut();
    match m {
        ToClient::Snapshot { screen, .. } => {
            *g = screen
                .iter()
                .map(|l| l.0.iter().map(|s| s.text.as_str()).collect())
                .collect();
        }
        ToClient::Damage { lines, .. } => {
            for (row, line) in lines {
                let r = *row as usize;
                if g.len() <= r {
                    g.resize(r + 1, String::new());
                }
                g[r] = line.0.iter().map(|s| s.text.as_str()).collect();
            }
        }
        _ => {}
    }
}

/// The sidebar column only, trimmed.
fn sidebar_of(grid: &std::cell::RefCell<Vec<String>>) -> Vec<String> {
    grid.borrow()
        .iter()
        .map(|r| {
            r.chars()
                .take(23)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

// --------------------------------------------------------------------- tests

#[test]
fn attach_snapshot_input_echo_and_kill() {
    let home = TestHome::new("basic");
    new_agent(&home, "echo", "printf 'hello from agent\\n'; cat");
    let sock = home.sock("echo");

    let (mut viewer, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot {
        cols, rows, screen, ..
    } = &snap
    else {
        unreachable!()
    };
    assert_eq!((*cols, *rows), (80, 24));
    // The agent races us: its greeting is either already in the snapshot or
    // arrives as the damage right after.
    let greeted = screen_text(screen).contains("hello from agent")
        || viewer
            .await_frame(5_000, |m| match m {
                ToClient::Damage { lines, .. } => lines.iter().any(|(_, l)| {
                    screen_text(std::slice::from_ref(l)).contains("hello from agent")
                }),
                _ => false,
            })
            .is_some();
    assert!(greeted, "the agent's first output reaches the viewer");

    // Typed input reaches the child's pty (echo mode bounces it back).
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"typed-line\r")));
    let damage = viewer.await_frame(5_000, |m| {
        matches!(m, ToClient::Damage { lines, .. }
            if lines.iter().any(|(_, l)| l.0.iter().any(|s| s.text.contains("typed-line"))))
    });
    assert!(damage.is_some(), "echoed input arrives as damage");

    // warren ls sees it.
    let out = home.warren("unused").arg("ls").output().unwrap();
    let ls = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(ls.contains("echo"), "ls lists the agent: {ls}");

    // Kill → Exited frame → socket unlinked.
    let out = home
        .warren("unused")
        .args(["kill", "echo"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let exited = viewer.await_frame(5_000, |m| matches!(m, ToClient::Exited { .. }));
    assert!(exited.is_some(), "viewer told about exit");
    assert!(!sock.exists(), "socket cleaned up");
}

#[test]
fn resize_reflows_and_resnapshots_all_viewers() {
    let home = TestHome::new("resize");
    new_agent(&home, "rsz", "printf 'resize me\\n'; cat");
    let sock = home.sock("rsz");

    let (mut a, _) = Viewer::attach(&sock, 80, 24);
    let (mut b, _) = Viewer::attach(&sock, 80, 24);

    a.send(&ToDaemon::Resize {
        cols: 100,
        rows: 30,
    });
    // BOTH viewers get the authoritative new snapshot.
    for v in [&mut a, &mut b] {
        let snap = v.await_frame(5_000, |m| {
            matches!(
                m,
                ToClient::Snapshot {
                    cols: 100,
                    rows: 30,
                    ..
                }
            )
        });
        assert!(snap.is_some(), "resized snapshot broadcast");
    }
}

#[test]
fn agent_exit_reports_status_and_unlinks() {
    let home = TestHome::new("exit");
    new_agent(&home, "mortal", "sleep 2; exit 7");
    let sock = home.sock("mortal");

    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);
    let exited = viewer.await_frame(10_000, |m| matches!(m, ToClient::Exited { .. }));
    match exited {
        Some(ToClient::Exited { status }) => assert_eq!(status, 7),
        other => panic!("expected Exited, got {other:?}"),
    }
    // Daemon unlinks on the way out.
    let deadline = Instant::now() + Duration::from_secs(3);
    while sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!sock.exists());
}

#[test]
fn hook_state_round_trip() {
    let home = TestHome::new("hook");
    new_agent(&home, "hooked", "cat");
    let sock = home.sock("hooked");

    // Run `warren hook attention` the way Claude's hooks would.
    let out = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "attention"])
        .output()
        .unwrap();
    assert!(out.status.success(), "hook must exit 0");

    let (_, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot { state, .. } = snap else {
        unreachable!()
    };
    assert_eq!(state.hook, Some(HookState::Attention));
    // No stdin payload, so no conversation to resume yet.
    assert_eq!(state.session, None);

    // Claude pipes each hook a JSON payload carrying the session id; that is
    // what makes the agent sleepable (there is something to --resume).
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"0199b4c1-7f3e-4b2a-9d18-2c6f5a0e77bd","cwd":"/tmp"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success(), "hook must exit 0");

    let (_, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot { state, .. } = snap else {
        unreachable!()
    };
    assert_eq!(state.hook, Some(HookState::Waiting));
    assert_eq!(
        state.session.as_deref(),
        Some("0199b4c1-7f3e-4b2a-9d18-2c6f5a0e77bd"),
        "the daemon learns what to --resume from the hook payload"
    );
    assert!(state.resumable);

    // Without WARREN_SOCK it's silently a no-op (claude outside warren).
    let out = Command::new(BIN)
        .args(["hook", "working"])
        .output()
        .unwrap();
    assert!(out.status.success());
}

/// Is that pid still around? (The daemon reaps its child, so a slept agent's
/// process is gone, not a zombie.)
fn pid_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn sleep_stops_the_process_and_keeps_the_agent() {
    let home = TestHome::new("sleep");
    // Announces its own pid, then sits there like an idle claude.
    new_agent(&home, "napper", "printf 'awake as %s\\n' $$; sleep 300");
    let sock = home.sock("napper");

    let (mut viewer, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot { screen, .. } = &snap else {
        unreachable!()
    };
    let mut text = screen_text(screen);
    if !text.contains("awake as") {
        let frame = viewer
            .await_frame(5_000, |m| matches!(m, ToClient::Damage { .. }))
            .expect("agent output");
        let ToClient::Damage { lines, .. } = frame else {
            unreachable!()
        };
        text = lines
            .iter()
            .map(|(_, l)| screen_text(std::slice::from_ref(l)))
            .collect();
    }
    let pid: String = text
        .split("awake as ")
        .nth(1)
        .expect("pid on screen")
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    assert!(pid_alive(&pid), "the agent process should be running");

    viewer.send(&ToDaemon::Sleep);
    let asleep = viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("agent reports itself asleep");
    let ToClient::StateChanged(state) = asleep else {
        unreachable!()
    };
    assert_eq!(state.hook, None, "no process, no lifecycle state");

    // The process is gone — that's the whole point — but the agent is not.
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(&pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !pid_alive(&pid),
        "sleeping must kill the agent's process group"
    );
    assert!(
        sock.exists(),
        "the daemon (and so the tab) outlives its process"
    );

    // A fresh viewer still gets the agent, its metadata and its last screen.
    let (_, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot {
        screen,
        state,
        meta,
        ..
    } = &snap
    else {
        unreachable!()
    };
    assert_eq!(meta.name, "napper");
    assert_eq!(state.power, Power::Asleep);
    assert!(
        screen_text(screen).contains("awake as"),
        "the last frame stays readable"
    );

    // Waking respawns it: same agent, new process.
    viewer.send(&ToDaemon::Wake);
    let frame = viewer
        .await_frame(10_000, |m| match m {
            ToClient::Damage { lines, .. } => lines
                .iter()
                .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("awake as")),
            _ => false,
        })
        .expect("the woken agent paints again");
    let ToClient::Damage { lines, .. } = frame else {
        unreachable!()
    };
    let text: String = lines
        .iter()
        .map(|(_, l)| screen_text(std::slice::from_ref(l)))
        .collect();
    let new_pid: String = text
        .split("awake as ")
        .nth(1)
        .unwrap()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    assert_ne!(new_pid, pid, "wake starts a new process");
    assert!(pid_alive(&new_pid));
}

#[test]
fn a_wake_sent_while_still_falling_asleep_is_not_dropped() {
    let home = TestHome::new("wakemid");
    // Takes its time over SIGTERM, as claude does running its SessionEnd
    // hooks: the window `warren sleep; warren wake` used to fall into.
    new_agent(
        &home,
        "slow",
        "trap 'sleep 1; exit 143' TERM; printf 'up\\r\\n'; while :; do sleep 0.1; done",
    );
    let sock = home.sock("slow");
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);

    viewer.send(&ToDaemon::Sleep);
    viewer
        .await_frame(
            5_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Sleeping),
        )
        .expect("falling asleep");
    viewer.send(&ToDaemon::Wake);
    viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("the sleep completes");
    let woke = viewer.await_frame(10_000, |m| {
        matches!(m, ToClient::StateChanged(s) if matches!(s.power, Power::Waking | Power::Awake))
    });
    assert!(woke.is_some(), "and the wake that came early happens then");
}

#[test]
fn an_agent_stopped_from_outside_sleeps_and_keeps_its_note() {
    let home = TestHome::new("sigterm");
    // Like claude on SIGTERM: exits cleanly, with 128+signal.
    new_agent(
        &home,
        "shutdown",
        "trap 'exit 143' TERM; printf 'awake as %s\\n' $$; while :; do sleep 1; done",
    );
    let sock = home.sock("shutdown");

    // A conversation to come back to, so the agent is written down at all.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-7"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let note = home.dir.join("notes").join("shutdown.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&note)
        .unwrap_or_default()
        .contains("conv-7")
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(note.exists(), "the agent is written down");

    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);
    let frame = viewer.await_frame(5_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("awake as")),
        _ => false,
    });
    let text = match frame {
        Some(ToClient::Damage { lines, .. }) => lines
            .iter()
            .map(|(_, l)| screen_text(std::slice::from_ref(l)))
            .collect::<String>(),
        _ => {
            let (_, snap) = Viewer::attach(&sock, 80, 24);
            let ToClient::Snapshot { screen, .. } = snap else {
                unreachable!()
            };
            screen_text(&screen)
        }
    };
    let pid: String = text
        .split("awake as ")
        .nth(1)
        .expect("pid on screen")
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();

    // The machine is going down: the agent's process is told to stop, and
    // its daemon has not been told yet.
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let asleep = viewer.await_frame(
        10_000,
        |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
    );
    assert!(asleep.is_some(), "a stopped agent goes to sleep");
    std::thread::sleep(Duration::from_millis(300));
    assert!(sock.exists(), "and keeps its tab");
    assert!(note.exists(), "and its note, so a restart brings it back");
}

#[test]
fn an_agent_that_exits_by_itself_is_over() {
    let home = TestHome::new("selfexit");
    // `/exit`: the agent chooses to end.
    new_agent(&home, "done", "sleep 1; exit 0");
    let sock = home.sock("done");
    let deadline = Instant::now() + Duration::from_secs(10);
    while sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !sock.exists(),
        "an agent that exits on its own takes its tab with it"
    );
}

/// Antigravity answers SIGTERM by exiting 0, the same as quitting. When a
/// machine goes down its daemon is sent SIGTERM as well; that, not the exit
/// status, is what has to keep the note. Left alone, the same exit still
/// ends the agent, once the wait is over.
#[test]
fn an_agent_that_exits_0_when_the_machine_goes_down_keeps_its_note() {
    let home = TestHome::new("agyshutdown");
    let agy_like = "trap 'exit 0' TERM; while :; do sleep 0.2; done";
    let start = |name: &str| {
        let out = home
            .warren(agy_like)
            .env("WARREN_SHUTDOWN_GRACE_MS", "3000")
            .args(["new", name])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let sock = home.sock(name);
        let mut hook = Command::new(BIN)
            .env("WARREN_SOCK", &sock)
            .args(["hook", "waiting"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        hook.stdin
            .take()
            .unwrap()
            .write_all(format!(r#"{{"session_id":"conv-{name}"}}"#).as_bytes())
            .unwrap();
        assert!(hook.wait().unwrap().success());
        let note = home.dir.join("notes").join(format!("{name}.json"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !note.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(note.exists(), "{name} is written down");
        let daemon = daemon_pid(name).expect("daemon pid");
        let out = Command::new("pgrep")
            .args(["-P", &daemon])
            .output()
            .unwrap();
        let agent = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .expect("agent pid")
            .to_string();
        (note, daemon, agent)
    };
    let gone = |pid: &str| {
        !Command::new("kill")
            .args(["-0", pid])
            .status()
            .unwrap()
            .success()
    };
    let term = |pid: &str| {
        assert!(
            Command::new("kill")
                .args(["-TERM", pid])
                .status()
                .unwrap()
                .success()
        )
    };

    // Shutdown: the agent hears first and exits 0; its daemon hears a moment later.
    let (note, daemon, agent) = start("downed");
    term(&agent);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gone(&agent) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(1000));
    assert!(
        note.exists(),
        "an agent that exits 0 unasked is not forgotten at once"
    );
    term(&daemon);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gone(&daemon) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gone(&daemon), "the daemon's own SIGTERM ends it");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        std::fs::read_to_string(&note)
            .unwrap_or_default()
            .contains("conv-downed"),
        "and the note is still there for the restart"
    );

    // Quit: the same exit with no shutdown behind it is the agent ending.
    let (note, daemon, agent) = start("quitter");
    term(&agent);
    let deadline = Instant::now() + Duration::from_secs(10);
    while (note.exists() || !gone(&daemon)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!note.exists(), "once the wait is over the agent is over");
    assert!(gone(&daemon), "and its daemon is gone");
}

#[test]
fn keys_typed_at_a_sleeping_agent_land_in_the_resumed_one() {
    let home = TestHome::new("buffer");
    new_agent(&home, "dozy", "cat");
    let sock = home.sock("dozy");
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);

    viewer.send(&ToDaemon::Sleep);
    viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("asleep");

    // Typing at a sleeping agent: the daemon holds the bytes…
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"knock knock\r")));
    assert!(
        viewer
            .await_frame(500, |m| matches!(m, ToClient::Damage { .. }))
            .is_none(),
        "a sleeping agent paints nothing"
    );
    // …and hands them to the process the wake starts.
    viewer.send(&ToDaemon::Wake);
    let frame = viewer.await_frame(10_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("knock knock")),
        _ => false,
    });
    assert!(
        frame.is_some(),
        "buffered keystrokes reach the resumed agent"
    );
}

#[test]
fn a_wake_that_fails_leaves_the_agent_asleep() {
    let home = TestHome::new("badwake");
    // Starts fine; refuses to start again once the marker exists — standing
    // in for a `claude --resume` whose session has gone missing.
    let marker = home.dir.join("no-resume");
    let cmd = format!(
        "if [ -f {m} ]; then printf 'cannot resume\\r\\n'; exit 3; fi; printf 'up\\r\\n'; sleep 300",
        m = marker.display()
    );
    new_agent(&home, "doomed", &cmd);
    let sock = home.sock("doomed");
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);

    viewer.send(&ToDaemon::Sleep);
    viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("asleep");

    std::fs::write(&marker, b"").unwrap();
    viewer.send(&ToDaemon::Wake);

    // The agent tries, fails, and settles back to asleep — with the reason on
    // screen. What it must NOT do is take its own tab down.
    let back = viewer.await_frame(
        10_000,
        |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
    );
    assert!(back.is_some(), "a failed wake falls back to asleep");
    assert!(sock.exists(), "the agent outlives a resume it could not do");

    let (_, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot { screen, state, .. } = &snap else {
        unreachable!()
    };
    assert_eq!(state.power, Power::Asleep);
    assert!(
        screen_text(screen).contains("cannot resume"),
        "claude's own complaint stays readable: {:?}",
        screen_text(screen)
    );

    // And it can still be woken once the problem goes away.
    std::fs::remove_file(&marker).unwrap();
    viewer.send(&ToDaemon::Wake);
    let up = viewer.await_frame(10_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("up")),
        _ => false,
    });
    assert!(
        up.is_some(),
        "the agent comes back when the resume can succeed"
    );
}

#[test]
fn closing_an_agent_just_after_waking_it_still_closes_it() {
    let home = TestHome::new("wakekill");
    new_agent(&home, "brief", "printf 'up\\r\\n'; sleep 300");
    let sock = home.sock("brief");
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);

    viewer.send(&ToDaemon::Sleep);
    viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("asleep");
    viewer.send(&ToDaemon::Wake);
    viewer
        .await_frame(10_000, |m| matches!(m, ToClient::Damage { .. }))
        .expect("awake again");

    // Inside the window where a dying child means "the resume failed" — but
    // this death was asked for, and must close the agent, not re-sleep it.
    viewer.send(&ToDaemon::Kill);
    let exited = viewer.await_frame(10_000, |m| matches!(m, ToClient::Exited { .. }));
    assert!(
        exited.is_some(),
        "kill right after a wake still ends the agent"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!sock.exists(), "and unlinks its socket");
}

#[test]
fn closing_a_sleeping_agent_ends_its_daemon() {
    let home = TestHome::new("sleepkill");
    new_agent(&home, "dozer", "sleep 300");
    let sock = home.sock("dozer");
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);

    viewer.send(&ToDaemon::Sleep);
    viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("asleep");

    // No child means no child exit to end the daemon: Kill has to do it.
    viewer.send(&ToDaemon::Kill);
    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !sock.exists(),
        "closing a sleeping agent must unlink its socket"
    );
}

#[test]
fn stalled_viewer_is_dropped_and_never_blocks_the_daemon() {
    let home = TestHome::new("stall");
    // A chatty agent: continuous output forever.
    new_agent(
        &home,
        "noisy",
        "while :; do printf 'spam %s\\n' $RANDOM; done",
    );
    let sock = home.sock("noisy");

    // Viewer that attaches and then never reads — v0's freeze recipe.
    // (Set the timeout now: macOS rejects setsockopt once the peer drops us.)
    let mut stalled = UnixStream::connect(&sock).unwrap();
    stalled
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stalled
        .write_all(&proto::encode_frame(&ToDaemon::Attach { cols: 80, rows: 24 }).unwrap())
        .unwrap();

    // While the stalled viewer's queue fills, the daemon must keep serving:
    // repeated Queries and a live attach all work throughout.
    let busy_until = Instant::now() + Duration::from_secs(3);
    let mut queries = 0;
    while Instant::now() < busy_until {
        let mut v = Viewer::connect(&sock);
        v.send(&ToDaemon::Query);
        let meta = v.await_frame(2_000, |m| matches!(m, ToClient::MetaChanged(_)));
        assert!(
            meta.is_some(),
            "daemon answers Query #{queries} while a viewer stalls"
        );
        queries += 1;
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        queries >= 10,
        "daemon stayed responsive ({queries} queries)"
    );

    // The stalled connection got dropped at the cap (read returns EOF).
    let mut drain = vec![0u8; 1 << 20];
    let mut got_eof = false;
    loop {
        match stalled.read(&mut drain) {
            Ok(0) => {
                got_eof = true;
                break;
            }
            Ok(_) => {} // the bytes queued before the drop
            Err(_) => break,
        }
    }
    assert!(got_eof, "stalled viewer disconnected by the daemon");

    // A fresh attach still gets a clean snapshot afterwards.
    let (_, snap) = Viewer::attach(&sock, 80, 24);
    assert!(matches!(snap, ToClient::Snapshot { .. }));
}

#[test]
fn title_sync_policy() {
    let home = TestHome::new("title");
    // Claude-style title with a leading spinner glyph; then the idle title.
    new_agent(
        &home,
        "titled",
        "printf '\\033]0;\\xe2\\x9c\\xb3 Fix the bug\\007'; sleep 0.3; printf '\\033]0;Claude Code\\007'; cat",
    );
    let sock = home.sock("titled");

    // The title may land before any viewer attaches, so poll snapshots:
    // spinner glyph stripped, task title mirrored.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut display = String::new();
    while Instant::now() < deadline {
        let (_, snap) = Viewer::attach(&sock, 80, 24);
        let ToClient::Snapshot { meta, .. } = snap else {
            unreachable!()
        };
        display = meta.display;
        if display == "Fix the bug" {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        display, "Fix the bug",
        "title mirrored with spinner stripped"
    );
    // The idle title ("Claude Code", emitted 300ms in) must NOT overwrite it.
    std::thread::sleep(Duration::from_millis(600));
    let (_, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot { meta, .. } = snap else {
        unreachable!()
    };
    assert_eq!(meta.display, "Fix the bug", "idle title ignored");
}

#[test]
fn pinned_name_resists_title_sync() {
    let home = TestHome::new("pin");
    new_agent(
        &home,
        "pinned",
        "sleep 0.4; printf '\\033]0;Sneaky title\\007'; cat",
    );
    let sock = home.sock("pinned");

    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);
    viewer.send(&ToDaemon::SetMeta {
        name: Some("my-name".into()),
        color: None,
        pinned: Some(true),
        slot: None,
        retitle: false,
    });
    let renamed = viewer.await_frame(
        5_000,
        |m| matches!(m, ToClient::MetaChanged(meta) if meta.display == "my-name" && meta.pinned),
    );
    assert!(renamed.is_some(), "manual rename lands");

    // Give the title plenty of time to arrive after the rename.
    std::thread::sleep(Duration::from_millis(800));
    let (_, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot { meta, .. } = snap else {
        unreachable!()
    };
    assert_eq!(
        meta.display, "my-name",
        "pinned name wins over Claude's title"
    );
}

#[test]
fn mouse_forwarded_only_when_subscribed() {
    let home = TestHome::new("mouse");
    // The app subscribes to drag tracking + SGR by WRITING the DECSET (only
    // app output reaches the emulator); cat -v then makes the forwarded
    // mouse bytes visible on screen.
    new_agent(&home, "mousey", "printf '\\033[?1002h\\033[?1006h'; cat -v");
    let sock = home.sock("mousey");
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);

    // Wait until the daemon reports the subscription, so the click can't race
    // the app's DECSET. (Snapshot may already carry it; ask fresh.)
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (_, snap) = Viewer::attach(&sock, 80, 24);
        let ToClient::Snapshot { mouse, .. } = snap else {
            unreachable!()
        };
        if mouse == proto::MouseProto::Drag {
            break;
        }
        assert!(Instant::now() < deadline, "agent never subscribed to mouse");
        std::thread::sleep(Duration::from_millis(50));
    }
    viewer.send(&ToDaemon::Mouse {
        kind: proto::MouseKind::Down(0),
        col: 4,
        row: 2,
        mods: 0,
    });

    // cat -v echoes the click's SGR encoding: ^[[<0;5;3M.
    let damage = viewer.await_frame(5_000, |m| {
        matches!(m, ToClient::Damage { lines, .. }
            if lines.iter().any(|(_, l)| l.0.iter().any(|s| s.text.contains("[<0;5;3M"))))
    });
    assert!(
        damage.is_some(),
        "subscribed click reaches the app, SGR-encoded"
    );
}

#[test]
fn unique_names_and_slots() {
    let home = TestHome::new("uniq");
    new_agent(&home, "twin", "cat");
    new_agent(&home, "twin", "cat");
    let out = home.warren("unused").arg("ls").output().unwrap();
    let ls = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(ls.contains("twin"), "{ls}");
    assert!(ls.contains("twin-2"), "auto-suffixed name: {ls}");
    assert!(home.sock("twin").exists() && home.sock("twin-2").exists());
}

#[test]
fn big_frame_tail_flushes_while_daemon_is_idle() {
    // Regression: a Damage frame bigger than the socket buffer (8KiB on
    // macOS) hits WouldBlock mid-write; the tail sits in the conn queue. The
    // daemon must arm writable interest BEFORE sleeping, or the tail waits
    // for the next unrelated event and every viewer renders one redraw
    // behind, "unstuck" by each keypress.
    let home = TestHome::new("bigframe");

    // One burst of 1200 cells, every one a different color, so RLE can't
    // merge spans and the encoded frame is far larger than the socket
    // buffers (yet under the 64KiB test out-cap: overflow must NOT trip).
    let mut burst = String::new();
    for i in 0..1200u32 {
        burst.push_str(&format!("\x1b[38;5;{}mX", i % 256));
    }
    burst.push_str("\x1b[0m");
    let payload = home.dir.join("burst");
    std::fs::write(&payload, burst).unwrap();

    // The delay guarantees the burst lands AFTER the attach snapshot, in one
    // coalesced flush, while the viewer below is deliberately not reading.
    new_agent(
        &home,
        "big",
        &format!("sleep 1; cat {}; sleep 30", payload.display()),
    );

    let (mut viewer, _snap) = Viewer::attach(&home.sock("big"), 120, 30);

    // Don't read while the daemon flushes: the kernel buffers ~16KiB, the
    // daemon queues the rest and goes to sleep — the child stays silent and
    // we send nothing, so writability is the ONLY thing that can wake it.
    std::thread::sleep(Duration::from_millis(2500));

    let seen = std::cell::Cell::new(0usize);
    let done = viewer.await_frame(5_000, |m| {
        let text: String = match m {
            ToClient::Damage { lines, .. } => lines
                .iter()
                .flat_map(|(_, l)| l.0.iter())
                .map(|s| s.text.as_str())
                .collect(),
            ToClient::Snapshot { screen, .. } => screen_text(screen),
            _ => return false,
        };
        seen.set(seen.get() + text.matches('X').count());
        seen.get() >= 1200
    });
    assert!(
        done.is_some(),
        "frame tail never arrived (got {}/1200 cells): daemon slept without writable interest",
        seen.get()
    );
}
// Scratch discriminator: is the DAEMON slow to deliver an input-triggered
// burst to a continuously-reading viewer? (The C-g-opens-editor shape.)

#[test]
fn input_triggered_burst_arrives_promptly() {
    let home = TestHome::new("trigburst");
    // Each input line triggers 600 distinct-color cells (~30KB encoded).
    new_agent(
        &home,
        "trig",
        "while read x; do i=0; while [ $i -lt 600 ]; do printf '\\033[38;5;%dmY' $((i%256)); i=$((i+1)); done; printf '\\033[0m\\n'; done",
    );
    let (mut viewer, _snap) = Viewer::attach(&home.sock("trig"), 120, 30);
    std::thread::sleep(Duration::from_millis(300)); // let the shell reach read

    for round in 1..=3 {
        let t0 = Instant::now();
        viewer.send(&ToDaemon::Input(proto::b64_encode(b"\n")));
        let seen = std::cell::Cell::new(0usize);
        let done = viewer.await_frame(4_000, |m| {
            let text: String = match m {
                ToClient::Damage { lines, .. } => lines
                    .iter()
                    .flat_map(|(_, l)| l.0.iter())
                    .map(|s| s.text.as_str())
                    .collect(),
                ToClient::Snapshot { screen, .. } => screen_text(screen),
                _ => return false,
            };
            seen.set(seen.get() + text.matches('Y').count());
            seen.get() >= 600
        });
        let ms = t0.elapsed().as_millis();
        assert!(
            done.is_some(),
            "round {round}: burst never arrived ({}Y)",
            seen.get()
        );
        assert!(
            ms < 1500,
            "round {round}: burst took {ms}ms — daemon-side stall"
        );
    }
}

/// End-to-end: a REAL dashboard showing agents from two machines at once.
///
/// The far machine is this one wearing a different WARREN_HOME, reached
/// through a stand-in for ssh (WARREN_SSH) that runs the command here. That
/// exercises everything but the network itself: the roster, a `warren __pipe`
/// per agent, the socketpair each becomes, and the sidebar that has to number
/// folders straight through both machines.
#[test]
fn a_second_machine_shares_the_sidebar() {
    let far = TestHome::new("far");
    let near = TestHome::new("near");
    let outer = TestHome::new("nearout");

    // Two directories over there, one here.
    new_agent_in(&far, "spork", &far.dir.join("Games"), "sleep 300");
    new_agent_in(&far, "terrain", &far.dir.join("Games"), "sleep 300");
    new_agent_in(&far, "grader", &far.dir.join("Courses"), "sleep 300");
    new_agent_in(&near, "svm", &near.dir.join("Research"), "sleep 300");

    // The near machine is told where the far one is.
    std::fs::write(near.dir.join("hosts"), format!("faraway  {BIN}\n")).unwrap();

    // ssh, for the purposes of this test: drop the destination, run the rest
    // here against the far machine's home.
    let shim = near.dir.join("fake-ssh");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nshift\nexec env WARREN_HOME={} WARREN_AGENT_CMD='sleep 300' \"$@\"\n",
            far.dir.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dash_cmd = format!(
        "WARREN_HOME={} WARREN_SSH={} {} up",
        near.dir.display(),
        shim.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    let apply = |grid: &std::cell::RefCell<Vec<String>>, m: &ToClient| {
        let mut g = grid.borrow_mut();
        match m {
            ToClient::Snapshot { screen, .. } => {
                *g = screen
                    .iter()
                    .map(|l| l.0.iter().map(|s| s.text.as_str()).collect())
                    .collect();
            }
            ToClient::Damage { lines, .. } => {
                for (row, line) in lines {
                    let r = *row as usize;
                    if g.len() <= r {
                        g.resize(r + 1, String::new());
                    }
                    g[r] = line.0.iter().map(|s| s.text.as_str()).collect();
                }
            }
            _ => {}
        }
    };
    apply(&grid, &snap);
    fn sidebar(grid: &std::cell::RefCell<Vec<String>>) -> Vec<String> {
        grid.borrow()
            .iter()
            .map(|r| {
                r.chars()
                    .take(23)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    // Everything from both machines, in one list.
    let up = viewer.await_frame(20_000, |m| {
        apply(&grid, m);
        let rows = sidebar(&grid);
        rows.iter().any(|r| r.contains("grader")) && rows.iter().any(|r| r.contains("svm"))
    });
    assert!(
        up.is_some(),
        "both machines' agents arrived: {:?}",
        sidebar(&grid)
    );

    let rows = sidebar(&grid);
    let faraway = rows
        .iter()
        .position(|r| r.trim() == "faraway")
        .expect("a heading for the far machine");
    let here = rows.iter().position(|r| r.contains("Research/")).unwrap();
    assert!(here < faraway, "this machine comes first: {rows:?}");
    // Folder numbers run straight through, so two digits still reach any of
    // them — 1 is local, 2 and 3 are one machine away.
    assert!(rows.iter().any(|r| r.trim() == "1 Research/"), "{rows:?}");
    assert!(rows.iter().any(|r| r.trim() == "2 Games/"), "{rows:?}");
    assert!(rows.iter().any(|r| r.trim() == "3 Courses/"), "{rows:?}");
    // And the sidebar says nothing about which machine an agent is on beyond
    // the heading it sits under.
    assert!(
        !rows.iter().any(|r| r.contains("faraway:")),
        "no host tags on rows: {rows:?}"
    );

    // ^Space 2 1 reaches an agent on the other machine.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x0021")));
    let landed = viewer.await_frame(10_000, |m| {
        apply(&grid, m);
        grid.borrow()
            .last()
            .map(|s| s.contains("spork"))
            .unwrap_or(false)
    });
    assert!(
        landed.is_some(),
        "two digits crossed the machine: {:?}",
        grid.borrow().last()
    );
}

/// End-to-end, on a REAL dashboard: agents are grouped into folders by their
/// working directory, `^Space <folder> <agent>` reaches one, and clicking a
/// folder header folds that directory away.
#[test]
fn sidebar_groups_agents_by_directory_and_two_digits_navigate() {
    let inner = TestHome::new("folders");
    let research = inner.dir.join("Research");
    let phylogen = inner.dir.join("Developer").join("Phylogen");
    new_agent_in(&inner, "svm", &research, "sleep 300");
    new_agent_in(&inner, "splitr", &research, "sleep 300");
    new_agent_in(&inner, "phylo", &phylogen, "sleep 300");

    let outer = TestHome::new("foldersout");
    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    let apply = |grid: &std::cell::RefCell<Vec<String>>, m: &ToClient| {
        let mut g = grid.borrow_mut();
        match m {
            ToClient::Snapshot { screen, .. } => {
                *g = screen
                    .iter()
                    .map(|l| l.0.iter().map(|s| s.text.as_str()).collect())
                    .collect();
            }
            ToClient::Damage { lines, .. } => {
                for (row, line) in lines {
                    let r = *row as usize;
                    if g.len() <= r {
                        g.resize(r + 1, String::new());
                    }
                    g[r] = line.0.iter().map(|s| s.text.as_str()).collect();
                }
            }
            _ => {}
        }
    };
    apply(&grid, &snap);
    /// The sidebar column only, trimmed.
    fn sidebar(grid: &std::cell::RefCell<Vec<String>>) -> Vec<String> {
        grid.borrow()
            .iter()
            .map(|r| {
                r.chars()
                    .take(23)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    let up = viewer.await_frame(15_000, |m| {
        apply(&grid, m);
        sidebar(&grid).iter().any(|r| r.contains("Phylogen/"))
    });
    assert!(
        up.is_some(),
        "dashboard came up with folders: {:?}",
        sidebar(&grid)
    );

    // A folder is the directory itself, named by its own last component —
    // never the path that got you there.
    let rows = sidebar(&grid);
    let research_row = rows.iter().position(|r| r.contains("Research/")).unwrap();
    assert_eq!(rows[research_row].trim(), "1 Research/");
    assert!(rows[research_row + 1].contains("├ 1 svm"), "{rows:?}");
    assert!(rows[research_row + 2].contains("└ 2 splitr"), "{rows:?}");
    let phylo_row = rows.iter().position(|r| r.contains("Phylogen/")).unwrap();
    assert_eq!(rows[phylo_row].trim(), "2 Phylogen/");
    assert!(rows[phylo_row + 1].contains("└ 1 phylo"), "{rows:?}");
    assert!(
        !rows
            .iter()
            .any(|r| r.contains(&inner.dir.display().to_string())),
        "no full paths in the sidebar: {rows:?}"
    );

    // ^Space 1 2 — folder one, agent two.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x001")));
    let armed = viewer.await_frame(5_000, |m| {
        apply(&grid, m);
        grid.borrow()
            .last()
            .map(|s| s.contains("go to  1 Research/"))
            .unwrap_or(false)
    });
    assert!(
        armed.is_some(),
        "first digit arms the folder: {:?}",
        grid.borrow().last()
    );
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"2")));
    let landed = viewer.await_frame(5_000, |m| {
        apply(&grid, m);
        grid.borrow()
            .last()
            .map(|s| s.contains("splitr"))
            .unwrap_or(false)
    });
    assert!(
        landed.is_some(),
        "second digit lands on it: {:?}",
        grid.borrow().last()
    );

    // Click the folder header: the directory folds away, agents keep running.
    viewer.send(&ToDaemon::Mouse {
        kind: MouseKind::Down(0),
        col: 3,
        row: research_row as u16,
        mods: 0,
    });
    viewer.send(&ToDaemon::Mouse {
        kind: MouseKind::Up(0),
        col: 3,
        row: research_row as u16,
        mods: 0,
    });
    let folded = viewer.await_frame(5_000, |m| {
        apply(&grid, m);
        let rows = sidebar(&grid);
        rows.iter()
            .any(|r| r.contains("Research/") && r.contains('▸'))
            && !rows.iter().any(|r| r.contains("svm"))
    });
    assert!(
        folded.is_some(),
        "clicking a folder folds it: {:?}",
        sidebar(&grid)
    );

    // And opens it again.
    viewer.send(&ToDaemon::Mouse {
        kind: MouseKind::Down(0),
        col: 3,
        row: research_row as u16,
        mods: 0,
    });
    viewer.send(&ToDaemon::Mouse {
        kind: MouseKind::Up(0),
        col: 3,
        row: research_row as u16,
        mods: 0,
    });
    let opened = viewer.await_frame(5_000, |m| {
        apply(&grid, m);
        sidebar(&grid).iter().any(|r| r.contains("svm"))
    });
    assert!(
        opened.is_some(),
        "clicking again opens it: {:?}",
        sidebar(&grid)
    );
}

/// End-to-end: a REAL dashboard (running as an agent under an outer daemon,
/// which provides its pty) viewing an inner agent that bursts a vis-like
/// screen (alt-screen toggle + 600 colored cells) when poked. The burst must
/// render on the dashboard's actual output WITHOUT any further keypress.
#[test]
fn dashboard_paints_triggered_burst_without_extra_keys() {
    let inner = TestHome::new("e2ein");
    new_agent(
        &inner,
        "trig",
        "while read x; do printf '\\033[?1049l\\033[?1049h'; i=0; while [ $i -lt 600 ]; do printf '\\033[38;5;%dmY' $((i%256)); i=$((i+1)); done; printf '\\033[0m'; done",
    );

    let outer = TestHome::new("e2eout");
    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);

    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 140, 40);

    // Local model of the dashboard's screen: apply Snapshot/Damage rows.
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    let apply = |grid: &std::cell::RefCell<Vec<String>>, m: &ToClient| {
        let mut g = grid.borrow_mut();
        match m {
            ToClient::Snapshot { screen, .. } => {
                *g = screen
                    .iter()
                    .map(|l| l.0.iter().map(|s| s.text.as_str()).collect())
                    .collect();
            }
            ToClient::Damage { lines, .. } => {
                for (row, line) in lines {
                    let r = *row as usize;
                    if g.len() <= r {
                        g.resize(r + 1, String::new());
                    }
                    g[r] = line.0.iter().map(|s| s.text.as_str()).collect();
                }
            }
            _ => {}
        }
    };
    apply(&grid, &snap);

    // Wait for the dashboard to attach the inner agent (sidebar shows it).
    let up = viewer.await_frame(10_000, |m| {
        apply(&grid, m);
        grid.borrow().iter().any(|r| r.contains("trig"))
    });
    assert!(up.is_some(), "dashboard came up showing the inner agent");

    // The C-g moment: one key through the whole stack.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\r")));
    let t0 = Instant::now();
    let drawn = viewer.await_frame(5_000, |m| {
        apply(&grid, m);
        grid.borrow()
            .iter()
            .map(|r| r.matches('Y').count())
            .sum::<usize>()
            >= 300
    });
    let ms = t0.elapsed().as_millis();
    eprintln!("burst rendered by the dashboard in {ms}ms");
    assert!(
        drawn.is_some(),
        "dashboard never painted the burst without another key"
    );
    assert!(
        ms < 2000,
        "dashboard took {ms}ms to paint an input-triggered burst"
    );
}

/// A machine with nothing running on it is still a machine that answered.
/// The roster reports an empty list as a list, so the sidebar stops saying
/// "connecting…" about a machine that is connected — which is what it would
/// say if the ssh had never landed at all. A quiet machine then keeps no
/// heading, which is the rule for any machine with nothing on it.
#[test]
fn a_machine_with_no_agents_still_says_it_is_there() {
    let far = TestHome::new("emptyfar");
    let near = TestHome::new("emptynear");
    let outer = TestHome::new("emptyout");

    // Nothing over there at all; one agent here so the sidebar has a shape.
    new_agent_in(&near, "svm", &near.dir.join("Research"), "sleep 300");
    std::fs::create_dir_all(far.dir.join("run")).unwrap();
    std::fs::write(near.dir.join("hosts"), format!("faraway  {BIN}\n")).unwrap();

    let shim = fake_ssh(&near, &far);
    let dash_cmd = format!(
        "WARREN_HOME={} WARREN_SSH={} {} up",
        near.dir.display(),
        shim.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    // Give it well past a roster tick to say "connecting…" if it were going
    // to: the sidebar is up, and what matters is what it settles on.
    let settled = viewer.await_frame(20_000, |m| {
        apply_frame(&grid, m);
        let rows = sidebar_of(&grid);
        rows.iter().any(|r| r.contains("Research/")) && !rows.iter().any(|r| r.contains("faraway"))
    });
    assert!(
        settled.is_some(),
        "no word about connecting: {:?}",
        sidebar_of(&grid)
    );

    // And it stays that way — the roster is current, not merely unheard.
    std::thread::sleep(Duration::from_millis(2_500));
    let _ = viewer.await_frame(500, |m| {
        apply_frame(&grid, m);
        false
    });
    let rows = sidebar_of(&grid);
    assert!(
        !rows
            .iter()
            .any(|r| r.contains("connecting") || r.contains("reconnecting")),
        "an answering machine says nothing about connecting: {rows:?}"
    );
}

/// The new-agent form's first field is the machine, and picking one sends
/// the whole form there: `warren new` runs on that machine, which names the
/// agent and gives it a slot, and the row arrives in its next roster. The
/// near machine gains nothing at all.
#[test]
fn the_form_creates_an_agent_on_another_machine() {
    let far = TestHome::new("mkfar");
    let near = TestHome::new("mknear");
    let outer = TestHome::new("mkout");

    new_agent_in(&far, "spork", &far.dir.join("Games"), "sleep 300");
    new_agent_in(&near, "svm", &near.dir.join("Research"), "sleep 300");
    let burrow = far.dir.join("Burrow");
    std::fs::create_dir_all(&burrow).unwrap();
    std::fs::write(near.dir.join("hosts"), format!("faraway  {BIN}\n")).unwrap();

    let shim = fake_ssh(&near, &far);
    let dash_cmd = format!(
        "WARREN_HOME={} WARREN_SSH={} {} up",
        near.dir.display(),
        shim.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(20_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(|r| r.contains("spork"))
    });
    assert!(
        up.is_some(),
        "both machines are up: {:?}",
        sidebar_of(&grid)
    );

    // ^Space n opens the form; Machine leads it, and `l` moves off "here".
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x00n")));
    let form = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("Machine"))
    });
    assert!(
        form.is_some(),
        "the form offers a machine: {:?}",
        grid.borrow().clone()
    );
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"l")));
    let picked = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .iter()
            .any(|r| r.contains("new claude agent on faraway"))
    });
    assert!(
        picked.is_some(),
        "the form says where it will run: {:?}",
        grid.borrow().clone()
    );

    // Tab to Title, name it, Tab to Root dir, clear the `~` the machine
    // switch left there, and give it one over on the far side.
    let mut keys: Vec<u8> = b"\t\t\tremote-made\t".to_vec();
    keys.extend([0x7f; 4]); // backspace out "~"
    keys.extend(burrow.to_str().unwrap().as_bytes());
    keys.push(b'\r');
    viewer.send(&ToDaemon::Input(proto::b64_encode(&keys)));

    let made = viewer.await_frame(25_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(|r| r.contains("remote-made"))
    });
    assert!(
        made.is_some(),
        "the agent arrived from over there: {:?}",
        sidebar_of(&grid)
    );

    let rows = sidebar_of(&grid);
    let faraway = rows
        .iter()
        .position(|r| r.trim() == "faraway")
        .expect("a heading for the far machine");
    let made_at = rows.iter().position(|r| r.contains("remote-made")).unwrap();
    assert!(made_at > faraway, "it belongs to the far machine: {rows:?}");
    assert!(
        rows.iter().any(|r| r.contains("Burrow/")),
        "in the directory asked for: {rows:?}"
    );

    // And it really is over there: this machine's run dir never saw it.
    let here: Vec<String> = std::fs::read_dir(near.dir.join("run"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        here,
        vec!["svm.sock".to_string()],
        "nothing was created here: {here:?}"
    );
    let there = std::fs::read_dir(far.dir.join("run"))
        .unwrap()
        .flatten()
        .count();
    assert_eq!(there, 2, "spork and the new one, over there");
}

/// The new-agent form is as clickable as the sidebar: a chip picks its
/// option, a field row takes the cursor, and neither needs the keyboard to
/// have found it first.
#[test]
fn the_new_agent_form_answers_the_mouse() {
    let far = TestHome::new("mousefar");
    let near = TestHome::new("mousenear");
    let outer = TestHome::new("mouseout");

    new_agent_in(&far, "spork", &far.dir.join("Games"), "sleep 300");
    new_agent_in(&near, "svm", &near.dir.join("Research"), "sleep 300");
    std::fs::write(near.dir.join("hosts"), format!("faraway  {BIN}\n")).unwrap();

    let shim = fake_ssh(&near, &far);
    let dash_cmd = format!(
        "WARREN_HOME={} WARREN_SSH={} {} up",
        near.dir.display(),
        shim.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 24);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(20_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(|r| r.contains("spork"))
    });
    assert!(
        up.is_some(),
        "both machines are up: {:?}",
        sidebar_of(&grid)
    );

    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x00n")));
    let form = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("[ faraway ]"))
    });
    assert!(
        form.is_some(),
        "the machine chips are drawn: {:?}",
        grid.borrow().clone()
    );

    // Click the far machine's chip, wherever the form happened to draw it.
    let (row, col) = find_in_grid(&grid, "[ faraway ]").expect("the faraway chip is on screen");
    click(&mut viewer, row + 1, col + 2); // inside the chip, 1-based
    let picked = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .iter()
            .any(|r| r.contains("new claude agent on faraway"))
    });
    assert!(
        picked.is_some(),
        "clicking a chip picks it: {:?}",
        grid.borrow().clone()
    );

    // Click a text field: the cursor goes there, with no tabbing to reach it.
    let (row, _) = find_in_grid(&grid, "Sys prompt").expect("the field is on screen");
    click(&mut viewer, row + 1, 30);
    let moved = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .get(row)
            .map(|r| r.contains("Sys prompt") && r.trim_end().ends_with('\u{2588}'))
            .unwrap_or(false)
    });
    assert!(
        moved.is_some(),
        "clicking a field focuses it: {:?}",
        grid.borrow().get(row)
    );
}

/// Where a string sits on the dashboard's screen, 0-based.
fn find_in_grid(grid: &std::cell::RefCell<Vec<String>>, needle: &str) -> Option<(usize, usize)> {
    grid.borrow()
        .iter()
        .enumerate()
        .find_map(|(r, line)| line.find(needle).map(|c| (r, line[..c].chars().count())))
}

/// One left-button click, as a terminal reports it: SGR, 1-based.
fn click(viewer: &mut Viewer, row: usize, col: usize) {
    let press = format!("\x1b[<0;{col};{row}M");
    let release = format!("\x1b[<0;{col};{row}m");
    viewer.send(&ToDaemon::Input(proto::b64_encode(press.as_bytes())));
    viewer.send(&ToDaemon::Input(proto::b64_encode(release.as_bytes())));
}

/// ^Z is warren's, in either mode. Typed at an agent it would be the tty's
/// own SUSP — the harness stops, the daemon is still holding a process that
/// answers nothing, and the tab is neither awake nor resumable. Sleeping is
/// what someone reaching for ^Z wants anyway, and it can be woken.
#[test]
fn ctrl_z_sleeps_the_agent_instead_of_suspending_it() {
    let home = TestHome::new("ctrlz");
    // Announces its pid, then sits there like an idle harness.
    new_agent_in(
        &home,
        "napper",
        &home.dir.join("Burrow"),
        "printf 'awake as %s\\n' $$; sleep 300",
    );

    // Sleep needs a session to resume, which is what the hooks report.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", home.sock("napper"))
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"deadbeef"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success(), "the hook must exit 0");

    let outer = TestHome::new("ctrlzout");
    let dash_cmd = format!("WARREN_HOME={} {} up", home.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("awake as"))
    });
    assert!(
        up.is_some(),
        "the agent is up and painting: {:?}",
        grid.borrow().clone()
    );
    let text: String = grid.borrow().concat();
    let pid: String = text
        .split("awake as ")
        .nth(1)
        .expect("pid on screen")
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    assert!(pid_alive(&pid), "the agent's process is running");

    // CLAUDE mode, where every other key goes straight to the agent.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1a")));
    let slept = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(|r| r.contains("napper z"))
    });
    assert!(
        slept.is_some(),
        "the row says it is asleep: {:?}",
        sidebar_of(&grid)
    );
    assert!(!pid_alive(&pid), "the process is gone, not stopped");

    // And it wakes the same way, from NORMAL this time.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x00\x1a")));
    let woke = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        !sidebar_of(&grid).iter().any(|r| r.contains("napper z"))
    });
    assert!(woke.is_some(), "^Z woke it again: {:?}", sidebar_of(&grid));
}

/// What a harness leaves on the primary screen is history, and warren is the
/// terminal it left it in: the wheel reads it back. OMP flushes a finished
/// turn up there in one go, so this is the view that matters — and typing,
/// or the next turn starting, puts you back on the live screen.
#[test]
fn the_wheel_reads_the_scrollback_when_the_turn_is_over() {
    let home = TestHome::new("scroll");
    // Forty lines, a quiet spell, then a second "turn".
    new_agent(
        &home,
        "reader",
        "for i in $(seq 1 40); do echo \"line $i\"; done; sleep 12; echo 'TURN TWO'; sleep 300",
    );
    let (mut viewer, snap) = Viewer::attach(&home.sock("reader"), 60, 10);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    // The burst races the attach: it is either already in the snapshot or
    // lands as the damage right after.
    let done = grid.borrow().iter().any(|r| r.contains("line 40"))
        || viewer
            .await_frame(10_000, |m| {
                apply_frame(&grid, m);
                grid.borrow().iter().any(|r| r.contains("line 40"))
            })
            .is_some();
    assert!(
        done,
        "the first burst finished: {:?}",
        grid.borrow().clone()
    );
    // Ten rows: the early lines are long gone from the screen.
    assert!(
        !grid.borrow().iter().any(|r| r.contains("line 5")),
        "{:?}",
        grid.borrow().clone()
    );

    // Wait out the busy heuristic — this is the "turn is over" the rule is
    // about — then wheel up.
    std::thread::sleep(Duration::from_millis(1_800));
    // Three lines a notch, the way a terminal does it, so this is a dozen
    // notches back up a thirty-line history — it clamps at the top.
    for _ in 0..12 {
        viewer.send(&ToDaemon::Mouse {
            kind: MouseKind::WheelUp,
            col: 10,
            row: 5,
            mods: 0,
        });
    }
    let back = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("line 5"))
    });
    assert!(
        back.is_some(),
        "the wheel reached the scrollback: {:?}",
        grid.borrow().clone()
    );
    // A viewer reading history is shown no cursor: it is down on the live
    // screen, where this viewer is not looking.
    if let Some(ToClient::Snapshot { cursor_visible, .. }) = back {
        assert!(!cursor_visible, "no cursor while reading history");
    }

    // The next turn starts: no scrolling while it works, so the view comes
    // back down on its own.
    let live = viewer.await_frame(20_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("TURN TWO"))
    });
    assert!(
        live.is_some(),
        "a turn starting ends the scroll: {:?}",
        grid.borrow().clone()
    );
}

/// No scrolling while it works. Mid-turn a harness repaints a live region,
/// so what went past the top is not in the scrollback yet — the wheel must
/// not freeze the view on a history that has nothing in it.
#[test]
fn the_wheel_does_nothing_while_the_agent_is_working() {
    let home = TestHome::new("scrollbusy");
    // Never stops printing: busy by the same heuristic the sidebar uses.
    new_agent(
        &home,
        "chatty",
        "i=0; while :; do i=$((i+1)); echo \"tick $i\"; sleep 0.2; done",
    );
    let (mut viewer, snap) = Viewer::attach(&home.sock("chatty"), 60, 10);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let running = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        highest_tick(&grid) >= 8
    });
    assert!(
        running.is_some(),
        "it is working: {:?}",
        grid.borrow().clone()
    );

    let at_wheel = highest_tick(&grid);
    for _ in 0..6 {
        viewer.send(&ToDaemon::Mouse {
            kind: MouseKind::WheelUp,
            col: 10,
            row: 5,
            mods: 0,
        });
    }
    // The view stays live: new ticks keep arriving rather than the viewer
    // being parked on a frozen screen.
    let still_live = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        highest_tick(&grid) > at_wheel + 3
    });
    assert!(
        still_live.is_some(),
        "the wheel left the live view alone: at wheel {at_wheel}, now {}",
        highest_tick(&grid)
    );
}

/// The biggest "tick N" currently on screen.
fn highest_tick(grid: &std::cell::RefCell<Vec<String>>) -> u32 {
    grid.borrow()
        .iter()
        .filter_map(|r| r.split("tick ").nth(1))
        .filter_map(|rest| {
            let n: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            n.parse().ok()
        })
        .max()
        .unwrap_or(0)
}

/// A flick of the wheel goes as far as it was flicked. The answer to a
/// scroll is a snapshot, and a snapshot used to be counted as the agent
/// having produced output — so the first notch made the dashboard believe a
/// turn had started and it refused the rest of the flick for a second and a
/// half. Through a real dashboard, because that is where the gate lives.
#[test]
fn a_flick_of_the_wheel_scrolls_further_than_one_notch() {
    let inner = TestHome::new("flick");
    new_agent_in(
        &inner,
        "pager",
        &inner.dir.join("Burrow"),
        "for i in $(seq 1 200); do echo \"line $i\"; done; sleep 300",
    );

    let outer = TestHome::new("flickout");
    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 24);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = grid.borrow().iter().any(|r| r.contains("line 200"))
        || viewer
            .await_frame(15_000, |m| {
                apply_frame(&grid, m);
                grid.borrow().iter().any(|r| r.contains("line 200"))
            })
            .is_some();
    assert!(up, "the agent painted: {:?}", grid.borrow().clone());

    // Past the busy window, so the turn counts as over.
    std::thread::sleep(Duration::from_millis(1_800));
    let before = topmost_line(&grid);
    assert!(
        before > 0,
        "a live view to scroll from: {:?}",
        grid.borrow().clone()
    );

    // Eight notches spread over a flick's worth of time, which is what a
    // trackpad sends — the answer to one notch lands before the next is
    // typed, and that answer must not read as the agent going back to work.
    for _ in 0..8 {
        viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1b[<64;50;10M")));
        std::thread::sleep(Duration::from_millis(100));
    }
    let moved = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        let now = topmost_line(&grid);
        now > 0 && before - now >= 12
    });
    assert!(
        moved.is_some(),
        "the whole flick landed: from line {before} to line {} ({:?})",
        topmost_line(&grid),
        sidebar_of(&grid).first()
    );
}

/// The lowest "line N" visible in the pane, 0 if none.
fn topmost_line(grid: &std::cell::RefCell<Vec<String>>) -> u32 {
    grid.borrow()
        .iter()
        .filter_map(|r| r.split("line ").nth(1))
        .filter_map(|rest| {
            let n: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            n.parse().ok()
        })
        .min()
        .unwrap_or(0)
}

/// Asking for an agent in a directory nobody has made yet is how you say you
/// want that directory — and the agent has to really be in it. The pty spawn
/// ignores a working directory it cannot enter, so getting this wrong once
/// meant an agent running in `/` while its row named somewhere else.
#[test]
fn a_directory_that_is_not_there_yet_is_made_and_used() {
    let home = TestHome::new("mkdir");
    let fresh = home.dir.join("Developer").join("brand-new");
    assert!(!fresh.exists(), "not there to begin with");

    let out = home
        .warren("pwd; sleep 300")
        .args(["new", "fresh", fresh.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fresh.is_dir(), "the directory was made");

    // The agent says where it is, in its own voice.
    let (mut viewer, snap) = Viewer::attach(&home.sock("fresh"), 80, 10);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let says = grid.borrow().iter().any(|r| r.contains("brand-new"))
        || viewer
            .await_frame(10_000, |m| {
                apply_frame(&grid, m);
                grid.borrow().iter().any(|r| r.contains("brand-new"))
            })
            .is_some();
    assert!(
        says,
        "the agent is in the directory it was given: {:?}",
        grid.borrow().clone()
    );
    assert!(
        !grid.borrow().iter().any(|r| r.trim() == "/"),
        "and not in the root of the disk: {:?}",
        grid.borrow().clone()
    );
}

/// A path warren cannot read is an error, not a silent `/`.
#[test]
fn a_path_that_makes_no_sense_is_refused() {
    let home = TestHome::new("nonsense");
    for bad in ["~~nonsense//path", "~someone-else/code"] {
        let out = home
            .warren("sleep 300")
            .args(["new", "nope", bad])
            .output()
            .unwrap();
        assert!(!out.status.success(), "'{bad}' was accepted");
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(!why.is_empty(), "it says why");
    }
    // A file is not somewhere to run, either.
    let file = home.dir.join("notes.md");
    std::fs::write(&file, "x").unwrap();
    let out = home
        .warren("sleep 300")
        .args(["new", "nope", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "a file was accepted as a directory");
    assert!(!home.sock("nope").exists(), "nothing was started");
}

/// `!` means the agent cannot go on without you. Claude Code fires its
/// Notification hook for a permission prompt, but also for an idle nudge a
/// minute after your turn starts — and taking every one of those as a block
/// put `!` on every agent that was merely waiting for you to think.
#[test]
fn an_idle_nudge_is_not_a_permission_prompt() {
    let home = TestHome::new("notify");
    new_agent(&home, "pinged", "cat");
    let sock = home.sock("pinged");
    let notify = |kind: &str| {
        let mut hook = Command::new(BIN)
            .env("WARREN_SOCK", &sock)
            .args(["hook", "attention"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let payload = format!(r#"{{"session_id":"s-1","notification_type":"{kind}"}}"#);
        hook.stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        assert!(hook.wait().unwrap().success(), "a hook always exits 0");
    };
    let hook_state = || {
        let (_, snap) = Viewer::attach(&sock, 80, 24);
        let ToClient::Snapshot { state, .. } = snap else {
            unreachable!()
        };
        state
    };

    // The turn ended: your move.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"s-1"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    assert_eq!(hook_state().hook, Some(HookState::Waiting));

    // A minute of quiet later, Claude says so. Nothing has changed about
    // whether this agent is blocked, so nothing changes.
    notify("idle_prompt");
    let state = hook_state();
    assert_eq!(
        state.hook,
        Some(HookState::Waiting),
        "an idle nudge is not a block"
    );
    assert_eq!(
        state.session.as_deref(),
        Some("s-1"),
        "the session still comes through"
    );

    // A permission prompt is the real thing.
    notify("permission_prompt");
    assert_eq!(hook_state().hook, Some(HookState::Attention));

    // And a notification with no type at all still counts, for a Claude too
    // old to say which kind it is.
    let out = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(hook_state().hook, Some(HookState::Waiting));
    let out = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "attention"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(hook_state().hook, Some(HookState::Attention));
}

/// A note for an agent that is not running and never will be again.
fn record_note(home: &TestHome, name: &str, session: &str) -> PathBuf {
    let dir = home.dir.join("notes");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.json"));
    std::fs::write(
        &path,
        format!(
            r#"{{"name":"{name}","display":"{name}","color":0,"pinned":false,"slot":9,"cwd":"{}","kind":"claude","sys":null,"extra":null,"session":"{session}"}}"#,
            home.dir.display()
        ),
    )
    .unwrap();
    path
}

/// An OMP agent's note names its session by file, the way OMP's own tty row
/// does; the store lists sessions by id. Both are the same conversation.
#[test]
fn an_omp_agent_lost_with_the_machine_comes_back_too() {
    let home = TestHome::new("omprestore");
    let omp = home.dir.join("omp");
    let project = omp.join("agent").join("sessions").join("-Games");
    std::fs::create_dir_all(&project).unwrap();
    let file = project.join("2026-10-16T19-22-13-200Z_01a1462a.jsonl");
    std::fs::write(
        &file,
        format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"01a1462a\",\"cwd\":\"{}\",\"title\":\"SPORE\"}}\n",
            home.dir.display()
        ),
    )
    .unwrap();
    let note = record_note(&home, "spore", &file.display().to_string());
    let body = std::fs::read_to_string(&note)
        .unwrap()
        .replace("\"kind\":\"claude\"", "\"kind\":\"omp\"");
    std::fs::write(&note, body).unwrap();

    let out = home
        .warren("sleep 300")
        .env("WARREN_OMP_HOME", &omp)
        .arg("restore")
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("restored 'spore'"), "{said}");
}

/// An OMP title starts with an emoji. Its name must not start with a dash,
/// or the daemon is handed what looks like a flag and never comes up.
#[test]
fn an_agent_titled_with_an_emoji_comes_up() {
    let home = TestHome::new("emoji");
    let out = home
        .warren("sleep 300")
        .args([
            "new",
            "🎚️ LIMIT: Review new TEAM A report",
            home.dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("'LIMIT-Review-new-TEAM-A-report'"), "{said}");
    let sock = home.sock("LIMIT-Review-new-TEAM-A-report");
    let deadline = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&sock).is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(UnixStream::connect(&sock).is_ok(), "its daemon is up");
}

/// The pid of an agent's daemon, for killing it the way a shutdown would.
fn daemon_pid(name: &str) -> Option<String> {
    let out = Command::new("pgrep")
        .args(["-f", &format!("__daemon {name} ")])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .map(String::from)
}

/// An agent is a process, and a machine that restarts kills every one of
/// them. What it cannot kill is the note the daemon left of what it was —
/// SIGKILL is what a shutdown looks like from in here, and nothing gets to
/// clean up after itself. So the tab comes back: same name, colour, slot and
/// directory, asleep on the conversation it was having.
#[test]
fn agents_lost_with_the_machine_come_back_asleep() {
    let home = TestHome::new("restore");
    let courses = home.dir.join("Courses");
    // A harness store of its own, holding the one conversation this agent is
    // having. Restore checks that a note still names something resumable —
    // `claude --resume` on an id that means nothing exits 1, and a tab that
    // can never wake is worse than no tab.
    let store = home
        .dir
        .join("store")
        .join(".claude")
        .join("projects")
        .join("Courses");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        store.join("conv-42.jsonl"),
        format!("{{\"type\":\"user\",\"cwd\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"grade these\"}}}}\n", courses.display()),
    )
    .unwrap();
    let fake_home = home.dir.join("store");

    new_agent_in(&home, "grader-lost", &courses, "sleep 300");
    let sock = home.sock("grader-lost");

    // A conversation to come back to is what the hooks report.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-42"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());

    // And a name of its own, as a rename in the dashboard would give it.
    {
        let (mut viewer, _) = Viewer::attach(&sock, 80, 10);
        viewer.send(&ToDaemon::SetMeta {
            name: Some("ILKD-GRADER".into()),
            color: Some(33),
            pinned: Some(true),
            slot: None,
            retitle: false,
        });
        let named = viewer.await_frame(
            5_000,
            |m| matches!(m, ToClient::MetaChanged(meta) if meta.display == "ILKD-GRADER"),
        );
        assert!(named.is_some(), "the rename landed");
    }

    // The note follows the agent, without anyone asking it to.
    // The note follows the agent — the session it learned, and then the name
    // it was given — without anyone asking it to.
    let note = home.dir.join("notes").join("grader-lost.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut body = String::new();
    while Instant::now() < deadline {
        body = std::fs::read_to_string(&note).unwrap_or_default();
        if body.contains("conv-42") && body.contains("ILKD-GRADER") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        body.contains("conv-42") && body.contains("ILKD-GRADER"),
        "{body}"
    );

    // The machine stops. Every daemon dies where it stands, cleaning up
    // nothing: the socket is left stale and the note is left behind.
    let pid = daemon_pid("grader-lost").expect("the daemon is running");
    assert!(
        Command::new("kill")
            .args(["-9", &pid])
            .status()
            .unwrap()
            .success()
    );
    let gone = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&sock).is_ok() && Instant::now() < gone {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(UnixStream::connect(&sock).is_err(), "the daemon is gone");
    assert!(note.exists(), "the note outlives the machine");

    // A note for an agent whose conversation is gone is not offered back.
    let orphan = record_note(&home, "ghost", "conv-none");
    assert!(orphan.exists());

    // Back it comes, and asleep: a row and a burrow, with nothing running.
    let out = home
        .warren("sleep 300")
        .env("HOME", &fake_home)
        .args(["restore"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("ILKD-GRADER"),
        "it says what it restored: {said}"
    );
    // The one it cannot resume is not offered — and not thrown away either:
    // "cannot find it" is not "it is not there".
    assert!(orphan.exists(), "the note it could not use is still kept");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot find"),
        "saying so: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!said.contains("ghost"), "and not restored: {said}");

    let (mut viewer, snap) = Viewer::attach(&home.sock("grader-lost"), 80, 10);
    let ToClient::Snapshot { meta, state, .. } = &snap else {
        unreachable!()
    };
    assert_eq!(state.power, Power::Asleep, "restored asleep, not running");
    assert_eq!(meta.display, "ILKD-GRADER", "with the name it had");
    assert_eq!(meta.color, 33, "and the colour");
    assert!(
        meta.cwd.ends_with("Courses"),
        "in its own directory: {}",
        meta.cwd
    );
    assert_eq!(
        state.session.as_deref(),
        Some("conv-42"),
        "on its own conversation"
    );
    assert!(state.resumable, "and it knows it can come back");

    // And it wakes exactly as a sleeping tab always has — the dashboard
    // sends this the moment you type at one.
    viewer.send(&ToDaemon::Wake);
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"x")));
    let awake = viewer.await_frame(
        15_000,
        |m| matches!(m, ToClient::StateChanged(s) if s.power != Power::Asleep),
    );
    assert!(awake.is_some(), "a keystroke woke it");
}

/// An agent that ends on purpose is over, and leaves nothing to offer back.
#[test]
fn an_agent_that_ends_on_purpose_is_not_restored() {
    let home = TestHome::new("restoreclean");
    new_agent_in(&home, "shortlived", &home.dir.join("Burrow"), "sleep 300");
    let sock = home.sock("shortlived");
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-7"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let note = home.dir.join("notes").join("shortlived.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !note.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(note.exists(), "it was written down while it lived");

    let out = home
        .warren("unused")
        .args(["kill", "shortlived"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while note.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!note.exists(), "and forgotten when it ended");

    let out = home.warren("sleep 300").args(["restore"]).output().unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("nothing to restore"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A refusal has to say which kind of busy it is: "mid-turn" means wait for
/// it, "painted 0.3s ago" means press the key again. A harness with no
/// lifecycle hooks can only ever be read the second way, which is where an
/// unexplained refusal is both most likely and least explicable.
#[test]
fn a_refused_sleep_says_why_it_was_refused() {
    let inner = TestHome::new("whybusy");
    // Never stops printing: busy by the activity heuristic, with no hooks to
    // say otherwise — an OMP agent mid-turn, as far as warren can tell.
    new_agent_in(
        &inner,
        "chatterer",
        &inner.dir.join("Burrow"),
        "i=0; while :; do i=$((i+1)); echo \"tick $i\"; sleep 0.2; done",
    );

    let outer = TestHome::new("whybusyout");
    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);

    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("tick"))
    });
    assert!(
        up.is_some(),
        "the agent is printing: {:?}",
        grid.borrow().clone()
    );

    // ^Z at something that is painting: refused, and told why.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1a")));
    let said = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("AGENT BUSY"))
    });
    assert!(said.is_some(), "it refused: {:?}", grid.borrow().last());
    let status: String = grid
        .borrow()
        .iter()
        .find(|r| r.contains("AGENT BUSY"))
        .cloned()
        .unwrap();
    assert!(
        status.contains("painted") && status.contains("s ago"),
        "and said which kind of busy: {status:?}"
    );
}

#[test]
fn shift_z_sleeps_an_agent_even_mid_turn() {
    let inner = TestHome::new("forcez");
    new_agent_in(
        &inner,
        "stuck",
        &inner.dir.join("Burrow"),
        "printf 'thinking\\r\\n'; sleep 300",
    );
    let sock = inner.sock("stuck");
    // Mid-turn, with a conversation to come back to — as a claude whose turn
    // never ends (or whose Stop hook never arrived) would look.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "working"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-9"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let (mut agent, _) = Viewer::attach(&sock, 80, 24);

    let outer = TestHome::new("forcezout");
    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("thinking"))
    });
    assert!(
        up.is_some(),
        "the dashboard shows the agent: {:?}",
        grid.borrow().clone()
    );

    // `z` mid-turn is refused, and says how to insist.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x00z")));
    let said = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .iter()
            .any(|r| r.contains("AGENT BUSY") && r.contains("Z sleeps it anyway"))
    });
    assert!(said.is_some(), "z is refused: {:?}", grid.borrow().last());

    // `Z` insists.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"Z")));
    let asleep = agent.await_frame(
        10_000,
        |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
    );
    assert!(asleep.is_some(), "Z sleeps it anyway");
}

#[test]
fn colon_set_moves_the_focused_agent() {
    let inner = TestHome::new("colonset");
    let burrow = inner.dir.join("Burrow");
    new_agent_in(&inner, "mover", &burrow, "printf 'here\\r\\n'; sleep 300");
    let moved = burrow.join("deeper");
    std::fs::create_dir_all(&moved).unwrap();
    let (mut agent, _) = Viewer::attach(&inner.sock("mover"), 80, 24);

    let outer = TestHome::new("colonsetout");
    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("here"))
    });
    assert!(
        up.is_some(),
        "the dashboard shows the agent: {:?}",
        grid.borrow().clone()
    );

    // No name: it is the agent you are looking at. A space, not `=`, and a
    // path relative to where the agent already is.
    viewer.send(&ToDaemon::Input(proto::b64_encode(
        b"\x00:set dir deeper\r",
    )));
    let real = std::fs::canonicalize(&moved)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let changed = agent.await_frame(
        10_000,
        |m| matches!(m, ToClient::MetaChanged(meta) if meta.cwd == real),
    );
    assert!(changed.is_some(), "the agent now runs in {real}");
    let said = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .iter()
            .any(|r| r.contains("runs in") && r.contains("deeper"))
    });
    assert!(
        said.is_some(),
        "and the status bar says so: {:?}",
        grid.borrow().last()
    );

    // A directory that is not there is refused, by the machine it is not on.
    viewer.send(&ToDaemon::Input(proto::b64_encode(
        b":set dir /nowhere/at/all\r",
    )));
    let refused = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("not a directory"))
    });
    assert!(
        refused.is_some(),
        "a missing dir is refused: {:?}",
        grid.borrow().last()
    );
}

#[test]
fn warren_sleep_force_sleeps_a_busy_agent() {
    let home = TestHome::new("forcecli");
    new_agent(&home, "busy", "sleep 300");
    let sock = home.sock("busy");
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "working"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-3"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());

    let out = home
        .warren("sleep 300")
        .args(["sleep", "busy"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a busy agent is not slept without --force"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--force"),
        "and says how to insist"
    );

    let out = home
        .warren("sleep 300")
        .args(["sleep", "busy", "--force"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("asleep"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// The gutter before a machine's name is not part of the name.
#[test]
fn a_machine_heading_underlines_its_name_and_not_the_space_before_it() {
    let far = TestHome::new("headfar");
    let near = TestHome::new("headnear");
    let outer = TestHome::new("headout");
    new_agent_in(&far, "spork", &far.dir.join("Games"), "sleep 300");
    new_agent_in(&near, "svm", &near.dir.join("Research"), "sleep 300");
    std::fs::write(near.dir.join("hosts"), format!("faraway  {BIN}\n")).unwrap();
    let shim = fake_ssh(&near, &far);
    let dash_cmd = format!(
        "WARREN_HOME={} WARREN_SSH={} {} up",
        near.dir.display(),
        shim.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);

    // Keep the rows as spans, not text: the styling is the point here.
    let rows = std::cell::RefCell::new(Vec::<spans::LineSpans>::new());
    let keep = |rows: &std::cell::RefCell<Vec<spans::LineSpans>>, m: &ToClient| match m {
        ToClient::Snapshot { screen, .. } => *rows.borrow_mut() = screen.clone(),
        ToClient::Damage { lines, .. } => {
            let mut r = rows.borrow_mut();
            for (row, line) in lines {
                let i = *row as usize;
                if r.len() <= i {
                    r.resize(i + 1, spans::LineSpans::default());
                }
                r[i] = line.clone();
            }
        }
        _ => {}
    };
    keep(&rows, &snap);
    let text_of = |line: &spans::LineSpans| -> String {
        line.0
            .iter()
            .map(|s| s.text.as_str())
            .collect::<String>()
            .chars()
            .take(23)
            .collect()
    };
    let found = viewer.await_frame(20_000, |m| {
        keep(&rows, m);
        rows.borrow().iter().any(|l| text_of(l).trim() == "faraway")
    });
    assert!(found.is_some(), "the far machine has a heading");

    let heading = rows
        .borrow()
        .iter()
        .find(|l| text_of(l).trim() == "faraway")
        .cloned()
        .unwrap();
    let first = heading.0.first().expect("the row starts with something");
    assert!(
        first.text.starts_with(' '),
        "the gutter comes first: {first:?}"
    );
    assert_eq!(
        first.attrs & spans::attr::UNDERLINE,
        0,
        "and is not underlined: {first:?}"
    );
    let name = heading
        .0
        .iter()
        .find(|s| s.text.contains("faraway"))
        .expect("the name is drawn");
    assert_ne!(
        name.attrs & spans::attr::UNDERLINE,
        0,
        "the name still is: {name:?}"
    );
}

/// Opening one conversation twice makes two agents, not one agent with two
/// rows: nothing about the pair is shared, so either can be closed on its
/// own. (What they *do* share is the transcript they both append to, which
/// is why the form asks before making the pair at all.)
#[test]
fn two_agents_on_one_conversation_are_still_two_agents() {
    let home = TestHome::new("twins");
    let work = home.dir.join("Burrow");
    std::fs::create_dir_all(&work).unwrap();
    let sid = "11111111-2222-3333-4444-555555555555";
    for name in ["TWIN", "TWIN-B"] {
        let out = home
            .warren("sleep 300")
            .args(["new", name, work.to_str().unwrap(), "0", "resume", sid])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(home.sock("TWIN").exists() && home.sock("TWIN-B").exists());

    let out = home
        .warren("sleep 300")
        .args(["kill", "TWIN"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while home.sock("TWIN").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !home.sock("TWIN").exists(),
        "the one that was killed is gone"
    );
    // The other is untouched: still listening, still its own process.
    assert!(home.sock("TWIN-B").exists(), "and the other is not");
    let (_viewer, snap) = Viewer::attach(&home.sock("TWIN-B"), 40, 8);
    assert!(
        matches!(snap, ToClient::Snapshot { .. }),
        "it still answers: {snap:?}"
    );
    assert!(
        daemon_pid("TWIN-B").is_some(),
        "and its daemon is still running"
    );
}

/// A conversation only has one transcript, so resuming one that is already
/// open means two agents writing over each other's history. The form says so
/// before it happens — and takes the same key again as "I meant it".
#[test]
fn a_conversation_that_is_already_open_is_not_opened_twice_by_accident() {
    let inner = TestHome::new("dupin");
    let outer = TestHome::new("dupout");
    let work = inner.dir.join("Burrow");
    std::fs::create_dir_all(&work).unwrap();

    // One resumable conversation, in a home the picker will read.
    let fake_home = inner.dir.join("home");
    let sid = "11111111-2222-3333-4444-555555555555";
    let proj = fake_home.join(".claude").join("projects").join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(
        proj.join(format!("{sid}.jsonl")),
        format!(
            "{{\"type\":\"user\",\"cwd\":\"{}\",\"message\":{{\"content\":\"the one conversation\"}}}}\n",
            work.display()
        ),
    )
    .unwrap();
    // And an agent already on it.
    let out = inner
        .warren("sleep 300")
        .args(["new", "FIRST", work.to_str().unwrap(), "0", "resume", sid])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let dash_cmd = format!(
        "HOME={} WARREN_HOME={} {} up",
        fake_home.display(),
        inner.dir.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(20_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(|r| r.contains("FIRST"))
    });
    assert!(
        up.is_some(),
        "the first agent is up: {:?}",
        sidebar_of(&grid)
    );

    // ^Space n opens the form; Tab reaches Mode, `l` picks resume.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x00n\tl")));
    let listed = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .iter()
            .any(|r| r.contains("the one conversation"))
    });
    assert!(
        listed.is_some(),
        "the picker offers it: {:?}",
        grid.borrow().clone()
    );

    // Enter: refused, with the name of the agent that already has it.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\r")));
    let warned = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .iter()
            .any(|r| r.contains("already on this conversation"))
    });
    assert!(warned.is_some(), "it warned: {:?}", grid.borrow().clone());
    let said: String = grid
        .borrow()
        .iter()
        .find(|r| r.contains("already on this conversation"))
        .cloned()
        .unwrap();
    assert!(said.contains("FIRST"), "and said which agent: {said:?}");
    assert!(said.contains("fork"), "and what to do instead: {said:?}");
    let live = std::fs::read_dir(inner.dir.join("run"))
        .unwrap()
        .flatten()
        .count();
    assert_eq!(live, 1, "and made nothing: {said:?}");

    // The same key again is how you say you meant it.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\r")));
    let made = viewer.await_frame(20_000, |m| {
        apply_frame(&grid, m);
        // The sidebar is 23 columns; the name arrives clipped, the more so beside a
        // spinner.
        sidebar_of(&grid)
            .iter()
            .any(|r| r.contains("the-one-conversa"))
    });
    assert!(
        made.is_some(),
        "the twin was made after all: {:?}",
        sidebar_of(&grid)
    );
}

/// Fork is Claude Code's `--fork-session`, so it is offered exactly where it
/// exists: switching the form to a harness without one must not leave a mode
/// selected that that harness cannot run.
#[test]
fn the_form_offers_a_fork_only_where_the_harness_has_one() {
    let inner = TestHome::new("forkin");
    let outer = TestHome::new("forkout");
    let empty_claude = inner.dir.join("claude-empty");
    std::fs::create_dir_all(empty_claude.join("projects")).unwrap();
    // Configure a host so Machine leads the form (Agent is field 1, Mode is
    // field 2), exercising chip navigation when Agent is not at index 0.
    std::fs::write(inner.dir.join("hosts"), "faraway\n").unwrap();
    new_agent_in(&inner, "svm", &inner.dir.join("Research"), "sleep 300");
    let dash_cmd = format!(
        "WARREN_SSH=/usr/bin/false CLAUDE_CONFIG_DIR={} WARREN_OMP_HOME={} WARREN_AGY_HOME={} WARREN_HOME={} {} up",
        empty_claude.display(),
        inner.dir.join("omp-empty").display(),
        inner.dir.join("agy-empty").display(),
        inner.dir.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(|r| r.contains("svm"))
    });
    assert!(up.is_some(), "agent is up: {:?}", sidebar_of(&grid));

    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x00n")));
    let form = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("Machine"))
            && grid.borrow().iter().any(|r| r.contains("Mode"))
    });
    assert!(
        form.is_some(),
        "the form is open with Machine and Mode: {:?}",
        grid.borrow().clone()
    );
    let mode_row = |grid: &std::cell::RefCell<Vec<String>>| -> String {
        grid.borrow()
            .iter()
            .find(|r| r.contains("Mode"))
            .cloned()
            .unwrap_or_default()
    };
    assert!(
        mode_row(&grid).contains("fork"),
        "claude can fork: {:?}",
        mode_row(&grid)
    );
    assert!(
        grid.borrow().iter().any(|r| r.contains("Sys prompt")),
        "claude offers Sys prompt"
    );

    // Tab past Machine and Agent to Mode, then step right in place:
    // new -> resume -> continue -> fork.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\t\tlll")));
    let forked = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("Fork of"))
    });
    assert!(
        forked.is_some(),
        "fork picks a conversation too: {:?}",
        grid.borrow().clone()
    );

    // Shift-Tab up to Agent, then Right-arrow to omp: focus stays on Agent so
    // another Right-arrow reaches agy without tabbing back.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1b[Z\x1b[C")));
    let omp = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("new omp agent"))
    });
    assert!(
        omp.is_some(),
        "the harness changed: {:?}",
        grid.borrow().clone()
    );
    assert!(
        !mode_row(&grid).contains("fork"),
        "omp is offered none: {:?}",
        mode_row(&grid)
    );
    assert!(
        !grid.borrow().iter().any(|r| r.contains("Fork of")),
        "and is not left on one: {:?}",
        grid.borrow().clone()
    );

    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1b[C")));
    let agy = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("new agy agent"))
    });
    assert!(agy.is_some(), "cycled to agy: {:?}", grid.borrow().clone());
    assert!(
        !mode_row(&grid).contains("fork"),
        "agy is offered none either: {:?}",
        mode_row(&grid)
    );
    assert!(
        !grid.borrow().iter().any(|r| r.contains("Sys prompt")),
        "agy has no --sys flag, so Sys prompt is hidden: {:?}",
        grid.borrow().clone()
    );
}

/// An agent is found by the name it has. `sanitize` trims to 32 characters
/// because that is the rule for *making* a name; running it over one you
/// were asked to look up maps two agents onto one — which is how a
/// 34-character `…-par-2` came to hold `…-par`'s socket, and why two rows in
/// the sidebar were one daemon wearing two hats.
#[test]
fn an_agent_is_found_by_the_name_it_has_and_not_a_trimmed_one() {
    let home = TestHome::new("longname");
    let work = home.dir.join("Burrow");
    std::fs::create_dir_all(&work).unwrap();
    let short = "x".repeat(32); // exactly NAME_MAX
    let long = format!("{short}-2"); // 34: what an older warren made of a duplicate

    new_agent_in(&home, &short, &work, "sleep 300");
    // The over-long one can only be made directly now, which is the point:
    // it is the shape already out there on disk, not one warren still mints.
    let mut raw = home
        .warren("sleep 300")
        .args(["__daemon", &long, "9", "0", "new", work.to_str().unwrap()])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(home.sock(&short).exists() && home.sock(&long).exists()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        home.sock(&short).exists() && home.sock(&long).exists(),
        "both are up"
    );

    // The far side of an ssh: `__pipe NAME` must carry the agent named, not
    // whatever that name trims to.
    let mut pipe = home
        .warren("sleep 300")
        .args(["__pipe", &long])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    pipe.stdin
        .as_mut()
        .unwrap()
        .write_all(&proto::encode_frame(&ToDaemon::Query).unwrap())
        .unwrap();
    let mut decoder = FrameDecoder::new();
    let mut out = pipe.stdout.take().unwrap();
    let mut buf = [0u8; 4096];
    let mut piped_to = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while piped_to.is_none() && Instant::now() < deadline {
        let n = out.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        decoder.push(&buf[..n]);
        while let Ok(Some(msg)) = decoder.next::<ToClient>() {
            if let ToClient::MetaChanged(meta) = msg {
                piped_to = Some(meta.name);
            }
        }
    }
    let _ = pipe.kill();
    let _ = pipe.wait();
    assert_eq!(
        piped_to.as_deref(),
        Some(long.as_str()),
        "the pipe carried the agent asked for"
    );

    // And killing it kills it, not its shorter neighbour.
    let out = home
        .warren("sleep 300")
        .args(["kill", &long])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while home.sock(&long).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!home.sock(&long).exists(), "the one named is gone");
    assert!(home.sock(&short).exists(), "and the other one is untouched");
    let _ = raw.kill();
    let _ = raw.wait();
}

/// Claude Code's `/color` knows eight names and only lands on resume; the
/// tab's own colour is one of 255 and is on screen now. So the rules of the
/// harness's UI — the lines around its prompt — wear the agent's warren
/// colour, and so does the divider they meet. A name written into a rule
/// becomes a chip of that colour, and nothing that is not a rule changes.
#[test]
fn a_coloured_agent_wears_its_colour_on_the_rules_of_its_ui() {
    let inner = TestHome::new("rulein");
    let outer = TestHome::new("ruleout");
    let work = inner.dir.join("Burrow");
    std::fs::create_dir_all(&work).unwrap();
    let rule = "\u{2500}".repeat(30);
    let script =
        format!("printf 'hello\\n{rule}\\n> prompt\\n\u{2500}\u{2500} label {rule}\\n'; sleep 300");
    let out = inner
        .warren(&script)
        .args(["new", "painted", work.to_str().unwrap(), "34"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);
    let rows = std::cell::RefCell::new(Vec::<spans::LineSpans>::new());
    let keep = |rows: &std::cell::RefCell<Vec<spans::LineSpans>>, m: &ToClient| match m {
        ToClient::Snapshot { screen, .. } => *rows.borrow_mut() = screen.clone(),
        ToClient::Damage { lines, .. } => {
            let mut r = rows.borrow_mut();
            for (row, line) in lines {
                let i = *row as usize;
                if r.len() <= i {
                    r.resize(i + 1, spans::LineSpans::default());
                }
                r[i] = line.clone();
            }
        }
        _ => {}
    };
    keep(&rows, &snap);
    let text = |l: &spans::LineSpans| l.0.iter().map(|s| s.text.as_str()).collect::<String>();
    let drawn = viewer.await_frame(15_000, |m| {
        keep(&rows, m);
        rows.borrow().iter().any(|l| text(l).contains("label"))
    });
    assert!(drawn.is_some(), "the agent's box is on screen");

    let green = spans::Color::Indexed(34);
    let rows = rows.borrow().clone();
    // The spans that carry a glyph, whatever else they are next to.
    let fg_of = |line: &spans::LineSpans, ch: char| -> Vec<spans::Color> {
        line.0
            .iter()
            .filter(|s| s.text.contains(ch))
            .map(|s| s.fg)
            .collect()
    };
    let bare = rows
        .iter()
        .find(|l| text(l).contains(&rule) && !text(l).contains("label"))
        .expect("the plain rule");
    let rule_fgs: Vec<_> = bare
        .0
        .iter()
        .filter(|s| s.text.contains('\u{2500}'))
        .map(|s| s.fg)
        .collect();
    assert!(
        !rule_fgs.is_empty() && rule_fgs.iter().all(|c| *c == green),
        "the rule: {rule_fgs:?}"
    );
    assert!(
        fg_of(bare, '\u{251c}').iter().all(|c| *c == green),
        "and the junction it meets"
    );

    let labelled = rows.iter().find(|l| text(l).contains("label")).unwrap();
    let label = labelled
        .0
        .iter()
        .find(|s| s.text.contains("label"))
        .unwrap();
    // A label is a chip of the agent's colour, as Claude draws one under its
    // own `/color`: the colour behind it, and text that reads on top.
    assert_eq!(
        label.bg, green,
        "a label in a rule sits on the agent's colour: {label:?}"
    );
    assert_eq!(
        label.fg,
        spans::Color::Indexed(16),
        "in black, on a green that light: {label:?}"
    );
    assert!(
        labelled
            .0
            .iter()
            .filter(|s| s.text.contains('\u{2500}'))
            .all(|s| s.fg == green),
        "while the rule around it takes the agent's"
    );

    let hello = rows.iter().find(|l| text(l).contains("hello")).unwrap();
    assert!(
        hello
            .0
            .iter()
            .filter(|s| s.text.contains("hello"))
            .all(|s| s.fg != green),
        "and text is left alone"
    );
}

/// A harness store holding one conversation, for a `HOME` to point at:
/// restore only offers back a note whose conversation is still there.
fn fake_store(home: &TestHome, session: &str) -> PathBuf {
    let fake_home = home.dir.join("store");
    let store = fake_home.join(".claude").join("projects").join("burrow");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        store.join(format!("{session}.jsonl")),
        format!(
            "{{\"type\":\"user\",\"cwd\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
            home.dir.display()
        ),
    )
    .unwrap();
    fake_home
}

/// A machine that stopped does not wait to be asked: the dashboard opened
/// after it comes up with the colony already back in the sidebar, asleep.
#[test]
fn a_dashboard_opened_after_a_restart_has_its_agents_back_asleep() {
    let near = TestHome::new("autorest");
    let outer = TestHome::new("autoresto");
    let fake_home = fake_store(&near, "conv-9");
    record_note(&near, "napper", "conv-9");

    let dash_cmd = format!(
        "HOME={} WARREN_HOME={} WARREN_AGENT_CMD='sleep 300' {} up",
        fake_home.display(),
        near.dir.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let shown = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(|r| r.contains("napper"))
    });
    assert!(
        shown.is_some(),
        "it is in the sidebar unasked: {:?}",
        sidebar_of(&grid)
    );

    let (_agent, snap) = Viewer::attach(&near.sock("napper"), 80, 10);
    let ToClient::Snapshot { state, .. } = &snap else {
        unreachable!()
    };
    assert_eq!(
        state.power,
        Power::Asleep,
        "back asleep, with nothing running"
    );
    assert_eq!(state.session.as_deref(), Some("conv-9"));
}

/// Two warrens looking at once — a dashboard here and a roster opened from
/// another machine, say — bring a lost agent back once, not twice.
///
/// The daemon's own "already running" check catches most of this by itself;
/// what it cannot is two racers that both find the old socket stale, which
/// the notes lock closes. That window is narrow, so this catches the lock
/// going missing only now and then — it guards the outcome, not the cause.
#[test]
fn restores_that_race_bring_an_agent_back_once() {
    let far = TestHome::new("racerest");
    let fake_home = fake_store(&far, "conv-3");
    record_note(&far, "only-once", "conv-3");
    // What a restart leaves: the socket of the daemon that died, answering
    // nothing. Every racer reads it as stale and clears it to bind its own,
    // which is the window the daemon's own "already running" check cannot
    // close by itself.
    std::fs::create_dir_all(far.dir.join("run")).unwrap();
    drop(std::os::unix::net::UnixListener::bind(far.sock("only-once")).unwrap());

    // Killed however the test ends: a roster runs until its reader goes away,
    // and /dev/null never does.
    struct Rosters(Vec<std::process::Child>);
    impl Drop for Rosters {
        fn drop(&mut self) {
            for roster in &mut self.0 {
                let _ = roster.kill();
                let _ = roster.wait();
            }
        }
    }
    let _rosters = Rosters(
        (0..4)
            .map(|_| {
                far.warren("sleep 300")
                    .env("HOME", &fake_home)
                    .arg("__roster")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect(),
    );
    let out = far
        .warren("sleep 300")
        .env("HOME", &fake_home)
        .arg("restore")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let sock = far.sock("only-once");
    let deadline = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&sock).is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        UnixStream::connect(&sock).is_ok(),
        "a roster alone brings it back"
    );
    // Long enough for a second restore to have spawned a second daemon.
    std::thread::sleep(Duration::from_millis(1_000));
    let daemons = Command::new("pgrep")
        .args(["-f", "__daemon only-once "])
        .output()
        .unwrap();
    let count = String::from_utf8_lossy(&daemons.stdout)
        .split_whitespace()
        .count();
    if count != 1 {
        let _ = Command::new("pkill")
            .args(["-f", "__daemon only-once "])
            .status();
    }
    assert_eq!(count, 1, "one agent, one daemon");
}

/// A name typed for a new agent is the agent's name: on the row as it was
/// typed — spaces and all, where the socket's name has to be tamer — and
/// handed to the harness so the session itself starts under it. Where the
/// harness cannot be told (OMP has no flag for it), the row is pinned so
/// the harness's own idea of a title does not replace it.
#[test]
fn a_typed_name_is_the_name_the_agent_keeps() {
    let home = TestHome::new("typedname");
    let meta_of = |name: &str| {
        let (_viewer, snap) = Viewer::attach(&home.sock(name), 80, 10);
        let ToClient::Snapshot { meta, .. } = snap else {
            unreachable!()
        };
        meta
    };

    let out = home
        .warren("sleep 300")
        .args([
            "new",
            "open-eq",
            home.dir.to_str().unwrap(),
            "0",
            "new",
            "--title=Open EQ: v2",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta = meta_of("open-eq");
    assert_eq!(
        meta.display, "Open EQ: v2",
        "as typed, from the first frame"
    );
    assert!(
        !meta.pinned,
        "claude is told the name, so the row can go on following it"
    );

    let out = home
        .warren("sleep 300")
        .args([
            "new",
            "omp-eq",
            home.dir.to_str().unwrap(),
            "0",
            "new",
            "--kind=omp",
            "--title=OMP EQ",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta = meta_of("omp-eq");
    assert_eq!(meta.display, "OMP EQ");
    assert!(
        meta.pinned,
        "omp cannot be told, so the row holds the name itself"
    );

    // No name typed: nothing changes — the row follows the harness's title.
    new_agent(&home, "untitled", "sleep 300");
    let meta = meta_of("untitled");
    assert_eq!(meta.display, "untitled");
    assert!(!meta.pinned);
}

/// Shift+j and shift+k carry the focused agent down and up inside its
/// folder. A folder is everything under one directory in home, so its agents
/// nearly all have directories of their own — the order between them is
/// yours, not the alphabet's.
#[test]
fn shift_j_and_k_move_an_agent_within_its_folder() {
    let inner = TestHome::new("reorder");
    let dev = inner.dir.join("Developer");
    // Three checkouts under one folder, deliberately not in name order.
    new_agent_in(&inner, "zeta", &dev.join("zeta"), "sleep 300");
    new_agent_in(&inner, "alpha", &dev.join("alpha"), "sleep 300");
    new_agent_in(&inner, "mid", &dev.join("mid"), "sleep 300");
    // And a neighbour in a folder of its own, which nothing here may disturb.
    new_agent_in(&inner, "other", &inner.dir.join("Research"), "sleep 300");

    let outer = TestHome::new("reorderout");
    // Home as the agents see it: their directories are resolved, and /tmp
    // is a link on macOS.
    let home = std::fs::canonicalize(&inner.dir).unwrap();
    let dash_cmd = format!(
        "HOME={} WARREN_HOME={} {} up",
        home.display(),
        inner.dir.display(),
        BIN
    );
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);

    /// The agents in the sidebar, top to bottom.
    fn order(grid: &std::cell::RefCell<Vec<String>>) -> Vec<String> {
        sidebar_of(grid)
            .iter()
            // Agent rows hang off a branch; the status line names one too.
            .filter(|row| row.contains('├') || row.contains('└'))
            .filter_map(|row| {
                ["zeta", "alpha", "mid", "other"]
                    .into_iter()
                    .find(|n| row.contains(n))
            })
            .map(String::from)
            .collect()
    }
    let expect = |viewer: &mut Viewer, keys: &[u8], want: [&str; 4], why: &str| {
        if !keys.is_empty() {
            viewer.send(&ToDaemon::Input(proto::b64_encode(keys)));
        }
        let got = viewer.await_frame(10_000, |m| {
            apply_frame(&grid, m);
            order(&grid) == want
        });
        assert!(got.is_some(), "{why}: {:?}", sidebar_of(&grid));
    };

    // As made: slot order, whatever the directories are called.
    expect(
        &mut viewer,
        b"",
        ["zeta", "alpha", "mid", "other"],
        "they start in the order they were made",
    );
    // ^Space for NORMAL, `g` for the first agent.
    expect(
        &mut viewer,
        b"\x00gJ",
        ["alpha", "zeta", "mid", "other"],
        "shift+j carries it down a row",
    );
    expect(
        &mut viewer,
        b"J",
        ["alpha", "mid", "zeta", "other"],
        "and the focus goes with it, so again",
    );
    // The bottom of the folder is the end of the road, not a way into the next.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"J")));
    std::thread::sleep(Duration::from_millis(1_200));
    expect(
        &mut viewer,
        b"K",
        ["alpha", "zeta", "mid", "other"],
        "shift+k brings it back up, from where it stopped",
    );
}

/// What an agent is launched with can change without making it again: the
/// daemon takes it, the note follows, and the next wake uses it. The case
/// this is for — a directory renamed under a sleeping agent — is also the
/// one a wake must refuse rather than paper over: an agent resumed in a
/// fresh, empty directory finds no conversation there.
#[test]
fn set_changes_how_an_agent_next_starts() {
    let home = TestHome::new("setlaunch");
    let old = home.dir.join("this-is-my-research-institute");
    std::fs::create_dir_all(&old).unwrap();
    let old = std::fs::canonicalize(&old).unwrap();
    new_agent_in(&home, "mentor", &old, "pwd; sleep 300");
    let sock = home.sock("mentor");
    // A conversation, so the agent is written down.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-m"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let note = home.dir.join("notes").join("mentor.json");
    let read_note = || std::fs::read_to_string(&note).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !read_note().contains("conv-m") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    // Extra args land in the note at once — a hand edit there would not.
    let set = |args: &[&str]| {
        home.warren("unused")
            .arg("set")
            .arg("mentor")
            .args(args)
            .output()
            .unwrap()
    };
    let out = set(&["--extra=--mcp-config /x/mcp.json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("extra args: --mcp-config /x/mcp.json"));
    assert!(
        read_note().contains("--mcp-config /x/mcp.json"),
        "{}",
        read_note()
    );

    // A directory that is not there is not a place to move an agent to.
    let out = set(&["--dir=/nowhere/at/all"]);
    assert!(!out.status.success(), "a missing directory is refused");

    // Asleep, its directory renamed out from under it.
    let mut viewer = Viewer::attach(&sock, 80, 10).0;
    viewer.send(&ToDaemon::Sleep);
    viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("asleep");
    let new = home.dir.join("IAI");
    std::fs::rename(&old, &new).unwrap();
    let new = std::fs::canonicalize(&new).unwrap();

    // Waking now would start it somewhere empty; it says so instead.
    let out = home
        .warren("unused")
        .args(["wake", "mentor"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "the command line refuses");
    assert!(String::from_utf8_lossy(&out.stderr).contains("warren set mentor --dir="));
    viewer.send(&ToDaemon::Wake);
    let said = viewer.await_frame(5_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("could not wake")),
        _ => false,
    });
    assert!(said.is_some(), "and so does the agent, on its own screen");
    assert!(!old.exists(), "without making the old directory again");

    // Told where it went, it wakes there.
    let out = set(&[&format!("--dir={}", new.display())]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        read_note().contains(&*new.to_string_lossy()),
        "{}",
        read_note()
    );
    assert!(
        read_note().contains("--mcp-config"),
        "what was set before is kept"
    );
    let out = home
        .warren("unused")
        .args(["wake", "mentor"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let woke_there = viewer.await_frame(10_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("/IAI")),
        _ => false,
    });
    assert!(
        woke_there.is_some(),
        "it runs in the directory it was given"
    );

    // And an empty value clears.
    let out = set(&["--extra="]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(read_note().contains("\"extra\": null"), "{}", read_note());
}

/// A daemon that dies before it is listening says why, instead of leaving
/// `warren new` (or the form) waiting on a socket that will never answer. A
/// directory squatting on the socket's path is a start that cannot work.
#[test]
fn a_daemon_that_cannot_start_says_why() {
    let home = TestHome::new("nostart");
    std::fs::create_dir_all(home.sock("doomed").join("in-the-way")).unwrap();
    let started = Instant::now();
    let out = home
        .warren("sleep 300")
        .args(["new", "doomed", home.dir.to_str().unwrap()])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        said.contains("did not start") && said.contains("binding"),
        "{said}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "it did not wait out the clock"
    );
    assert!(
        !home.dir.join("run").join("doomed.err").exists(),
        "the reason is read once"
    );
}

/// The form does the same: "creating agent…" turns into the reason, rather
/// than staying up for an agent that is never coming.
#[test]
fn the_form_gives_up_on_an_agent_that_cannot_start() {
    let inner = TestHome::new("formdoom");
    new_agent_in(
        &inner,
        "keeper",
        &inner.dir.join("Burrow"),
        "printf 'here\\r\\n'; sleep 300",
    );
    std::fs::create_dir_all(inner.sock("doomed").join("in-the-way")).unwrap();

    let outer = TestHome::new("formdoomout");
    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 20);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    let up = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        grid.borrow().iter().any(|r| r.contains("here"))
    });
    assert!(
        up.is_some(),
        "the dashboard is up: {:?}",
        grid.borrow().clone()
    );

    // ^Space n, Tab past Kind and Mode to Title, name it, Tab to Root, Enter.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x00n")));
    std::thread::sleep(Duration::from_millis(300));
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\t\tdoomed\t\r")));
    let said = viewer.await_frame(10_000, |m| {
        apply_frame(&grid, m);
        grid.borrow()
            .iter()
            .any(|r| r.contains("did not start") && r.contains("binding"))
    });
    assert!(
        said.is_some(),
        "the status bar says why: {:#?}",
        grid.borrow()
    );
}

/// Chat is wired into the harness's own command line, not faked: a pretend
/// `claude` and `omp` on PATH write down what they were started with. With a
/// chat setup on the machine, a new agent gets its own channel — its config,
/// who may reach it, the MCP file that runs it — and Claude Code is told to
/// take it as a channel; OMP gets the extension instead.
#[test]
fn chat_is_wired_into_each_harness() {
    let home = TestHome::new("chat");
    let bin = home.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for h in ["claude", "omp"] {
        let script = bin.join(h);
        std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$WARREN_HOME/argv-$WARREN_AGENT\"\nexec sleep 300\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        home.dir.join("matrix.json"),
        r#"{"channel": "/opt/matrix_channel.py", "python": "/usr/bin/python3", "machine": "smq",
            "allowedUsers": ["@sam:x", "@*:x"], "inviters": ["@sam:x", "@warren:x"],
            "rosterRoom": "!roster:x", "reserved": ["sam"],
            "agents": {"chatty": {"allowedUsers": ["@hermes:x"], "agentLoopCap": 0,
                                  "rooms": {"!pair:x": {"requireMention": false}}}}}"#,
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let new = |args: &[&str]| {
        let out = Command::new(BIN)
            .env("WARREN_HOME", &home.dir)
            .env("PATH", &path)
            .env_remove("WARREN_AGENT_CMD")
            .arg("new")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let argv = |name: &str| {
        let file = home.dir.join(format!("argv-{name}"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::read_to_string(&file).unwrap_or_default()
    };
    let work = home.dir.join("work");
    let work = work.to_str().unwrap();

    // Claude Code: its own MCP file, and that server loaded as a channel.
    new(&["chatty", work]);
    let said = argv("chatty");
    let mcp = home.dir.join("matrix/chatty/mcp.json");
    assert!(said.contains(mcp.to_str().unwrap()), "{said}");
    assert!(said.contains("server:warren-matrix"), "{said}");
    let channel: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.dir.join("matrix/chatty/config.json")).unwrap())
            .unwrap();
    assert_eq!(channel["claim"]["machine"], "smq");
    assert_eq!(channel["rosterRoom"], "!roster:x");
    assert_eq!(
        channel["roomDefaults"]["requireMention"], true,
        "agents need a mention by default"
    );
    assert_eq!(
        channel["approvers"],
        serde_json::json!(["@sam:x"]),
        "a pattern never approves"
    );
    // One agent's own settings, over everyone's: its partner's word, its room.
    assert_eq!(
        channel["allowedUsers"],
        serde_json::json!(["@sam:x", "@*:x", "@hermes:x"])
    );
    assert_eq!(channel["agentLoopCap"], 0);
    assert_eq!(channel["rooms"]["!pair:x"]["requireMention"], false);
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&home.dir.join("matrix/chatty")), 0o700);
    assert_eq!(mode(&home.dir.join("matrix/chatty/config.json")), 0o600);

    // OMP: the extension, from the copy built into warren.
    new(&["ompy", work, "--kind=omp"]);
    let said = argv("ompy");
    let ompy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.dir.join("matrix/ompy/config.json")).unwrap())
            .unwrap();
    assert_eq!(
        ompy["allowedUsers"],
        serde_json::json!(["@sam:x", "@*:x"]),
        "overrides are one agent's"
    );
    assert!(ompy.get("agentLoopCap").is_none());
    let ext = home.dir.join("omp-warren-matrix.ts");
    assert!(said.contains(ext.to_str().unwrap()), "{said}");
    assert_eq!(
        std::fs::read_to_string(&ext).unwrap(),
        include_str!("../omp/warren-matrix.ts")
    );

    // Off for one agent, and nothing of chat on its command line.
    new(&["quiet", work, "--no-matrix"]);
    let said = argv("quiet");
    assert!(
        !said.contains("warren-matrix") && !said.contains("mcp-config"),
        "{said}"
    );

    // No name claimed yet: nothing to invite.
    let out = home
        .warren("x")
        .args(["join", "chatty", "#lab:x"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no chat name yet"));

    // Ending the agent retires its chat state, so a later agent given the
    // same warren name does not wake up as this one.
    kill_via_socket(&home.sock("chatty")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while home.dir.join("matrix/chatty").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!home.dir.join("matrix/chatty").exists(), "retired");
    assert_eq!(
        std::fs::read_dir(home.dir.join("matrix/.ended"))
            .unwrap()
            .count(),
        1
    );
}

/// Talkback rides beside chat: an agent working under one of its dirs gets a
/// second server in its MCP file, named for talkback by its warren name (its
/// display name once pinned), and Claude Code takes both as channels. One
/// working elsewhere gets chat alone; an OMP agent gets it in the file only,
/// for warren's extension to start.
#[test]
fn talkback_is_wired_beside_chat_for_agents_under_its_dirs() {
    let home = TestHome::new("talkback");
    let bin = home.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for h in ["claude", "omp"] {
        let script = bin.join(h);
        std::fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$WARREN_HOME/argv-$WARREN_AGENT\"\nexec sleep 300\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let studio = home.dir.join("studio");
    let elsewhere = home.dir.join("elsewhere");
    std::fs::create_dir_all(studio.join("plug")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(
        home.dir.join("matrix.json"),
        format!(
            r#"{{"channel": "/opt/matrix_channel.py", "python": "/usr/bin/python3", "machine": "smq",
                "allowedUsers": ["@sam:x"], "inviters": ["@sam:x"],
                "talkback": {{"channel": "/opt/talkback_channel.py",
                             "env": {{"TALKBACK_URL": "https://tb.x"}},
                             "dirs": ["{}"]}},
                "sidecars": {{"marginalia": {{"channel": "/opt/marginalia_channel.py",
                                             "env": {{"MARGINALIA_URL": "https://mg.x"}},
                                             "dirs": ["{}"]}},
                              "bad name": {{"channel": "/opt/x.py"}}}}}}"#,
            studio.display(),
            elsewhere.display()
        ),
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let new = |args: &[&str]| {
        let out = Command::new(BIN)
            .env("WARREN_HOME", &home.dir)
            .env("PATH", &path)
            .env_remove("WARREN_AGENT_CMD")
            .arg("new")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let argv = |name: &str| {
        let file = home.dir.join(format!("argv-{name}"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::read_to_string(&file).unwrap_or_default()
    };
    let mcp = |name: &str| -> serde_json::Value {
        serde_json::from_slice(
            &std::fs::read(home.dir.join(format!("matrix/{name}/mcp.json"))).unwrap(),
        )
        .unwrap()
    };

    new(&["plugger", studio.join("plug").to_str().unwrap()]);
    let said = argv("plugger");
    assert!(
        said.contains("server:warren-matrix\nserver:talkback"),
        "{said}"
    );
    let tb = &mcp("plugger")["mcpServers"]["talkback"];
    let args: Vec<&str> = tb["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(
        &args[2..5],
        ["/usr/bin/python3", "/opt/talkback_channel.py", "plugger"]
    );
    assert_eq!(tb["env"]["TALKBACK_URL"], "https://tb.x");

    assert!(
        !said.contains("server:marginalia"),
        "marginalia is for elsewhere: {said}"
    );
    assert!(!said.contains("bad name"), "{said}");

    new(&["outsider", elsewhere.to_str().unwrap()]);
    let said = argv("outsider");
    assert!(
        said.contains("server:warren-matrix\nserver:marginalia")
            && !said.contains("server:talkback"),
        "{said}"
    );
    assert!(mcp("outsider")["mcpServers"].get("talkback").is_none());
    let mg = &mcp("outsider")["mcpServers"]["marginalia"];
    assert_eq!(mg["args"][3], "/opt/marginalia_channel.py");
    assert_eq!(mg["args"][4], "outsider");
    assert!(mg["args"][5].as_str().unwrap().ends_with("marginalia.log"));
    assert_eq!(mg["env"]["MARGINALIA_URL"], "https://mg.x");

    new(&["ompy", studio.to_str().unwrap(), "--kind=omp"]);
    let said = argv("ompy");
    assert!(!said.contains("server:talkback") && !said.contains("server:marginalia"));
    // OMP has no channels flag: warren's extension starts what the file lists.
    assert!(
        mcp("ompy")["mcpServers"].get("talkback").is_some(),
        "OMP agents get talkback too"
    );
}

/// `warren renew` puts an agent on a new daemon — the binary it is run from
/// — without losing anything: same name, slot, colour and conversation, chat
/// turned on as asked, and awake again because it was awake before.
#[test]
fn renew_moves_an_agent_onto_a_new_daemon() {
    let home = TestHome::new("renew");
    std::fs::write(
        home.dir.join("matrix.json"),
        r#"{"channel": "/c.py", "machine": "smq", "allowedUsers": ["@sam:x"], "inviters": ["@sam:x"]}"#,
    )
    .unwrap();
    let out = home
        .warren("sleep 300")
        .args([
            "new",
            "renewed",
            home.dir.join("w").to_str().unwrap(),
            "42",
            "--no-matrix",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sock = home.sock("renewed");
    // A conversation to come back on, as the hooks report one.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-7"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let note_path = home.dir.join("notes/renewed.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !note_path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let before = daemon_pid("renewed").expect("a daemon");

    let out = home
        .warren("sleep 300")
        .args(["renew", "renewed", "--matrix=on"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = daemon_pid("renewed").expect("a daemon again");
    assert_ne!(before, after, "a new daemon");

    let note: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&note_path).unwrap()).unwrap();
    assert_eq!(note["matrix"], true);
    assert_eq!(note["session"], "conv-7");
    assert_eq!(note["color"], 42);
    let ls = home.warren("x").arg("ls").output().unwrap();
    let ls = String::from_utf8_lossy(&ls.stdout);
    assert!(
        ls.contains("renewed") && !ls.contains("asleep"),
        "woken again: {ls}"
    );
}

#[test]
fn cycle_waits_for_background_work_before_restarting() {
    let home = TestHome::new("cycle");
    // A harness whose turn is over but which still has a shell running in
    // the background, as a Bash tool command left running would.
    let cmd = "sh -c 'sleep 4; true' & exec sleep 300";
    let out = home
        .warren(cmd)
        .args(["new", "cyc", home.dir.join("w").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sock = home.sock("cyc");
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-9"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    std::thread::sleep(Duration::from_millis(500));

    let started = Instant::now();
    let out = home.warren(cmd).args(["cycle", "cyc"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("waiting on cyc (1 background shell)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("'cyc' is asleep") && stdout.contains("'cyc' is waking"),
        "{stdout}"
    );
    // The shell had about 3.5s left, then the agent has to stay quiet for 10s.
    assert!(
        started.elapsed() >= Duration::from_secs(12),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn work_left_running_after_a_turn_shows_in_ls_and_the_sidebar() {
    let inner = TestHome::new("bgin");
    let outer = TestHome::new("bgout");
    // Turn over (it paints nothing), a shell still going underneath.
    new_agent_in(
        &inner,
        "bg",
        &inner.dir.join("Research"),
        "sh -c 'sleep 60; true' & exec sleep 300",
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ls = String::new();
    while Instant::now() < deadline {
        let out = inner.warren("x").arg("ls").output().unwrap();
        ls = String::from_utf8_lossy(&out.stdout).into_owned();
        if ls.contains("(1 background shell)") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(ls.contains("idle (1 background shell)"), "{ls}");

    // And again after a wake, which starts out Waking rather than Awake.
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", inner.sock("bg"))
        .args(["hook", "waiting"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"conv-bg"}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    for verb in ["sleep", "wake"] {
        let out = inner
            .warren("sh -c 'sleep 60; true' & exec sleep 300")
            .args([verb, "bg"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{verb}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let out = inner.warren("x").arg("ls").output().unwrap();
        ls = String::from_utf8_lossy(&out.stdout).into_owned();
        if ls.contains("(1 background shell)") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(ls.contains("(1 background shell)"), "after a wake: {ls}");

    let dash_cmd = format!("WARREN_HOME={} {} up", inner.dir.display(), BIN);
    new_agent(&outer, "dash", &dash_cmd);
    let (mut viewer, snap) = Viewer::attach(&outer.sock("dash"), 100, 22);
    let grid = std::cell::RefCell::new(Vec::<String>::new());
    apply_frame(&grid, &snap);
    // The slow dot: one of the single-dot braille cells.
    let dot = |r: &String| {
        r.contains(" bg")
            && r.chars().any(|c| {
                "\u{2801}\u{2808}\u{2810}\u{2820}\u{2880}\u{2840}\u{2804}\u{2802}".contains(c)
            })
    };
    let seen = viewer.await_frame(15_000, |m| {
        apply_frame(&grid, m);
        sidebar_of(&grid).iter().any(dot)
    });
    assert!(
        seen.is_some(),
        "a slow dot beside it: {:?}",
        sidebar_of(&grid)
    );
}

#[test]
fn a_working_report_on_a_still_screen_goes_stale_once_the_turn_is_over() {
    let home = TestHome::new("stale");
    let claude = home.dir.join("claude");
    let project = claude.join("projects").join("-w");
    std::fs::create_dir_all(&project).unwrap();
    // One turn that ended (a Stop after the last message), one stopped on a
    // permission prompt (a tool call with nothing after it).
    std::fs::write(
        project.join("conv-done.jsonl"),
        concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"stop_hook_summary"}"#,
            "\n",
            r#"{"type":"system","subtype":"turn_duration"}"#,
            "\n",
        ),
    )
    .unwrap();
    std::fs::write(
        project.join("conv-asking.jsonl"),
        concat!(
            r#"{"type":"system","subtype":"turn_duration"}"#,
            "\n",
            r#"{"type":"user","message":{"content":"go"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            "\n",
        ),
    )
    .unwrap();
    for (name, sid) in [("done", "conv-done"), ("asking", "conv-asking")] {
        let out = home
            .warren("sleep 300")
            .env("WARREN_STALE_WORKING_MS", "1000")
            .env("CLAUDE_CONFIG_DIR", &claude)
            .args(["new", name, home.dir.join("w").to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // A "working", and then a still screen.
        let mut hook = Command::new(BIN)
            .env("WARREN_SOCK", home.sock(name))
            .args(["hook", "working"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        hook.stdin
            .take()
            .unwrap()
            .write_all(format!(r#"{{"session_id":"{sid}"}}"#).as_bytes())
            .unwrap();
        assert!(hook.wait().unwrap().success());
    }
    let row = |name: &str| {
        let out = home.warren("x").arg("ls").output().unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find(|l| l.contains(name))
            .unwrap_or_default()
            .to_string()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while row(" done").contains("working") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        row(" done").contains("waiting"),
        "taken as over: {}",
        row(" done")
    );
    // Well past the threshold, the one on a prompt is still mid-turn.
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        row("asking").contains("working"),
        "still mid-turn: {}",
        row("asking")
    );
}

#[test]
fn an_agent_started_from_inside_claude_code_is_not_a_child_session() {
    let home = TestHome::new("childenv");
    let seen = home.dir.join("env.txt");
    let out = home
        .warren(&format!("env > '{}'; sleep 300", seen.display()))
        .env("CLAUDE_CODE_CHILD_SESSION", "1")
        .env("CLAUDECODE", "1")
        .env("CLAUDE_CONFIG_DIR", "/kept")
        .args(["new", "kid", home.dir.join("w").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !seen.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100));
    let env = std::fs::read_to_string(&seen).unwrap();
    assert!(!env.contains("CLAUDE_CODE_CHILD_SESSION"), "{env}");
    assert!(!env.contains("CLAUDECODE="), "{env}");
    assert!(env.contains("CLAUDE_CONFIG_DIR=/kept"), "{env}");
}

#[test]
fn cycle_renew_leaves_an_agent_already_on_this_warren() {
    let home = TestHome::new("uptodate");
    new_agent(&home, "fresh", "sleep 300");
    let out = home
        .warren("sleep 300")
        .args(["cycle", "--renew", "fresh"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("skipping 'fresh': already on this warren"),
        "{stdout}"
    );
}

/// Claude can report a new session id before it has written anything to it.
/// Taking that id at once would make the next wake `--resume` a file that
/// doesn't exist and lose the conversation, so the written one is kept until
/// the new one has a transcript.
#[test]
fn an_unwritten_session_id_does_not_replace_a_written_one() {
    let home = TestHome::new("unwritten");
    let claude = home.dir.join("claude");
    let proj = claude.join("projects").join("-w");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("conv-old.jsonl"), "{}\n").unwrap();
    let out = home
        .warren("sleep 300")
        .env("CLAUDE_CONFIG_DIR", &claude)
        .args(["new", "keeper", home.dir.join("w").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hook = |sid: &str| {
        let mut h = Command::new(BIN)
            .env("WARREN_SOCK", home.sock("keeper"))
            .args(["hook", "waiting"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(format!(r#"{{"session_id":"{sid}"}}"#).as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());
    };
    let noted = || {
        std::fs::read_to_string(home.dir.join("notes").join("keeper.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v["session"].as_str().map(str::to_string))
    };
    let wait_for = |want: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while noted().as_deref() != Some(want) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        noted()
    };
    hook("conv-old");
    assert_eq!(wait_for("conv-old").as_deref(), Some("conv-old"));
    hook("conv-new"); // named, never written
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        noted().as_deref(),
        Some("conv-old"),
        "kept the written session"
    );
    std::fs::write(proj.join("conv-new.jsonl"), "{}\n").unwrap();
    hook("conv-new"); // its first turn is on disk now
    assert_eq!(
        wait_for("conv-new").as_deref(),
        Some("conv-new"),
        "and moved once it was written"
    );
}

/// `warren hook STATE`, as Claude Code's hooks run it, with a session id.
fn hook(sock: &Path, state: &str, sid: &str) {
    let mut hook = Command::new(BIN)
        .env("WARREN_SOCK", sock)
        .args(["hook", state])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(format!(r#"{{"session_id":"{sid}"}}"#).as_bytes())
        .unwrap();
    assert!(hook.wait().unwrap().success());
}

fn screen_of(sock: &Path) -> String {
    let (_, snap) = Viewer::attach(sock, 80, 24);
    let ToClient::Snapshot { screen, .. } = snap else {
        unreachable!()
    };
    screen_text(&screen)
}

fn wait_for_screen(sock: &Path, needle: &str, ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        if screen_of(sock).contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

#[test]
fn a_rename_reaches_claude_code_once_it_sits_idle_at_an_empty_prompt() {
    let home = TestHome::new("retitle");
    // The terminal echoes what is typed, so the screen shows what Claude
    // would get; cat's own copy of each line goes nowhere.
    new_agent(&home, "retitled", "cat >/dev/null");
    let sock = home.sock("retitled");
    hook(&sock, "working", "conv-r");

    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);
    viewer.send(&ToDaemon::SetMeta {
        name: Some("fresh-name".into()),
        color: None,
        pinned: Some(true),
        slot: None,
        retitle: true,
    });
    // Mid-turn, nothing is typed.
    std::thread::sleep(Duration::from_millis(3_000));
    assert!(!screen_of(&sock).contains("/rename"), "not while it works");

    // Idle, but with a draft in the prompt: still nothing.
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"a draft")));
    hook(&sock, "waiting", "conv-r");
    std::thread::sleep(Duration::from_millis(3_000));
    assert!(
        !screen_of(&sock).contains("/rename"),
        "not over someone's draft"
    );

    // The draft goes in with the next prompt; when that turn ends, it lands.
    hook(&sock, "working", "conv-r");
    hook(&sock, "waiting", "conv-r");
    assert!(
        wait_for_screen(&sock, "/rename fresh-name", 6_000),
        "typed once idle: {}",
        screen_of(&sock)
    );
    // Once.
    std::thread::sleep(Duration::from_millis(3_000));
    assert_eq!(screen_of(&sock).matches("/rename").count(), 1);
}

#[test]
fn a_label_handed_back_is_not_a_rename() {
    let home = TestHome::new("relabel");
    new_agent(&home, "relabelled", "cat");
    let sock = home.sock("relabelled");
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);
    viewer.send(&ToDaemon::SetMeta {
        name: Some("same-as-ever".into()),
        color: None,
        pinned: Some(true),
        slot: None,
        retitle: false,
    });
    hook(&sock, "waiting", "conv-l");
    std::thread::sleep(Duration::from_millis(3_500));
    assert!(!screen_of(&sock).contains("/rename"));
}

#[test]
fn rename_moves_the_agent_and_what_is_kept_under_its_name() {
    let home = TestHome::new("rename");
    new_agent(&home, "oldname", "cat");
    let sock = home.sock("oldname");
    hook(&sock, "waiting", "conv-n");
    let note = home.dir.join("notes").join("oldname.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&note)
        .unwrap_or_default()
        .contains("conv-n")
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    // A chat profile, as one with an account would have.
    let chat = home.dir.join("matrix").join("oldname");
    std::fs::create_dir_all(&chat).unwrap();
    std::fs::write(chat.join("identity.json"), "{}").unwrap();

    // Not over another agent.
    new_agent(&home, "taken", "cat");
    let out = home
        .warren("cat")
        .args(["rename", "oldname", "taken"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "a name in use is refused");
    assert!(sock.exists(), "and nothing changed");

    let out = home
        .warren("cat")
        .args(["rename", "oldname", "newname"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let new_sock = home.sock("newname");
    assert!(new_sock.exists(), "it answers to the new name");
    assert!(!sock.exists(), "and not the old one");
    assert!(!note.exists(), "the old note is gone");
    let new_note = std::fs::read_to_string(home.dir.join("notes").join("newname.json")).unwrap();
    assert!(
        new_note.contains("\"name\": \"newname\"") && new_note.contains("conv-n"),
        "{new_note}"
    );
    assert!(!chat.exists(), "the chat profile moved");
    assert!(
        home.dir
            .join("matrix")
            .join("newname")
            .join("identity.json")
            .exists()
    );

    // Awake again, on the same conversation, under the new label.
    let (_, snap) = Viewer::attach(&new_sock, 80, 24);
    let ToClient::Snapshot { meta, state, .. } = snap else {
        unreachable!()
    };
    assert_eq!(meta.display, "newname");
    assert_eq!(state.session.as_deref(), Some("conv-n"));
    assert_ne!(state.power, Power::Asleep, "it was awake, so it is woken");
}

#[test]
fn agy_hook_roundtrip_and_sessions_cli() {
    let home = TestHome::new("agyhook");
    let out = home
        .warren("cat")
        .args(["new", "agy1", "--kind=agy"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let sock = home.sock("agy1");

    // Antigravity's title command receives telemetry JSON on stdin and prints
    // the conversation title to stdout so agy updates the terminal title.
    let mut child = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "agy"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"agent_state":"waiting","conversation_id":"agy-conv-42","conversation_title":"Wire up Antigravity"}"#,
        )
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "Wire up Antigravity"
    );

    let (_, snap) = Viewer::attach(&sock, 80, 24);
    let ToClient::Snapshot { state, .. } = snap else {
        unreachable!()
    };
    assert_eq!(state.hook, Some(HookState::Attention));
    assert_eq!(state.session.as_deref(), Some("agy-conv-42"));
    assert!(state.resumable);

    // `warren sessions agy` reads from WARREN_AGY_HOME.
    let agy_home = home.dir.join("agy-store");
    std::fs::create_dir_all(agy_home.join("conversations")).unwrap();
    std::fs::write(agy_home.join("conversations/agy-conv-42.db"), b"").unwrap();
    std::fs::write(
        agy_home.join("history.jsonl"),
        r#"{"conversationId":"agy-conv-42","timestamp":1760000000000,"workspace":"/w/warren","display":"Add agy support"}"#,
    )
    .unwrap();
    let out = Command::new(BIN)
        .env("WARREN_AGY_HOME", &agy_home)
        .args(["sessions", "agy"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(
        listed.contains("agy-conv-42\t1760000000\t/w/warren\tAdd agy support"),
        "unexpected sessions output: {listed}"
    );
}

#[test]
fn agy_matrix_push_drains_mid_turn_and_wakes_idle_prompt() {
    use std::io::BufRead;

    let home = TestHome::new("agymcp");
    let gem_cfg = home.dir.join("gemini-config");

    // Outside warren (no WARREN_AGENT), `warren __mcp` is a zero-tool no-op.
    let mut noop = Command::new(BIN)
        .env("WARREN_HOME", &home.dir)
        .env_remove("WARREN_AGENT")
        .env_remove("WARREN_SOCK")
        .args(["__mcp", "warren-matrix"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    noop.stdin
        .take()
        .unwrap()
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n\
              {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
        )
        .unwrap();
    let noop_out = noop.wait_with_output().unwrap();
    assert!(noop_out.status.success());
    let noop_txt = String::from_utf8_lossy(&noop_out.stdout);
    assert!(noop_txt.contains("\"tools\":[]"), "{noop_txt}");

    // Fake `matrix_channel.py`: answers MCP initialize, then emits three channel
    // pushes when triggered by files on disk.
    let fake_channel = home.dir.join("fake_channel.sh");
    let trig_mid = home.dir.join("push_mid");
    let trig_idle = home.dir.join("push_idle");
    let trig_resumed = home.dir.join("push_resumed");
    std::fs::write(
        &fake_channel,
        format!(
            "#!/bin/sh\n\
             IFS= read -r _init\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":\"2025-06-18\",\"instructions\":\"Use matrix tools.\",\"capabilities\":{{\"tools\":{{}}}}}}}}'\n\
             IFS= read -r _inited\n\
             while [ ! -f '{mid}' ]; do sleep 0.05; done\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/claude/channel\",\"params\":{{\"content\":\"mid-turn ping\",\"meta\":{{\"room\":\"!r:x\",\"sender\":\"@sam:x\"}}}}}}'\n\
             while [ ! -f '{idle}' ]; do sleep 0.05; done\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/claude/channel\",\"params\":{{\"content\":\"wake up ada\",\"meta\":{{\"room\":\"!r:x\",\"sender\":\"@sam:x\"}}}}}}'\n\
             while [ ! -f '{resumed}' ]; do sleep 0.05; done\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/claude/channel\",\"params\":{{\"content\":\"after resume\",\"meta\":{{\"room\":\"!r:x\",\"sender\":\"@sam:x\"}}}}}}'\n\
             sleep 30\n",
            mid = trig_mid.display(),
            idle = trig_idle.display(),
            resumed = trig_resumed.display(),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake_channel, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Configure matrix.json and write the agent's MCP profile as `launch_flags` does.
    std::fs::write(
        home.dir.join("matrix.json"),
        format!(
            r#"{{"channel":"{}","python":"/bin/sh","machine":"smq","allowedUsers":["@sam:x"],"inviters":["@sam:x"]}}"#,
            fake_channel.display()
        ),
    )
    .unwrap();

    // Spawn a real `--kind=agy` daemon whose pty child enables bracketed paste
    // and echoes whatever lands on its stdin so we can see the wakeup paste.
    let out = home
        .warren("printf '\\033[?2004hready\\r\\n'; cat")
        .env("WARREN_GEMINI_CONFIG", &gem_cfg)
        .args(["new", "ada", "--kind=agy", "--matrix"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sock = home.sock("ada");

    // Set up ada's matrix files directly (since WARREN_AGENT_CMD bypassed Spawn::command's flags).
    let ada_mat = home.dir.join("matrix").join("ada");
    std::fs::create_dir_all(&ada_mat).unwrap();
    std::fs::write(ada_mat.join("agy.on"), b"1\n").unwrap();
    std::fs::write(
        ada_mat.join("mcp.json"),
        format!(
            r#"{{"mcpServers":{{"warren-matrix":{{"command":"{}"}}}}}}"#,
            fake_channel.display()
        ),
    )
    .unwrap();

    // Start `warren __mcp warren-matrix` as Antigravity would.
    let mut mcp = Command::new(BIN)
        .env("WARREN_HOME", &home.dir)
        .env("WARREN_AGENT", "ada")
        .env("WARREN_SOCK", &sock)
        .args(["__mcp", "warren-matrix"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut mcp_in = mcp.stdin.take().unwrap();
    let mut mcp_out = std::io::BufReader::new(mcp.stdout.take().unwrap());
    mcp_in
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        )
        .unwrap();
    let mut init_line = String::new();
    mcp_out.read_line(&mut init_line).unwrap();
    assert!(init_line.contains("Use matrix tools."), "{init_line}");
    mcp_in
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .unwrap();

    // SessionStart hook injects the captured channel instructions once.
    let sess_hook = Command::new(BIN)
        .env("WARREN_HOME", &home.dir)
        .env("WARREN_AGENT", "ada")
        .env("WARREN_SOCK", &sock)
        .args(["hook", "agy-session"])
        .output()
        .unwrap();
    let sess_json = String::from_utf8_lossy(&sess_hook.stdout);
    assert!(sess_json.contains("Use matrix tools."), "{sess_json}");

    // 1) Mid-turn: agent is Working, so a push stays queued until PostInvocation drains it.
    let _ = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "working"])
        .output()
        .unwrap();
    std::fs::write(&trig_mid, b"1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut drained_out = String::new();
    while Instant::now() < deadline {
        let post = Command::new(BIN)
            .env("WARREN_HOME", &home.dir)
            .env("WARREN_AGENT", "ada")
            .env("WARREN_SOCK", &sock)
            .args(["hook", "agy-post"])
            .output()
            .unwrap();
        let s = String::from_utf8_lossy(&post.stdout).trim().to_string();
        if s.contains("mid-turn ping") {
            drained_out = s;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        drained_out.contains("mid-turn ping") && drained_out.contains("force_continue"),
        "expected PostInvocation drain, got: {drained_out}"
    );

    // 2) Idle: agent is Waiting and screen has settled (even after a stray
    // escape sequence like an arrow key), so a push wakes the pty directly!
    let (mut viewer, _) = Viewer::attach(&sock, 80, 24);
    let _ = Command::new(BIN)
        .env("WARREN_SOCK", &sock)
        .args(["hook", "waiting"])
        .output()
        .unwrap();
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1b[A")));
    std::fs::write(&trig_idle, b"1").unwrap();
    let woke = viewer.await_frame(8_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("wake up ada")),
        ToClient::Snapshot { screen, .. } => screen_text(screen).contains("wake up ada"),
        _ => false,
    });
    assert!(
        woke.is_some(),
        "idle pty should be woken by pushed channel message; screen:\n{}",
        screen_of(&sock)
    );

    // 3) Resumed from sleep: `finish_sleep` resets `hook` to `None`, and
    // `agy --conversation <id>` does not fire `SessionStart` on resume. Once
    // the prompt re-enables bracketed paste and settles, a synced Matrix push
    // still wakes the pty without waiting for a manual turn.
    viewer.send(&ToDaemon::Sleep);
    assert!(
        viewer
            .await_frame(8_000, |m| matches!(
                m,
                ToClient::StateChanged(s) if s.power == proto::Power::Asleep
            ))
            .is_some(),
        "ada should fall asleep"
    );
    viewer.send(&ToDaemon::Wake);
    assert!(
        viewer
            .await_frame(8_000, |m| matches!(
                m,
                ToClient::StateChanged(s) if s.power == proto::Power::Awake && s.hook.is_none()
            ))
            .is_some(),
        "ada should wake with hook == None"
    );
    std::fs::write(&trig_resumed, b"1").unwrap();
    let woke_resumed = viewer.await_frame(8_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("after resume")),
        ToClient::Snapshot { screen, .. } => screen_text(screen).contains("after resume"),
        _ => false,
    });
    assert!(
        woke_resumed.is_some(),
        "resumed pty with hook == None should be woken by pushed channel message; screen:\n{}",
        screen_of(&sock)
    );

    drop(mcp_in);
    let _ = mcp.wait();
}

#[test]
fn every_agent_starts_with_the_machines_env_but_warrens_own_win() {
    let home = TestHome::new("env");
    std::fs::write(
        home.dir.join("env.json"),
        r#"{"WARREN_TEST_FLAG": "1", "WARREN_TEST_N": 7, "WARREN_AGENT": "not-this"}"#,
    )
    .unwrap();
    new_agent(
        &home,
        "envy",
        "printf 'flag=%s n=%s agent=%s\\n' \"$WARREN_TEST_FLAG\" \"$WARREN_TEST_N\" \"$WARREN_AGENT\"; cat",
    );
    let sock = home.sock("envy");
    assert!(
        wait_for_screen(&sock, "flag=1 n=7 agent=envy", 5_000),
        "{}",
        screen_of(&sock)
    );

    // A file that cannot be read as names to values stops the start.
    std::fs::write(home.dir.join("env.json"), r#"["WARREN_TEST_FLAG=1"]"#).unwrap();
    let out = home.warren("cat").args(["new", "broken"]).output().unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("env.json"), "and says which file: {said}");
}

fn push_chat(sock: &Path, text: &str) {
    let mut v = Viewer::connect(sock);
    v.send(&ToDaemon::ChannelPush(format!(
        "<channel source=\"warren-matrix\">{text}</channel>"
    )));
}

/// `TakeChannel`, as an Antigravity hook sends it: the lent batch and its id.
fn take_chat(sock: &Path) -> (u64, Vec<String>) {
    let mut v = Viewer::connect(sock);
    v.send(&ToDaemon::TakeChannel);
    match v.await_frame(3_000, |m| matches!(m, ToClient::ChannelLent { .. })) {
        Some(ToClient::ChannelLent { id, batch }) => (id, batch),
        other => panic!("no ChannelLent: {other:?}"),
    }
}

fn new_agy(home: &TestHome, name: &str, agent_cmd: &str, env: &[(&str, &str)]) -> PathBuf {
    let mut cmd = home.warren(agent_cmd);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.args(["new", name, "--kind=agy"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    home.sock(name)
}

#[test]
fn chat_a_hook_took_but_never_confirmed_goes_back_in_the_queue() {
    let home = TestHome::new("lend");
    let sock = new_agy(&home, "lender", "cat", &[("WARREN_CHANNEL_LEND_MS", "600")]);
    // Mid-turn: nothing is pasted, so the hooks are the only way out.
    hook(&sock, "working", "conv-l");
    push_chat(&sock, "first");
    push_chat(&sock, "second");
    std::thread::sleep(Duration::from_millis(200));

    let (id, batch) = take_chat(&sock);
    assert_ne!(id, 0);
    assert_eq!(batch.len(), 2, "{batch:?}");
    // Lent: nothing more to take until it comes back.
    assert_eq!(take_chat(&sock), (0, vec![]));

    // Never confirmed: it is back, in order, ahead of anything newer.
    std::thread::sleep(Duration::from_millis(900));
    push_chat(&sock, "third");
    std::thread::sleep(Duration::from_millis(200));
    let (id2, again) = take_chat(&sock);
    assert_ne!(id2, 0);
    assert_eq!(again.len(), 3, "{again:?}");
    assert!(
        again[0].contains("first") && again[1].contains("second") && again[2].contains("third")
    );

    // Confirmed: gone for good.
    let mut v = Viewer::connect(&sock);
    v.send(&ToDaemon::AckChannel(id2));
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(take_chat(&sock), (0, vec![]));
}

#[test]
fn chat_waits_for_a_draft_being_written_and_clears_one_left_alone() {
    let home = TestHome::new("draft");
    // Raw, so every byte the daemon types is shown (cat -v) rather than acted
    // on by the line discipline; bracketed paste on, as Antigravity's prompt has.
    let sock = new_agy(
        &home,
        "drafty",
        "stty raw -echo; printf '\\033[?2004hready\\r\\n'; cat -v",
        &[("WARREN_CHANNEL_TYPING_MS", "1500")],
    );
    assert!(wait_for_screen(&sock, "ready", 5_000));
    hook(&sock, "waiting", "conv-d");
    let (mut viewer, _) = Viewer::attach(&sock, 120, 24);

    // A paste counts as a draft, as typing does.
    viewer.send(&ToDaemon::Input(proto::b64_encode(
        b"\x1b[200~half a thought\x1b[201~",
    )));
    push_chat(&sock, "hi-drafty");
    std::thread::sleep(Duration::from_millis(1_000));
    assert!(
        !screen_of(&sock)
            .split_whitespace()
            .collect::<String>()
            .contains("hi-drafty"),
        "not while it is being written"
    );

    // Left alone past the quiet time: cleared (End, then ctrl-u), then the
    // chat goes in on its own.
    // (Compared without whitespace: the paste wraps where the screen ends.)
    let flat_screen = || screen_of(&sock).split_whitespace().collect::<String>();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !flat_screen().contains("hi-drafty") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    let screen = screen_of(&sock);
    let flat = flat_screen();
    let draft = flat.find("halfathought").expect("draft on screen");
    let clear = flat.find("^[[F^U^U").expect("cleared with End + ctrl-u");
    let chat = flat.find("hi-drafty").unwrap();
    assert!(draft < clear && clear < chat, "{screen}");
}

#[test]
fn a_key_that_is_not_typing_holds_back_neither_a_rename_nor_chat() {
    let home = TestHome::new("esc-rename");
    // An Antigravity agent renamed just before someone pressed Esc in its
    // pane (or the dashboard sent a focus report): chat waits for the
    // rename, so if the key held the rename back until a turn, nothing
    // reached the agent at all.
    let sock = new_agy(
        &home,
        "escaped",
        "stty raw -echo; printf '\\033[?2004hready\\r\\n'; cat -v",
        &[],
    );
    assert!(wait_for_screen(&sock, "ready", 5_000));
    hook(&sock, "waiting", "conv-e");
    let (mut viewer, _) = Viewer::attach(&sock, 120, 24);
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1b")));
    viewer.send(&ToDaemon::Input(proto::b64_encode(b"\x1b[I")));
    viewer.send(&ToDaemon::SetMeta {
        name: Some("renamed".into()),
        color: None,
        pinned: Some(true),
        slot: None,
        retitle: true,
    });
    push_chat(&sock, "hi-escaped");

    let flat_screen = || screen_of(&sock).split_whitespace().collect::<String>();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !flat_screen().contains("hi-escaped") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    let flat = flat_screen();
    let rename = flat.find("/renamerenamed").expect("the rename went in");
    let chat = flat.find("hi-escaped").expect("and then the chat");
    assert!(rename < chat, "{}", screen_of(&sock));
}

#[test]
fn fetch_messages_suppresses_duplicate_injection_without_dropping_newer_messages() {
    use std::io::BufRead;
    use std::os::unix::fs::PermissionsExt;

    let home = TestHome::new("fetchdedup");
    let gem_cfg = home.dir.join("gemini-config");
    let log_path = home.dir.join("daemon.log");

    let trig_a = home.dir.join("trig_a");
    let trig_b = home.dir.join("trig_b");
    let trig_b_late = home.dir.join("trig_b_late");
    let trig_c = home.dir.join("trig_c");
    let fake_channel = home.dir.join("fake_fetch_channel.sh");
    std::fs::write(
        &fake_channel,
        format!(
            "#!/bin/sh\n\
             IFS= read -r _init\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":\"2025-06-18\",\"instructions\":\"Use matrix tools.\",\"capabilities\":{{\"tools\":{{}}}}}}}}'\n\
             IFS= read -r _inited\n\
             while [ ! -f '{a}' ]; do sleep 0.02; done\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/claude/channel\",\"params\":{{\"content\":\"message A\",\"meta\":{{\"room\":\"#lobby:x\",\"room_id\":\"!r:x\",\"sender\":\"@alice:x\",\"event_id\":\"$msg-a\"}}}}}}'\n\
             while [ ! -f '{b}' ]; do sleep 0.02; done\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/claude/channel\",\"params\":{{\"content\":\"message B\",\"meta\":{{\"room\":\"#lobby:x\",\"room_id\":\"!r:x\",\"sender\":\"@alice:x\",\"event_id\":\"$msg-b\"}}}}}}'\n\
             IFS= read -r _err_fetch\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"isError\":true,\"content\":[{{\"type\":\"text\",\"text\":\"fetch_messages failed: temporary error ($msg-b)\"}}]}}}}\x27\n\
             IFS= read -r _ok_fetch\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"#lobby:x (!r:x), the latest 2, oldest first:\\n2026-11-20T22:35:00+00:00 @alice:x (Alice) $msg-a: message A\\n2026-11-20T22:35:05+00:00 @alice:x (Alice) $msg-b: message B\"}}]}}}}'\n\
             while [ ! -f '{b_late}' ]; do sleep 0.02; done\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/claude/channel\",\"params\":{{\"content\":\"message B\",\"meta\":{{\"room\":\"#lobby:x\",\"room_id\":\"!r:x\",\"sender\":\"@alice:x\",\"event_id\":\"$msg-b\"}}}}}}'\n\
             while [ ! -f '{c}' ]; do sleep 0.02; done\n\
             printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/claude/channel\",\"params\":{{\"content\":\"message C\",\"meta\":{{\"room\":\"#lobby:x\",\"room_id\":\"!r:x\",\"sender\":\"@alice:x\",\"event_id\":\"$msg-c\"}}}}}}'\n\
             sleep 30\n",
            a = trig_a.display(),
            b = trig_b.display(),
            b_late = trig_b_late.display(),
            c = trig_c.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_channel, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(
        home.dir.join("matrix.json"),
        format!(
            r#"{{"channel":"{}","python":"/bin/sh","machine":"host","allowedUsers":["@alice:x"],"inviters":["@alice:x"]}}"#,
            fake_channel.display()
        ),
    )
    .unwrap();

    let out = home
        .warren("printf '\\033[?2004hready\\r\\n'; cat")
        .env("WARREN_GEMINI_CONFIG", &gem_cfg)
        .env("WARREN_LOG", &log_path)
        .args(["new", "ada", "--kind=agy", "--matrix"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sock = home.sock("ada");

    let ada_mat = home.dir.join("matrix").join("ada");
    std::fs::create_dir_all(&ada_mat).unwrap();
    std::fs::write(ada_mat.join("agy.on"), b"1\n").unwrap();
    std::fs::write(
        ada_mat.join("mcp.json"),
        format!(
            r#"{{"mcpServers":{{"warren-matrix":{{"command":"{}"}}}}}}"#,
            fake_channel.display()
        ),
    )
    .unwrap();

    let mut mcp = Command::new(BIN)
        .env("WARREN_HOME", &home.dir)
        .env("WARREN_AGENT", "ada")
        .env("WARREN_SOCK", &sock)
        .args(["__mcp", "warren-matrix"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut mcp_in = mcp.stdin.take().unwrap();
    let mut mcp_out = std::io::BufReader::new(mcp.stdout.take().unwrap());

    mcp_in
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        )
        .unwrap();
    let mut line = String::new();
    mcp_out.read_line(&mut line).unwrap();
    assert!(line.contains("Use matrix tools."), "{line}");
    mcp_in
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .unwrap();

    // 1) Message A arrives while idle -> wakes the prompt and starts the turn!
    let (mut viewer, _) = Viewer::attach(&sock, 100, 24);
    hook(&sock, "waiting", "conv-dedup");
    std::fs::write(&trig_a, b"1").unwrap();
    let woke_a = viewer.await_frame(8_000, |m| match m {
        ToClient::Damage { lines, .. } => lines
            .iter()
            .any(|(_, l)| screen_text(std::slice::from_ref(l)).contains("message A")),
        ToClient::Snapshot { screen, .. } => screen_text(screen).contains("message A"),
        _ => false,
    });
    assert!(
        woke_a.is_some(),
        "Message A should wake idle agent; screen:\n{}",
        screen_of(&sock)
    );
    hook(&sock, "working", "conv-dedup");

    // 2) Message B arrives mid-turn and is queued in the daemon for injection.
    std::fs::write(&trig_b, b"1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&log_path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("channel push queued"))
        .count()
        < 2
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("channel push queued"))
            .count()
            >= 2,
        "Message B should be queued in daemon before fetch_messages; log:\n{}",
        std::fs::read_to_string(&log_path).unwrap_or_default()
    );

    // Failed fetch_messages (id=2) must NOT mark Message B as seen.
    mcp_in
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"fetch_messages\",\"arguments\":{\"room\":\"#lobby:x\",\"limit\":5}}}\n",
        )
        .unwrap();
    line.clear();
    mcp_out.read_line(&mut line).unwrap();
    assert!(line.contains("\"isError\":true"), "{line}");

    // Successful fetch_messages(limit=5) (id=3) returns [A, B].
    mcp_in
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"fetch_messages\",\"arguments\":{\"room\":\"#lobby:x\",\"limit\":5}}}\n",
        )
        .unwrap();
    line.clear();
    mcp_out.read_line(&mut line).unwrap();
    assert!(
        line.contains("$msg-a") && line.contains("$msg-b"),
        "fetch_messages returned [A, B]: {line}"
    );

    // 3) Turn ends: injector sees B was already returned by fetch_messages and does NOT re-inject B!
    let post = Command::new(BIN)
        .env("WARREN_HOME", &home.dir)
        .env("WARREN_AGENT", "ada")
        .env("WARREN_SOCK", &sock)
        .args(["hook", "agy-post"])
        .output()
        .unwrap();
    let post_out = String::from_utf8_lossy(&post.stdout).trim().to_string();
    assert_eq!(
        post_out, "{}",
        "B must not be injected in agy-post: {post_out}"
    );

    let stop = Command::new(BIN)
        .env("WARREN_HOME", &home.dir)
        .env("WARREN_AGENT", "ada")
        .env("WARREN_SOCK", &sock)
        .args(["hook", "agy-stop"])
        .output()
        .unwrap();
    let stop_out = String::from_utf8_lossy(&stop.stdout).trim().to_string();
    assert_eq!(
        stop_out, "{\"decision\":\"stop\"}",
        "B must not be injected in agy-stop: {stop_out}"
    );

    // Even if /sync delivers B after fetch_messages, B is still suppressed.
    hook(&sock, "working", "conv-dedup");
    std::fs::write(&trig_b_late, b"1").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let post_late = Command::new(BIN)
        .env("WARREN_HOME", &home.dir)
        .env("WARREN_AGENT", "ada")
        .env("WARREN_SOCK", &sock)
        .args(["hook", "agy-post"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&post_late.stdout).trim(),
        "{}",
        "late /sync push of B must also be suppressed"
    );

    // 4) Message C arrives AFTER fetch_messages -> C IS injected normally!
    std::fs::write(&trig_c, b"1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut c_injected = String::new();
    while Instant::now() < deadline {
        let stop_c = Command::new(BIN)
            .env("WARREN_HOME", &home.dir)
            .env("WARREN_AGENT", "ada")
            .env("WARREN_SOCK", &sock)
            .args(["hook", "agy-stop"])
            .output()
            .unwrap();
        let s = String::from_utf8_lossy(&stop_c.stdout).trim().to_string();
        if s.contains("message C") {
            c_injected = s;
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        c_injected.contains("\"decision\":\"continue\"")
            && c_injected.contains("$msg-c")
            && c_injected.contains("message C")
            && !c_injected.contains("message B"),
        "Message C should be injected normally without B, got: {c_injected}"
    );

    drop(mcp_in);
    let _ = mcp.wait();
}

/// A sleeping agent can change harness without being made again: its name,
/// row, chat and the rest stay, and its next wake starts a new conversation
/// in the new harness, since one cannot pick up another's. The note keeps
/// the old conversation until the new harness names one.
#[test]
fn set_kind_moves_a_sleeping_agent_to_a_new_conversation_in_another_harness() {
    let home = TestHome::new("setkind");
    let dir = home.dir.join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let log = home.dir.join("daemon.log");
    let out = home
        .warren("sleep 300")
        .env("WARREN_LOG", &log)
        .args(["new", "mono", dir.to_str().unwrap(), "--kind=omp"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sock = home.sock("mono");
    let report = |sid: &str| {
        let mut hook = Command::new(BIN)
            .env("WARREN_SOCK", &sock)
            .args(["hook", "waiting"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        hook.stdin
            .take()
            .unwrap()
            .write_all(format!(r#"{{"session_id":"{sid}"}}"#).as_bytes())
            .unwrap();
        assert!(hook.wait().unwrap().success());
    };
    let note = home.dir.join("notes").join("mono.json");
    let read_note = || std::fs::read_to_string(&note).unwrap_or_default();
    let note_says = |what: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !read_note().contains(what) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        read_note().contains(what)
    };
    report("conv-omp");
    assert!(note_says("conv-omp"), "{}", read_note());
    let set = |args: &[&str]| {
        home.warren("unused")
            .arg("set")
            .arg("mono")
            .args(args)
            .output()
            .unwrap()
    };

    // Running, it cannot become something else.
    let out = set(&["--kind=codex"]);
    assert!(!out.status.success(), "a running agent is refused");
    assert!(String::from_utf8_lossy(&out.stderr).contains("warren sleep mono"));
    let out = set(&["--kind=gemini"]);
    assert!(!out.status.success(), "and a harness warren does not know");

    let mut viewer = Viewer::attach(&sock, 80, 10).0;
    viewer.send(&ToDaemon::Sleep);
    viewer
        .await_frame(
            10_000,
            |m| matches!(m, ToClient::StateChanged(s) if s.power == Power::Asleep),
        )
        .expect("asleep");

    let out = set(&["--kind=codex", "--extra=-m gpt-6.3-astra"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("runs codex (a new conversation)"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let switched = viewer.await_frame(5_000, |m| {
        matches!(m, ToClient::StateChanged(s)
            if s.kind.as_deref() == Some("codex") && s.session.is_none() && s.resumable)
    });
    assert!(
        switched.is_some(),
        "no conversation yet, and still wakeable"
    );
    assert!(
        read_note().contains("\"omp\"") && read_note().contains("conv-omp"),
        "the note keeps the old conversation until there is a new one: {}",
        read_note()
    );
    let out = set(&["--kind=codex"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("already runs codex"));

    // It wakes into a new conversation, not the newest one lying about.
    let out = home
        .warren("unused")
        .args(["wake", "mono"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let logged = || std::fs::read_to_string(&log).unwrap_or_default();
    while !logged().contains("wake: new") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(logged().contains("wake: new"), "{}", logged());

    // The new harness names its conversation, and the note follows.
    report("conv-codex");
    assert!(note_says("conv-codex"), "{}", read_note());
    assert!(read_note().contains("\"codex\""), "{}", read_note());
    assert!(read_note().contains("-m gpt-6.3-astra"), "{}", read_note());
}
