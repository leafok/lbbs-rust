/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026 Ling YE <leaflet@leafok.com> */
//! The accept loops of `src/net_server.c`, with the fork replaced by a task.
//!
//! C listens on one socket (or two: telnet and SSH behind the same `epoll`), and for every
//! connection that passes the two limits it `fork_server()`s a child that serves exactly one
//! user and then exits. The accounting that `SYS_child_process_count` and the
//! `hash_dict_sockaddr_count` did is [`Gateway`] here, and `fork` is `tokio::spawn`, which
//! leaves four differences worth naming:
//!
//! * A child counted itself, so `SYS_child_process_count` is the number of *user* processes and
//!   the loader keeps its own `SYS_loader_process_count` (`common.c:115`, `net_server.c:822`): the
//!   gate at `net_server.c:1175` compares the children directly. [`Gateway::admit`] reserves the
//!   slot for that number, and the loader task of this daemon is not counted by it at all.
//! * C closes the accepted socket without a word when it refuses it. The port does the same,
//!   because a client that has been refused gets the same RST either way.
//! * On exit C signals every child it forked — one `kill(pid, SIGTERM)` per entry of
//!   `hash_dict_pid_sockaddr`, not the process-group broadcast it used to send, which reached the
//!   loader too — then `waitpid`s until the count drops, escalates to `kill(pid, SIGKILL)` for
//!   each of those pids after 15 s and gives up 5 s later (`net_server.c:937-1011`). The port runs
//!   the same three clocks ([`Gateway::drain`]) against the same list of live sessions
//!   ([`Gateway::tasks`]), where [`tokio::task::AbortHandle`] stands for the signal: it stops a
//!   task that never noticed the exit flag, and the future's `Drop` still gives both accept
//!   counts back.
//! * That kill loop walks the dict with `hash_dict_iter_first`/`hash_dict_iter_next`
//!   (`hash_dict.h:41-48`, `hash_dict.c:264-323`), an iterator the reference grew for it. The
//!   port iterates a [`HashMap`] instead, and its walk is safer than C's for one reason and more
//!   awkward for another: C's slots never move, so only the item removed under the walk goes bad
//!   (`hash_dict.h:39-40`) and it kills in place; here the borrow of the list lasts the whole
//!   walk and an aborted task removes its own entry, so the handles are copied out first
//!   ([`Gateway::kill_listed`]).
//!
//! The reload and exit signals are the daemon's ([`crate::state::AppState`]); the listeners
//! only ever stop for them.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

use crate::bbs;
use crate::session::{clamp_bytes, sid_for};
use crate::state::AppState;
use crate::term::{ByteIo, Terminal};

/// `WAIT_CHILD_PROCESS_EXIT_TIMEOUT` (`net_server.c:76`): how long the drain waits for the
/// sessions to notice `SYS_server_exit` on their own.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// `WAIT_CHILD_PROCESS_KILL_TIMEOUT`: the five seconds before the daemon stops waiting.
pub const FORCE_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// `user_online.SID varchar(32)` (`db.rs:37`): the width the identifier has to fit.
const SID_MAX_LEN: usize = 32;

/// The two accept limits and the live counts they are checked against.
///
/// The count is the total: [`Gateway::reserve_total`] both checks and reserves, so two
/// connections arriving at once cannot both be told they are the last one. C had that race too —
/// it read `SYS_child_process_count` in the parent, but only ever one accept ran at a time. The
/// per-IP map is behind a plain [`Mutex`] rather than an async one because neither its update nor
/// the release of a finished session ever awaits while it is held; an async mutex would leave the
/// `Drop` of [`Admitted`] unable to take it, and a `try_lock` that failed there used to leak the
/// address's count until the daemon restarted.
pub struct Gateway {
    pub state: Arc<AppState>,
    /// The directory `data/` and `var/` hang off, as in `main.c:231-243`.
    pub root: std::path::PathBuf,
    limits: Mutex<PerIp>,
    /// `SYS_child_process_count`, the number the total gate compares against the limit the
    /// config reload published, and what the drain watches fall. The loader is outside it here,
    /// as `SYS_loader_process_count` put it outside the C one.
    live: Arc<AtomicUsize>,
    /// The `user_online.SID` sequence: `getpid()` for C, a counter per process here.
    next_sid: AtomicU64,
    /// `hash_dict_pid_sockaddr`: the live session tasks, under the number their `SID` was made
    /// from, so the drain can stop them one at a time like the pids C walks at
    /// `net_server.c:987-997`.
    tasks: Mutex<HashMap<u64, AbortHandle>>,
}

/// `hash_dict_sockaddr_count`, plus the count the dictionary's value held.
#[derive(Default)]
struct PerIp {
    by_addr: HashMap<IpAddr, usize>,
}

impl Gateway {
    pub fn new(state: Arc<AppState>, root: std::path::PathBuf) -> Arc<Self> {
        Arc::new(Gateway {
            limits: Mutex::new(PerIp::default()),
            tasks: Mutex::new(HashMap::new()),
            live: Arc::new(AtomicUsize::new(0)),
            next_sid: AtomicU64::new(1),
            state,
            root,
        })
    }

    /// Live user sessions, the number the reject messages quote.
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// The `user_online.SID` of the next session. C used `getpid()`, which is unique among the
    /// live children; the counter is unique among the live tasks and doubles as the key the
    /// session is listed under in [`Gateway::tasks`].
    fn next_sid(&self) -> u64 {
        self.next_sid.fetch_add(1, Ordering::Relaxed)
    }

    /// The per-address table, with a poisoned lock reused rather than propagated: the counts are
    /// the only state in it, and a task that panicked while incrementing one must not stop every
    /// later connection from being accounted for.
    fn per_ip(&self) -> MutexGuard<'_, PerIp> {
        self.limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The session-task list, with the same poisoned-lock policy: a task that panicked on its way
    /// in must not stop the drain from listing the ones that are still running.
    fn tasks(&self) -> MutexGuard<'_, HashMap<u64, AbortHandle>> {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The `hash_dict_set(hash_dict_pid_sockaddr, pid, addr)` the parent runs on the pid the
    /// moment `fork_server()` returns (`net_server.c:1186-1196`), and the reason the drain has a
    /// list to walk instead of a broadcast to kill.
    fn track(&self, id: u64, handle: AbortHandle) {
        self.tasks().insert(id, handle);
    }

    /// C's `kill((pid_t)p_child->key, SIGKILL)` for every entry of `hash_dict_pid_sockaddr`, and
    /// the `Kill %d of the %d child process listed for this pid` count beside it
    /// (`net_server.c:983-1001`). `AbortHandle::abort` stands for the signal: the task's `Drop`
    /// still runs, so the two accept counts go back the way a reaped child's did.
    ///
    /// The handles are cloned out of the list before any of them is cancelled, because an aborted
    /// task takes its own entry back out and the lock must not be held across that. A task that
    /// finished between the spawn and [`Gateway::track`] stays listed with nowhere to go, exactly
    /// as a child that exited before the parent reached its `hash_dict_set`, so finished handles
    /// are dropped before the survivors are counted.
    ///
    /// Returns the cancellations that found a running task, the size of the list afterwards, and
    /// the counted sessions the list never held.
    fn kill_listed(&self) -> (usize, usize, usize) {
        let handles: Vec<AbortHandle> = {
            let mut tasks = self.tasks();
            tasks.retain(|_, handle| !handle.is_finished());
            tasks.values().cloned().collect()
        };
        let killed = handles
            .iter()
            .filter(|handle| {
                let running = !handle.is_finished();
                handle.abort();
                running
            })
            .count();
        let listed = self.tasks().len();
        (killed, listed, self.live().saturating_sub(listed))
    }

    /// The three numbers of C's first escalation, the `Notify %d of the %d child process listed
    /// for this pid, %d process counted is not listed` line (`net_server.c:965-967`): the entries
    /// whose `kill()` did not answer `ESRCH`, the size of the dict afterwards, and the counted
    /// children the dict never held. Here the first is the tasks that were still running when the
    /// exit flag went up.
    fn listed_running(&self) -> (usize, usize, usize) {
        let tasks = self.tasks();
        let listed = tasks.len();
        let running = tasks
            .values()
            .filter(|handle| !handle.is_finished())
            .count();
        (running, listed, self.live().saturating_sub(listed))
    }

    /// `SYS_child_process_count < BBS_max_client` (`net_server.c:1175`), checked and reserved in
    /// one compare-exchange so two connections cannot both take the last slot. The limit is the
    /// one the config reload published, which is the value C read on every accept; a semaphore
    /// sized at startup would keep letting `bbs_max_client` connections through after the file
    /// said fewer.
    fn reserve_total(&self, max_client: usize) -> bool {
        let mut live = self.live.load(Ordering::Acquire);
        loop {
            if live >= max_client {
                return false;
            }
            match self.live.compare_exchange_weak(
                live,
                live + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(next) => live = next,
            }
        }
    }

    /// The `SYS_child_process_count < BBS_max_client` (`net_server.c:1175`) and
    /// `j < BBS_max_client_per_ip` tests, in the order the original ran them, so a connection
    /// that breaks both is reported for the total as C reported it.
    async fn admit(self: &Arc<Self>, addr: SocketAddr) -> Admission {
        let (max_client, max_per_ip) = self.state.limits();
        if !self.reserve_total(max_client) {
            return Admission::Rejected(Reject::Total(self.live(), max_client));
        }

        let same_ip = {
            let mut per_ip = self.per_ip();
            let same_ip = per_ip.by_addr.get(&addr.ip()).copied().unwrap_or(0);
            if same_ip >= max_per_ip {
                // The C code refused this connection before it forked, so the slot taken for it
                // goes back before the rejection is reported.
                self.live.fetch_sub(1, Ordering::Release);
                return Admission::Rejected(Reject::PerIp(same_ip, max_per_ip));
            }
            per_ip.by_addr.insert(addr.ip(), same_ip + 1);
            same_ip
        };

        Admission::Accepted(Admitted {
            gateway: Arc::clone(self),
            addr,
            same_ip,
            id: self.next_sid(),
        })
    }

    /// `hash_dict_inc(hash_dict_sockaddr_count, addr, -1)` on the child's exit, together with the
    /// `hash_dict_del(hash_dict_pid_sockaddr, pid)` of `net_server.c:928-932` that takes the
    /// session off the drain's list.
    ///
    /// The address's count is given back even when another task is looking at the table: this is
    /// the only place it ever decreases, so skipping it (as a failed `try_lock` did) would make
    /// the address's entry grow by one for every session that ended during that window, and the
    /// per-IP limit would refuse every later connection from it for the life of the process.
    fn release(&self, admitted: &Admitted) {
        {
            let mut per_ip = self.per_ip();
            if let Some(count) = per_ip.by_addr.get_mut(&admitted.addr.ip()) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    per_ip.by_addr.remove(&admitted.addr.ip());
                }
            }
        }
        self.tasks().remove(&admitted.id);
        self.live.fetch_sub(1, Ordering::Release);
    }

    /// `while (!SYS_server_exit || SYS_child_process_count > 0 || SYS_loader_process_count > 0)`
    /// in the parent: the three escalation clocks of `net_server.c:937-1011`.
    ///
    /// Returns once no session is left or the second timeout expired, which is where C's
    /// `notify_child_exit = 2` branch stopped it. C then sets `SYS_child_process_count = 0`
    /// (`net_server.c:1009`) because the children that outlived the wait are nobody's to count;
    /// the port leaves the count to the `Drop` of each session, which is the only thing that
    /// still holds a permit for it.
    pub async fn drain(&self) {
        let started = match self.live() {
            0 => return,
            _ => Instant::now(),
        };
        let mut stage = 0;
        let mut stage_at = started;

        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if self.live() == 0 {
                return;
            }

            let now = Instant::now();
            match stage {
                0 => {
                    // C's one `kill(0, SIGTERM)` became a `kill(pid, SIGTERM)` per entry of
                    // `hash_dict_pid_sockaddr` (`net_server.c:953-963`), so the loader is no
                    // longer swept up with the sessions. The port's ask is the flag every menu
                    // loop and key read polls, which reaches the sessions the list never held
                    // too, so the count beside the line is the running ones it did list.
                    let (notified, listed, unlisted) = self.listed_running();
                    tracing::info!(
                        "Notify {notified} of the {listed} sessions listed for this process, {unlisted} sessions counted are not listed"
                    );
                    self.state.exit();
                    stage = 1;
                    stage_at = now;
                }
                1 if now - stage_at >= DRAIN_TIMEOUT => {
                    let (killed, listed, unlisted) = self.kill_listed();
                    tracing::error!(
                        "Kill {killed} of the {listed} sessions listed for this process, {unlisted} sessions counted are not listed"
                    );
                    stage = 2;
                    stage_at = now;
                }
                2 if now - stage_at >= FORCE_EXIT_TIMEOUT => {
                    tracing::error!(
                        "Main process prepare to exit without waiting for {} sessions any longer",
                        self.live()
                    );
                    // `net_server.c:1008-1010`: giving up on the wait is the incomplete shutdown,
                    // which the parent's closing line reports rather than the status.
                    self.state.mark_shutdown_incomplete();
                    return;
                }
                _ => {}
            }
        }
    }
}

/// What [`Gateway::admit`] decided.
pub(crate) enum Admission {
    /// The reserved slot, carrying the permit that keeps the count honest.
    Accepted(Admitted),
    Rejected(Reject),
}

/// Which limit refused, with the two numbers C prints beside it.
pub(crate) enum Reject {
    /// `(SYS_child_process_count >= BBS_max_client)`, with the count C prints at
    /// `net_server.c:1184-1185`.
    Total(usize, usize),
    /// `(j >= BBS_max_client_per_ip)`.
    PerIp(usize, usize),
}

/// A connection that holds a slot: the `Drop` gives both counts back, whether the session ran,
/// failed to start, or was never polled.
pub(crate) struct Admitted {
    pub(crate) gateway: Arc<Gateway>,
    pub(crate) addr: SocketAddr,
    /// `j`, the number from the same address before this one.
    same_ip: usize,
    /// The pid of C's child, here the number this session's `SID` is spelled from and the key it
    /// is listed under in [`Gateway::tasks`].
    id: u64,
}

impl Admitted {
    /// The `user_online.SID` string for this session.
    pub(crate) fn sid(&self) -> String {
        clamp_bytes(&sid_for(self.id), SID_MAX_LEN)
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        self.gateway.release(self);
    }
}

/// The `net_server.c` accept loop serves both sockets from one `epoll`, and the only thing that
/// differs between them is what happens to the accepted socket.
pub enum Front {
    /// The telnet arm: the session reads and writes the socket directly.
    Telnet,
    /// The SSH arm: russh runs the protocol over the socket and [`crate::ssh`] moves the
    /// terminal's bytes through the channel. Carries the host keys and the password-only
    /// method list that `ssh_set_auth_methods()` installed.
    Ssh(Arc<russh::server::Config>),
    /// The WebSocket arm: RFC 6455 framing over the same socket, one binary frame per write.
    Ws,
}

impl Front {
    /// `NET_SERVER_TYPE_*` in C's log messages; the reject lines quote the same word.
    fn kind(&self) -> &'static str {
        match self {
            Front::Telnet => "telnet",
            Front::Ssh(_) => "SSH",
            Front::Ws => "WebSocket",
        }
    }
}

/// `net_server.c:1198-1213`: the second connection from one address says how many were already
/// counted, the first says nothing of the kind.
fn log_accept(admitted: &Admitted, kind: &str) {
    if admitted.same_ip == 0 {
        tracing::info!("Accept {kind} connection from {}", admitted.addr);
    } else {
        tracing::info!(
            "Accept {kind} connection from {}, already have {} connections",
            admitted.addr,
            admitted.same_ip
        );
    }
}

/// One accepted telnet connection: `bbs_main` on the socket.
async fn serve_one(admitted: Admitted, stream: TcpStream) {
    let gateway = Arc::clone(&admitted.gateway);
    let addr = admitted.addr;
    // `net_server.c:508-523`: a telnet connection turns Nagle off before the first byte goes out.
    // The interactive paths hand a few bytes to the socket per keystroke, which is exactly what
    // Nagle holds back while a segment is unacknowledged, and the client's delayed ACK waits on the
    // same window, so pasted text arrives in bursts. The SSH path is left alone because libssh
    // coalesces channel data into whole packets before it reaches the socket.
    if let Err(err) = stream.set_nodelay(true) {
        tracing::error!("setsockopt(socket_client, TCP_NODELAY) error ({err})");
    }
    let mut terminal = Terminal::with_size(ByteIo::Tcp(stream), crate::term::ScreenSize::new());
    terminal.set_exit_watch(gateway.state.exit_watch());

    // `net_server.c:510-548`: ask the client to report its window size and every later change
    // (RFC 1073), before any charset selection can transcode the bytes. Through the negotiation
    // wrapper, which is what keeps the `0xff` off the converter's path.
    let _ = terminal.telnet_negotiate(&[0xff, 0xfd, 0x1f]).await;
    let mut session = crate::session::Session::new(
        Arc::clone(&gateway.state),
        gateway.root.clone(),
        admitted.sid(),
        addr.ip().to_string(),
        addr.port(),
        false,
    );

    bbs::bbs_main(&mut terminal, &mut session).await;
    // `bbs_session_cleanup()`, which C ran on the `cleanup:` label of every exit path.
    session.cleanup().await;
}

/// One accepted WebSocket connection (`net_server.c:564-579`, `6a39ba3`): the HTTP upgrade runs
/// first, then the session speaks the same `bbs_main` over frames.
async fn serve_ws(admitted: Admitted, mut stream: TcpStream) {
    let gateway = Arc::clone(&admitted.gateway);
    let addr = admitted.addr;
    let mut client_ip = String::new();
    let codec = match crate::ws::handshake(&mut stream, &mut client_ip).await {
        Ok(codec) => codec,
        Err(err) => {
            tracing::error!("WebSocket handshake with {addr} failed: {err}");
            return;
        }
    };
    if let Err(err) = stream.set_nodelay(true) {
        tracing::error!("setsockopt(socket_client, TCP_NODELAY) error ({err})");
    }
    let mut terminal =
        Terminal::with_size(ByteIo::Ws(codec, stream), crate::term::ScreenSize::new());
    terminal.set_exit_watch(gateway.state.exit_watch());

    // The BBS was talking to the local proxy; the visitor it named is the real peer
    // (`net_server.c:556-574`).
    let (ip, port) = if client_ip.is_empty() {
        (addr.ip().to_string(), addr.port())
    } else {
        (client_ip, 0)
    };
    let mut session = crate::session::Session::new(
        Arc::clone(&gateway.state),
        gateway.root.clone(),
        admitted.sid(),
        ip,
        port,
        false,
    );

    bbs::bbs_main(&mut terminal, &mut session).await;
    session.cleanup().await;
}

/// `net_server(hostaddr, port)` for one socket, until the daemon asks to stop.
///
/// The listener is nonblocking in the C sense too: `accept` is called in a loop until it
/// reports `EAGAIN`, which `accept()` on a Tokio listener does by awaiting. The difference
/// shows up only under a burst, where the port hands each connection its own task instead of
/// its own process.
pub async fn listen(gateway: Arc<Gateway>, listener: TcpListener, front: Front) {
    let kind = front.kind();
    let addr = listener
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
    tracing::info!("Listening at {addr} ({kind})");

    loop {
        tokio::select! {
            _ = gateway.state.shutdown() => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        // C logs the errno and keeps the listener; a persistent failure shows
                        // up as a stream of these lines, as it did in the log of the original.
                        tracing::error!("accept(socket_server) error: {err}");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                };

                match gateway.admit(peer).await {
                    Admission::Accepted(admitted) => {
                        log_accept(&admitted, kind);
                        let id = admitted.id;
                        let task = match &front {
                            Front::Telnet => tokio::spawn(serve_one(admitted, stream)),
                            Front::Ssh(config) => tokio::spawn(crate::ssh::serve(
                                admitted,
                                stream,
                                Arc::clone(config),
                            )),
                            Front::Ws => tokio::spawn(serve_ws(admitted, stream)),
                        };
                        gateway.track(id, task.abort_handle());
                    }
                    Admission::Rejected(Reject::Total(live, max)) => {
                        tracing::error!("Rejected {kind} connection from {peer} over limit ({live} >= {max})")
                    }
                    Admission::Rejected(Reject::PerIp(count, max)) => {
                        tracing::error!("Rejected {kind} connection from {peer} over limit per IP ({count} >= {max})")
                    }
                }
            }
        }
    }
}

/// Bind one address, which is `net_server.c:672-718`'s `socket()`+`bind()`+`listen()` and the
/// reason the daemon's exit code is `-1` when it fails.
pub async fn bind(addr: &str) -> Result<TcpListener, BindError> {
    let listener = TcpListener::bind(addr).await.map_err(|err| BindError {
        addr: addr.to_string(),
        cause: err.to_string(),
    })?;
    Ok(listener)
}

/// `SocketError` in `net_server.c`: the address and the reason, which `main.c` reports and
/// exits on.
#[derive(Debug)]
pub struct BindError {
    pub addr: String,
    pub cause: String,
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Failed to listen on {}: {}", self.addr, self.cause)
    }
}

impl std::error::Error for BindError {}

#[cfg(test)]
#[path = "../tests/test_net.rs"]
mod tests;
