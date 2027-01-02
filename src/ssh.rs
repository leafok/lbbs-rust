/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The SSH front end, ported from the libssh callbacks in `src/net_server.c`.
//!
//! C `fork_server()`s as soon as an SSH connection is accepted, then runs the whole protocol in
//! the child: `ssh_bind_accept_fd()`, the key exchange, the password callback, waiting up to
//! `SSH_AUTH_MAX_DURATION` (60 s) for the client's channel, and finally `bbs_main()` with the
//! libssh session in nonblocking mode and `ssh_channel_read_nonblocking()` standing in for
//! `read(1)`. One process cannot fork, so the port keeps C's observable contract and moves the
//! plumbing around it:
//!
//! * [`crate::net`] still accepts and counts connections, and hands the connected socket to
//!   [`russh::server::run_stream`] with a ready [`SshHandler`]. The `Server` trait, which would
//!   own an accept loop of its own, stays unimplemented so the two limits live in one place.
//! * Password authentication only, the way `ssh_set_auth_methods(…, SSH_AUTH_METHOD_PASSWORD)`
//!   asked for it, and with the same three-try budget: `auth_password` (`net_server.c:129-159`)
//!   counts a failed, an erroring, or a format-rejected attempt, and after `BBS_login_retry_times`
//!   refuses every further attempt. C's `2` from `check_user` becomes [`Session::update_eula`]
//!   instead of a prompt.
//! * One session channel per connection. C's `channel_open` handed back the single
//!   `SSH_channel` it kept in file scope; a second request here is rejected.
//! * `exec` and `subsystem` are refused in the way C's `exec_request` refused them: log
//!   `Forbid exec /bin/sh -c <command>)` and let the request succeed without running anything
//!   (`net_server.c:212-234`, `236-253`).
//! * Nothing here can sit in the key exchange. C's `ssh_bind_set_blocking()` only covered the
//!   listening socket, so the accepted session was still blocking and the child could hold
//!   `ssh_handle_key_exchange()` for `SSH_OPTIONS_TIMEOUT` with no `SYS_server_exit` checkpoint to
//!   return on; the reference fixes that by putting the session in nonblocking mode before its
//!   first exchange call and carrying the exchange on in the same 0.1 s shards as the
//!   authentication (`net_server.c:418-423`). russh awaits the exchange on the runtime instead, so
//!   no thread is held and the exchange simply ends when the connection does — which on a stopping
//!   daemon is [`crate::net::Gateway::drain`] cancelling the task.
//!
//! A client that authenticates but never opens a channel is the one path C had to add a word
//! about (`SSH channel never opened (%d ms, exit=%d)`, `net_server.c:454-459`), because its shard
//! loop also ends on the deadline and on the exit flag. russh has no such loop — [`serve`] only
//! reaches `bbs_main` when a channel arrived — so the port logs the same fact in the same terms
//! where it notices the absence.
//!
//! The difference worth knowing about: there is no 60-second auth clock. russh's
//! `inactivity_timeout` counts packets, so reusing C's `SSH_AUTH_MAX_DURATION` for it would drop
//! an idle *session* after a minute; the port leaves it unset, keeps `max_auth_attempts` at C's
//! retry count, and lets [`crate::bbs::bbs_center`] enforce `BBS_max_user_idle_time` on the key
//! reads as it always did.
//!
//! The window size *is* honoured, the way C's `pty_request`/`pty_resize` callbacks honoured it:
//! both record the client's rows and columns in the connection's [`crate::term::ScreenSize`],
//! which is `io_screen_set_size()`. The readers turn the recorded change into
//! [`crate::term::KEY_RESIZE`] and redraw, and the shuttle relays the unclamped client size
//! through `io_screen_get_client_size`'s counterpart.
//!
//! Between the two halves sits a [`crate::term::Pipe`], which is what `dup2(socket_client,
//! STDIN_FILENO)` was for C. A pump task copies the channel's bytes into the pipe and the
//! terminal's bytes into `Handle::data`; when either side goes away [`Pipe::hang_up`] makes the
//! terminal's next read report end of stream, which is the same `KEY_NULL` a telnet client
//! hanging up produces, so `bbs_main` needs no SSH-specific exit path.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use russh::server::{self, Auth, Msg, Session as SshSession};
use russh::{Channel, ChannelId, Pty, SshId};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::bbs;
use crate::login::{self, LOGIN_RETRY_TIMES};
use crate::net::Admitted;
use crate::paths::{SSH_HOST_ECDSA_KEY, SSH_HOST_ED25519_KEY, SSH_HOST_RSA_KEY};
use crate::session::Session;
use crate::term::{ByteIo, Pipe, Terminal};

/// The buffer the pump copies out of the terminal with, in bytes.
const PUMP_BUF_LEN: usize = 16 * 1024;

/// What [`load_host_keys`] could not do.
#[derive(Debug)]
pub struct HostKeyError {
    /// The reason, in C's words: it gave up on the whole SSH listener rather than one key.
    pub cause: String,
}

impl std::fmt::Display for HostKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.cause)
    }
}

impl std::error::Error for HostKeyError {}

/// `net_server.c:649-675`: the three packaged key types, in the order libssh was offered them.
///
/// A key that is not there is logged and skipped, exactly as a failed
/// `ssh_bind_options_set()` was; only an empty set is fatal, because a server that cannot sign
/// the handshake cannot finish one.
pub fn load_host_keys(root: &Path) -> Result<Vec<russh::keys::PrivateKey>, HostKeyError> {
    let mut keys = Vec::new();
    for path in [
        SSH_HOST_RSA_KEY(),
        SSH_HOST_ED25519_KEY(),
        SSH_HOST_ECDSA_KEY(),
    ] {
        let full = root.join(path);
        match russh::keys::load_secret_key(&full, None) {
            Ok(key) => keys.push(key),
            Err(err) => tracing::error!("Error loading SSH host key {}: {err}", full.display()),
        }
    }

    if keys.is_empty() {
        return Err(HostKeyError {
            cause: "Error: no valid SSH host key".to_string(),
        });
    }
    Ok(keys)
}

/// The `sshbind` options of `net_server.c:649-691` plus the child's session options.
///
/// The host key algorithms are the same list C appended with `+ssh-ed25519,ecdsa-sha2-nistp256,
/// ssh-rsa`: `Config::preferred` takes `Cow`ed algorithm lists, and the default already offers
/// all three of the keys [`load_host_keys`] reads, so only the banner is set here.
pub fn config(keys: Vec<russh::keys::PrivateKey>) -> Arc<server::Config> {
    Arc::new(server::Config {
        // libssh answered `SSH-2.0-libssh_<version>`; name the port instead of that.
        server_id: SshId::Standard(Cow::Owned(format!(
            "SSH-2.0-lbbs-rust_{}",
            env!("CARGO_PKG_VERSION")
        ))),
        methods: (&[russh::MethodKind::Password][..]).into(),
        keys,
        max_auth_attempts: LOGIN_RETRY_TIMES as usize,
        inactivity_timeout: None,
        // A terminal session dies on buffered output, and C's child never buffered either:
        // the reference now sets `ssh_set_blocking(SSH_session, 0)` ahead of the key exchange
        // (`net_server.c:423`) and leaves no option behind it.
        nodelay: true,
        ..server::Config::default()
    })
}

/// One SSH connection, shared by the handler russh drives and the two tasks it starts.
///
/// Everything is in a `Mutex<Option<_>>` because each piece is handed over exactly once: the
/// terminal and the session go to the session task, the far half of the pipe and the input
/// queue go to the pump, and the input sender is the only thing both sides touch.
struct Connection {
    session: Mutex<Option<Session>>,
    /// `io_screen_set_size`'s target: `pty_request`/`pty_resize` report into it, the session
    /// task draws from it.
    size: crate::term::ScreenSize,
    /// `io_client_term`: `pty_request` records what the client named, the session task reads it
    /// back from the terminal it takes over.
    client_term: crate::term::ClientTerm,
    terminal: Mutex<Option<Terminal>>,
    /// The network half of [`Pipe::hang_up`]'s pair, taken by the pump.
    net: Mutex<Option<Pipe>>,
    input_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    input_rx: Mutex<Option<mpsc::UnboundedReceiver<Vec<u8>>>>,
    /// `bbs_main`, awaited by [`serve`] so the online row is deleted before the slot is given
    /// back and the daemon's drain sees the session as finished.
    session_task: Mutex<Option<JoinHandle<()>>>,
}

impl Connection {
    fn new(admitted: &Admitted) -> Arc<Self> {
        let gateway = Arc::clone(&admitted.gateway);
        let (session_pipe, net) = Pipe::new();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let addr = admitted.addr;

        let session = Session::new(
            Arc::clone(&gateway.state),
            gateway.root.clone(),
            admitted.sid(),
            addr.ip().to_string(),
            addr.port(),
            true,
        );

        let size = crate::term::ScreenSize::new();
        let client_term = crate::term::ClientTerm::new();
        let mut terminal = Terminal::with_client_term(
            ByteIo::Pipe(session_pipe),
            size.clone(),
            client_term.clone(),
        );
        terminal.set_exit_watch(gateway.state.exit_watch());

        Arc::new(Connection {
            session: Mutex::new(Some(session)),
            size,
            client_term,
            terminal: Mutex::new(Some(terminal)),
            net: Mutex::new(Some(net)),
            input_tx: Mutex::new(Some(input_tx)),
            input_rx: Mutex::new(Some(input_rx)),
            session_task: Mutex::new(None),
        })
    }

    /// Client keystrokes, or `false` once the connection is over.
    async fn send_input(&self, data: &[u8]) -> bool {
        let input = self.input_tx.lock().await;
        match &*input {
            Some(sender) => sender.send(data.to_vec()).is_ok(),
            None => false,
        }
    }

    /// `sdata->error`, and the child's exit when the socket went away: no more input, so the
    /// pump hangs up the pipe and the session's next key read ends it.
    async fn hang_up(&self) {
        *self.input_tx.lock().await = None;
    }
}

/// The handler russh runs for one connection. `Handler` has no lifetime parameters of its own,
/// so the connection state is an [`Arc`] that outlives it.
pub struct SshHandler {
    conn: Arc<Connection>,
    /// `SSH_channel`: the one session channel this connection gets.
    chan: Option<ChannelId>,
    /// `sdata->tries`.
    tries: u32,
    /// `sdata->error`.
    refused: bool,
}

impl SshHandler {
    fn new(conn: Arc<Connection>) -> Self {
        SshHandler {
            conn,
            chan: None,
            tries: 0,
            refused: false,
        }
    }

    /// C started `bbs_main()` once the channel existed; here that is also where the pump starts,
    /// because until the channel id is known there is nowhere to send output.
    async fn start(&mut self, handle: server::Handle, chan: ChannelId) {
        let Some(net) = self.conn.net.lock().await.take() else {
            return;
        };
        let Some(input_rx) = self.conn.input_rx.lock().await.take() else {
            return;
        };
        let (Some(terminal), Some(session)) = (
            self.conn.terminal.lock().await.take(),
            self.conn.session.lock().await.take(),
        ) else {
            return;
        };

        let conn = Arc::clone(&self.conn);
        let task = tokio::spawn(async move {
            let (mut terminal, mut session) = (terminal, session);
            bbs::bbs_main(&mut terminal, &mut session).await;
            // `bbs_session_cleanup()`, on the `cleanup:` label C reached from every exit.
            session.cleanup().await;
            // Dropping the terminal drops its end of the pipe, which is how the pump learns the
            // session is over and closes the channel.
        });
        *conn.session_task.lock().await = Some(task);

        tokio::spawn(pump(net, input_rx, handle, chan));
    }
}

impl server::Handler for SshHandler {
    type Error = russh::Error;

    /// `auth_password` (`net_server.c:129-159`).
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        // libssh kept offering password after a denial; russh's `Auth::reject()` drops the
        // method from the method set, so a client sees no methods left and stops after one try.
        let reject = || Auth::Reject {
            proceed_with_methods: Some((&[russh::MethodKind::Password][..]).into()),
            partial_success: false,
        };
        if self.refused {
            return Ok(reject());
        }

        let accepted = {
            // The session is taken by the channel once it opens, and an account may not be
            // authenticated into a session that has already started.
            let mut session = self.conn.session.lock().await;
            let Some(session) = session.as_mut() else {
                return Ok(reject());
            };

            let outcome = if user == "new" {
                // `net_server.c:134-138`: registration is a core answer for either backend.
                session.register_pending = true;
                Ok(login::Auth::Success)
            } else if let Some(client) = session.state.phpbb.clone() {
                // `bbs_backend_ssh_auth` (`backend_session.c:65-77`) → `backend_phpbb_ssh_auth`
                // (`backend_phpbb_login.c:532-583`): the guest answer, the refusal and the fatal
                // error all come from the worker.
                match crate::phpbb::login::ssh_auth(&client, session, user, password).await {
                    0 => Ok(login::Auth::Success),
                    1 => Ok(login::Auth::Failed),
                    _ => Ok(login::Auth::Error),
                }
            } else if user == "guest" {
                login::load_guest_info(session).await;
                Ok(login::Auth::Success)
            } else {
                // C printed `check_user`'s messages to the child's stdout, which was not yet the
                // channel's: nothing the client could see, so the writes go to a closed pipe.
                login::check_user(&mut mute_terminal(), session, user, password).await
            };

            match outcome {
                Ok(login::Auth::Success) => true,
                Ok(login::Auth::Agreement) => {
                    session.update_eula = true;
                    true
                }
                Ok(login::Auth::TempPassword) => true,
                // C counted `1` and `-1` the same way, and a database error is `-1`.
                Ok(login::Auth::Failed) | Ok(login::Auth::Error) | Err(_) => {
                    self.tries += 1;
                    tracing::info!(
                        "User [{user}] authentication failed ({}/{LOGIN_RETRY_TIMES})",
                        self.tries
                    );
                    if self.tries >= LOGIN_RETRY_TIMES {
                        tracing::error!("SSH auth error, tried {} times", self.tries);
                        self.refused = true;
                    }
                    false
                }
            }
        };

        if !accepted {
            return Ok(reject());
        }
        tracing::info!("User [{user}] authenticated successfully");
        Ok(Auth::Accept)
    }

    /// `channel_open` (`net_server.c:290-302`), which handed back its one channel.
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        if self.chan.is_some() {
            reply
                .reject(russh::ChannelOpenFailure::ResourceShortage)
                .await;
            return Ok(());
        }

        let handle = session.handle();
        reply.accept().await;
        self.chan = Some(channel.id());
        self.start(handle, channel.id()).await;
        Ok(())
    }

    /// `pty_request` (`net_server.c:161-187`): note the terminal type and size, then acknowledge.
    /// C handed the name to `io_client_term_set()` (`net_server.c:170`) so the SSH announcement
    /// lands in the same record the telnet TERMINAL-TYPE subnegotiation fills.
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        cols: u32,
        rows: u32,
        _px: u32,
        _py: u32,
        _modes: &[(Pty, u32)],
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        self.conn.client_term.set(term.as_bytes());
        self.conn.size.set(rows, cols);
        let _ = session.channel_success(channel);
        Ok(())
    }

    /// `pty_resize` (`net_server.c:189-210`), the window-change request: the size is recorded
    /// and the reader is told through [`crate::term::KEY_RESIZE`].
    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        self.conn.size.set(row_height, col_width);
        let _ = session.channel_success(channel);
        Ok(())
    }

    /// `shell_request` (`net_server.c:255-273`), which C answered by `exec_pty("-l", NULL)` —
    /// nothing spawned, the request simply granted.
    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        let _ = session.channel_success(channel);
        Ok(())
    }

    /// `exec_request` (`net_server.c:236-253`) and the `subsystem_request` arm (`net_server.c:275-286`)
    /// that fed `/usr/lib/sftp-server` (`net_server.c:127`) into it, which this port does not.
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        tracing::error!("Forbid exec /bin/sh -c {})", String::from_utf8_lossy(data));
        let _ = session.channel_success(channel);
        Ok(())
    }

    /// `subsystem_request` (`net_server.c:275-288`).
    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        tracing::error!("subsystem_request(subsystem={name})");
        if name != "sftp" {
            let _ = session.channel_failure(channel);
        }
        Ok(())
    }

    /// The channel's bytes. C registered no data callback — `channel_cb` (`net_server.c:344-352`)
    /// covers the pty requests, the shell and the exec — and the child pulled the bytes itself with
    /// `ssh_channel_read_nonblocking(…, 0)` inside its key loop (`io.c:1281-1290`), into what
    /// `bbs_main()` then read as stdin. russh delivers them here, and they go to the input queue.
    async fn data(
        &mut self,
        _channel: ChannelId,
        data: &[u8],
        _session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        self.conn.send_input(data).await;
        Ok(())
    }

    /// The half-close in C's read loop: `ssh_channel_read_nonblocking()` returning `0` made the
    /// child break out of the poll loop and finish `bbs_main()` on a closed input.
    async fn channel_eof(
        &mut self,
        _channel: ChannelId,
        _session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        self.conn.hang_up().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        self.conn.hang_up().await;
        self.chan = None;
        let _ = session.close(channel);
        Ok(())
    }
}

/// `ssh_channel_read_nonblocking`/`ssh_channel_write` in one loop: channel → pipe and
/// pipe → channel, ending when either side is gone.
async fn pump(
    mut net: Pipe,
    mut input_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    handle: server::Handle,
    chan: ChannelId,
) {
    let mut buf = vec![0u8; PUMP_BUF_LEN];
    // Once the sender is gone the receive branch would be ready forever, so it is switched off
    // the first time it reports `None` — the pipe's hang-up then ends the session for us.
    let mut input_open = true;

    loop {
        tokio::select! {
            biased;

            written = net.read(&mut buf) => match written {
                // The terminal is gone, so the session has run to its end.
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if handle.data(chan, buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            },
            keystroke = input_rx.recv(), if input_open => {
                match keystroke {
                    Some(data) => net.push(&data),
                    None => {
                        input_open = false;
                        net.hang_up();
                    }
                }
            }
        }
    }

    // C's child called `ssh_channel_close(SSH_channel)` on the same paths.
    let _ = handle.eof(chan).await;
    let _ = handle.close(chan).await;
}

/// A terminal whose writes all fail, for messages the original had no channel to show.
fn mute_terminal() -> Terminal {
    let (terminal, client) = Pipe::new();
    drop(client);
    Terminal::new(ByteIo::Pipe(terminal))
}

/// One accepted SSH connection, from [`crate::net`]'s accept loop.
///
/// The slot in [`crate::net::Gateway`] is released when this function returns, which is after
/// `bbs_main` has deleted the `user_online` row — the counting difference a forked child did not
/// have, since its exit was the parent's `waitpid`.
pub(crate) async fn serve(admitted: Admitted, stream: TcpStream, config: Arc<server::Config>) {
    let addr: SocketAddr = admitted.addr;
    let conn = Connection::new(&admitted);
    let started = std::time::Instant::now();
    let exiting = admitted.gateway.state.exit_watch().clone();

    if config.nodelay && stream.set_nodelay(true).is_err() {
        // libssh set the same option on the same socket and only logged the failure.
        tracing::error!("set_nodelay() failed");
    }

    let handler = SshHandler::new(Arc::clone(&conn));
    let running = match russh::server::run_stream(config, stream, handler).await {
        Ok(running) => running,
        Err(err) => {
            // `ssh_handle_key_exchange() error: %s` in the child, followed by its `cleanup:`.
            tracing::error!("ssh_handle_key_exchange() error: {err}");
            conn.hang_up().await;
            return;
        }
    };

    // The future ends with russh's own loop for this connection: the client disconnected, a
    // protocol error happened, or the channel closed.
    match running.await {
        // russh reads each packet with `read_exact()`, so a peer that vanishes between the length
        // and the body — the usual way a terminal window is closed instead of logging out — ends
        // the loop with `UnexpectedEof` rather than a protocol complaint. C's libssh loop simply
        // returned from the same abrupt disconnect, so this is an ordinary ending, not a fault.
        Err(russh::Error::IO(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            tracing::debug!("SSH connection from {addr} ended: {err}");
        }
        Err(err) => {
            // russh folds C's two `ssh_event_dopoll()` shards into its own loop, and the reference
            // made both of them troubleshooting lines rather than faults (`net_server.c:443`
            // during authentication, `465-478` once the channel exists): a client that vanishes
            // mid-exchange leaves libssh having closed the socket itself.
            tracing::debug!("ssh_event_dopoll() error: {err}");
        }
        Ok(()) => {}
    }

    conn.hang_up().await;
    let task = conn.session_task.lock().await.take();
    match task {
        Some(task) => {
            // A session task that panicked has already lost its half of the pipe, so the pump is
            // done too; waiting is what gives the online row a chance to go.
            let _ = task.await;
        }
        None => {
            // The shard loops in C also end on their deadline and on `SYS_server_exit`, not only
            // when a channel arrives, and a session with no channel "has nothing for the BBS
            // process to talk over" — so the reference prints which of the two it gave up on
            // (`SSH channel never opened (%d ms, exit=%d)`, `net_server.c:454-459`). No session
            // task means no channel ever opened here either.
            tracing::debug!(
                "SSH channel never opened ({} ms, exit={})",
                started.elapsed().as_millis(),
                exiting.is_exiting() as i32,
            );
            // `check_user`/`load_guest_info` already wrote this session's `user_online` row during
            // authentication. If the client never opened a channel there is no `bbs_main` to run
            // the cleanup at its end, so the row would otherwise stay in the table forever.
            if let Some(mut session) = conn.session.lock().await.take() {
                session.cleanup().await;
            }
        }
    }
    drop(admitted);
    tracing::debug!("SSH connection from {addr} closed");
}
