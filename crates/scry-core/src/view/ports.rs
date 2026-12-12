//! The Ports view model: one row per listening process and port, each with the sentence
//! that explains it, and `why`'s evidence for one port. `scry ports` and `scry why` print
//! these; the TUI draws the same rows.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::{Detail, Evidence, Fact, State, Target, human_age};
use crate::control::system_prefix;
use crate::home::Home;
use crate::model::{Agent, IpFamily, ProjectKind, Proto, Snapshot, Socket, TcpState};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PortsView {
    pub rows: Vec<PortRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortRow {
    pub proto: Proto,
    pub port: u16,
    /// Bound addresses, `*` for any.
    pub addresses: Vec<String>,
    pub pid: i32,
    /// Workers that last used a socket held by this parent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_pids: Vec<i32>,
    /// `None` when the pid is not in the process list.
    pub start_us: Option<i64>,
    /// The command label, such as `next dev --port 3000`, for the viewer's own processes;
    /// the process name for others', and `pid N` when the pid is not in the process list.
    /// For a multiprocessing worker, the label of the process it works for.
    pub process: String,
    /// Set when the pid is a Python multiprocessing worker, such as the server process of
    /// `uvicorn --reload`: the pid of the process it works for, whose label `process` is.
    #[serde(default)]
    pub worker_of: Option<i32>,
    /// The process's uid, or the socket's when the process is not in the list.
    pub uid: u32,
    /// "you", or the account `uid` belongs to.
    pub owner: String,
    pub cwd: Option<String>,
    pub project: Option<String>,
    pub project_kind: Option<ProjectKind>,
    pub session: Option<SessionRef>,
    pub age_secs: Option<i64>,
    /// Physical footprint in bytes, readable for the viewer's own processes.
    #[serde(default)]
    pub ram: Option<u64>,
    /// `system` for macOS's listeners and other users', `unowned` for yours without a
    /// session stamp. Whether a stamped session is live or ended needs session tracking,
    /// so those have none yet.
    #[serde(default)]
    pub state: Option<State>,
    pub sentence: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRef {
    pub agent: Agent,
    pub id: String,
    /// The environment key the id came from.
    pub key: String,
}

impl PortRow {
    pub fn yours(&self, snap: &Snapshot) -> bool {
        self.uid == snap.viewer_uid
    }

    /// `:3000`, or `:5353/udp`.
    pub fn label(&self) -> String {
        port_label(self.proto, self.port)
    }

    fn mine(&self) -> bool {
        self.owner == "you"
    }

    /// `process` as a list shows it, with `(worker)` after a worker's parent's label.
    pub fn holder(&self) -> String {
        match self.worker_of {
            Some(_) => format!("{} (worker)", self.process),
            None => self.process.clone(),
        }
    }

    /// What the detail pane shows for the row.
    pub fn detail(&self) -> Detail {
        let fact = |label: &str, value: String| Fact {
            label: label.into(),
            value,
        };
        let mut facts = vec![fact("pid", self.pid.to_string())];
        if !self.mine() {
            facts.push(fact("user", self.owner.clone()));
        } else if self.state != Some(State::System)
            && let Some(addr) = self.addresses.first()
        {
            let addr = if addr.contains(':') {
                format!("[{addr}]")
            } else {
                addr.clone()
            };
            facts.push(fact("addr", format!("{addr}:{}", self.port)));
        }
        let evidence = self
            .session
            .iter()
            .map(|s| format!("{} in the process environment (exact)", s.key))
            .collect();
        Detail {
            title: format!("{} · {}", self.label(), self.holder()),
            facts,
            sentence: self.sentence.clone(),
            evidence,
        }
    }

    /// What `x` in the TUI would stop: only the viewer's own processes, never macOS's.
    pub fn stop_target(&self) -> Option<Target> {
        (self.mine() && self.start_us.is_some() && self.state != Some(State::System)).then(|| {
            Target {
                pid: self.pid,
                port: Some((self.proto, self.port)),
                start_us: self.start_us,
                command: self.holder(),
                session: self.session.as_ref().map(SessionRef::short),
                session_id: None,
                evidence: self.session.as_ref().map(|_| Evidence::Stamp),
                age_s: self.age_secs.unwrap_or(0).max(0) as u64,
                frees: self.ram,
                keep: None,
            }
        })
    }
}

impl SessionRef {
    /// `claude 7f3a9c2e`: the agent and the start of the id.
    pub fn short(&self) -> String {
        let id: String = self.id.chars().take(8).collect();
        format!("{} {id}", self.agent.short())
    }
}

pub fn port_label(proto: Proto, port: u16) -> String {
    match proto {
        Proto::Tcp => format!(":{port}"),
        Proto::Udp => format!(":{port}/udp"),
    }
}

impl PortsView {
    /// Paths are shown as [`Home::redact`] writes them: home as `~`, and the account name
    /// nowhere, as in a snapshot.
    pub fn build(snap: &Snapshot, home: Option<&Home>) -> PortsView {
        let mut groups: BTreeMap<(u16, Proto, i32), Vec<&Socket>> = BTreeMap::new();
        for s in snap.sockets.iter().filter(|s| s.is_listening()) {
            groups
                .entry((s.local_port, s.proto, s.pid))
                .or_default()
                .push(s);
        }
        let rows = groups
            .into_iter()
            .map(|((port, proto, pid), sockets)| row(snap, home, port, proto, pid, &sockets))
            .collect();
        PortsView { rows }
    }
}

fn row(
    snap: &Snapshot,
    home: Option<&Home>,
    port: u16,
    proto: Proto,
    pid: i32,
    sockets: &[&Socket],
) -> PortRow {
    let mut addresses: Vec<String> = sockets.iter().map(|s| address(s.local_ip)).collect();
    addresses.sort_by_key(|a| (a != "*", a.clone()));
    addresses.dedup();
    let p = snap.process(pid);
    // A daemon can open its socket as root and then switch users, so the socket's uid is not
    // the process's.
    let uid = p.map_or(sockets[0].uid, |p| p.uid);
    let shown = |path: &str| home.map_or_else(|| path.to_string(), |h| h.redact(path));
    let parent = p.and_then(|p| snap.worker_parent(p));
    let project = p.and_then(|p| p.project.as_ref());
    let session = p
        .and_then(|p| p.stamps.session())
        .map(|(agent, id, key)| SessionRef {
            agent,
            id: id.to_string(),
            key: key.to_string(),
        });
    let state = match p {
        Some(p) if p.uid != snap.viewer_uid || p.id.pid < 100 => Some(State::System),
        Some(p) if p.exe.as_deref().and_then(system_prefix).is_some() => Some(State::System),
        Some(_) if session.is_none() => Some(State::Unowned),
        Some(_) => None,
        None if uid != snap.viewer_uid => Some(State::System),
        None => None,
    };
    let mut worker_pids: Vec<_> = sockets.iter().filter_map(|s| s.last_pid).collect();
    worker_pids.sort_unstable();
    worker_pids.dedup();
    let mut r = PortRow {
        worker_pids,
        proto,
        port,
        addresses,
        pid,
        start_us: p.map(|p| p.id.start_us),
        process: parent
            .or(p)
            .map_or_else(|| format!("pid {pid}"), |p| p.label()),
        worker_of: parent.map(|w| w.id.pid),
        uid,
        owner: snap.owner_name(uid),
        cwd: p.and_then(|p| p.cwd.as_deref()).map(shown),
        project: project.map(|r| shown(&r.root)),
        project_kind: project.map(|r| r.kind),
        session,
        age_secs: p.map(|p| (snap.taken_at_ms * 1000 - p.id.start_us).max(0) / 1_000_000),
        ram: p.and_then(|p| p.footprint),
        state,
        sentence: String::new(),
    };
    r.sentence = sentence(&r, snap, &r.label());
    r
}

fn address(ip: IpAddr) -> String {
    if ip.is_unspecified() {
        "*".into()
    } else {
        ip.to_string()
    }
}

/// ":3000 is held by `next dev` in ~/acme/wt-auth, started 2h ago." `port` is how the
/// sentence names the port, such as `:3000` or `:5353 (TCP and UDP)`.
fn sentence(r: &PortRow, snap: &Snapshot, port: &str) -> String {
    if r.start_us.is_none() {
        return format!(
            "{port} is held by pid {}, which is not in the process list, owned by {}.",
            r.pid, r.owner
        );
    }
    let mut s = match r.worker_of {
        Some(_) => format!("{port} is held by a worker of `{}`", r.process),
        None => format!("{port} is held by `{}`", r.process),
    };
    if let Some(project) = &r.project {
        s.push_str(&format!(" in {project}"));
    }
    if !r.yours(snap) {
        s.push_str(&format!(", owned by {}", r.owner));
    }
    if let Some(age) = r.age_secs {
        s.push_str(&format!(", started {} ago", human_age(age as u64)));
    }
    s.push('.');
    s
}

/// Cuts long text to `max` characters, ending in an ellipsis.
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Why a port is held: the sentence first, then the evidence for each holder.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Why {
    pub port: u16,
    pub sentence: String,
    pub holders: Vec<Holder>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Holder {
    #[serde(flatten)]
    pub row: PortRow,
    pub evidence: Vec<Proof>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Proof {
    pub strength: Strength,
    pub detail: String,
}

/// `exact` facts come from the process itself; `observed` ones from a table that can lag it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Strength {
    Exact,
    Observed,
}

impl Why {
    pub fn build(snap: &Snapshot, port: u16, home: Option<&Home>) -> Why {
        let holders: Vec<Holder> = PortsView::build(snap, home)
            .rows
            .into_iter()
            .filter(|r| r.port == port)
            .map(|row| Holder {
                evidence: evidence(snap, &row),
                row,
            })
            .collect();
        // One process can hold the port over TCP and UDP; it is still one process.
        let mut processes: Vec<&PortRow> = Vec::new();
        for h in &holders {
            if !processes.iter().any(|r| r.pid == h.row.pid) {
                processes.push(&h.row);
            }
        }
        let sentence = match processes.as_slice() {
            [] => format!("Nothing listens on :{port}."),
            [one] => {
                let label = if holders.len() > 1 {
                    format!(":{port} (TCP and UDP)")
                } else {
                    one.label()
                };
                let mut s = sentence(one, snap, &label);
                if let Some(session) = &one.session {
                    s.push_str(&format!(
                        " It runs under {} session {}.",
                        session.agent.title(),
                        session.id
                    ));
                }
                s
            }
            many => format!(
                ":{port} is held by {} processes: {}.",
                many.len(),
                many.iter()
                    .map(|r| match r.worker_of {
                        Some(_) =>
                            format!("a worker of `{}` (pid {}, {})", r.process, r.pid, r.owner),
                        None => format!("`{}` (pid {}, {})", r.process, r.pid, r.owner),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        Why {
            port,
            sentence,
            holders,
        }
    }

    /// Records a live check of whether the pid has a `proto` socket on the port open.
    pub fn confirm(&mut self, pid: i32, proto: Proto, holds: Option<bool>) {
        for h in self
            .holders
            .iter_mut()
            .filter(|h| h.row.pid == pid && h.row.proto == proto)
        {
            let detail = match holds {
                Some(true) => format!("pid {pid} has a socket on {} open.", h.row.label()),
                Some(false) => format!(
                    "pid {pid} has no socket on {} open. The table's pid is stale.",
                    h.row.label()
                ),
                None => continue,
            };
            h.evidence.push(Proof {
                strength: Strength::Exact,
                detail,
            });
        }
    }
}

fn evidence(snap: &Snapshot, r: &PortRow) -> Vec<Proof> {
    let exact = |detail: String| Proof {
        strength: Strength::Exact,
        detail,
    };
    let mut ev = Vec::new();
    let mut seen: Vec<(String, i32, usize)> = Vec::new();
    for s in snap.sockets.iter().filter(|s| {
        s.is_listening() && s.local_port == r.port && s.proto == r.proto && s.pid == r.pid
    }) {
        let fam = match s.family {
            IpFamily::V4 => "4",
            IpFamily::V6 => "6",
            IpFamily::Dual => "46",
        };
        let state = match s.state {
            Some(TcpState::Listen) => " LISTEN",
            _ => "",
        };
        let line = format!(
            "{}{fam} {}.{}{state}",
            s.proto.name(),
            address(s.local_ip),
            s.local_port
        );
        let last = s.last_pid.unwrap_or(s.pid);
        match seen
            .iter_mut()
            .find(|(l, pid, _)| *l == line && *pid == last)
        {
            Some((_, _, n)) => *n += 1,
            None => seen.push((line, last, 1)),
        }
    }
    for (line, last, n) in seen {
        let times = if n > 1 {
            format!(" ({n} sockets)")
        } else {
            String::new()
        };
        ev.push(Proof {
            strength: Strength::Observed,
            detail: format!("{line}{times} in the kernel socket table, last used by pid {last}."),
        });
        if last != r.pid {
            ev.push(exact(format!(
                "Its ancestor pid {} holds the same listening socket.",
                r.pid
            )));
        }
    }
    if r.start_us.is_none() {
        ev.push(Proof {
            strength: Strength::Observed,
            detail: format!(
                "pid {} is not in the process list. The table keeps the last pid that used a socket, which can outlive it.",
                r.pid
            ),
        });
        return ev;
    }
    let own = snap
        .process(r.pid)
        .map_or_else(|| r.process.clone(), |p| p.label());
    ev.push(exact(format!(
        "pid {} is `{}`, started {} ago.",
        r.pid,
        clip(&own, 160),
        human_age(r.age_secs.unwrap_or(0).max(0) as u64)
    )));
    if let Some(parent) = r.worker_of {
        ev.push(exact(format!(
            "It is a Python multiprocessing worker. It works for pid {parent}, `{}`.",
            clip(&r.process, 160)
        )));
    }
    if !r.yours(snap) {
        ev.push(exact(format!(
            "Owned by {}. Without root Scry cannot read its command line or directory.",
            r.owner
        )));
        return ev;
    }
    if let Some(cwd) = &r.cwd {
        ev.push(exact(format!("Working directory {cwd}.")));
    }
    if let (Some(root), Some(kind)) = (&r.project, r.project_kind) {
        ev.push(exact(format!(
            "{root} is the project root: it holds {}.",
            kind.marker()
        )));
    }
    if let Some(s) = &r.session {
        ev.push(exact(format!(
            "{}={} in the process environment.",
            s.key, s.id
        )));
    }
    ev
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture;

    fn typical() -> Snapshot {
        fixture::parse(include_str!("../../../../fixtures/typical.json")).unwrap()
    }

    #[test]
    fn the_fixture_rows_explain_themselves() {
        let snap = typical();
        let view = PortsView::build(&snap, None);
        let s: Vec<&str> = view.rows.iter().map(|r| r.sentence.as_str()).collect();
        assert!(
            s.contains(&":3000 is held by `next dev` in ~/acme/wt-auth, started 2h ago."),
            "{s:#?}"
        );
        assert!(
            s.contains(&":22 is held by `launchd`, owned by root, started 9d ago."),
            "{s:#?}"
        );
    }

    #[test]
    fn ipv4_and_ipv6_listeners_of_one_process_are_one_row() {
        let snap = typical();
        let view = PortsView::build(&snap, None);
        let r: Vec<&PortRow> = view.rows.iter().filter(|r| r.port == 3000).collect();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].addresses, ["127.0.0.1", "::1"]);
        let ssh: Vec<&PortRow> = view.rows.iter().filter(|r| r.port == 22).collect();
        assert_eq!(ssh[0].addresses, ["*"]);
        assert_eq!(ssh[0].process, "launchd", "root's arguments are unreadable");
    }

    #[test]
    fn connected_and_unbound_sockets_are_not_rows() {
        let snap = typical();
        let view = PortsView::build(&snap, None);
        assert!(view.rows.iter().all(|r| r.port != 0 && r.port != 54012));
    }

    #[test]
    fn rows_are_sorted_by_port_and_udp_says_so() {
        let snap = typical();
        let view = PortsView::build(&snap, None);
        let ports: Vec<u16> = view.rows.iter().map(|r| r.port).collect();
        let mut sorted = ports.clone();
        sorted.sort();
        assert_eq!(ports, sorted);
        let mdns = view.rows.iter().find(|r| r.proto == Proto::Udp).unwrap();
        assert!(
            mdns.sentence.starts_with(":5353/udp is held by"),
            "{}",
            mdns.sentence
        );
    }

    #[test]
    fn why_gives_the_sentence_session_and_evidence() {
        let snap = typical();
        let mut why = Why::build(&snap, 3000, None);
        assert_eq!(
            why.sentence,
            ":3000 is held by `next dev` in ~/acme/wt-auth, started 2h ago. It runs under Claude Code session 7f3a9c2e."
        );
        why.confirm(1320, Proto::Tcp, Some(true));
        let ev: Vec<&str> = why.holders[0]
            .evidence
            .iter()
            .map(|e| e.detail.as_str())
            .collect();
        assert!(
            ev.iter()
                .any(|e| e.contains("LISTEN in the kernel socket table, last used by pid 1320")),
            "{ev:#?}"
        );
        assert!(
            ev.contains(&"~/acme/wt-auth is the project root: it holds .git."),
            "{ev:#?}"
        );
        assert!(
            ev.contains(&"CLAUDE_CODE_SESSION_ID=7f3a9c2e in the process environment."),
            "{ev:#?}"
        );
        assert!(
            ev.contains(&"pid 1320 has a socket on :3000 open."),
            "{ev:#?}"
        );
    }

    #[test]
    fn why_for_a_free_port_and_a_vanished_pid() {
        let snap = typical();
        assert_eq!(
            Why::build(&snap, 9, None).sentence,
            "Nothing listens on :9."
        );
        let gone = Why::build(&snap, 8080, None);
        assert_eq!(
            gone.sentence,
            ":8080 is held by pid 4999, which is not in the process list, owned by you."
        );
    }

    #[test]
    fn why_counts_a_process_on_tcp_and_udp_once_and_confirms_each_protocol() {
        let mut snap = typical();
        let mut udp = snap.sockets[2].clone();
        udp.proto = Proto::Udp;
        udp.state = None;
        snap.sockets.push(udp);
        let mut why = Why::build(&snap, 3000, None);
        assert_eq!(why.holders.len(), 2);
        assert_eq!(
            why.sentence,
            ":3000 (TCP and UDP) is held by `next dev` in ~/acme/wt-auth, started 2h ago. It runs under Claude Code session 7f3a9c2e."
        );
        why.confirm(1320, Proto::Udp, Some(false));
        let stale = |h: &Holder| h.evidence.iter().any(|e| e.detail.contains("stale"));
        let by = |proto| why.holders.iter().find(|h| h.row.proto == proto).unwrap();
        assert!(stale(by(Proto::Udp)));
        assert!(!stale(by(Proto::Tcp)), "the TCP row keeps its own result");

        let mut other = snap.sockets[2].clone();
        other.pid = 1311;
        snap.sockets.push(other);
        let why = Why::build(&snap, 3000, None);
        assert_eq!(
            why.sentence,
            ":3000 is held by 2 processes: `claude` (pid 1311, you), `next dev` (pid 1320, you)."
        );
    }

    #[test]
    fn the_owner_is_the_process_owner_not_the_socket_owner() {
        let mut snap = typical();
        let mut p = snap.process(725).unwrap().clone();
        p.id.pid = 300;
        p.uid = 222;
        p.name = "netbiosd".into();
        snap.processes.push(p);
        let mut s = snap.sockets[0].clone();
        s.local_port = 139;
        s.pid = 300;
        snap.sockets.push(s);
        snap.user_names.insert(222, "_netbios".into());
        let view = PortsView::build(&snap, None);
        let row = view.rows.iter().find(|r| r.port == 139).unwrap();
        assert_eq!((row.uid, row.owner.as_str()), (222, "_netbios"));
        assert!(
            row.sentence.contains("owned by _netbios"),
            "{}",
            row.sentence
        );
    }

    #[test]
    fn home_is_written_as_tilde_by_any_name() {
        let home = Home::new(std::path::Path::new("/Users/dev/")).unwrap();
        for spelling in ["/Users/dev", "/System/Volumes/Data/Users/dev", "/USERS/DEV"] {
            let mut snap = typical();
            for p in &mut snap.processes {
                if let Some(proj) = &mut p.project {
                    proj.root = proj.root.replace('~', spelling);
                }
            }
            let view = PortsView::build(&snap, Some(&home));
            let row = view.rows.iter().find(|r| r.port == 3000).unwrap();
            assert_eq!(row.project.as_deref(), Some("~/acme/wt-auth"), "{spelling}");
            let text = serde_json::to_string(&Why::build(&snap, 3000, Some(&home))).unwrap();
            assert!(!text.to_lowercase().contains("/dev/"), "{spelling}: {text}");
        }
        // A directory outside home can hold the account name too.
        let mut snap = typical();
        let p = snap
            .processes
            .iter_mut()
            .find(|p| p.id.pid == 1320)
            .unwrap();
        p.cwd = Some("/private/tmp/build-DEV/web".into());
        let view = PortsView::build(&snap, Some(&home));
        let row = view.rows.iter().find(|r| r.port == 3000).unwrap();
        assert_eq!(row.cwd.as_deref(), Some("/private/tmp/build-…/web"));
    }

    /// The fixture with :3000 held by a worker that `python3 -m uvicorn --reload` started,
    /// instead of by `next dev`.
    fn with_worker() -> Snapshot {
        let mut snap = typical();
        let parent = snap.process(1320).unwrap().clone();
        let mut worker = parent.clone();
        worker.id.pid = 1330;
        worker.ppid = 1320;
        worker.worker = true;
        worker.command =
            Some(serde_json::from_str(r#""python3 -B -c … --multiprocessing-fork""#).unwrap());
        snap.processes.push(worker);
        let p = snap
            .processes
            .iter_mut()
            .find(|p| p.id.pid == 1320)
            .unwrap();
        p.command = Some(serde_json::from_str(r#""python3 -m uvicorn … --reload""#).unwrap());
        for s in snap.sockets.iter_mut().filter(|s| s.local_port == 3000) {
            s.pid = 1330;
        }
        snap
    }

    #[test]
    fn a_multiprocessing_worker_is_named_by_its_parent() {
        let snap = with_worker();
        let view = PortsView::build(&snap, None);
        let row = view.rows.iter().find(|r| r.port == 3000).unwrap();
        assert_eq!(row.pid, 1330);
        assert_eq!(row.process, "python3 -m uvicorn … --reload");
        assert_eq!(row.worker_of, Some(1320));
        assert_eq!(row.holder(), "python3 -m uvicorn … --reload (worker)");
        assert!(
            row.sentence
                .starts_with(":3000 is held by a worker of `python3 -m uvicorn … --reload` in "),
            "{}",
            row.sentence
        );
        let why = Why::build(&snap, 3000, None);
        let ev: Vec<&str> = why.holders[0]
            .evidence
            .iter()
            .map(|e| e.detail.as_str())
            .collect();
        assert!(
            ev.iter()
                .any(|e| e.starts_with("pid 1330 is `python3 -B -c … --multiprocessing-fork`")),
            "{ev:#?}"
        );
        assert!(
            ev.contains(&"It is a Python multiprocessing worker. It works for pid 1320, `python3 -m uvicorn … --reload`."),
            "{ev:#?}"
        );
        // A worker whose parent is gone, or another user's, keeps its own label.
        let mut orphan = snap.clone();
        orphan.processes.retain(|p| p.id.pid != 1320);
        let view = PortsView::build(&orphan, None);
        let row = view.rows.iter().find(|r| r.port == 3000).unwrap();
        assert_eq!(
            (row.process.as_str(), row.worker_of),
            ("python3 -B -c … --multiprocessing-fork", None)
        );
    }

    #[test]
    fn why_distinguishes_the_listener_from_the_last_worker() {
        let mut snap = typical();
        for socket in snap.sockets.iter_mut().filter(|s| s.local_port == 3000) {
            socket.last_pid = Some(1330);
        }
        let why = Why::build(&snap, 3000, None);
        let holder = &why.holders[0];
        assert_eq!(holder.row.pid, 1320);
        assert_eq!(holder.row.worker_pids, [1330]);
        assert!(
            holder
                .evidence
                .iter()
                .any(|e| e.detail.contains("last used by pid 1330"))
        );
        assert!(
            holder
                .evidence
                .iter()
                .any(|e| e.detail.contains("ancestor pid 1320"))
        );
    }

    #[test]
    fn rows_carry_what_the_tui_draws() {
        let snap = typical();
        let view = PortsView::build(&snap, None);
        let by_port = |port| view.rows.iter().find(|r| r.port == port).unwrap();
        let next = by_port(3000);
        assert_eq!(
            next.state, None,
            "stamped: live or ended needs session tracking"
        );
        let detail = next.detail();
        assert_eq!(detail.title, ":3000 · next dev");
        assert_eq!(
            detail.evidence,
            ["CLAUDE_CODE_SESSION_ID in the process environment (exact)"]
        );
        let target = next.stop_target().expect("yours");
        assert_eq!((target.pid, target.command.as_str()), (1320, "next dev"));
        assert_eq!(target.port, Some((Proto::Tcp, 3000)));
        assert_eq!(target.session.as_deref(), Some("claude 7f3a9c2e"));
        let ssh = by_port(22);
        assert_eq!(ssh.state, Some(State::System));
        assert_eq!(ssh.stop_target(), None);
        let user = &ssh.detail().facts[1];
        assert_eq!((user.label.as_str(), user.value.as_str()), ("user", "root"));
    }
}
