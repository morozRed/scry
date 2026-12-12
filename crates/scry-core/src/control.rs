//! Stopping a process. Every caller, human or agent, goes through the same steps before
//! each signal, SIGKILL included, in this order:
//!
//! 1. a kqueue watch is put on the pid, for its exit and for an exec;
//! 2. for a target named by port, the process must still hold that port;
//! 3. a [`Gate`] reads the machine and the config again: stopping is still allowed, the
//!    process is still the viewer's own and not the system's, and, for a reap, still a
//!    leftover of the session it was listed under;
//! 4. the gate writes an audit row saying what is about to be sent, flushed to disk, and
//!    nothing is sent when it cannot;
//! 5. the gate reads `destructive` and the keep list once more, after that row;
//! 6. the identity `(pid, start_time)` is read again, then the watch is asked, without
//!    waiting, whether that process exited or exec'd at any point since step 1;
//! 7. the signal.
//!
//! The watch belongs to the process, not the number, so a process that exits after step 1
//! is caught even when its pid is handed to another before the identity is read, and one
//! that execs another program while it is being judged, keeping its pid and start time, is
//! caught as well. What remains is the few microseconds between the last question to the
//! watch and `kill(2)`: the process would have to exit and macOS hand its pid to a new
//! process in that time, which takes the pid counter going all the way round. No call on
//! macOS signals a process by anything but its pid, so that window cannot be closed.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::model::{ProcId, Process, Proto, Snapshot};
use crate::sys::{self, Liveness};
use crate::view::ports::port_label;

/// How long SIGTERM gets before Scry reports the process as still running.
pub const TERM_GRACE: Duration = Duration::from_secs(3);
const KILL_GRACE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(25);

/// How long a port is watched after its holder was stopped, for whatever takes it again.
pub const PORT_WATCH: Duration = Duration::from_secs(1);
const PORT_POLL: Duration = Duration::from_millis(100);

/// Executables under these prefixes belong to macOS.
const SYSTEM_PREFIXES: [&str; 4] = ["/System/", "/usr/libexec/", "/usr/sbin/", "/sbin/"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Pid(i32),
    Port(u16),
}

impl FromStr for Target {
    type Err = String;

    /// `4821` is a pid, `:3000` a port.
    fn from_str(s: &str) -> Result<Self, String> {
        match s.strip_prefix(':') {
            Some(port) => port
                .parse()
                .map(Target::Port)
                .map_err(|_| format!("`{s}` is not a port")),
            None => s
                .parse()
                .map(Target::Pid)
                .map_err(|_| format!("`{s}` is neither a pid nor :port")),
        }
    }
}

/// A process chosen to stop, with what the confirmation shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StopTarget {
    pub id: ProcId,
    /// The command label, or the process name when there is none. For a multiprocessing
    /// worker, the label of the process it works for.
    pub process: String,
    /// The pid of that process, when the target is a worker.
    pub worker_of: Option<i32>,
    /// Set when the target was named by port. The pid must still hold it when signalled.
    pub port: Option<(Proto, u16)>,
}

impl StopTarget {
    /// How a confirmation names the process: `` `next dev` `` or `` a worker of `uvicorn …` ``.
    pub fn described(&self) -> String {
        let label = crate::view::ports::clip(&self.process, 120);
        match self.worker_of {
            Some(_) => format!("a worker of `{label}`"),
            None => format!("`{label}`"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "refused", rename_all = "snake_case")]
pub enum Refusal {
    NotFound {
        target: String,
    },
    NotYours {
        pid: i32,
        owner: String,
    },
    Protected {
        pid: i32,
        reason: String,
    },
    Ambiguous {
        port: u16,
        pids: Vec<i32>,
    },
    /// The pid exited, or now belongs to a different process than the one chosen.
    Changed {
        pid: i32,
    },
    NotHolding {
        pid: i32,
        port: String,
    },
    SignalFailed {
        pid: i32,
        error: String,
    },
    /// The leftover rule no longer selects it, re-checked just before the signal.
    NotLeftover {
        pid: i32,
        why: String,
    },
    /// `destructive = false` in the config.
    Disabled {
        config: String,
        line: Option<usize>,
    },
    /// The audit row could not be written, so nothing is signalled.
    Unaudited {
        error: String,
    },
    /// `--session` named the start of more than one session's id.
    AmbiguousSession {
        session: String,
        ids: Vec<String>,
    },
    /// `--session` named no session Scry knows.
    NoSession {
        session: String,
    },
}

impl Refusal {
    /// Why, in a sentence, without saying that nothing was signalled.
    pub fn reason(&self) -> String {
        match self {
            Refusal::NotFound { target } => format!("Nothing found for {target}."),
            Refusal::NotYours { pid, owner } => {
                format!("pid {pid} is owned by {owner}. Scry stops only your own processes.")
            }
            Refusal::Protected { pid, reason } => format!("pid {pid} is protected: {reason}."),
            Refusal::Ambiguous { port, pids } => format!(
                ":{port} is held by several processes ({}). Stop one by pid.",
                pids.iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Refusal::Changed { pid } => {
                format!("pid {pid} is no longer the process that was chosen.")
            }
            Refusal::NotHolding { pid, port } => format!("pid {pid} no longer has {port} open."),
            Refusal::SignalFailed { pid, error } => {
                format!("Signalling pid {pid} failed: {error}.")
            }
            Refusal::NotLeftover { pid, why } => format!(
                "pid {pid} is no longer a leftover: {}.",
                why.trim_end_matches('.')
            ),
            Refusal::Disabled { config, line } => {
                let at = line.map(|l| format!(" line {l}")).unwrap_or_default();
                format!(
                    "Stopping is turned off by `destructive = false` in {config}{at}. Set it to true to allow stop and reap."
                )
            }
            Refusal::Unaudited { error } => {
                format!("The audit row could not be written: {error}")
            }
            Refusal::AmbiguousSession { session, ids } => format!(
                "`{session}` starts more than one session's id: {}. Give more of it.",
                ids.join(", ")
            ),
            Refusal::NoSession { session } => {
                format!("No session Scry knows has an id that is or starts with `{session}`.")
            }
        }
    }

    /// The reason short enough for one footer line at 80 columns.
    pub fn brief(&self) -> String {
        match self {
            Refusal::NotYours { pid, .. } => format!("pid {pid} is not yours."),
            Refusal::Protected { pid, .. } => format!("pid {pid} is protected."),
            Refusal::NotHolding { pid, .. } => format!("pid {pid} closed its port."),
            Refusal::SignalFailed { pid, .. } => format!("signalling pid {pid} failed."),
            Refusal::NotLeftover { pid, .. } => format!("pid {pid} is no longer a leftover."),
            Refusal::Disabled { config, line } => {
                let name = config.rsplit('/').next().unwrap_or(config);
                let name = name.split(' ').next().unwrap_or(name);
                let at = line.map(|l| format!(" line {l}")).unwrap_or_default();
                format!("`destructive = false` in {name}{at}.")
            }
            Refusal::Unaudited { .. } => "the audit row could not be written.".into(),
            other => other.reason(),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Changed { .. } | Refusal::NotHolding { .. } | Refusal::NotLeftover { .. } => {
                write!(f, "{} Nothing was signalled.", self.reason())
            }
            Refusal::Unaudited { error } => write!(
                f,
                "The audit row could not be written, so nothing was signalled: {error}"
            ),
            other => f.write_str(&other.reason()),
        }
    }
}

impl std::error::Error for Refusal {}

/// Chooses the process a target names, or says why it may not be stopped.
pub fn resolve(snap: &Snapshot, target: Target) -> Result<StopTarget, Refusal> {
    let (pid, port) = match target {
        Target::Pid(pid) => (pid, None),
        Target::Port(port) => {
            let holders: Vec<_> = snap
                .sockets
                .iter()
                .filter(|s| s.is_listening() && s.local_port == port)
                .collect();
            let mut pids: Vec<i32> = holders.iter().map(|s| s.pid).collect();
            pids.sort();
            pids.dedup();
            match pids.as_slice() {
                [] => {
                    return Err(Refusal::NotFound {
                        target: format!(":{port}"),
                    });
                }
                [pid] => (*pid, Some((holders[0].proto, port))),
                _ => return Err(Refusal::Ambiguous { port, pids }),
            }
        }
    };
    let Some(p) = snap.process(pid) else {
        return Err(Refusal::NotFound {
            target: format!("pid {pid}"),
        });
    };
    guard(p, snap)?;
    let parent = snap.worker_parent(p);
    Ok(StopTarget {
        id: p.id,
        process: parent.unwrap_or(p).label(),
        worker_of: parent.map(|w| w.id.pid),
        port,
    })
}

/// The macOS directory an executable runs from, if it is one of macOS's own.
pub fn system_prefix(exe: &str) -> Option<&'static str> {
    SYSTEM_PREFIXES.iter().copied().find(|s| exe.starts_with(s))
}

/// Refuses what Scry never stops, whatever chose it: pids below 100, launchd, macOS's own
/// executables, other users' processes and this process.
pub fn guard(p: &Process, snap: &Snapshot) -> Result<(), Refusal> {
    let pid = p.id.pid;
    let protected = |reason: &str| {
        Err(Refusal::Protected {
            pid,
            reason: reason.into(),
        })
    };
    if pid < 100 {
        return protected("pids below 100 belong to the system");
    }
    if p.name == "launchd" {
        return protected("it is launchd");
    }
    if let Some(prefix) = p.exe.as_deref().and_then(system_prefix) {
        return protected(&format!("it runs from {prefix}"));
    }
    if p.uid != snap.viewer_uid {
        return Err(Refusal::NotYours {
            pid,
            owner: snap.owner_name(p.uid),
        });
    }
    if pid == std::process::id() as i32 {
        return protected("it is this scry process");
    }
    Ok(())
}

/// The identity check before a signal: same pid, same start time, not already exited.
pub fn check_identity(expected: ProcId, now: Option<Liveness>) -> Result<(), Refusal> {
    match now {
        Some(l) if l.start_us == expected.start_us && !l.zombie => Ok(()),
        _ => Err(Refusal::Changed { pid: expected.pid }),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Outcome {
    /// The process exited after `signal`.
    Exited { signal: String, after_ms: u64 },
    /// Still alive after SIGTERM and its grace period. SIGKILL needs `--kill`.
    StillRunning { after_ms: u64 },
    /// Still alive after SIGTERM, and SIGKILL was not sent: the check before it failed.
    KillRefused { after_ms: u64, why: String },
}

/// What must hold right before each signal besides the identity, and the audit row that
/// comes before it. Every stop and reap passes one; see the module's steps.
pub trait Gate {
    /// Everything but the identity, read again: allowed, the viewer's own and not the
    /// system's, and for a reap still a leftover.
    fn check(&mut self, id: ProcId) -> Result<(), Refusal>;
    /// Records that `signal` is about to go to `id`. An error refuses the signal.
    fn intend(&mut self, id: ProcId, signal: &str) -> Result<(), Refusal>;
    /// After the audit row, right before the identity and the signal: the config read
    /// once more, so a `destructive = false` or a keep entry saved while the row was
    /// written still refuses.
    fn confirm(&mut self, id: ProcId) -> Result<(), Refusal>;
}

/// What stopping needs from the system. Tests stand in for it to show the order of the
/// checks and signals.
pub(crate) trait Host {
    fn liveness(&self, pid: i32) -> Option<Liveness>;
    fn holds_port(&self, pid: i32, proto: Proto, port: u16) -> Option<bool>;
    /// Starts watching the process that holds `pid` for its exit or an exec.
    fn watch(&self, pid: i32) -> std::io::Result<Box<dyn Watch>>;
    fn signal(&self, pid: i32, sig: libc::c_int) -> std::io::Result<()>;
}

/// A watch from [`Host::watch`].
pub(crate) trait Watch {
    /// Whether the process exited or exec'd since the watch began. An error counts as yes.
    fn changed(&self) -> bool;
}

impl Watch for sys::kqueue::ChangeWatch {
    fn changed(&self) -> bool {
        sys::kqueue::ChangeWatch::changed(self).unwrap_or(true)
    }
}

pub(crate) struct Live;

impl Host for Live {
    fn liveness(&self, pid: i32) -> Option<Liveness> {
        sys::liveness(pid)
    }

    fn holds_port(&self, pid: i32, proto: Proto, port: u16) -> Option<bool> {
        sys::sockets::pid_holds_port(pid, proto, port)
    }

    fn watch(&self, pid: i32) -> std::io::Result<Box<dyn Watch>> {
        Ok(Box::new(sys::kqueue::ChangeWatch::new(pid)?))
    }

    fn signal(&self, pid: i32, sig: libc::c_int) -> std::io::Result<()> {
        if unsafe { libc::kill(pid, sig) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

/// SIGTERM, then up to `grace` for the process to exit. With `kill`, a process still alive
/// after that gets SIGKILL. `gate` comes before each signal.
pub fn stop(
    t: &StopTarget,
    kill: bool,
    grace: Duration,
    gate: &mut dyn Gate,
) -> Result<Outcome, Refusal> {
    stop_on(&Live, t, kill, grace, gate)
}

pub(crate) fn stop_on(
    host: &impl Host,
    t: &StopTarget,
    kill: bool,
    grace: Duration,
    gate: &mut dyn Gate,
) -> Result<Outcome, Refusal> {
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    authorised_signal(host, t, gate, libc::SIGTERM)?;
    let term_worked = || {
        Ok(Outcome::Exited {
            signal: "SIGTERM".into(),
            after_ms: elapsed(),
        })
    };
    if wait_gone(host, t.id, grace) {
        return term_worked();
    }
    if !kill {
        return Ok(Outcome::StillRunning {
            after_ms: elapsed(),
        });
    }
    // A port target that let go of its port after SIGTERM is not escalated: the process
    // still running is no longer the one named by that port.
    match authorised_signal(host, t, gate, libc::SIGKILL) {
        Ok(()) => {}
        // Gone between the wait and now, or as SIGKILL was sent: SIGTERM ended it.
        Err(Refusal::Changed { .. }) => return term_worked(),
        Err(r @ Refusal::SignalFailed { .. }) => return Err(r),
        Err(r) => {
            return Ok(Outcome::KillRefused {
                after_ms: elapsed(),
                why: r.reason(),
            });
        }
    }
    let gone = wait_gone(host, t.id, KILL_GRACE);
    let after_ms = elapsed();
    if gone {
        Ok(Outcome::Exited {
            signal: "SIGKILL".into(),
            after_ms,
        })
    } else {
        Ok(Outcome::StillRunning { after_ms })
    }
}

/// SIGKILL alone, for a process that outlived SIGTERM and a second confirmation, after
/// `gate`.
pub fn kill(t: &StopTarget, gate: &mut dyn Gate) -> Result<Outcome, Refusal> {
    kill_on(&Live, t, gate)
}

pub(crate) fn kill_on(
    host: &impl Host,
    t: &StopTarget,
    gate: &mut dyn Gate,
) -> Result<Outcome, Refusal> {
    let started = Instant::now();
    authorised_signal(host, t, gate, libc::SIGKILL)?;
    let gone = wait_gone(host, t.id, KILL_GRACE);
    let after_ms = started.elapsed().as_millis() as u64;
    if gone {
        Ok(Outcome::Exited {
            signal: "SIGKILL".into(),
            after_ms,
        })
    } else {
        Ok(Outcome::StillRunning { after_ms })
    }
}

/// The module's steps for one signal: the watch first, then the port, the gate, the audit
/// row and the config once more, then the identity and the watch again, then the signal.
fn authorised_signal(
    host: &impl Host,
    t: &StopTarget,
    gate: &mut dyn Gate,
    sig: libc::c_int,
) -> Result<(), Refusal> {
    let id = t.id;
    let watch = host.watch(id.pid).map_err(|e| match e.raw_os_error() {
        Some(libc::ESRCH) => Refusal::Changed { pid: id.pid },
        _ => Refusal::SignalFailed {
            pid: id.pid,
            error: format!("cannot watch it: {e}"),
        },
    })?;
    // The same process, unchanged since the watch began: nothing it did after that can
    // pass for what was checked.
    let unchanged = || -> Result<(), Refusal> {
        check_identity(id, host.liveness(id.pid))?;
        if watch.changed() {
            return Err(Refusal::Changed { pid: id.pid });
        }
        Ok(())
    };
    if let Some((proto, port)) = t.port
        && host.holds_port(id.pid, proto, port) != Some(true)
    {
        unchanged()?;
        return Err(Refusal::NotHolding {
            pid: id.pid,
            port: port_label(proto, port),
        });
    }
    gate.check(id)?;
    gate.intend(
        id,
        if sig == libc::SIGKILL {
            "SIGKILL"
        } else {
            "SIGTERM"
        },
    )?;
    gate.confirm(id)?;
    // The port check and the gate read the pid's files, and the pid can be reused
    // meanwhile, so the identity is read after them, right before the signal.
    unchanged()?;
    match host.signal(id.pid, sig) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Err(Refusal::Changed { pid: id.pid }),
        Err(e) => Err(Refusal::SignalFailed {
            pid: id.pid,
            error: e.to_string(),
        }),
    }
}

/// Who listens on a port after the process that held it was stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Holder {
    pub pid: i32,
    /// It started after the stop: something, such as a launchd service with `KeepAlive` or
    /// a process manager, started the server again. Otherwise it is an older process that
    /// shares the socket and outlived the one stopped.
    pub restarted: bool,
}

impl Holder {
    /// What to tell the person who wanted the port free.
    pub fn sentence(&self, port: &str) -> String {
        let pid = self.pid;
        if self.restarted {
            format!(
                "{port} is listening again, held by pid {pid}, which started after the stop: \
                 something restarts this server, such as a launchd service or a process \
                 manager. Stop it there, for example with `brew services stop <name>` or \
                 `launchctl bootout`."
            )
        } else {
            format!(
                "{port} is still held by pid {pid}, which shares the socket with the process \
                 that was stopped."
            )
        }
    }
}

/// Watches `port` for `wait` after its holder was stopped at `stopped_ms`. Returns as soon
/// as a process started since then listens on it, and otherwise whoever still holds it when
/// the wait is over. `None` when the port stayed free, or the socket table cannot be read.
pub fn port_after(proto: Proto, port: u16, stopped_ms: i64, wait: Duration) -> Option<Holder> {
    let until = Instant::now() + wait;
    loop {
        let holders: Vec<i32> = sys::sockets::read(proto)
            .ok()?
            .iter()
            .filter(|s| s.is_listening() && s.local_port == port)
            .map(|s| s.pid)
            .collect();
        let started = |pid: i32| sys::liveness(pid).map(|l| l.start_us);
        if let Some(pid) = newest_since(&holders, stopped_ms * 1000, started) {
            return Some(Holder {
                pid,
                restarted: true,
            });
        }
        if Instant::now() >= until {
            return holders.first().map(|&pid| Holder {
                pid,
                restarted: false,
            });
        }
        std::thread::sleep(PORT_POLL);
    }
}

/// The first of `holders` that started at or after `since_us`, by `started`.
fn newest_since(
    holders: &[i32],
    since_us: i64,
    started: impl Fn(i32) -> Option<i64>,
) -> Option<i32> {
    holders
        .iter()
        .copied()
        .find(|&pid| started(pid).is_some_and(|at| at >= since_us))
}

fn wait_gone(host: &impl Host, id: ProcId, timeout: Duration) -> bool {
    let until = Instant::now() + timeout;
    loop {
        if check_identity(id, host.liveness(id.pid)).is_err() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture;
    use std::cell::{Cell, RefCell};
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    fn typical() -> Snapshot {
        fixture::parse(include_str!("../../../fixtures/typical.json")).unwrap()
    }

    #[test]
    fn targets_parse_as_pid_or_port() {
        assert_eq!("4821".parse(), Ok(Target::Pid(4821)));
        assert_eq!(":3000".parse(), Ok(Target::Port(3000)));
        assert!(":x".parse::<Target>().is_err());
        assert!("abc".parse::<Target>().is_err());
    }

    #[test]
    fn a_port_resolves_to_its_one_holder() {
        let t = resolve(&typical(), Target::Port(3000)).unwrap();
        assert_eq!(t.id.pid, 1320);
        assert_eq!(t.process, "next dev");
        assert_eq!(t.port, Some((Proto::Tcp, 3000)));
        assert_eq!(t.described(), "`next dev`");
    }

    #[test]
    fn a_worker_is_described_by_the_process_it_works_for() {
        let mut snap = typical();
        let mut worker = snap.process(1320).unwrap().clone();
        worker.id.pid = 1330;
        worker.ppid = 1320;
        worker.worker = true;
        snap.processes.push(worker);
        for s in snap.sockets.iter_mut().filter(|s| s.local_port == 3000) {
            s.pid = 1330;
        }
        let t = resolve(&snap, Target::Port(3000)).unwrap();
        assert_eq!((t.id.pid, t.worker_of), (1330, Some(1320)));
        assert_eq!(t.described(), "a worker of `next dev`");
    }

    #[test]
    fn system_and_other_users_processes_are_refused() {
        let snap = typical();
        assert!(matches!(
            resolve(&snap, Target::Port(22)),
            Err(Refusal::Protected { pid: 1, .. })
        ));
        assert!(matches!(
            resolve(&snap, Target::Pid(412)),
            Err(Refusal::Protected { .. })
        ));
        let mut s = snap.clone();
        let p = s.processes.iter_mut().find(|p| p.id.pid == 412).unwrap();
        p.exe = Some("/opt/x/server".into());
        assert_eq!(
            resolve(&s, Target::Pid(412)),
            Err(Refusal::NotYours {
                pid: 412,
                owner: "root".into()
            })
        );
        assert!(matches!(
            resolve(&snap, Target::Pid(99999)),
            Err(Refusal::NotFound { .. })
        ));
        assert!(matches!(
            resolve(&snap, Target::Port(9)),
            Err(Refusal::NotFound { .. })
        ));
    }

    #[test]
    fn a_holder_that_started_after_the_stop_was_restarted() {
        let started = |pid: i32| match pid {
            10 => Some(900),
            11 => Some(1_000),
            _ => None,
        };
        assert_eq!(newest_since(&[10, 11], 1_000, started), Some(11));
        assert_eq!(newest_since(&[10, 12], 1_000, started), None);
        let again = Holder {
            pid: 11,
            restarted: true,
        };
        assert!(
            again
                .sentence(":8080")
                .starts_with(":8080 is listening again")
        );
        let shared = Holder {
            pid: 10,
            restarted: false,
        };
        assert!(
            shared
                .sentence(":8080")
                .starts_with(":8080 is still held by pid 10")
        );
    }

    #[test]
    fn several_holders_are_ambiguous() {
        let mut snap = typical();
        let mut other = snap.sockets[2].clone();
        other.pid = 1321;
        snap.sockets.push(other);
        assert_eq!(
            resolve(&snap, Target::Port(3000)),
            Err(Refusal::Ambiguous {
                port: 3000,
                pids: vec![1320, 1321]
            })
        );
    }

    #[test]
    fn identity_must_match_start_time_and_be_alive() {
        let id = ProcId {
            pid: 500,
            start_us: 10,
        };
        let live = |start_us, zombie| Some(Liveness { start_us, zombie });
        assert_eq!(check_identity(id, live(10, false)), Ok(()));
        assert!(check_identity(id, live(11, false)).is_err());
        assert!(check_identity(id, live(10, true)).is_err());
        assert!(check_identity(id, None).is_err());
    }

    /// A process that answers through `Host` and logs every call.
    #[derive(Default)]
    struct Fake {
        start_us: Cell<i64>,
        exited: Cell<bool>,
        /// Set to make the pid be reused, with this start time, while its files are read.
        reused_as: Option<i64>,
        /// The process exits on its own once `liveness` has been asked this many times.
        exits_after: Cell<Option<usize>>,
        /// The watch reports an exit that came after the identity was read.
        exits_after_identity: bool,
        ignores_term: bool,
        /// Closes its port when SIGTERM arrives, and keeps running when it ignores it.
        closes_port_on_term: bool,
        termed: Cell<bool>,
        /// Execs so far. A watch sees those after it began.
        execs: std::rc::Rc<Cell<u32>>,
        log: RefCell<Vec<&'static str>>,
    }

    impl Fake {
        fn gone(&self) -> bool {
            if self.exits_after.get() == Some(0) {
                self.exited.set(true);
            }
            self.exited.get()
        }
    }

    struct FakeWatch {
        exits_after_identity: bool,
        execs_at_start: u32,
        execs: std::rc::Rc<Cell<u32>>,
    }

    impl Watch for FakeWatch {
        fn changed(&self) -> bool {
            self.exits_after_identity || self.execs.get() > self.execs_at_start
        }
    }

    impl Host for Fake {
        fn liveness(&self, _pid: i32) -> Option<Liveness> {
            self.log.borrow_mut().push("liveness");
            let gone = self.gone();
            if let Some(n) = self.exits_after.get().filter(|&n| n > 0) {
                self.exits_after.set(Some(n - 1));
            }
            (!gone).then(|| Liveness {
                start_us: self.start_us.get(),
                zombie: false,
            })
        }

        fn holds_port(&self, _pid: i32, _proto: Proto, _port: u16) -> Option<bool> {
            self.log.borrow_mut().push("holds_port");
            if let Some(s) = self.reused_as {
                self.start_us.set(s);
            }
            Some(!(self.closes_port_on_term && self.termed.get()))
        }

        fn watch(&self, _pid: i32) -> std::io::Result<Box<dyn Watch>> {
            self.log.borrow_mut().push("watch");
            if self.gone() {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(Box::new(FakeWatch {
                exits_after_identity: self.exits_after_identity,
                execs_at_start: self.execs.get(),
                execs: self.execs.clone(),
            }))
        }

        fn signal(&self, _pid: i32, sig: libc::c_int) -> std::io::Result<()> {
            let kill = sig == libc::SIGKILL;
            self.log
                .borrow_mut()
                .push(if kill { "SIGKILL" } else { "SIGTERM" });
            if self.gone() {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            self.termed.set(true);
            if kill || !self.ignores_term {
                self.exited.set(true);
            }
            Ok(())
        }
    }

    /// A gate that allows everything and logs, in the host's log, each time it is asked.
    struct Logged<'a>(&'a RefCell<Vec<&'static str>>);

    impl Gate for Logged<'_> {
        fn check(&mut self, _: ProcId) -> Result<(), Refusal> {
            self.0.borrow_mut().push("check");
            Ok(())
        }

        fn intend(&mut self, _: ProcId, signal: &str) -> Result<(), Refusal> {
            self.0.borrow_mut().push(match signal {
                "SIGKILL" => "intend SIGKILL",
                _ => "intend SIGTERM",
            });
            Ok(())
        }

        fn confirm(&mut self, _: ProcId) -> Result<(), Refusal> {
            self.0.borrow_mut().push("confirm");
            Ok(())
        }
    }

    /// The gate of a stop that nothing else constrains, for the live tests below.
    struct Open;

    impl Gate for Open {
        fn check(&mut self, _: ProcId) -> Result<(), Refusal> {
            Ok(())
        }

        fn intend(&mut self, _: ProcId, _: &str) -> Result<(), Refusal> {
            Ok(())
        }

        fn confirm(&mut self, _: ProcId) -> Result<(), Refusal> {
            Ok(())
        }
    }

    fn fake_target(port: bool) -> StopTarget {
        StopTarget {
            id: ProcId {
                pid: 500,
                start_us: 0,
            },
            process: "server".into(),
            worker_of: None,
            port: port.then_some((Proto::Tcp, 3000)),
        }
    }

    fn stop_fake(host: &Fake, t: &StopTarget, kill: bool) -> Result<Outcome, Refusal> {
        stop_on(host, t, kill, Duration::ZERO, &mut Logged(&host.log))
    }

    #[test]
    fn a_pid_reused_during_the_port_check_is_not_signalled() {
        let host = Fake {
            reused_as: Some(1),
            ..Fake::default()
        };
        assert_eq!(
            stop_fake(&host, &fake_target(true), true),
            Err(Refusal::Changed { pid: 500 })
        );
        assert_eq!(
            *host.log.borrow(),
            [
                "watch",
                "holds_port",
                "check",
                "intend SIGTERM",
                "confirm",
                "liveness"
            ]
        );
    }

    #[test]
    fn each_signal_comes_after_the_gate_the_audit_the_watch_and_the_identity() {
        let host = Fake {
            ignores_term: true,
            ..Fake::default()
        };
        let out = stop_fake(&host, &fake_target(true), true).unwrap();
        assert!(
            matches!(out, Outcome::Exited { ref signal, .. } if signal == "SIGKILL"),
            "{out:?}"
        );
        assert_eq!(
            *host.log.borrow(),
            [
                "watch",
                "holds_port",
                "check",
                "intend SIGTERM",
                "confirm",
                "liveness",
                "SIGTERM",
                "liveness",
                "watch",
                "holds_port",
                "check",
                "intend SIGKILL",
                "confirm",
                "liveness",
                "SIGKILL",
                "liveness"
            ]
        );
    }

    #[test]
    fn a_process_that_exits_after_its_identity_is_read_is_not_signalled() {
        let host = Fake {
            exits_after_identity: true,
            ..Fake::default()
        };
        assert_eq!(
            stop_fake(&host, &fake_target(false), false),
            Err(Refusal::Changed { pid: 500 })
        );
        assert_eq!(
            *host.log.borrow(),
            ["watch", "check", "intend SIGTERM", "confirm", "liveness"]
        );
    }

    /// A gate that lets the process exec another program while it judges, at the `nth`
    /// signal, from 1.
    struct ExecsWhileJudged<'a> {
        host: &'a Fake,
        nth: u32,
        checks: u32,
    }

    impl Gate for ExecsWhileJudged<'_> {
        fn check(&mut self, _: ProcId) -> Result<(), Refusal> {
            self.checks += 1;
            if self.checks == self.nth {
                self.host.execs.set(self.host.execs.get() + 1);
            }
            Ok(())
        }
        fn intend(&mut self, _: ProcId, _: &str) -> Result<(), Refusal> {
            Ok(())
        }
        fn confirm(&mut self, _: ProcId) -> Result<(), Refusal> {
            Ok(())
        }
    }

    #[test]
    fn a_process_that_execs_while_it_is_judged_is_not_signalled() {
        // The exec keeps the pid and the start time, so only the watch can tell.
        let host = Fake::default();
        let mut gate = ExecsWhileJudged {
            host: &host,
            nth: 1,
            checks: 0,
        };
        let got = stop_on(&host, &fake_target(false), true, Duration::ZERO, &mut gate);
        assert_eq!(got, Err(Refusal::Changed { pid: 500 }));
        assert!(!host.log.borrow().contains(&"SIGTERM"));
        let got = kill_on(
            &host,
            &fake_target(false),
            &mut ExecsWhileJudged {
                host: &host,
                nth: 1,
                checks: 0,
            },
        );
        assert_eq!(got, Err(Refusal::Changed { pid: 500 }));
        assert!(!host.log.borrow().contains(&"SIGKILL"));

        // Between SIGTERM and SIGKILL: SIGKILL is not sent.
        let host = Fake {
            ignores_term: true,
            ..Fake::default()
        };
        let mut gate = ExecsWhileJudged {
            host: &host,
            nth: 2,
            checks: 0,
        };
        stop_on(&host, &fake_target(false), true, Duration::ZERO, &mut gate).unwrap();
        assert!(host.log.borrow().contains(&"SIGTERM"));
        assert!(!host.log.borrow().contains(&"SIGKILL"));
    }

    #[test]
    fn a_port_target_that_lets_go_of_its_port_after_sigterm_is_not_killed() {
        let host = Fake {
            ignores_term: true,
            closes_port_on_term: true,
            ..Fake::default()
        };
        let out = stop_fake(&host, &fake_target(true), true).unwrap();
        let Outcome::KillRefused { why, .. } = &out else {
            panic!("{out:?}");
        };
        assert_eq!(why, "pid 500 no longer has :3000 open.");
        let log = host.log.borrow();
        assert!(!log.contains(&"SIGKILL"), "{log:?}");
        assert!(
            !log.contains(&"intend SIGKILL"),
            "nothing to audit: {log:?}"
        );
    }

    #[test]
    fn a_gate_that_refuses_or_cannot_audit_sends_nothing() {
        /// Refuses at the check (0), the audit row (1) or the last read of the config (2).
        struct No(Refusal, u8);
        impl Gate for No {
            fn check(&mut self, _: ProcId) -> Result<(), Refusal> {
                if self.1 == 0 {
                    Err(self.0.clone())
                } else {
                    Ok(())
                }
            }
            fn intend(&mut self, _: ProcId, _: &str) -> Result<(), Refusal> {
                if self.1 == 1 {
                    Err(self.0.clone())
                } else {
                    Ok(())
                }
            }
            fn confirm(&mut self, _: ProcId) -> Result<(), Refusal> {
                Err(self.0.clone())
            }
        }
        for refusal in [
            Refusal::Disabled {
                config: "~/.config/scry/config.toml".into(),
                line: Some(3),
            },
            Refusal::Unaudited {
                error: "disk full".into(),
            },
        ] {
            for at in 0..3 {
                let host = Fake::default();
                let mut gate = No(refusal.clone(), at);
                let got = stop_on(&host, &fake_target(false), true, Duration::ZERO, &mut gate);
                assert_eq!(got, Err(refusal.clone()));
                let got = kill_on(&host, &fake_target(false), &mut gate);
                assert_eq!(got, Err(refusal.clone()));
                assert_eq!(*host.log.borrow(), ["watch", "watch"], "no signal");
            }
        }
    }

    #[test]
    fn a_process_that_exits_just_before_sigkill_was_stopped_by_sigterm() {
        // Alive through the wait, gone at the check before SIGKILL.
        let host = Fake {
            ignores_term: true,
            exits_after: Cell::new(Some(2)),
            ..Fake::default()
        };
        let out = stop_fake(&host, &fake_target(false), true).unwrap();
        assert!(
            matches!(out, Outcome::Exited { ref signal, .. } if signal == "SIGTERM"),
            "{out:?}"
        );
        assert!(!host.log.borrow().contains(&"SIGKILL"));

        // Alive at that check, gone by the time SIGKILL is sent.
        let host = Fake {
            ignores_term: true,
            exits_after: Cell::new(Some(3)),
            ..Fake::default()
        };
        let out = stop_fake(&host, &fake_target(false), true).unwrap();
        assert!(
            matches!(out, Outcome::Exited { ref signal, .. } if signal == "SIGTERM"),
            "{out:?}"
        );
        assert_eq!(host.log.borrow().last(), Some(&"SIGKILL"));
    }

    /// `sleep 30` under `sh`, ignoring SIGTERM when asked. It returns once the shell has set
    /// its trap and exec'd `sleep`, which a fixed wait cannot promise on a busy machine: an
    /// exec after the watch begins would refuse the signal.
    fn spawn(ignore_term: bool) -> (Child, StopTarget) {
        let trap = if ignore_term { "trap '' TERM; " } else { "" };
        let mut child = Command::new("/bin/sh")
            .args(["-c", &format!("{trap}echo ready; exec /bin/sleep 30")])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        let pid = child.id() as i32;
        let until = Instant::now() + Duration::from_secs(5);
        while sys::exe_path(pid).as_deref() != Some("/bin/sleep") {
            assert!(Instant::now() < until, "sh never exec'd sleep");
            std::thread::sleep(Duration::from_millis(5));
        }
        let live = sys::liveness(pid).unwrap();
        let t = StopTarget {
            id: ProcId {
                pid,
                start_us: live.start_us,
            },
            process: "sleep".into(),
            worker_of: None,
            port: None,
        };
        (child, t)
    }

    #[test]
    fn a_reused_pid_is_refused_and_not_signalled() {
        let (mut child, mut t) = spawn(false);
        t.id.start_us += 1;
        assert_eq!(
            stop(&t, true, Duration::from_millis(200), &mut Open),
            Err(Refusal::Changed { pid: t.id.pid })
        );
        assert!(child.try_wait().unwrap().is_none(), "still running");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn sigterm_stops_a_process_and_reports_it() {
        let (mut child, t) = spawn(false);
        let out = stop(&t, false, TERM_GRACE, &mut Open).unwrap();
        assert!(
            matches!(out, Outcome::Exited { ref signal, .. } if signal == "SIGTERM"),
            "{out:?}"
        );
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn sigkill_comes_only_with_kill() {
        let (mut child, t) = spawn(true);
        let out = stop(&t, false, Duration::from_millis(300), &mut Open).unwrap();
        assert!(matches!(out, Outcome::StillRunning { .. }), "{out:?}");
        assert!(child.try_wait().unwrap().is_none());
        let out = stop(&t, true, Duration::from_millis(300), &mut Open).unwrap();
        assert!(
            matches!(out, Outcome::Exited { ref signal, .. } if signal == "SIGKILL"),
            "{out:?}"
        );
        child.wait().unwrap();
    }

    #[test]
    fn a_live_process_that_execs_while_it_is_judged_is_not_signalled() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read go; exec /bin/sleep 30"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let t = StopTarget {
            id: ProcId {
                pid,
                start_us: sys::liveness(pid).unwrap().start_us,
            },
            process: "sh".into(),
            worker_of: None,
            port: None,
        };
        /// Lets the shell exec `sleep` during the check, and waits until it has.
        struct Exec(Option<std::process::ChildStdin>, i32);
        impl Gate for Exec {
            fn check(&mut self, _: ProcId) -> Result<(), Refusal> {
                let seen = sys::kqueue::ChangeWatch::new(self.1).unwrap();
                use std::io::Write;
                writeln!(self.0.take().unwrap(), "go").unwrap();
                let until = Instant::now() + Duration::from_secs(5);
                while !seen.changed().unwrap() {
                    assert!(Instant::now() < until, "the shell never exec'd");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            }
            fn intend(&mut self, _: ProcId, _: &str) -> Result<(), Refusal> {
                Ok(())
            }
            fn confirm(&mut self, _: ProcId) -> Result<(), Refusal> {
                Ok(())
            }
        }
        let mut gate = Exec(child.stdin.take(), pid);
        assert_eq!(
            stop(&t, true, Duration::from_millis(200), &mut gate),
            Err(Refusal::Changed { pid })
        );
        assert!(child.try_wait().unwrap().is_none(), "never signalled");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_port_target_must_still_hold_its_port() {
        let (mut child, mut t) = spawn(false);
        t.port = Some((Proto::Tcp, 1));
        assert_eq!(
            stop(&t, false, TERM_GRACE, &mut Open),
            Err(Refusal::NotHolding {
                pid: t.id.pid,
                port: ":1".into()
            })
        );
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn sigkill_reports_elapsed_time_after_waiting_for_exit() {
        struct SlowKill {
            killed_at: Cell<Option<Instant>>,
            ignores_term: bool,
        }
        struct NeverChanged;
        impl Watch for NeverChanged {
            fn changed(&self) -> bool {
                false
            }
        }
        impl Host for SlowKill {
            fn liveness(&self, _: i32) -> Option<Liveness> {
                let gone = self
                    .killed_at
                    .get()
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(60));
                (!gone).then_some(Liveness {
                    start_us: 0,
                    zombie: false,
                })
            }
            fn holds_port(&self, _: i32, _: Proto, _: u16) -> Option<bool> {
                Some(true)
            }
            fn watch(&self, _: i32) -> std::io::Result<Box<dyn Watch>> {
                Ok(Box::new(NeverChanged))
            }
            fn signal(&self, _: i32, sig: libc::c_int) -> std::io::Result<()> {
                if sig == libc::SIGKILL || !self.ignores_term {
                    self.killed_at.set(Some(Instant::now()));
                }
                Ok(())
            }
        }

        let host = SlowKill {
            killed_at: Cell::new(None),
            ignores_term: true,
        };
        let out = kill_on(&host, &fake_target(false), &mut Open).unwrap();
        assert!(
            matches!(out, Outcome::Exited { ref signal, after_ms } if signal == "SIGKILL" && after_ms >= 50),
            "{out:?}"
        );

        let host = SlowKill {
            killed_at: Cell::new(None),
            ignores_term: true,
        };
        let out = stop_on(&host, &fake_target(false), true, Duration::ZERO, &mut Open).unwrap();
        assert!(
            matches!(out, Outcome::Exited { ref signal, after_ms } if signal == "SIGKILL" && after_ms >= 50),
            "{out:?}"
        );
    }
}
