//! warren - a meta-harness for Claude Code, OMP, Antigravity, and Codex.
//!
//! One binary, several roles:
//!   warren                 open the dashboard (stateless viewer; reconstructs from daemons)
//!   warren new NAME [DIR] [COLOR 0-255] [new|resume|continue] [session-id]
//!   warren ls              list agents and their status
//!   warren kill NAME       terminate an agent
//!   warren sleep NAME      kill the agent's harness process, keeping the resumable tab
//!   warren wake NAME       respawn it on the same conversation
//!   warren attach NAME     raw single-agent viewer
//!   warren restore [NAME]  re-create agents that died with the machine, asleep
//!   warren sessions [claude|omp|agy|codex]  resumable sessions (id<TAB>mtime<TAB>cwd<TAB>title)
//!   warren hook STATE      called by Claude / Antigravity hooks; reports state to the daemon
//!   warren __mcp SERVER    internal: Antigravity per-agent MCP and push-to-wake bridge
//!   warren __daemon …      internal: the per-agent daemon process

mod cli;
mod cycle;
mod daemon;
mod dash;
mod hooks;
mod kind;
mod matrix;
mod names;
mod paths;
mod procs;
mod proto;
mod record;
mod remote;
mod sessions;
mod spans;

use anyhow::Result;

const HELP: &str = "\
warren - a meta-harness for Claude Code, OMP, Antigravity, and Codex

  warren                 open the dashboard, or rebuild the view if agents are running
  warren new NAME [DIR] [COLOR 0-255] [new|resume|continue] [session-id] [--kind=claude|omp|agy|codex]
  warren ls              list agents and their status
  warren kill NAME       terminate an agent
  warren sleep NAME [--force]
                         stop the agent's harness process, keep the agent
                         (--force: even mid-turn, losing the turn)
  warren wake NAME       start it again on the same conversation
  warren set NAME [--dir=DIR [--move]] [--kind=KIND] [--extra=ARGS] [--sys=PROMPT] [--matrix=on|off]
                         change how an agent starts, from its next start on
                         (--move, while asleep: carry the conversation to DIR
                         and merge the old directory's memories into DIR's;
                         --kind, while asleep: another harness, from a new
                         conversation)
  warren join NAME ROOM  invite an agent to a Matrix room (chat; see man warren)
  warren rename NAME NEW-NAME [--force]
                         give an agent a new name: the command line's, the
                         row's and its session's; same conversation
  warren renew NAME [--matrix=on|off] [--force]
                         move an agent onto this warren (its daemon keeps the
                         binary it started from), optionally turning chat on
  warren cycle [NAME...] [--renew]
                         restart agents (default: all but this one) as each
                         comes to rest: no turn, no background shells or
                         subagents (--renew: renew each instead)
  warren attach NAME     view a single agent raw (no sidebar)
  warren restore [NAME]  bring back agents this machine lost when it stopped (asleep)
  warren sessions [KIND] list resumable sessions (claude, omp, agy, or codex)
  warren help            show this help

Agents run as independent daemons: the dashboard (and your SSH connection)
can die and restart freely without touching them.
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sub = args.first().map(String::as_str).unwrap_or("up");
    let rest = if args.is_empty() {
        &args[..]
    } else {
        &args[1..]
    };

    let result: Result<()> = match sub {
        "up" => dash::run(),
        "new" | "create" => cli::cmd_new(rest),
        "ls" | "list" => cli::cmd_ls(),
        "kill" | "rm" => cli::cmd_kill(rest),
        "sleep" => cli::cmd_power(rest, false),
        "wake" => cli::cmd_power(rest, true),
        "set" => cli::cmd_set(rest),
        "join" => cli::cmd_join(rest),
        "rename" => cli::cmd_rename(rest),
        "renew" => cli::cmd_renew(rest),
        "cycle" => cycle::cmd_cycle(rest),
        "attach" => cli::cmd_attach(rest),
        "restore" => cli::cmd_restore(rest),
        "sessions" => sessions::cmd_sessions(rest),
        "hook" => hooks::cmd_hook(rest),
        "__mcp" => matrix::cmd_mcp(rest),
        "__roster" => remote::wire::cmd_roster(),
        "__pipe" => remote::wire::cmd_pipe(rest),
        "__daemon" => daemon::DaemonArgs::parse(rest).and_then(daemon::run),
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(())
        }
        _ => {
            eprintln!("warren: unknown command '{sub}' (try: warren help)");
            std::process::exit(1);
        }
    };

    if let Err(e) = result {
        eprintln!("warren: {e:#}");
        std::process::exit(1);
    }
}
