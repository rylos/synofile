//! The transfer daemon: started with the package, it keeps the jobs, runs
//! their workers and remembers how each one went, so a transfer goes on
//! when the browser closes and its dialog, opened again, shows the whole
//! history. The CGI talks to it over a Unix socket only the package user
//! can open.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{ChildStdin, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::protocol::{Command, ConflictInfo, Event, Expect, FileState, Landed, Op, Pair, Policy, Progress, Spec, Status};
use super::partial::{Kept, Store};
use super::queue::Uses;
use crate::identity::User;

/// Jobs with nothing in common run together, up to this many.
const MAX_PARALLEL: usize = 8;
const SAMPLE_EVERY: Duration = Duration::from_millis(250);
const MAX_SAMPLES: usize = 2400;
const MAX_ERRORS: usize = 500;
const KEEP_FINISHED: Duration = Duration::from_secs(24 * 3600);
const MAX_JOBS: usize = 200;
/// Items of one job kept to be tried again.
const MAX_AGAIN: usize = 20_000;
/// Rows of the lists of files kept for the jobs over, all together.
const MAX_OLD_ROWS: usize = 100_000;

pub fn socket_path() -> PathBuf {
    crate::var_dir().join("transfers.sock")
}

/// What the interface shows about the job, besides the progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Info {
    pub sources: Vec<String>,
    pub dest: Option<String>,
    #[serde(default)]
    pub permanent: bool,
    /// a second try: how many items it repeats
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub again: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum Request {
    Ping,
    Submit { user: User, spec: Box<Spec>, info: Info },
    List { user: String, since: u64 },
    /// whether a job of anybody, stopped ones too, works in these folders
    Busy { dirs: Vec<PathBuf> },
    /// what a comparison found, once it is over
    Found { user: String, id: u64 },
    /// the list of a job's files: the rows changed after revision `since`
    Files { user: String, id: u64, since: u64 },
    Control {
        user: String,
        id: u64,
        action: String,
        #[serde(default)]
        policy: Option<Policy>,
        #[serde(default)]
        all: bool,
        #[serde(default)]
        bps: Option<u64>,
        #[serde(default)]
        conflict: Option<u64>,
        #[serde(default)]
        password: Option<String>,
        /// skip: the row of the list, and whether it is taken out
        #[serde(default)]
        row: Option<u32>,
        #[serde(default)]
        skip: bool,
        /// move: the waiting job this one goes before; none for the end
        #[serde(default)]
        before: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Paused,
    Conflict,
    Done,
    Failed,
    Cancelled,
}

impl State {
    fn finished(self) -> bool {
        matches!(self, State::Done | State::Failed | State::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorItem {
    pub path: String,
    pub msg: String,
}

/// What a queued job waits for.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Waits {
    /// the job, when it is the same user's
    pub id: Option<u64>,
    /// it touches the same files; else it only uses the same disk or server
    pub files: bool,
}

struct Row {
    path: String,
    /// the name it got, when not its own
    to: String,
    size: u64,
    state: FileState,
    msg: String,
    /// the user took it out: it will be skipped when its turn comes
    out: bool,
    rev: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub id: u64,
    pub op: Op,
    pub info: Info,
    pub state: State,
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    /// time spent running, pauses and waits for an answer left out
    pub active_ms: u64,
    pub progress: Progress,
    pub conflict: Option<ConflictInfo>,
    pub errors: Vec<ErrorItem>,
    pub msg: String,
    pub verify: bool,
    pub limit: u64,
    pub policy: Policy,
    /// [ms since start, bytes done, files done, bytes verified]
    /// [ms since start, bytes done, files done, bytes verified, bytes done without moving data]
    pub samples: Vec<[u64; 5]>,
    /// stopped by a restart of the package: it can be run again
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// items that failed and can be tried again on their own
    pub again: usize,
    /// files in the list, those past its end, and its revision
    pub rows: usize,
    pub rows_more: u64,
    pub rows_rev: u64,
    pub waits: Option<Waits>,
    /// unfinished copies that can go on: how many, and their bytes
    pub kept: (usize, u64),
    /// they were to go and did not: their disk or server is away
    pub stuck: bool,
    /// the items picked that got another name
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub landed: Vec<Landed>,
}

struct Job {
    view: JobView,
    owner: String,
    user: User,
    spec: Spec,
    stdin: Option<ChildStdin>,
    run_since: Option<Instant>,
    active: Duration,
    last_sample: Option<Instant>,
    start_instant: Option<Instant>,
    finished_at: Option<Instant>,
    force: bool,
    uses: Uses,
    rows: Vec<Row>,
    again: Vec<Pair>,
    /// what a comparison found
    found: Option<serde_json::Value>,
    /// back from the journal, its temporary files still being removed: it
    /// cannot run again yet, and its journal entry stays until done
    cleaning: bool,
}

impl Job {
    fn set_state(&mut self, state: State) {
        let running = |s: State| s == State::Running;
        if running(self.view.state) && !running(state) {
            if let Some(since) = self.run_since.take() {
                self.active += since.elapsed();
            }
        } else if !running(self.view.state) && running(state) {
            self.run_since = Some(Instant::now());
        }
        self.view.state = state;
        if state.finished() {
            self.finished_at = Some(Instant::now());
            self.view.finished = Some(now_ms());
            self.stdin = None;
            self.view.waits = None;
            if !self.cleaning {
                let _ = std::fs::remove_file(journal_path(self.view.id));
            }
        }
    }

    fn active_ms(&self) -> u64 {
        (self.active + self.run_since.map(|s| s.elapsed()).unwrap_or_default()).as_millis() as u64
    }

    fn sample(&mut self, force: bool) {
        let Some(start) = self.start_instant else { return };
        if !force && self.last_sample.is_some_and(|t| t.elapsed() < SAMPLE_EVERY) {
            return;
        }
        self.last_sample = Some(Instant::now());
        let p = &self.view.progress;
        self.view.samples.push([start.elapsed().as_millis() as u64, p.bytes_done, p.files_done, p.verify_bytes, p.bytes_free]);
        if self.view.samples.len() > MAX_SAMPLES {
            // halve the resolution of the older half, keep the recent one sharp
            let half = self.view.samples.len() / 2;
            let old: Vec<[u64; 5]> = self.view.samples[..half].iter().step_by(2).copied().collect();
            self.view.samples.splice(..half, old);
        }
    }

    fn send(&mut self, cmd: &Command) -> bool {
        let Some(stdin) = self.stdin.as_mut() else { return false };
        let mut line = serde_json::to_vec(cmd).unwrap_or_default();
        line.push(b'\n');
        stdin.write_all(&line).and_then(|()| stdin.flush()).is_ok()
    }
}

type Jobs = Arc<Mutex<VecDeque<Job>>>;

pub fn run() -> std::process::ExitCode {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    // the socket is born 0600: no moment where others could connect
    // SAFETY: umask has no preconditions; no other thread runs yet
    let old_mask = unsafe { libc::umask(0o077) };
    let bound = UnixListener::bind(&path);
    // SAFETY: as above
    unsafe { libc::umask(old_mask) };
    let listener = match bound {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{}: cannot listen: {e}", path.display());
            return std::process::ExitCode::FAILURE;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    eprintln!("{} synofile daemon listening on {}", stamp(), path.display());
    let jobs: Jobs = Arc::new(Mutex::new(VecDeque::new()));
    // the jobs a restart cut short come back in the background: cleaning
    // up after them may take a while, the interface should not wait
    {
        let jobs = Arc::clone(&jobs);
        std::thread::spawn(move || {
            recover(&jobs);
            forget_old(&jobs)
        });
    }
    let mut next_id = now_ms();
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        next_id += 1;
        let jobs = Arc::clone(&jobs);
        let id = next_id;
        std::thread::spawn(move || {
            let _ = serve(stream, &jobs, id);
        });
    }
    std::process::ExitCode::SUCCESS
}

fn serve(stream: UnixStream, jobs: &Jobs, new_id: u64) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    // the language of the messages: the caller's, until a job says otherwise
    let raw: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
    crate::lang::set(raw.get("lang").and_then(|l| l.as_str()).unwrap_or("it"));
    let answer = match serde_json::from_value::<Request>(raw) {
        Ok(request) => handle(request, jobs, new_id),
        Err(e) => serde_json::json!({ "error": format!("bad request: {e}") }),
    };
    let mut out = &stream;
    serde_json::to_writer(&mut out, &answer)?;
    out.write_all(b"\n")
}

fn handle(request: Request, jobs: &Jobs, new_id: u64) -> serde_json::Value {
    match request {
        Request::Ping => serde_json::json!({ "ok": true, "can_switch_user": crate::caps::effective() || crate::identity::dev() }),
        Request::Submit { user, spec, info } => {
            // the table's cap holds when none of its jobs is finished too: no more are queued
            {
                let mut list = jobs.lock().unwrap();
                prune(&mut list);
                if list.len() >= MAX_JOBS {
                    return serde_json::json!({ "error": t!("troppi trasferimenti in attesa: lasciane finire qualcuno prima", "too many transfers are waiting: let some of them finish first") });
                }
            }
            // the clean-up of a job a restart cut short removes every
            // temporary file in its destination: a new job writing there
            // now would lose its own
            if let Some(dest) = &info.dest {
                let list = jobs.lock().unwrap();
                if list.iter().any(|j| j.cleaning && j.view.info.dest.as_deref().is_some_and(|d| overlaps(d, dest))) {
                    return serde_json::json!({ "error": t!("pulizia dei file temporanei in corso: riprova tra poco", "the temporary files are still being cleaned up: try again shortly") });
                }
            }
            let mut spec = *spec;
            // An SFTP server with no key known yet gets it pinned now, by
            // the package: the worker runs as the user and takes no
            // unknown key. A server out of reach fails in the job.
            // The CGI waits 15 s for this answer: pinning stops after 6.
            let start = std::time::Instant::now();
            for c in &mut spec.remotes {
                if start.elapsed() < std::time::Duration::from_secs(6) {
                    let _ = crate::remote::pin_host_key(&user.name, c);
                }
            }
            let view = JobView {
                id: new_id,
                op: spec.op,
                info,
                state: State::Queued,
                created: now_ms(),
                started: None,
                finished: None,
                active_ms: 0,
                progress: Progress::default(),
                conflict: None,
                errors: Vec::new(),
                msg: String::new(),
                verify: spec.verify,
                limit: spec.limit,
                policy: spec.conflict,
                samples: Vec::new(),
                interrupted: false,
                again: 0,
                rows: 0,
                rows_more: 0,
                rows_rev: 0,
                waits: None,
                kept: (0, 0),
                stuck: false,
                landed: Vec::new(),
            };
            let uses = Uses::of(&spec);
            journal(&JournalEntry { id: new_id, user: user.clone(), spec: spec.without_secrets(), info: view.info.clone(), created: view.created });
            let job = Job {
                view,
                owner: user.name.clone(),
                user,
                spec,
                stdin: None,
                run_since: None,
                active: Duration::ZERO,
                last_sample: None,
                start_instant: None,
                finished_at: None,
                force: false,
                uses,
                rows: Vec::new(),
                again: Vec::new(),
                found: None,
                cleaning: false,
            };
            {
                let mut list = jobs.lock().unwrap();
                prune(&mut list);
                list.push_back(job);
            }
            schedule(jobs);
            serde_json::json!({ "id": new_id })
        }
        Request::List { user, since } => {
            let list = jobs.lock().unwrap();
            let now = now_ms();
            let views: Vec<JobView> = list
                .iter()
                .filter(|j| j.owner.eq_ignore_ascii_case(&user))
                .map(|j| {
                    let mut v = j.view.clone();
                    v.active_ms = j.active_ms();
                    // only the samples taken after the client's previous call
                    let started = v.started.unwrap_or(0);
                    v.samples.retain(|s| started + s[0] > since);
                    v
                })
                .collect();
            serde_json::json!({ "jobs": views, "now": now })
        }
        Request::Busy { dirs } => {
            let dirs = crate::jobs::queue::real_dirs(dirs);
            let busy = jobs.lock().unwrap().iter().any(|j| (j.cleaning || !j.view.state.finished()) && j.uses.inside(&dirs));
            serde_json::json!({ "busy": busy })
        }
        Request::Found { user, id } => {
            let mut list = jobs.lock().unwrap();
            let job = list.iter_mut().find(|j| j.view.id == id && j.owner.eq_ignore_ascii_case(&user));
            // told once: it may be long, and nobody asks again
            job.and_then(|j| j.found.take()).unwrap_or_else(|| serde_json::json!({ "error": t!("confronto non trovato: ripetilo", "comparison not found: run it again") }))
        }
        Request::Files { user, id, since } => {
            let list = jobs.lock().unwrap();
            let Some(job) = list.iter().find(|j| j.view.id == id && j.owner.eq_ignore_ascii_case(&user)) else {
                return serde_json::json!({ "error": t!("trasferimento inesistente", "no such transfer") });
            };
            // [row, path, size, state, why, taken out, new name]
            let rows: Vec<_> = job
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.rev > since)
                .map(|(i, r)| (i, r.path.clone(), r.size, r.state, r.msg.clone(), r.out, r.to.clone()))
                .collect();
            let (rev, total, more) = (job.view.rows_rev, job.rows.len(), job.view.rows_more);
            drop(list);
            serde_json::json!({ "rows": rows, "rev": rev, "total": total, "more": more })
        }
        Request::Control { user, id, action, policy, all, bps, conflict, password, row, skip, before } => {
            let mut list = jobs.lock().unwrap();
            let Some(index) = list.iter().position(|j| j.view.id == id && j.owner.eq_ignore_ascii_case(&user)) else {
                return serde_json::json!({ "error": t!("trasferimento inesistente", "no such transfer") });
            };
            let job = &mut list[index];
            let ok = match action.as_str() {
                "pause" if job.view.state == State::Running => {
                    let ok = job.send(&Command::Pause);
                    if ok {
                        job.set_state(State::Paused);
                        // its disks are idle until it goes on: the next one may use them
                        drop(list);
                        schedule(jobs);
                    }
                    ok
                }
                "resume" if job.view.state == State::Paused => {
                    let ok = job.send(&Command::Resume);
                    if ok {
                        job.set_state(if job.view.conflict.is_some() { State::Conflict } else { State::Running });
                    }
                    ok
                }
                "cancel" if job.view.state == State::Queued => {
                    job.view.msg = t!("annullato", "cancelled");
                    job.set_state(State::Cancelled);
                    // others may have been waiting for it
                    drop(list);
                    schedule(jobs);
                    return serde_json::json!({ "ok": true });
                }
                "cancel" if !job.view.state.finished() => job.send(&Command::Cancel),
                "answer" if job.view.state == State::Conflict || job.view.state == State::Paused => {
                    let Some(waiting) = job.view.conflict.as_ref().map(|c| c.id) else {
                        return serde_json::json!({ "error": t!("nessun conflitto in attesa", "no conflict waiting") });
                    };
                    if conflict.is_some_and(|c| c != waiting) {
                        return serde_json::json!({ "error": t!("conflitto già risolto", "conflict already settled") });
                    }
                    let conflict = waiting;
                    let ok = job.send(&Command::Answer { id: conflict, action: policy.unwrap_or(Policy::Skip), all });
                    if ok {
                        job.view.conflict = None;
                        if all {
                            job.view.policy = policy.unwrap_or(Policy::Skip);
                        }
                        if job.view.state == State::Conflict {
                            job.set_state(State::Running);
                        }
                    }
                    ok
                }
                "limit" => {
                    let bps = bps.unwrap_or(0);
                    job.view.limit = bps;
                    job.spec.limit = bps;
                    job.view.state == State::Queued || job.send(&Command::Limit { bps })
                }
                "policy" if !job.view.state.finished() => {
                    let policy = policy.unwrap_or_default();
                    job.view.policy = policy;
                    if job.view.state == State::Queued {
                        job.spec.conflict = policy;
                        true
                    } else {
                        let ok = job.send(&Command::Policy { policy });
                        // the question on screen gets the same answer
                        if ok
                            && policy != Policy::Ask
                            && let Some(c) = job.view.conflict.take()
                        {
                            job.send(&Command::Answer { id: c.id, action: policy, all: true });
                            if job.view.state == State::Conflict {
                                job.set_state(State::Running);
                            }
                        }
                        ok
                    }
                }
                "skip" if !job.view.state.finished() => {
                    let i = row.unwrap_or(u32::MAX);
                    let waiting = job.rows.get(i as usize).is_some_and(|r| r.state == FileState::Waiting);
                    let ok = waiting && job.send(&Command::Skip { i, skip });
                    if ok {
                        job.view.rows_rev += 1;
                        let rev = job.view.rows_rev;
                        let r = &mut job.rows[i as usize];
                        (r.out, r.rev) = (skip, rev);
                    }
                    ok
                }
                "move" if job.view.state == State::Queued => {
                    if !reorder(&mut list, id, before) {
                        return serde_json::json!({ "error": t!("i trasferimenti che usano gli stessi file restano nel loro ordine", "transfers that use the same files stay in their order") });
                    }
                    drop(list);
                    schedule(jobs);
                    return serde_json::json!({ "ok": true });
                }
                "start" if job.view.state == State::Queued => {
                    // whatever the disks do; not while its files are in use
                    if blocker(&list, index).is_some_and(|b| b.1) {
                        return serde_json::json!({ "error": t!("aspetta un trasferimento che sta usando gli stessi file", "it waits for a transfer that is using the same files") });
                    }
                    let job = &mut list[index];
                    job.force = true;
                    drop(list);
                    schedule(jobs);
                    return serde_json::json!({ "ok": true });
                }
                "retry" | "dismiss" if job.cleaning => {
                    return serde_json::json!({ "error": t!("pulizia dei file temporanei in corso: riprova tra poco", "the temporary files are still being cleaned up: try again shortly") });
                }
                "retry" if job.view.state.finished() => {
                    // refused while another job's clean-up works in its destination (as Submit
                    // would), before the job leaves the list: it stays there for another Retry
                    let dest = job.view.info.dest.clone();
                    if let Some(dest) = &dest
                        && list.iter().any(|j| j.cleaning && j.view.info.dest.as_deref().is_some_and(|d| overlaps(d, dest)))
                    {
                        return serde_json::json!({ "error": t!("pulizia dei file temporanei in corso: riprova tra poco", "the temporary files are still being cleaned up: try again shortly") });
                    }
                    let job = &list[index];
                    // the same job again, with the archive's password; or only
                    // what failed, when the rest is done
                    let (mut spec, again) = second_try(job);
                    if password.is_some() {
                        spec.password = password;
                    }
                    let (user, mut info) = (job.user.clone(), job.view.info.clone());
                    info.again = again;
                    let old = list.remove(index);
                    drop(list);
                    // the connections as saved now: a job back from the
                    // journal has no secrets, and a password may have changed
                    if !spec.remotes.is_empty() {
                        spec.remotes = crate::remote::with_secrets(&user.name, &spec.remotes);
                    }
                    let answer = handle(Request::Submit { user, spec: Box::new(spec), info }, jobs, new_id);
                    // refused: still there for another Retry
                    if answer.get("error").is_some()
                        && let Some(old) = old
                    {
                        let mut list = jobs.lock().unwrap();
                        let at = index.min(list.len());
                        list.insert(at, old);
                    }
                    return answer;
                }
                // the unfinished copies of this job go, with what they take on the disk
                "unpart" if job.view.state.finished() && !job.cleaning && job.view.kept.0 > 0 => {
                    job.cleaning = true;
                    job.view.stuck = false;
                    let jobs = Arc::clone(jobs);
                    // a server may take its time to answer
                    std::thread::spawn(move || {
                        let store = Store::new();
                        forget(store.all().into_iter().filter(|k| k.job == id).collect());
                        if let Some(job) = jobs.lock().unwrap().iter_mut().find(|j| j.view.id == id) {
                            job.view.kept = store.of_job(id);
                            job.view.stuck = job.view.kept.0 > 0;
                            job.cleaning = false;
                        }
                        schedule(&jobs);
                    });
                    true
                }
                "dismiss" if job.view.state.finished() => {
                    list.remove(index);
                    true
                }
                _ => false,
            };
            serde_json::json!({ "ok": ok })
        }
    }
}

fn prune(list: &mut VecDeque<Job>) {
    list.retain(|j| j.finished_at.is_none_or(|t| t.elapsed() < KEEP_FINISHED));
    while list.len() >= MAX_JOBS {
        match list.iter().position(|j| j.view.state.finished()) {
            Some(i) => {
                list.remove(i);
            }
            None => break,
        }
    }
    // the lists of files of the older jobs go first
    let mut kept = 0;
    for j in list.iter_mut().rev().filter(|j| j.view.state.finished()) {
        kept += j.rows.len();
        if kept > MAX_OLD_ROWS && !j.rows.is_empty() {
            j.rows = Vec::new();
            (j.view.rows, j.view.rows_more) = (0, 0);
        }
    }
}

/// What a finished job does when run again: all of it when it was cut short
/// or never got going, else only the items that failed (and how many).
fn second_try(job: &Job) -> (Spec, Option<usize>) {
    let mut spec = job.spec.clone();
    if job.again.is_empty() || job.view.interrupted || job.view.state != State::Done {
        return (spec, job.view.info.again);
    }
    let mut seen = std::collections::HashSet::new();
    let pairs: Vec<Pair> = job.again.iter().filter(|p| seen.insert(p.src.clone())).cloned().collect();
    let n = pairs.len();
    // the answers given on the way hold
    spec.conflict = job.view.policy;
    match spec.op {
        Op::Copy | Op::Move => {
            // the pairs say where each goes
            spec.into.clear();
            if spec.roots.is_empty() {
                spec.roots = std::mem::take(&mut spec.sources);
            }
            spec.sources = pairs.iter().map(|p| p.src.clone()).collect();
            spec.pairs = pairs;
        }
        Op::Sync => {
            let root = spec.sources.first().cloned().unwrap_or_default();
            let seen: std::collections::HashMap<String, Expect> = spec.members.iter().cloned().zip(spec.expect.iter().copied()).collect();
            let dest = spec.dest.clone().unwrap_or_default();
            let rel = |p: &std::path::Path, top: &std::path::Path| Some(p.strip_prefix(top).ok()?.to_str()?.to_string());
            (spec.members, spec.into) = pairs.iter().filter_map(|p| Some((rel(&p.src, &root)?, rel(&p.dst, &dest)?))).unzip();
            // inside a folder that was missing on the other side nothing was
            // there: what appeared since is not replaced
            spec.expect = spec.members.iter().map(|m| seen.get(m).copied().unwrap_or_default()).collect();
        }
        _ => {
            let seen: std::collections::HashMap<PathBuf, Expect> = spec.sources.iter().cloned().zip(spec.expect.iter().copied()).collect();
            spec.sources = pairs.into_iter().map(|p| p.src).collect();
            if !seen.is_empty() {
                spec.expect = spec.sources.iter().map(|s| seen.get(s).copied().unwrap_or_default()).collect();
            }
        }
    }
    (spec, Some(n))
}

/// Puts a waiting job before another of the same user, or last. The places
/// in the queue stay theirs: nobody else's job moves. It goes one place at a
/// time and stops where it would change the order of two jobs on the same
/// files: what one copies the other may delete. False when it cannot move.
fn reorder(list: &mut VecDeque<Job>, id: u64, before: Option<u64>) -> bool {
    let Some(owner) = list.iter().find(|j| j.view.id == id).map(|j| j.owner.clone()) else { return false };
    let places: Vec<usize> = (0..list.len()).filter(|&i| list[i].view.state == State::Queued && list[i].owner == owner).collect();
    let Some(from) = places.iter().position(|&i| list[i].view.id == id) else { return false };
    let target = before.and_then(|b| places.iter().position(|&i| list[i].view.id == b));
    let to = match target {
        Some(t) if t > from => t - 1,
        Some(t) => t,
        None => places.len() - 1,
    };
    let mut at = from;
    while at != to {
        let next = if to > at { at + 1 } else { at - 1 };
        let (a, b) = (places[at.min(next)], places[at.max(next)]);
        // the two change places, passing whatever is between them
        let tied = list[a].uses.tied(&list[b].uses)
            || (a + 1..b).any(|m| !list[m].view.state.finished() && (list[a].uses.tied(&list[m].uses) || list[b].uses.tied(&list[m].uses)));
        if tied {
            break;
        }
        list.swap(a, b);
        at = next;
    }
    at != from || to == from
}

/// The job the queued one at `i` waits for, and whether for its files; none
/// when it can start.
fn blocker(list: &VecDeque<Job>, i: usize) -> Option<(usize, bool)> {
    let me = &list[i];
    let running = |j: &Job| !j.view.state.finished() && j.view.state != State::Queued;
    // those before it, and any that runs already
    let ahead = || list.iter().enumerate().filter(|(k, j)| *k != i && (running(j) || (*k < i && j.view.state == State::Queued)));
    if let Some((k, _)) = ahead().find(|(_, j)| me.uses.needs(&j.uses)) {
        return Some((k, true));
    }
    // a clean-up removes every temporary file in its destination
    let swept = |j: &Job| j.cleaning && matches!((&j.view.info.dest, &me.view.info.dest), (Some(a), Some(b)) if overlaps(a, b));
    if let Some(k) = list.iter().position(swept) {
        return Some((k, true));
    }
    if me.force {
        return None;
    }
    // one that is paused or waits for an answer leaves its disks idle, and so does one queued
    // behind its files. It goes on at once when told to, whoever uses them then
    let halted = halted(list);
    if let Some((k, _)) = ahead().find(|(k, j)| !halted[*k] && me.uses.shares(&j.uses)) {
        return Some((k, false));
    }
    let mut busy = ahead().filter(|(_, j)| running(j));
    let first = busy.next();
    (busy.count() + 1 >= MAX_PARALLEL).then(|| first.map(|(k, _)| (k, false))).flatten()
}

/// The jobs that move nothing until the user says so: those paused or asking,
/// and those queued behind the files of one of them.
fn halted(list: &VecDeque<Job>) -> Vec<bool> {
    let still = |j: &Job| matches!(j.view.state, State::Conflict | State::Paused);
    let mut out: Vec<bool> = list.iter().map(still).collect();
    if out.contains(&true) {
        for i in 0..list.len() {
            if list[i].view.state == State::Queued {
                out[i] = (0..list.len()).any(|k| k != i && out[k] && (k < i || still(&list[k])) && list[i].uses.needs(&list[k].uses));
            }
        }
    }
    out
}

/// Starts the queued jobs that wait for nothing, and notes what the others
/// wait for.
fn schedule(jobs: &Jobs) {
    let mut list = jobs.lock().unwrap();
    for i in 0..list.len() {
        if list[i].view.state != State::Queued {
            continue;
        }
        if let Some((k, files)) = blocker(&list, i) {
            let id = (list[k].owner == list[i].owner).then_some(list[k].view.id);
            list[i].view.waits = Some(Waits { id, files });
            continue;
        }
        let job = &mut list[i];
        job.view.waits = None;
        let id = job.view.id;
        match spawn(job) {
            Ok(stdout) => {
                let jobs = Arc::clone(jobs);
                std::thread::spawn(move || follow(&jobs, id, stdout));
            }
            Err(e) => {
                job.view.msg = t!("impossibile avviare la copia: {}", "the copy cannot start: {}", e);
                job.set_state(State::Failed);
            }
        }
    }
}

fn worker_command() -> io::Result<std::process::Command> {
    let exe = std::env::current_exe()?;
    let worker = exe.with_file_name("synofile-worker");
    if worker.exists() {
        return Ok(std::process::Command::new(worker));
    }
    if crate::identity::dev() {
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("worker");
        return Ok(cmd);
    }
    Err(io::Error::other(format!("{} is missing", worker.display())))
}

/// A worker running as `user`, with `spec` already sent.
fn start_worker(user: &User, spec: &Spec) -> io::Result<std::process::Child> {
    if !crate::caps::effective() && !crate::identity::dev() {
        return Err(io::Error::other(t!("permessi del pacchetto da attivare: sudo /var/packages/synofile/target/bin/synofile setup", "the package permissions need enabling: sudo /var/packages/synofile/target/bin/synofile setup")));
    }
    let mut cmd = worker_command()?;
    cmd.env_clear().env("PATH", "/usr/bin:/bin").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    let user = user.clone();
    if crate::identity::dev() {
        cmd.env("SYNOFILE_DEV_USER", &user.name);
    } else {
        let groups = user.groups.clone();
        let (uid, gid) = (user.uid, user.gid);
        // SAFETY: only system calls between fork and exec
        unsafe {
            cmd.pre_exec(move || crate::identity::become_raw(uid, gid, &groups));
        }
    }
    // one without a whole block is a leftover like any other
    let mut spec = spec.clone();
    if spec.op != Op::Forget {
        spec.keep = Store::new().all().into_iter().filter(|k| !k.record.sums.is_empty()).map(|k| k.record.part).collect();
    }
    let mut child = cmd.spawn()?;
    let sent = serde_json::to_vec(&spec).map_err(io::Error::other).and_then(|mut line| {
        line.push(b'\n');
        child.stdin.as_mut().ok_or_else(|| io::Error::other("no stdin"))?.write_all(&line)
    });
    if let Err(e) = sent {
        // a worker that never got its job: ended and reaped, not left as a zombie
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(child)
}

fn spawn(job: &mut Job) -> io::Result<std::process::ChildStdout> {
    let mut spec = job.spec.clone();
    if matches!(spec.op, Op::Copy | Op::Move | Op::Sync)
        && let Some(dest) = &spec.dest
    {
        let mine = |k: &Kept| k.user.uid == job.user.uid && !k.record.sums.is_empty() && k.record.part.starts_with(dest);
        let store = Store::new();
        spec.resume = store.all().into_iter().filter(mine).map(|k| k.record).collect();
        // those of its own items are this job's from now on, also if it fails before it gets there
        for r in spec.resume.iter().filter(|r| spec.sources.iter().chain(&spec.roots).any(|s| r.origin.src.starts_with(s))) {
            store.begin(&job.user, job.view.id, r.clone());
        }
    }
    let mut child = start_worker(&job.user, &spec)?;
    let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
    job.stdin = Some(stdin);
    job.view.started = Some(now_ms());
    job.start_instant = Some(Instant::now());
    job.set_state(State::Running);
    job.sample(true);
    // reap the child when it ends, whatever happened
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(stdout)
}

fn follow(jobs: &Jobs, id: u64, stdout: std::process::ChildStdout) {
    let lang = jobs.lock().unwrap().iter().find(|j| j.view.id == id).map(|j| j.spec.lang.clone()).unwrap_or_default();
    crate::lang::set(&lang);
    let mut done = false;
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Ok(event) = serde_json::from_str::<Event>(&line) else { continue };
        let mut list = jobs.lock().unwrap();
        let Some(job) = list.iter_mut().find(|j| j.view.id == id) else { return };
        match event {
            Event::Progress(p) => {
                job.view.progress = p;
                job.sample(false);
            }
            // asked while a rule for all of them was on its way: the worker takes the
            // rule and goes on (`ask_info`)
            Event::Conflict(_) if job.view.policy != Policy::Ask => {}
            Event::Conflict(c) => {
                job.view.conflict = Some(c);
                if job.view.state == State::Running {
                    job.set_state(State::Conflict);
                }
                // its disks are idle until the answer: the next one may use them
                drop(list);
                schedule(jobs);
            }
            Event::Files { rows, more } => {
                job.view.rows_rev += 1;
                let rev = job.view.rows_rev;
                job.rows.extend(rows.into_iter().map(|(path, size)| Row { path, to: String::new(), size, state: FileState::Waiting, msg: String::new(), out: false, rev }));
                job.view.rows = job.rows.len();
                job.view.rows_more = more;
            }
            Event::Rows { set } => {
                job.view.rows_rev += 1;
                let rev = job.view.rows_rev;
                for c in set {
                    if let Some(r) = job.rows.get_mut(c.i as usize) {
                        (r.state, r.msg, r.rev) = (c.s, c.msg, rev);
                        if !c.to.is_empty() {
                            r.to = c.to;
                        }
                    }
                }
            }
            Event::Again(pair) => {
                if job.again.len() < MAX_AGAIN {
                    job.again.push(pair);
                    job.view.again = job.again.len();
                }
            }
            Event::Compared { found } => job.found = Some(found),
            Event::Disk { id: disk } => {
                job.spec.disk = Some(disk);
                // also for a retry after a restart of the package
                journal(&JournalEntry { id, user: job.user.clone(), spec: job.spec.without_secrets(), info: job.view.info.clone(), created: job.view.created });
            }
            Event::Partial(record) => Store::new().begin(&job.user, id, record),
            Event::Block { part, sum } => Store::new().add(&job.user, &part, &sum),
            Event::Whole { part } => Store::new().end(&job.user, &part),
            Event::Landed(item) => {
                if job.view.landed.len() < MAX_AGAIN {
                    job.view.landed.push(item);
                }
            }
            Event::Error { path, msg } => {
                if job.view.errors.len() < MAX_ERRORS {
                    job.view.errors.push(ErrorItem { path, msg });
                }
            }
            Event::Done { status, msg } => {
                job.sample(true);
                job.view.msg = msg;
                job.view.conflict = None;
                job.set_state(match status {
                    Status::Ok => State::Done,
                    Status::Cancelled => State::Cancelled,
                    Status::Failed => State::Failed,
                });
                job.view.kept = Store::new().of_job(id);
                // cancelled: those on a server too, which the worker may not have reached
                if job.view.state == State::Cancelled && job.view.kept.0 > 0 {
                    job.view.kept = (0, 0);
                    std::thread::spawn(move || forget(Store::new().all().into_iter().filter(|k| k.job == id).collect()));
                }
                done = true;
            }
        }
    }
    if !done {
        let mut cleanup = None;
        // looked at with the table free: a disk of the network may not answer
        let spec = jobs.lock().unwrap().iter().find(|j| j.view.id == id).map(|j| j.spec.clone());
        let why = spec.as_ref().map(stop_reason).unwrap_or_default();
        let reachable = spec.is_some_and(|s| s.dest.is_some_and(|d| crate::remote::is_remote(&d) || d.exists()));
        {
            let mut list = jobs.lock().unwrap();
            if let Some(job) = list.iter_mut().find(|j| j.view.id == id) {
                job.sample(true);
                job.view.msg = why;
                job.view.kept = Store::new().of_job(id);
                // like a job a restart cut short: its leftovers cleaned, Retry offered
                job.view.interrupted = true;
                if job.spec.op.leaves_files() && reachable {
                    let mut clean = job.spec.clone();
                    clean.op = Op::Cleanup;
                    if job.spec.op != Op::Sync {
                        clean.members.clear();
                    }
                    job.cleaning = true;
                    cleanup = Some((job.user.clone(), clean));
                }
                job.set_state(State::Failed);
            }
        }
        if let Some((user, mut clean)) = cleanup {
            if !clean.remotes.is_empty() {
                clean.remotes = crate::remote::with_secrets(&user.name, &clean.remotes);
            }
            match start_worker(&user, &clean) {
                Ok(mut child) => {
                    drop(child.stdin.take());
                    let _ = child.wait();
                }
                Err(err) => eprintln!("{} cleanup of job {id} failed: {err}", stamp()),
            }
            if let Some(job) = jobs.lock().unwrap().iter_mut().find(|j| j.view.id == id) {
                job.cleaning = false;
            }
            // kept while cleaning, so a restart meanwhile would clean again
            let _ = std::fs::remove_file(journal_path(id));
        }
    }
    schedule(jobs);
}

/// Why a worker ended without saying so: most often a disk that went away
/// (DSM unmounts an unplugged USB drive and kills what writes to it).
fn stop_reason(spec: &Spec) -> String {
    let gone = |p: &std::path::Path| !crate::remote::is_remote(p) && !p.exists();
    if spec.dest.as_deref().is_some_and(gone) {
        return t!("la destinazione non è più disponibile: disco scollegato o rete caduta?", "the destination is no longer there: a drive unplugged or the network down?");
    }
    if !spec.sources.is_empty() && spec.sources.iter().all(|s| s.parent().is_some_and(gone)) {
        return t!("l'origine non è più disponibile: disco scollegato o rete caduta?", "the source is no longer there: a drive unplugged or the network down?");
    }
    t!("il processo di copia si è interrotto inaspettatamente", "the copy process stopped unexpectedly")
}

// ---- the journal: jobs not finished yet, on disk ----
//
// A restart of the package (an update, the NAS rebooting) stops the
// workers. The jobs are not resumed on their own: after an update that
// could surprise, and half a copy cannot be trusted. Instead their
// temporary files are cleaned up and they come back as interrupted, with
// Retry.

#[derive(Serialize, Deserialize)]
struct JournalEntry {
    id: u64,
    user: User,
    spec: Spec,
    info: Info,
    created: u64,
}

fn journal_path(id: u64) -> PathBuf {
    crate::var_dir().join("journal").join(format!("{id}.json"))
}

fn journal(entry: &JournalEntry) {
    use std::os::unix::fs::OpenOptionsExt;
    let path = journal_path(entry.id);
    let dir = path.parent().unwrap();
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    // no secrets in it (`Spec::without_secrets`), still the package's only:
    // it names the user's files
    let tmp = path.with_extension("tmp");
    let written = serde_json::to_vec(entry).ok().and_then(|b| {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).ok()?;
        f.write_all(&b).ok()
    });
    if written.is_some() {
        let _ = std::fs::rename(&tmp, &path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The jobs a restart cut short: shown as interrupted, then cleaned up.
/// Whether one folder is the other or holds it.
fn overlaps(a: &str, b: &str) -> bool {
    let inside = |x: &str, y: &str| x == y || x.strip_prefix(y).is_some_and(|rest| rest.starts_with('/') || y.ends_with('/'));
    inside(a, b) || inside(b, a)
}

fn recover(jobs: &Jobs) {
    let dir = crate::var_dir().join("journal");
    let mut entries: Vec<JournalEntry> = std::fs::read_dir(&dir)
        .map(|d| d.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()).collect())
        .unwrap_or_default();
    entries.sort_by_key(|e| e.id);
    // shown at once as interrupted; the ones with a destination keep their
    // journal entry until their temporary files are gone
    let mut cleanups = Vec::new();
    {
        let mut list = jobs.lock().unwrap();
        // before any job submitted since the start, oldest first
        for e in entries.into_iter().rev() {
            crate::lang::set(&e.spec.lang);
            eprintln!("{} job {} was interrupted by the restart", stamp(), e.id);
            let needs_cleanup = e.spec.op.leaves_files() && e.spec.dest.is_some();
            if needs_cleanup {
                let mut clean = e.spec.clone();
                clean.op = Op::Cleanup;
                // an extraction's members are paths inside its archive, not under dest
                if e.spec.op != Op::Sync {
                    clean.members.clear();
                }
                cleanups.push((e.id, e.user.clone(), clean));
            }
            list.push_front(interrupted(e, needs_cleanup));
        }
    }
    for (id, user, mut clean) in cleanups.into_iter().rev() {
        crate::lang::set(&clean.lang);
        // remote destinations: the connections as saved, secrets included
        if !clean.remotes.is_empty() {
            clean.remotes = crate::remote::with_secrets(&user.name, &clean.remotes);
        }
        match start_worker(&user, &clean) {
            Ok(mut child) => {
                drop(child.stdin.take());
                let _ = child.wait();
            }
            Err(err) => eprintln!("{} cleanup of job {id} failed: {err}", stamp()),
        }
        let mut list = jobs.lock().unwrap();
        if let Some(job) = list.iter_mut().find(|j| j.view.id == id) {
            job.cleaning = false;
        }
        drop(list);
        let _ = std::fs::remove_file(journal_path(id));
        // those that waited for it
        schedule(jobs);
    }
}

/// Removes unfinished copies, as the users they belong to. Those out of reach stay.
fn forget(mut kept: Vec<Kept>) {
    while let Some(first) = kept.pop() {
        let user = first.user.clone();
        let mut all = vec![first];
        all.extend(kept.extract_if(.., |k| k.user.uid == user.uid));
        let mut ids: Vec<String> = all.iter().filter_map(|k| crate::remote::split_path(&k.record.part).map(|p| p.0)).collect();
        ids.sort();
        ids.dedup();
        let resume: Vec<_> = all.into_iter().map(|k| super::partial::Record { sums: Vec::new(), ..k.record }).collect();
        let mut spec = Spec { op: Op::Forget, resume, lang: crate::lang::code().into(), ..serde_json::from_str(r#"{"op":"forget","sources":[]}"#).unwrap() };
        spec.remotes = crate::remote::of_user(&user.name, &ids);
        let Ok(mut child) = start_worker(&user, &spec) else { continue };
        drop(child.stdin.take());
        for line in child.stdout.take().into_iter().flat_map(|o| BufReader::new(o).lines()).map_while(Result::ok) {
            if let Ok(Event::Whole { part }) = serde_json::from_str(&line) {
                Store::new().end(&user, &part);
            }
        }
        let _ = child.wait();
    }
}

/// Unfinished copies nobody went on with in a week go; those on a disk that is away, when
/// it is back.
fn forget_old(jobs: &Jobs) -> ! {
    loop {
        let old = Store::new().expired();
        let live: Vec<u64> = jobs.lock().unwrap().iter().filter(|j| !j.view.state.finished()).map(|j| j.view.id).collect();
        forget(old.into_iter().filter(|k| !live.contains(&k.job)).collect());
        std::thread::sleep(Duration::from_secs(6 * 3600));
    }
}

/// A job of the journal, as the interface shows it after a restart.
fn interrupted(e: JournalEntry, cleaning: bool) -> Job {
    let view = JobView {
        id: e.id,
        op: e.spec.op,
        info: e.info,
        state: State::Queued,
        created: e.created,
        started: None,
        finished: None,
        active_ms: 0,
        progress: Progress::default(),
        conflict: None,
        errors: Vec::new(),
        msg: t!("interrotto dal riavvio del pacchetto", "interrupted by a restart of the package"),
        verify: e.spec.verify,
        limit: e.spec.limit,
        policy: e.spec.conflict,
        samples: Vec::new(),
        interrupted: true,
        again: 0,
        rows: 0,
        rows_more: 0,
        rows_rev: 0,
        waits: None,
        kept: Store::new().of_job(e.id),
        stuck: false,
        landed: Vec::new(),
    };
    let mut job = Job {
        view,
        owner: e.user.name.clone(),
        user: e.user,
        spec: e.spec,
        stdin: None,
        run_since: None,
        active: Duration::ZERO,
        last_sample: None,
        start_instant: None,
        finished_at: None,
        force: false,
        uses: Uses::default(),
        rows: Vec::new(),
        again: Vec::new(),
                found: None,
        cleaning,
    };
    job.set_state(State::Failed);
    job
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn stamp() -> String {
    let s = now_ms() / 1000;
    format!("[{}]", s)
}

/// The CGI side: one request, one answer.
pub fn call(request: &serde_json::Value) -> io::Result<serde_json::Value> {
    let stream = UnixStream::connect(socket_path())?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    let mut out = &stream;
    serde_json::to_writer(&mut out, request)?;
    out.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    serde_json::from_str(&line).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_overlap() {
        assert!(overlaps("/Film", "/Film"));
        assert!(overlaps("/Film", "/Film/2024"));
        assert!(overlaps("/Film/2024", "/Film"));
        assert!(!overlaps("/Film", "/Filmati"));
        assert!(!overlaps("/Film/a", "/Film/b"));
    }

    fn job(id: u64, owner: &str, op: &str, src: &str, dest: Option<&str>) -> Job {
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": op, "sources": [src], "dest": dest })).unwrap();
        let user: User = serde_json::from_value(serde_json::json!({ "name": owner, "uid": 1, "gid": 1, "groups": [], "home": "/" })).unwrap();
        let info = Info { sources: Vec::new(), dest: None, permanent: false, again: None };
        let mut j = interrupted(JournalEntry { id, user, spec: spec.clone(), info, created: 0 }, false);
        j.view.interrupted = false;
        j.view.state = State::Queued;
        j.uses = Uses::of(&spec);
        j
    }

    fn ids(list: &VecDeque<Job>) -> Vec<u64> {
        list.iter().map(|j| j.view.id).collect()
    }

    #[test]
    fn the_queue_by_disk_and_by_file() {
        // servers stand for disks: every one its own
        let mut list: VecDeque<Job> = [
            job(1, "a", "copy", "/:s1/x/f", Some("/:s2/x")),
            job(2, "a", "copy", "/:s2/x/g", Some("/:s2/y")),
            job(3, "b", "copy", "/:s3/x/g", Some("/:s4/y")),
            job(4, "a", "delete", "/:s1/x", None),
            job(5, "a", "delete", "/:s1/z", None),
        ]
        .into();
        assert_eq!(blocker(&list, 0), None);
        list[0].view.state = State::Running;
        assert_eq!(blocker(&list, 1), Some((0, false)));
        assert_eq!(blocker(&list, 2), None);
        assert_eq!(blocker(&list, 3), Some((0, true)));
        assert_eq!(blocker(&list, 4), None);
        // started by hand: the disk may be shared, the files not
        (list[1].force, list[3].force) = (true, true);
        assert_eq!(blocker(&list, 1), None);
        assert_eq!(blocker(&list, 3), Some((0, true)));
        list[1].force = false;
        // waiting for an answer it leaves the disks, not the files
        list[0].view.state = State::Conflict;
        assert_eq!(blocker(&list, 1), None);
        assert_eq!(blocker(&list, 3), Some((0, true)));
        // one queued behind its files moves nothing either: the next goes past both
        list.push_back(job(6, "a", "copy", "/:s2/x/f", Some("/:s5/y")));
        list.push_back(job(7, "a", "copy", "/:s5/k", Some("/:s6/y")));
        assert_eq!(blocker(&list, 5), Some((0, true)));
        assert_eq!(blocker(&list, 6), None);
        // the same while it is paused; its disk is still not to be ejected
        list[0].view.state = State::Paused;
        assert_eq!((blocker(&list, 1), blocker(&list, 3), blocker(&list, 6)), (None, Some((0, true)), None));
        let at = |d: &str| list[0].uses.inside(&[PathBuf::from(d)].into());
        assert!(at("/:s1/x") && at("/:s2") && !at("/:s1/xy") && !at("/:s3"));
        list[0].view.state = State::Done;
        assert_eq!(blocker(&list, 3), None);
        // nothing starts where a clean-up is removing the temporary files
        (list[0].cleaning, list[0].view.info.dest, list[3].view.info.dest) = (true, Some("/d".into()), Some("/d/e".into()));
        assert_eq!(blocker(&list, 3), Some((0, true)));
    }

    #[test]
    fn reorders_only_ones_own_jobs() {
        let mut list: VecDeque<Job> = [(1, "a"), (2, "b"), (3, "a"), (4, "a"), (5, "b")].map(|(i, o)| job(i, o, "copy", &format!("/:s1/x/{i}"), Some("/:s2/x"))).into();
        reorder(&mut list, 4, Some(1));
        assert_eq!(ids(&list), [4, 2, 1, 3, 5]);
        reorder(&mut list, 4, None);
        assert_eq!(ids(&list), [1, 2, 3, 4, 5]);
        // before a job of somebody else: last, and theirs stay where they were
        reorder(&mut list, 1, Some(2));
        assert_eq!(ids(&list), [3, 2, 4, 1, 5]);
    }

    #[test]
    fn jobs_on_the_same_files_keep_their_order() {
        let queue = |jobs: &[(u64, &str, &str, &str, Option<&str>)]| jobs.iter().map(|(i, o, op, s, d)| job(*i, o, op, s, *d)).collect::<VecDeque<Job>>();
        // copied, then copied on; and copied, then deleted
        for second in [("copy", "/:s2/x/f", Some("/:s3/y")), ("delete", "/:s1/x", None)] {
            let mut list = queue(&[(1, "a", "copy", "/:s1/x/f", Some("/:s2/x")), (2, "a", "copy", "/:s8/k", Some("/:s9")), (3, "a", second.0, second.1, second.2)]);
            assert!(reorder(&mut list, 3, Some(1)));
            assert_eq!(ids(&list), [1, 3, 2]);
            assert!(!reorder(&mut list, 3, Some(1)));
            // nor the first after the second
            assert!(!reorder(&mut list, 1, None));
            assert_eq!(ids(&list), [1, 3, 2]);
        }
        // past somebody else's job on the same files neither
        let mut list = queue(&[(1, "a", "copy", "/:s8/k", Some("/:s9")), (2, "b", "copy", "/:s1/x/f", Some("/:s2/x")), (3, "a", "delete", "/:s1/x", None)]);
        assert!(!reorder(&mut list, 3, Some(1)));
        assert_eq!(ids(&list), [1, 2, 3]);
    }

    #[test]
    fn a_second_try_repeats_what_failed() {
        let mut j = job(1, "a", "move", "/v/d", Some("/w"));
        j.view.state = State::Done;
        let p = Pair { src: "/v/d/f".into(), dst: "/w/d/f".into(), copied: None };
        j.again = vec![p.clone(), p.clone()];
        let (spec, n) = second_try(&j);
        assert_eq!((spec.pairs.as_slice(), n), ([p.clone()].as_slice(), Some(1)));
        assert_eq!((spec.sources, spec.roots), (vec![PathBuf::from("/v/d/f")], vec![PathBuf::from("/v/d")]));
        // cut short: all of it
        j.view.interrupted = true;
        let (spec, n) = second_try(&j);
        assert_eq!((spec.sources, spec.pairs.len(), n), (vec![PathBuf::from("/v/d")], 0, None));
        let mut j = job(1, "a", "sync", "/v", Some("/w"));
        j.view.state = State::Done;
        let seen = Expect { src: Some(super::super::protocol::Seen { size: 1, mtime: 2 }), dst: None };
        (j.spec.members, j.spec.expect) = (vec!["a".into(), "b".into()], vec![Expect::default(), seen]);
        j.again = vec![Pair { src: "/v/b".into(), dst: "/w/b".into(), copied: None }];
        let (spec, _) = second_try(&j);
        assert_eq!((spec.members, spec.expect), (vec!["b".to_string()], vec![seen]));
    }
}
