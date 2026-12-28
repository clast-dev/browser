//! How many agent sessions run at once, and how much memory they may use
//! before no more start (#628). A request past a limit fails at once with
//! [`ErrorCode::OverBudget`], or waits as long as it asked to, in the order
//! the requests came.
//!
//! The limits count the workspaces the service itself runs for agents:
//! active ones and ending ones, until their browser is gone. A settled one
//! gives its place up and takes one again when it is revived, which no limit
//! refuses. The person's own windows and their projects' spaces never count
//! and never wait.

use std::collections::VecDeque;

use clast_browser_protocol::{MAX_SESSION_WAIT, WaitingSession};
use tokio::sync::watch;

use super::*;

/// How often a request in line looks again, for what nothing announces:
/// less memory in use, or a session that settled.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// How long reading the memory waits for one browser: to finish starting or
/// closing, then to list its processes.
const LISTED_WITHIN: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Default)]
pub struct SessionLimits {
    /// The most sessions at once; `None`: no limit.
    pub max_sessions: Option<usize>,
    /// No session starts while the service and its browsers use this many
    /// bytes or more; `None`: no limit.
    pub max_memory: Option<u64>,
}

impl SessionLimits {
    fn any(self) -> bool {
        self.max_sessions.is_some() || self.max_memory.is_some()
    }
}

/// Reads the bytes in use in place of [`Service::memory_in_use`].
pub type MemoryReading = Box<dyn Fn() -> Option<u64> + Send + Sync>;

pub(crate) struct Admission {
    line: std::sync::Mutex<Line>,
    /// Marked when a place frees or the line moves.
    changed: watch::Sender<()>,
    reading: std::sync::OnceLock<MemoryReading>,
}

#[derive(Default)]
struct Line {
    limits: SessionLimits,
    waiting: VecDeque<Waiter>,
    next: u64,
    /// Places held by sessions being made or closed, which the grants do
    /// not list.
    held: usize,
    /// The Firefox hosts of sessions being closed, and their browsers.
    hosts: Vec<Host>,
    closed: bool,
}

struct Waiter {
    id: u64,
    since_ms: u64,
    /// Why it was last refused; none before its first look.
    why: Option<String>,
}

/// A Firefox host's process and its browser's.
type Host = (u32, Option<u32>);

/// A session's place while the grants do not list it, with its host if it
/// has one: the memory in use counts that until it is gone.
pub(crate) struct Place(Arc<Admission>, Option<Host>);

impl Place {
    fn set_host(&mut self, line: &mut Line, host: Option<Host>) {
        if let Some(old) = std::mem::replace(&mut self.1, host) {
            let at = line.hosts.iter().position(|h| *h == old);
            line.hosts.swap_remove(at.expect("held with the place"));
        }
        line.hosts.extend(host);
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let admission = self.0.clone();
        let mut line = lock(&admission.line);
        line.held -= 1;
        self.set_host(&mut line, None);
        drop(line);
        admission.changed.send_replace(());
    }
}

/// A request's spot in line, given up however its wait ends.
struct Spot<'a>(&'a Admission, u64);

impl Drop for Spot<'_> {
    fn drop(&mut self) {
        lock(&self.0.line).waiting.retain(|w| w.id != self.1);
        self.0.changed.send_replace(());
    }
}

enum Refused {
    /// Room may come.
    Full(String),
    Stopping,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            line: std::sync::Mutex::default(),
            changed: watch::channel(()).0,
            reading: std::sync::OnceLock::new(),
        }
    }
}

impl Admission {
    pub(crate) fn limited(&self) -> bool {
        lock(&self.line).limits.any()
    }

    /// Holds the place of `ws`, which leaves the grants before its browser
    /// is gone.
    pub(crate) fn hold<C>(self: &Arc<Self>, ws: &WorkspaceEntry<C>) -> Place {
        let host = host_of(ws);
        let mut place = Place(self.clone(), None);
        let mut line = lock(&self.line);
        line.held += 1;
        place.set_host(&mut line, host);
        drop(line);
        place
    }

    /// Refuses every request in line and those to come.
    pub(crate) fn close(&self) {
        lock(&self.line).closed = true;
        self.changed.send_replace(());
    }

    fn enter(&self) -> Spot<'_> {
        let mut line = lock(&self.line);
        let id = line.next;
        line.next += 1;
        line.waiting.push_back(Waiter {
            id,
            since_ms: sessions::unix_ms(),
            why: None,
        });
        Spot(self, id)
    }

    fn refused(&self, spot: &Spot<'_>, why: &str) {
        let mut line = lock(&self.line);
        let waiter = line.waiting.iter_mut().find(|w| w.id == spot.1);
        let before = waiter.and_then(|w| w.why.replace(why.to_owned()));
        drop(line);
        if before.is_none() {
            // For [`Admission::settled_ahead`].
            self.changed.send_replace(());
        }
    }

    /// Waits until each request in line now has been refused once or left:
    /// a later one that does not wait must not take its place while it
    /// still looks.
    async fn settled_ahead(&self) {
        let mut changed = self.changed.subscribe();
        let next = lock(&self.line).next;
        let looks = || {
            let line = lock(&self.line);
            line.waiting.iter().any(|w| w.id < next && w.why.is_none())
        };
        while looks() {
            // The service holds the sender.
            let _ = changed.changed().await;
        }
    }
}

impl Line {
    /// Whether a request may start next to `running` sessions. One in line
    /// goes before a later one. One that does not wait goes after all that
    /// were refused; those still looking came later
    /// ([`Admission::settled_ahead`]).
    fn room(&self, spot: Option<&Spot<'_>>, running: usize) -> Result<(), Refused> {
        if self.closed {
            return Err(Refused::Stopping);
        }
        let ahead = match spot {
            Some(spot) => self.waiting.iter().take_while(|w| w.id != spot.1).count(),
            None => self.waiting.iter().filter(|w| w.why.is_some()).count(),
        };
        let running = running + self.held;
        let full = self.limits.max_sessions.filter(|&max| running >= max);
        Err(Refused::Full(match (full, ahead) {
            (None, 0) => return Ok(()),
            (Some(max), 0) => format!("sessions running: {running} of at most {max}"),
            (Some(max), _) => {
                format!("sessions running: {running} of at most {max}; waiting ahead: {ahead}")
            }
            (None, _) => format!("requests waiting ahead: {ahead}"),
        }))
    }
}

fn mib(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 20)
}

/// Checks a request's `wait_ms`.
pub(crate) fn session_wait(wait_ms: Option<u64>) -> Result<Option<Duration>, ErrorBody> {
    let wait = wait_ms.map(Duration::from_millis);
    if wait.is_some_and(|w| w.is_zero() || w > MAX_SESSION_WAIT) {
        let max = MAX_SESSION_WAIT.as_millis();
        let why = format!("wait_ms wants a whole number from 1 to {max}");
        return Err(err(ErrorCode::BadRequest, &why));
    }
    Ok(wait)
}

/// Whether `w` takes a place: it is an agent's, and neither settled nor
/// closed.
pub(crate) fn counts<C>(w: &WorkspaceEntry<C>) -> bool {
    for_agents(w) && w.session.settled_for().is_none() && !w.session.is_closed()
}

fn host_of<C>(w: &WorkspaceEntry<C>) -> Option<Host> {
    lock(&w.host_process).as_ref().map(|h| (h.pid, h.browser))
}

/// Whether the service runs `w` for agents, not for the person's own tabs.
pub(crate) fn for_agents<C>(w: &WorkspaceEntry<C>) -> bool {
    (w.hosted.is_none() || w.service_host) && w.space.is_none() && !w.person
}

/// How many sessions take a place; `None` when `key`'s own session is among
/// them, or settled, for the request to resume.
fn running<W>(
    grants: &HashMap<[u8; 32], Grant<W>>,
    key: Option<(&[u8; 32], bool)>,
) -> Option<usize> {
    if key.is_some_and(|(key, private)| resumable(grants, key, private).is_some()) {
        return None;
    }
    Some(workspaces(grants).iter().filter(|w| counts(w)).count())
}

impl Service {
    /// Ends `ws`'s Firefox host, if it has one, and frees `place` once the
    /// process is gone.
    pub(crate) fn end_host<C>(&self, ws: &WorkspaceEntry<C>, mut place: Option<Place>) {
        let Some(host) = lock(&ws.host_process).take() else {
            return;
        };
        if let Some(place) = &mut place {
            // Its browser may have started since the place was held.
            let pids = (host.pid, host.browser);
            place.set_host(&mut lock(&self.admission.line), Some(pids));
        }
        tokio::spawn(async move {
            host.end().await;
            drop(place);
        });
    }

    /// Sets both limits; sessions that run already stay.
    pub fn set_session_limits(&self, limits: SessionLimits) {
        lock(&self.admission.line).limits = limits;
        self.admission.changed.send_replace(());
    }

    /// Has `max_memory` compare `reading` instead of what the processes use.
    #[doc(hidden)]
    pub fn set_memory_reading(&self, reading: MemoryReading) {
        if self.admission.reading.set(reading).is_err() {
            panic!("the memory reading is set once");
        }
    }

    /// A place for one more session, at once or within `wait`. `None` when
    /// `key`'s own session is there to resume, which needs none.
    pub(crate) async fn take_place(
        &self,
        key: Option<(&[u8; 32], bool)>,
        wait: Option<Duration>,
    ) -> Result<Option<Place>, ErrorBody> {
        let stopping = || err(ErrorCode::Engine, "the service is stopping");
        let Some(wait) = wait else {
            self.admission.settled_ahead().await;
            return match self.look(key, None).await {
                Ok(place) => Ok(place),
                Err(Refused::Full(why)) => Err(err(ErrorCode::OverBudget, &why)),
                Err(Refused::Stopping) => Err(stopping()),
            };
        };
        let mut last = "no place was free".to_owned();
        let spot = self.admission.enter();
        let waited = tokio::time::timeout(wait, async {
            let mut changed = self.admission.changed.subscribe();
            loop {
                changed.borrow_and_update();
                match self.look(key, Some(&spot)).await {
                    Ok(place) => return Ok(place),
                    Err(Refused::Stopping) => return Err(stopping()),
                    Err(Refused::Full(why)) => {
                        self.admission.refused(&spot, &why);
                        last = why;
                    }
                }
                let _ = tokio::time::timeout(LOOK_AGAIN, changed.changed()).await;
            }
        })
        .await;
        waited.unwrap_or_else(|_| {
            let why = format!("waited {} ms for a session: {last}", wait.as_millis());
            Err(err(ErrorCode::OverBudget, &why))
        })
    }

    /// Takes a place if there is one now.
    async fn look(
        &self,
        key: Option<(&[u8; 32], bool)>,
        spot: Option<&Spot<'_>>,
    ) -> Result<Option<Place>, Refused> {
        let max_memory = lock(&self.admission.line).limits.max_memory;
        if let Some(max) = max_memory {
            // Reading the memory can take a second, so first whatever
            // refuses without it.
            let grants = self.grants.read().await;
            let Some(running) = running(&grants, key) else {
                return Ok(None);
            };
            lock(&self.admission.line).room(spot, running)?;
            drop(grants);
            self.memory_below(max).await?;
        }
        // Counted and taken under both locks: no session joins the grants
        // and no other request takes the place in between.
        let grants = self.grants.read().await;
        let Some(running) = running(&grants, key) else {
            return Ok(None);
        };
        let mut line = lock(&self.admission.line);
        line.room(spot, running)?;
        line.held += 1;
        Ok(Some(Place(self.admission.clone(), None)))
    }

    async fn memory_below(&self, max: u64) -> Result<(), Refused> {
        let used = match self.admission.reading.get() {
            Some(reading) => reading(),
            None => self.memory_in_use().await,
        };
        Err(Refused::Full(match used {
            Some(used) if used < max => return Ok(()),
            Some(used) => {
                let (used, max) = (mib(used), mib(max));
                format!("memory in use: {used} MiB, and the limit is {max} MiB")
            }
            None => "the memory in use could not be read, and a memory limit is set".into(),
        }))
    }

    /// Bytes the service and the browsers it runs use, as `stats` measures
    /// them. `None` when the system does not report the service's own
    /// memory, or a browser does not list its processes in time.
    async fn memory_in_use(&self) -> Option<u64> {
        let own = clast_browser_engine_chromium::process_memory(std::process::id())?;
        let browsers: Vec<_> = (self.slots().into_iter())
            .map(|slot| {
                tokio::spawn(async move {
                    let listed = async {
                        // Held while its browser starts or closes.
                        let running = slot.lock().await.running.clone();
                        let Some(r) = running.filter(|r| !r.engine.exited()) else {
                            return Some(Vec::new());
                        };
                        match r.engine.process_stats().await {
                            Ok(listed) => Some(listed),
                            Err(_) => r.engine.exited().then(Vec::new),
                        }
                    };
                    tokio::time::timeout(LISTED_WITHIN, listed).await.ok()?
                })
            })
            .collect();
        let hosts = self.firefox_hosts().await;
        let mut processes: HashMap<u32, u64> = (firefox_stats::sample(&hosts).await)
            .into_iter()
            .filter_map(|(_, p)| Some((p.pid, p.memory_bytes?)))
            .collect();
        for sample in browsers {
            let listed = sample.await.ok().flatten()?;
            processes.extend(listed.iter().filter_map(|p| Some((p.pid, p.memory_bytes?))));
        }
        processes.insert(std::process::id(), own);
        Some(processes.values().sum())
    }

    /// Every Firefox host that may run. The grants are read first: a
    /// closing session is held before it leaves them.
    async fn firefox_hosts(&self) -> Vec<Host> {
        let mut hosts: Vec<_> = workspaces(&*self.grants.read().await)
            .iter()
            .filter_map(|w| host_of(w))
            .collect();
        hosts.extend(&lock(&self.admission.line).hosts);
        hosts
    }

    /// The requests in line, first to last ([`Op::ListWaiting`]).
    pub(crate) fn waiting_sessions(&self) -> Reply {
        let waiting = lock(&self.admission.line)
            .waiting
            .iter()
            .map(|w| WaitingSession {
                since_ms: w.since_ms,
                reason: w.why.clone().unwrap_or_default(),
            })
            .collect();
        Reply::Waiting { waiting }
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::pin::pin;
    use std::task::Poll;

    use clast_browser_engine_fake::FakeEngine;

    use super::*;

    /// A request cancelled between making its workspace and answering leaves
    /// a workspace nobody knows the tokens of. It must not keep its place.
    /// One with a session key is not lost: another client of the session may
    /// use it already.
    #[tokio::test]
    async fn a_workspace_whose_request_is_cancelled_before_the_reply_ends() {
        for key in [None, Some("k".to_owned())] {
            let dir = tempfile::tempdir().unwrap();
            let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
            service.set_end_grace(Duration::from_secs(60));
            let op = Op::CreatePrivateWorkspace {
                engine: Some(WorkspaceEngine::Chromium),
                session_key: key.clone(),
                wait_ms: None,
            };
            let made = service.grants.read().await;
            let arrived = (Instant::now(), None);
            let request = service.respond(&Grant::Owner, 1, &None, (1, op, None), arrived, None);
            let mut request = Box::pin(request);
            // Another writer queues behind the request's own write, so that
            // its read for the reply's identity waits after it made the
            // workspace.
            assert!(poll_once(request.as_mut()).await.is_none());
            let mut writer = pin!(service.grants.write());
            assert!(poll_once(writer.as_mut()).await.is_none());
            drop(made);
            assert!(poll_once(request.as_mut()).await.is_none());
            let grants = writer.await;
            let ws = workspaces(&grants).pop().expect("the workspace is made");
            assert!(ws.session.open());

            drop(request);
            drop(grants);
            let kept = Duration::from_millis(if key.is_some() { 100 } else { 5000 });
            let started = Instant::now();
            while ws.session.open() && started.elapsed() < kept {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(ws.session.open(), key.is_some());
        }
    }

    /// A session that closes leaves the grants while its Firefox still runs.
    /// Its memory counts until the host process is gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closing_sessions_firefox_counts_until_its_host_is_gone() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("host");
        let script =
            "#!/bin/sh\ntrap 'sleep 0.5; exit' TERM\necho ready\nwhile :; do sleep 0.02; done\n";
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let launcher = firefox_host::Launcher {
            exe,
            socket: dir.path().join("none"),
            cache_dir: dir.path().to_owned(),
            freeze_after: None,
        };
        let gone = Arc::new(AtomicBool::new(false));
        let flag = gone.clone();
        let exited = move || flag.store(true, Ordering::SeqCst);
        let runs = Arc::new(tokio::sync::RwLock::new(())).read_owned().await;
        let (host, output) = launcher.spawn("token", exited, runs).await.unwrap();
        // Its trap is set: ended before that, it would be gone at once.
        let mut ready = String::new();
        let mut output = BufReader::new(output);
        output.read_line(&mut ready).await.unwrap();
        assert_eq!(ready, "ready\n");
        let pid = host.pid;

        let (service, _) = Service::new(FakeEngine, dir.path().to_path_buf());
        service.set_end_grace(Duration::ZERO);
        service.create_workspace(None, None).await.unwrap();
        let ws = service.find_session("w1").await.unwrap();
        *lock(&ws.host_process) = Some(host);
        service.end_session("w1", false).await.unwrap();
        let started = Instant::now();
        let mut left_first = false;
        loop {
            let listed = !service.session_ids().await.is_empty();
            let counted = service.firefox_hosts().await.iter().any(|h| h.0 == pid);
            if gone.load(Ordering::SeqCst) {
                break;
            }
            assert!(counted, "not counted while it still runs");
            left_first |= !listed;
            assert!(started.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            left_first,
            "the session left the grants before its host ended"
        );
        while !service.firefox_hosts().await.is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn poll_once<F: Future>(mut future: std::pin::Pin<&mut F>) -> Option<F::Output> {
        poll_fn(|cx| match future.as_mut().poll(cx) {
            Poll::Ready(done) => Poll::Ready(Some(done)),
            Poll::Pending => Poll::Ready(None),
        })
        .await
    }
}
