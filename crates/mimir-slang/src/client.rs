//! Async client for the slang sidecar.
//!
//! Two layers, intentionally separable so the framing layer can be tested
//! without spawning a process:
//!
//! * [`Connection<R, W>`] — does NDJSON framing over any
//!   `(AsyncBufRead, AsyncWrite)` pair. Tests use [`tokio::io::duplex`] to
//!   exercise this in-process.
//! * [`Client`] — owns the [`tokio::process::Child`] for the sidecar binary
//!   and a [`Connection`] over its stdio. This is what `mimir-server` will
//!   actually hold onto.
//!
//! ## Concurrency
//!
//! The wire protocol allows out-of-order responses (each reply echoes the
//! request `id`), but the current implementation is **single-flight**: the
//! [`Connection`] holds `&mut self` across each `request → wait for
//! response` cycle, so callers serialise on the wrapping `Mutex` inside
//! [`Client`]. If we later need pipelining, the wire format already supports
//! it — only the client-side dispatcher needs replacing.
//!
//! To avoid blocking interactive editor requests behind a slow background
//! elaborate, **interactive methods** (`definition`, `complete`, etc.) use
//! `Mutex::try_lock` and return [`ClientError::Busy`] immediately when the
//! connection is occupied. The server falls through to its tree-sitter
//! fallback in that case. [`Client::compile`] uses the full `lock().await`
//! because it runs on a background task where waiting is acceptable.
//!
//! ## Failure model
//!
//! * Process won't spawn → [`ClientError::Spawn`].
//! * Sidecar's stdio closes mid-conversation → [`ConnectionError::Closed`].
//! * Sidecar replies with an `error` field → [`ConnectionError::Sidecar`].
//! * Sidecar replies but the JSON doesn't decode → [`ConnectionError::Decode`].
//!
//! * Sidecar doesn't answer within the request deadline →
//!   [`ConnectionError::Timeout`].
//!
//! None of these is recoverable *within* the failing request. A crash or a
//! timeout additionally kills that sidecar process, and [`Client`] spawns a
//! replacement before the next request on the same connection — so the
//! server sees one failed request, not a permanently dead slang backend.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, instrument, trace, warn};

/// Hard deadline for one `compile` round-trip. Generous because a real
/// project elaborate can legitimately take tens of seconds — the point is
/// to bound a *hung* sidecar (which used to block the elaborate task
/// forever), not to police slow-but-progressing compiles.
const COMPILE_TIMEOUT: Duration = Duration::from_secs(300);

/// Deadline for one `expandMacro` round-trip. A *cold* expand (first request
/// after an edit) preprocesses the whole compilation unit — a second or two
/// on a UVM-sized project, potentially more on a huge one — while every
/// repeat against the warm cache is a position lookup (sub-millisecond).
/// The ceiling exists to bound a *hung* sidecar, not a slow-but-progressing
/// preprocess: timing out a legitimate cold expand is worse than waiting,
/// because the timeout also clears `last_hash` and forces the next request
/// to resend full file payloads. Interactive callers stay responsive
/// regardless — the hover footer uses a try-lock plus a stale-result cache,
/// and the explicit command was invoked by a user who asked for the answer.
const EXPAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Deadline for the polite `shutdown` request and the subsequent child
/// wait. Past it we stop being polite and kill the process instead of
/// hanging the server's own shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

use crate::protocol::{
    methods, CompileResult, ElaborateParams, ExpandMacroParams, ExpandMacroResult, Request,
    Response, ResponseError, EXPAND_CACHE_STALE_CODE,
};

// --------------------------------------------------------------------------
// Errors
// --------------------------------------------------------------------------

/// Anything that can go wrong on a single request/response exchange over a
/// [`Connection`]. These are framing- or protocol-level — process lifecycle
/// failures live on [`ClientError`].
#[derive(Debug, Error)]
pub enum ConnectionError {
    /// Underlying reader/writer returned an I/O error. Most often "broken
    /// pipe" because the sidecar exited.
    #[error("I/O error talking to sidecar: {0}")]
    Io(#[from] std::io::Error),

    /// The sidecar closed its stdout cleanly without sending the response
    /// we were waiting for.
    #[error("sidecar closed its stdout before responding")]
    Closed,

    /// Got bytes back, but they didn't decode as a [`Response`] (or the
    /// `result` payload didn't decode as the expected type).
    #[error("could not decode sidecar response: {0}")]
    Decode(#[from] serde_json::Error),

    /// Sidecar processed our request and returned an `error` payload.
    #[error("sidecar returned error {}: {}", .0.code, .0.message)]
    Sidecar(ResponseError),

    /// Sidecar's response had an `id` strictly greater than the request we
    /// just sent. This is a genuine protocol violation — the sidecar skipped
    /// ahead in the id space, which should never happen with a single-flight
    /// sequenced sender.
    ///
    /// Note: responses with `id < expected` are *stale* (from a previously
    /// cancelled task) and are silently drained by [`Connection::request`],
    /// so they never surface as this error.
    #[error("response id mismatch: expected {expected}, got {got}")]
    IdMismatch {
        /// The id we put on the outgoing request.
        expected: u64,
        /// The id the sidecar echoed.
        got: u64,
    },

    /// The sidecar did not respond within the request's deadline
    /// (`COMPILE_TIMEOUT` / `EXPAND_TIMEOUT` / `SHUTDOWN_TIMEOUT`).
    /// Produced by [`Connection::request_with_deadline`]. The request bytes
    /// are already out, so a late response (or a partial line from the
    /// cancelled read) may still arrive — the next caller's
    /// resync-and-drain step in [`Connection::request`] disposes of it, so
    /// the connection stays usable.
    #[error("sidecar request timed out after {secs}s")]
    Timeout {
        /// Wall-clock seconds we waited before giving up.
        secs: u64,
    },

    /// Response had neither `result` nor `error`. Wire-protocol violation.
    #[error("response had neither `result` nor `error` (id={id})")]
    EmptyResponse {
        /// The id the bad response carried.
        id: u64,
    },
}

/// Anything that can go wrong constructing or running a [`Client`].
///
/// `Spawn` and `Connection` are kept separate because the recovery is
/// different — a spawn failure is usually misconfiguration (wrong path),
/// a connection failure is usually a sidecar crash.
#[derive(Debug, Error)]
pub enum ClientError {
    /// `tokio::process::Command::spawn` failed. Almost always "no such
    /// file or directory" — the configured sidecar path doesn't exist.
    #[error("could not spawn sidecar `{program}`: {source}")]
    Spawn {
        /// The path we tried to launch.
        program: String,
        /// The OS-level error.
        #[source]
        source: std::io::Error,
    },

    /// The child spawned but didn't expose the stdio handles we asked for.
    /// This shouldn't happen given we set [`Stdio::piped`] on all three —
    /// modelled as an error so we never silently `unwrap` and crash the
    /// LSP server.
    #[error("sidecar child is missing the {which} handle")]
    MissingStdio {
        /// Which of `stdin` / `stdout` / `stderr` was missing.
        which: &'static str,
    },

    /// A request through the underlying [`Connection`] failed.
    #[error(transparent)]
    Connection(#[from] ConnectionError),

    /// The sidecar connection is occupied by another in-flight request
    /// (typically a background elaborate). The caller should skip the slang
    /// path and fall through to its tree-sitter fallback immediately rather
    /// than queuing behind a potentially slow elaborate round-trip.
    #[error("sidecar connection is busy with another in-flight request")]
    Busy,

    /// No sidecar client exists to send the request to. Produced by
    /// embedders that hold an *optional* client (the server keeps
    /// `Option<Arc<Client>>` behind a lock) when a request races a
    /// configuration change that removed the sidecar — a recoverable
    /// "feature unavailable right now", never a panic.
    #[error("no slang sidecar is configured")]
    NotConfigured,
}

// --------------------------------------------------------------------------
// Connection — framing over any AsyncBufRead + AsyncWrite
// --------------------------------------------------------------------------

/// NDJSON framing over a generic reader/writer pair.
///
/// The reader must already be buffered (we use `read_line`), which is why
/// [`Client::spawn`] wraps the child's stdout in a [`BufReader`] before
/// constructing the [`Connection`].
pub struct Connection<R, W>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    reader: R,
    writer: W,
    /// Monotonically incremented per request. `u64` is plenty — at one
    /// request per microsecond it'd take 580,000 years to wrap.
    next_id: u64,
    /// Reusable line buffer. Kept as `Vec<u8>` + [`AsyncBufReadExt::read_until`]
    /// rather than `String` + `read_line` deliberately: `read_until` appends
    /// through this `&mut` borrow, so a read cancelled by a deadline leaves
    /// the partial line *here*, where the resync step at the top of
    /// [`Self::request`] can complete and discard it. `read_line` moves the
    /// buffer into its future and loses the partial bytes on cancellation,
    /// which would corrupt the framing undetectably.
    line_buf: Vec<u8>,
    /// The encoded request line currently (or most recently) being written,
    /// and how much of it has reached the writer. Kept on the connection
    /// rather than in the `request` future for the same reason as
    /// `line_buf`: a request cancelled *mid-write* (deadline, debounce
    /// abort) must leave enough state behind for the next caller to finish
    /// the line. Abandoning a half-written line would splice the next
    /// request onto it and hand the sidecar one unparseable line — to which
    /// it replies nothing, stalling the connection until a deadline fires.
    out_buf: Vec<u8>,
    /// Bytes of `out_buf` already accepted by the writer.
    out_pos: usize,
}

impl<R, W> Connection<R, W>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    /// Construct a connection over the given streams. Doesn't perform any
    /// I/O — the first request will.
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            next_id: 1,
            line_buf: Vec::new(),
            out_buf: Vec::new(),
            out_pos: 0,
        }
    }

    /// Test-only constructor that starts `next_id` at a given value.
    ///
    /// Used by tests that simulate a prior task having been cancelled after
    /// writing its request bytes (advancing `next_id`) but before reading
    /// the response, leaving stale bytes in the reader.
    #[cfg(test)]
    fn with_next_id(reader: R, writer: W, next_id: u64) -> Self {
        Self {
            reader,
            writer,
            next_id,
            line_buf: Vec::new(),
            out_buf: Vec::new(),
            out_pos: 0,
        }
    }

    /// Write whatever is left of `out_buf` and flush.
    ///
    /// Cancellation-safe: progress lives in `self.out_pos`, and each
    /// [`AsyncWriteExt::write`] either completes (and is recorded before the
    /// next `await`) or, if the future is dropped first, is guaranteed to
    /// have written nothing. Calling this again after a cancellation resumes
    /// exactly where the interrupted call stopped.
    async fn finish_pending_write(&mut self) -> std::io::Result<()> {
        while self.out_pos < self.out_buf.len() {
            let n = self.writer.write(&self.out_buf[self.out_pos..]).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "sidecar stdin accepted zero bytes",
                ));
            }
            self.out_pos += n;
        }
        self.writer.flush().await
    }

    /// Send a request and wait for its matching response.
    ///
    /// `params` is serialised to a `serde_json::Value` so we can build the
    /// outer envelope around it. The response's `result` is decoded into
    /// `Res` on success; an `error` field is surfaced as
    /// [`ConnectionError::Sidecar`].
    #[instrument(level = "debug", skip(self, params), fields(method))]
    pub async fn request<P, Res>(&mut self, method: &str, params: &P) -> Result<Res, ConnectionError>
    where
        P: Serialize,
        Res: DeserializeOwned,
    {
        // A previous request may have been cancelled (deadline elapsed, task
        // aborted) in the middle of `read_until`, leaving a *partial* line
        // in `line_buf` whose tail is still in the reader. Re-synchronise to
        // a line boundary before writing anything new: finish the partial
        // line and discard it. A line that is already complete is the
        // previous (processed or stale) response — discard without touching
        // the reader.
        //
        // Same story on the write side: a request cancelled while its bytes
        // were still going out left a partial line in the sidecar's stdin.
        // Complete it first so the sidecar only ever sees whole lines; the
        // response it eventually produces for that abandoned request carries
        // an older id and is drained by the stale-response loop below.
        if self.out_pos < self.out_buf.len() {
            debug!(
                remaining = self.out_buf.len() - self.out_pos,
                "completing a request line interrupted mid-write",
            );
            self.finish_pending_write().await?;
        }

        if !self.line_buf.is_empty() {
            if self.line_buf.last() != Some(&b'\n') {
                self.reader.read_until(b'\n', &mut self.line_buf).await?;
                debug!(
                    bytes = self.line_buf.len(),
                    "resynced framing after a cancelled read",
                );
            }
            self.line_buf.clear();
        }

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);

        let req = {
            mimir_core::time_scope!("slang.ipc.serialize");
            Request {
                id,
                method: method.to_string(),
                params: serde_json::to_value(params)?,
            }
        };

        // Encode + write + newline + flush. Doing the encode and append in
        // one allocation avoids a second syscall just for the `\n`.
        let line = {
            mimir_core::time_scope!("slang.ipc.encode_envelope");
            let mut l = serde_json::to_string(&req)?;
            l.push('\n');
            l
        };
        debug!(bytes = line.len(), "sending request");
        {
            mimir_core::time_scope!("slang.ipc.write_to_sidecar");
            // Stage the line on the connection before the first `await` so
            // a cancellation can't lose track of how much was sent.
            self.out_buf = line.into_bytes();
            self.out_pos = 0;
            self.finish_pending_write().await?;
        }

        // Read lines until we find the response for `id`.
        //
        // Responses with `resp.id < id` are *stale*: they were produced by
        // the sidecar for an earlier request whose Tokio task was aborted
        // after the request bytes were written but before the response was
        // read.  When a task is aborted at an `await` point the
        // `MutexGuard` on the `Connection` is dropped, so the next task
        // acquires the lock with `next_id` already advanced but the stale
        // bytes still sitting in the sidecar's stdout buffer.  We drain
        // them here rather than surfacing an `IdMismatch` error.
        // Outer timer captures the full read-and-match phase including any
        // stale responses we drain. Per-line decode + result decode are
        // sub-timers so we can attribute deserialise cost vs. raw wait.
        mimir_core::time_scope!("slang.ipc.read_and_match");
        loop {
            self.line_buf.clear();
            let n = {
                mimir_core::time_scope!("slang.ipc.read_line");
                self.reader.read_until(b'\n', &mut self.line_buf).await?
            };
            if n == 0 {
                return Err(ConnectionError::Closed);
            }
            debug!(bytes = n, "received response");

            let resp: Response = {
                mimir_core::time_scope!("slang.ipc.decode_envelope");
                serde_json::from_slice(&self.line_buf)?
            };
            if resp.id == id {
                return match (resp.result, resp.error) {
                    (Some(value), None) => {
                        mimir_core::time_scope!("slang.ipc.decode_result");
                        Ok(serde_json::from_value(value)?)
                    }
                    (None, Some(err)) => Err(ConnectionError::Sidecar(err)),
                    (None, None) | (Some(_), Some(_)) => {
                        Err(ConnectionError::EmptyResponse { id })
                    }
                };
            }
            if resp.id < id {
                // Stale response from a prior task that was cancelled mid-flight.
                trace!(stale_id = resp.id, expected = id, "discarding stale sidecar response");
                continue;
            }
            // resp.id > id — the sidecar jumped ahead. Genuine protocol error.
            return Err(ConnectionError::IdMismatch {
                expected: id,
                got: resp.id,
            });
        }
    }

    /// Like [`Self::request`], but gives up after `deadline` with
    /// [`ConnectionError::Timeout`].
    ///
    /// The timed-out request's bytes are already written, so the sidecar may
    /// still answer it later — the resync-and-drain logic at the top of
    /// [`Self::request`] disposes of that late response (and of any partial
    /// line the cancelled read left behind), so a single hung round-trip
    /// doesn't poison the connection.
    pub async fn request_with_deadline<P, Res>(
        &mut self,
        method: &str,
        params: &P,
        deadline: Duration,
    ) -> Result<Res, ConnectionError>
    where
        P: Serialize,
        Res: DeserializeOwned,
    {
        match tokio::time::timeout(deadline, self.request(method, params)).await {
            Ok(result) => result,
            Err(_elapsed) => {
                warn!(method, secs = deadline.as_secs(), "sidecar request hit its deadline");
                Err(ConnectionError::Timeout {
                    secs: deadline.as_secs(),
                })
            }
        }
    }

    /// Convenience wrapper for the [`methods::COMPILE`] method.
    pub async fn compile(
        &mut self,
        params: &ElaborateParams,
    ) -> Result<CompileResult, ConnectionError> {
        mimir_core::time_scope!("slang.compile.connection_total");
        self.request(methods::COMPILE, params).await
    }

    /// Convenience wrapper for the [`methods::EXPAND_MACRO`] method.
    pub async fn expand_macro(
        &mut self,
        params: &ExpandMacroParams,
    ) -> Result<ExpandMacroResult, ConnectionError> {
        mimir_core::time_scope!("slang.expand_macro.connection_total");
        self.request(methods::EXPAND_MACRO, params).await
    }
}

// --------------------------------------------------------------------------
// Client — owns the sidecar processes
// --------------------------------------------------------------------------

/// The concrete [`Connection`] type over one sidecar child's piped stdio.
type SidecarConnection = Connection<BufReader<ChildStdout>, ChildStdin>;

/// One running sidecar process: its framed connection, the child, and the
/// task draining its stderr — plus whether it is still usable.
///
/// A process that crashed (`Closed` / `Io`) or hung (`Timeout`) is marked
/// unhealthy and killed on the spot; [`Client`] replaces it with a fresh
/// spawn before the next request (see [`Client::ensure_healthy`]).
struct SidecarProcess {
    /// `"compile"` or `"expand"` — for logs.
    label: &'static str,
    conn: SidecarConnection,
    child: Child,
    /// Drains the child's stderr into `tracing`; aborted on drop.
    stderr_pump: JoinHandle<()>,
    /// `false` once a request failed in a way the process can't recover
    /// from. The next request respawns it.
    healthy: bool,
}

impl SidecarProcess {
    /// Launch `program args` with piped stdio and start its stderr drain.
    fn spawn(
        label: &'static str,
        program: &Path,
        args: &[std::ffi::OsString],
    ) -> Result<Self, ClientError> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Belt-and-braces: if a `Client` is dropped without a polite
            // shutdown (or a replaced process is dropped), kill the child
            // rather than leak it.
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|source| ClientError::Spawn {
            program: program.display().to_string(),
            source,
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or(ClientError::MissingStdio { which: "stdin" })?;
        let stdout = child
            .stdout
            .take()
            .ok_or(ClientError::MissingStdio { which: "stdout" })?;
        let stderr = child
            .stderr
            .take()
            .ok_or(ClientError::MissingStdio { which: "stderr" })?;

        let stderr_pump = tokio::spawn(drain_sidecar_stderr(stderr));
        debug!(label, pid = ?child.id(), "slang sidecar spawned");
        Ok(Self {
            label,
            conn: Connection::new(BufReader::new(stdout), stdin),
            child,
            stderr_pump,
            healthy: true,
        })
    }

    /// Inspect a request's outcome; on an error the process can't recover
    /// from, mark it unhealthy and kill it now (a hung sidecar would
    /// otherwise keep burning CPU on a request nobody is waiting for).
    fn note_result<T>(&mut self, result: &Result<T, ConnectionError>) {
        if let Err(e) = result {
            if e.needs_restart() {
                warn!(
                    label = self.label,
                    error = %e,
                    "slang sidecar is gone or hung; it will be restarted before the next request",
                );
                self.healthy = false;
                let _ = self.child.start_kill();
            }
        }
    }
}

impl Drop for SidecarProcess {
    fn drop(&mut self) {
        self.stderr_pump.abort();
    }
}

/// The expand sidecar's connection plus the input-hash of the file set it
/// last loaded successfully. Kept in one mutex so the hash can never drift
/// from what the connection actually sent (the negotiation in
/// [`expand_with_cache`] reads and writes both under one guard hold).
struct ExpandConnection {
    process: SidecarProcess,
    /// `Some(hash)` after a successful full-payload expand; `None` until
    /// then and after any failed request (forces the next request to carry
    /// file payloads again).
    last_hash: Option<String>,
}

/// The `input_hash` string sent with an `expandMacro` request: the shared
/// [`crate::input_hash::expand_inputs_hash`], hex-encoded for the wire.
fn expand_input_hash(params: &ExpandMacroParams) -> String {
    format!("{:016x}", crate::input_hash::expand_inputs_hash(params))
}

/// Run one `expandMacro` round-trip with input-hash cache negotiation.
///
/// When the sidecar already holds this file set (the hash matches the last
/// successful full send), only a *slim* request goes out — no file
/// payloads, which on a real UVM project removes megabytes of JSON per
/// hover. A sidecar whose cache turns out to be stale answers
/// [`EXPAND_CACHE_STALE_CODE`] and we retry once with the full payloads.
///
/// Free function generic over the stream pair (rather than a `Client`
/// method) so the negotiation is unit-testable against an in-memory duplex
/// pair. `last_hash` lives next to the connection inside
/// [`ExpandConnection`]; both are passed split so the borrow stays simple.
async fn expand_with_cache<R, W>(
    conn: &mut Connection<R, W>,
    last_hash: &mut Option<String>,
    params: &ExpandMacroParams,
) -> Result<ExpandMacroResult, ConnectionError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hash = expand_input_hash(params);

    if last_hash.as_deref() == Some(hash.as_str()) {
        // Slim request: everything except the file payloads.
        let slim = ExpandMacroParams {
            files: Vec::new(),
            include_dirs: params.include_dirs.clone(),
            defines: params.defines.clone(),
            extra_args: params.extra_args.clone(),
            single_unit: params.single_unit,
            timescale: params.timescale.clone(),
            target_path: params.target_path.clone(),
            position: params.position,
            input_hash: Some(hash.clone()),
        };
        match conn
            .request_with_deadline::<_, ExpandMacroResult>(
                methods::EXPAND_MACRO,
                &slim,
                EXPAND_TIMEOUT,
            )
            .await
        {
            Err(ConnectionError::Sidecar(e)) if e.code == EXPAND_CACHE_STALE_CODE => {
                debug!("expand cache stale on sidecar; resending file payloads");
            }
            Err(e) => {
                // Anything else is a real failure; force a full resend next
                // time in case the sidecar's state is now unknown.
                *last_hash = None;
                return Err(e);
            }
            Ok(r) => return Ok(r),
        }
    }

    // Full request: file payloads plus the hash the sidecar should cache
    // them under. Serialized via a borrowed wrapper so the (potentially
    // large) params are not cloned just to set `input_hash`.
    #[derive(serde::Serialize)]
    struct WithHash<'a> {
        #[serde(flatten)]
        params: &'a ExpandMacroParams,
        input_hash: &'a str,
    }
    let full = WithHash {
        params,
        input_hash: &hash,
    };
    let res = conn
        .request_with_deadline::<_, ExpandMacroResult>(methods::EXPAND_MACRO, &full, EXPAND_TIMEOUT)
        .await;
    *last_hash = if res.is_ok() { Some(hash) } else { None };
    res
}

/// Owns **two** running slang sidecar processes — one for heavy
/// `compile`/elaborate round-trips, one dedicated to on-demand `expandMacro` —
/// each with its own [`Connection`] over its stdio.
///
/// Why two: the wire protocol is single-flight, so a [`Connection`] serialises
/// all its callers behind one in-flight request. A real-project elaborate can
/// hold the compile connection for many seconds (or hang outright), and macro
/// expansion is interactive — a hover footer or the explicit "Expand Macro"
/// command must not queue behind it. Giving expansion its own process and
/// connection decouples the two completely. The expand sidecar only ever runs
/// the preprocessor (never builds the elaborated design), so its steady-state
/// memory stays small.
///
/// Self-healing: a sidecar that crashes or hits its request deadline is
/// killed and transparently respawned before the next request on its
/// connection, so one slang crash (or hang) costs one failed request rather
/// than every slang feature for the rest of the session.
///
/// Drop semantics: dropping the `Client` drops both [`Child`]ren, which sends
/// SIGKILL on Unix. For a graceful shutdown call [`Client::shutdown`] first,
/// which sends the protocol-level `shutdown` request to each and waits on both.
pub struct Client {
    /// The sidecar binary, kept so a dead process can be respawned.
    program: std::path::PathBuf,
    /// Its command-line arguments (identical for both processes).
    args: Vec<std::ffi::OsString>,
    /// Process + connection for `compile`/elaborate. Wrapped in a `Mutex`
    /// because [`Connection::request`] needs `&mut` access.
    compile: Mutex<SidecarProcess>,
    /// Dedicated process + connection for `expandMacro`, so an interactive
    /// expansion never queues behind — or stalls on — a long/stuck elaborate
    /// holding `compile`. Bundled with the input-hash of the file set last
    /// sent, so repeat expansions can skip the file payloads entirely (see
    /// [`expand_with_cache`]).
    expand_connection: Mutex<ExpandConnection>,
    /// How many times a dead sidecar has been replaced (both processes).
    restarts: std::sync::atomic::AtomicU64,
}

impl Client {
    /// Spawn the sidecar at `program` with the given arguments.
    ///
    /// All three of stdin/stdout/stderr are piped: stdin/stdout for the
    /// NDJSON channel, stderr for the sidecar's log output. Stderr is
    /// drained line-by-line on a background task and each line is
    /// re-emitted through `tracing` under the `mimir_slang_sidecar`
    /// target — both so the lines reach the same destination as the
    /// rest of the server's logs and so the OS pipe buffer never fills
    /// (an undrained pipe buffer eventually blocks `write` on the
    /// sidecar's end and stalls the elaborator).
    #[instrument(level = "debug", skip(args), fields(program = ?program.as_ref()))]
    pub async fn spawn<P, A, S>(program: P, args: A) -> Result<Self, ClientError>
    where
        P: AsRef<Path>,
        A: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let program = program.as_ref().to_path_buf();
        // Materialise the args so both sidecars (and any respawn) launch
        // with identical command lines.
        let args: Vec<std::ffi::OsString> =
            args.into_iter().map(|s| s.as_ref().to_os_string()).collect();

        let compile = SidecarProcess::spawn("compile", &program, &args)?;
        let expand = SidecarProcess::spawn("expand", &program, &args)?;
        debug!("slang sidecars spawned (compile + expand)");
        Ok(Self {
            program,
            args,
            compile: Mutex::new(compile),
            expand_connection: Mutex::new(ExpandConnection {
                process: expand,
                last_hash: None,
            }),
            restarts: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Replace `process` with a fresh spawn if a previous request left it
    /// dead or hung. Returns `true` when a respawn happened (the caller then
    /// drops any per-process state, like the expand payload hash).
    ///
    /// Lazy by design: a deterministic crash (an input slang can't handle)
    /// costs one spawn per request, not a respawn loop.
    fn ensure_healthy(&self, process: &mut SidecarProcess) -> Result<bool, ClientError> {
        if process.healthy {
            return Ok(false);
        }
        let label = process.label;
        // Dropping the old process kills it (kill_on_drop) and aborts its
        // stderr pump.
        *process = SidecarProcess::spawn(label, &self.program, &self.args)?;
        let total = self.restarts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        warn!(label, restarts = total, "restarted the slang sidecar");
        Ok(true)
    }

    /// How many times a crashed or hung sidecar has been replaced since this
    /// client was spawned.
    #[must_use]
    pub fn restart_count(&self) -> u64 {
        self.restarts.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Run a `compile` request against the sidecar.
    ///
    /// Elaborates all project files and serialises the full symbol table as a
    /// [`CompileResult`] containing a `MimirAst` and a flat diagnostics list.
    ///
    /// Bounded by `COMPILE_TIMEOUT` so a hung sidecar surfaces as
    /// [`ConnectionError::Timeout`] instead of blocking the elaborate task
    /// forever. A crashed or timed-out sidecar is restarted before the next
    /// request.
    pub async fn compile(
        &self,
        params: &ElaborateParams,
    ) -> Result<CompileResult, ClientError> {
        mimir_core::time_scope!("slang.compile.client_total");
        let mut process = {
            mimir_core::time_scope!("slang.compile.client_lock_wait");
            self.compile.lock().await
        };
        self.ensure_healthy(&mut process)?;
        mimir_core::time_scope!("slang.compile.connection_total");
        let result = process
            .conn
            .request_with_deadline(methods::COMPILE, params, COMPILE_TIMEOUT)
            .await;
        process.note_result(&result);
        Ok(result?)
    }

    /// Run an `expandMacro` request against the **dedicated expand sidecar**,
    /// blocking on its connection mutex.
    ///
    /// Because expansion has its own process and connection
    /// (`Self::expand_connection`), this no longer serialises behind a
    /// `compile` on the main connection — a long or stuck elaborate can't stall
    /// it. It only waits behind another in-flight expansion (sub-second), so
    /// the explicit "Expand Macro" command can safely block on it. Used by the
    /// command; the hover footer uses [`Client::try_expand_macro`].
    pub async fn expand_macro(
        &self,
        params: &ExpandMacroParams,
    ) -> Result<ExpandMacroResult, ClientError> {
        mimir_core::time_scope!("slang.expand_macro.client_total");
        let mut guard = {
            mimir_core::time_scope!("slang.expand_macro.client_lock_wait");
            self.expand_connection.lock().await
        };
        self.expand_on(&mut guard, params).await
    }

    /// Non-blocking variant of [`Client::expand_macro`].
    ///
    /// If the dedicated expand connection is momentarily held by another
    /// expansion, returns [`ClientError::Busy`] immediately instead of queuing.
    /// This is what the hover macro-expansion *footer* uses: a hover is
    /// high-frequency and latency-sensitive, so it must never block. When busy,
    /// the caller omits the footer (the cursor's macro still has its `define`
    /// shown by the base hover) and the next idle hover fills it in. With the
    /// dedicated connection this rarely happens — it's no longer contended by
    /// elaborate — but staying non-blocking keeps hovers cheap.
    pub async fn try_expand_macro(
        &self,
        params: &ExpandMacroParams,
    ) -> Result<ExpandMacroResult, ClientError> {
        mimir_core::time_scope!("slang.expand_macro.client_total");
        let Ok(mut guard) = self.expand_connection.try_lock() else {
            return Err(ClientError::Busy);
        };
        self.expand_on(&mut guard, params).await
    }

    /// Shared body of the two expand entry points, run under the expand
    /// connection's lock.
    async fn expand_on(
        &self,
        state: &mut ExpandConnection,
        params: &ExpandMacroParams,
    ) -> Result<ExpandMacroResult, ClientError> {
        if self.ensure_healthy(&mut state.process)? {
            // A fresh process has none of the old one's cached buffers.
            state.last_hash = None;
        }
        let result = expand_with_cache(&mut state.process.conn, &mut state.last_hash, params).await;
        state.process.note_result(&result);
        Ok(result?)
    }

    /// Send the `shutdown` request to **both** sidecars, then wait for each
    /// child to exit.
    ///
    /// We swallow a "sidecar already gone" error from the request itself
    /// (the sidecar might exit before flushing a response) but propagate
    /// other failures. Caller takes ownership so the type system enforces
    /// "you can't use this client after shutdown."
    ///
    /// Every phase is bounded by `SHUTDOWN_TIMEOUT`: a sidecar that
    /// ignores the polite request is killed rather than allowed to hang the
    /// server's own shutdown.
    pub async fn shutdown(self) -> Result<(), ClientError> {
        let mut compile = self.compile.lock().await;
        let mut expand = self.expand_connection.lock().await;
        Self::send_shutdown(&mut compile.conn).await;
        Self::send_shutdown(&mut expand.process.conn).await;

        Self::wait_or_kill(&mut compile.child, "compile").await?;
        Self::wait_or_kill(&mut expand.process.child, "expand").await?;
        Ok(())
    }

    /// Best-effort `shutdown` request on one connection, bounded by
    /// `SHUTDOWN_TIMEOUT`.
    async fn send_shutdown(conn: &mut SidecarConnection) {
        let res: Result<serde_json::Value, _> = conn
            .request_with_deadline(methods::SHUTDOWN, &serde_json::Value::Null, SHUTDOWN_TIMEOUT)
            .await;
        if let Err(e) = res {
            // Closed / Io after a shutdown request just means the sidecar
            // exited before (or while) replying — the expected outcome.
            match e {
                ConnectionError::Closed | ConnectionError::Io(_) => {
                    debug!(error = %e, "sidecar closed during shutdown (expected)");
                }
                other => warn!(error = %other, "unexpected error during shutdown"),
            }
        }
    }

    /// Wait for `child` to exit, killing it if it outlives
    /// `SHUTDOWN_TIMEOUT`.
    async fn wait_or_kill(child: &mut Child, label: &str) -> Result<(), ClientError> {
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
            Ok(status) => {
                debug!(status = ?status?, label, "sidecar exited");
            }
            Err(_elapsed) => {
                warn!(label, "sidecar ignored shutdown request; killing it");
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
        Ok(())
    }
}

impl ConnectionError {
    /// True if this error means the sidecar's stdio is gone — useful for
    /// the server to decide whether to respawn.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self, ConnectionError::Closed | ConnectionError::Io(_))
    }

    /// `true` when the process behind the connection must be replaced:
    /// it is gone ([`Self::is_terminal`]) or it blew its deadline — a hung
    /// sidecar would make every later request queue behind the stuck one.
    #[must_use]
    pub fn needs_restart(&self) -> bool {
        self.is_terminal() || matches!(self, ConnectionError::Timeout { .. })
    }
}

// std::io::Error doesn't implement From for ClientError directly because
// we want callers to use `?` on `Connection` errors. The blanket From
// above (via `#[from]`) covers ConnectionError, which already wraps Io.
impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        ClientError::Connection(ConnectionError::Io(e))
    }
}

// --------------------------------------------------------------------------
// Stderr drain
// --------------------------------------------------------------------------

/// Background task: read the sidecar's stderr line-by-line and re-emit
/// each line through `tracing`.
///
/// Level is picked from the line contents so users can filter normally:
///   * `panic`, `error:`, `parse error`           → `error!`
///   * `warn`                                     → `warn!`
///   * everything else (incl. `timing`, `scope=`) → `info!`
///
/// All lines use the `mimir_slang_sidecar` target so callers can scope
/// log filters at it specifically:
///
/// ```text
/// RUST_LOG=mimir=info,mimir_slang_sidecar=info
/// ```
///
/// Two invariants this preserves:
///
/// 1. **No pipe stalls.** Without this drain, the OS pipe buffer for
///    the sidecar's stderr (typically 64 KiB on Linux) fills under
///    `MIMIR_SLANG_TIMING=1` or `MIMIR_DEBUG_TIMING=1`, eventually
///    blocking the sidecar's `write` and stalling elaborate.
///
/// 2. **Timing output is visible.** Before this drain, the sidecar's
///    `[mimir-slang-sidecar] timing build=... visit=...` summary was
///    written but never observed because nothing read the pipe and the
///    pipe closed when the child exited.
async fn drain_sidecar_stderr(stderr: tokio::process::ChildStderr) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => {
                debug!("sidecar stderr closed");
                return;
            }
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\n', '\r']);
                if trimmed.is_empty() {
                    continue;
                }
                let lower = trimmed.to_ascii_lowercase();
                if lower.contains("panic")
                    || lower.contains("error:")
                    || lower.contains("parse error")
                {
                    error!(target: "mimir_slang_sidecar", "{}", trimmed);
                } else if lower.contains("warn") {
                    warn!(target: "mimir_slang_sidecar", "{}", trimmed);
                } else {
                    info!(target: "mimir_slang_sidecar", "{}", trimmed);
                }
            }
            Err(e) => {
                warn!(error = %e, "sidecar stderr read failed; ending drain");
                return;
            }
        }
    }
}

// --------------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::SourceFile;
    use pretty_assertions::assert_eq;
    use tokio::io::{duplex, AsyncWriteExt, BufReader};

    /// A `Connection` plumbed against an in-memory `duplex` pair acts as
    /// the test harness: one end stands in for "the sidecar", the other
    /// is the real client.
    ///
    /// Each test spawns a tokio task that role-plays the sidecar:
    /// reads exactly one request line, sends back the canned response.
    fn pair() -> ((BufReader<tokio::io::DuplexStream>, tokio::io::DuplexStream),
                  (BufReader<tokio::io::DuplexStream>, tokio::io::DuplexStream)) {
        // Two duplexes: one for client→sidecar, one for sidecar→client.
        // Each duplex gives us a (read, write) pair; we pair them so the
        // client writes go into what the sidecar reads, and vice versa.
        let (client_to_sidecar_w, client_to_sidecar_r) = duplex(64 * 1024);
        let (sidecar_to_client_w, sidecar_to_client_r) = duplex(64 * 1024);
        (
            // Client side: reads from sidecar, writes to sidecar.
            (BufReader::new(sidecar_to_client_r), client_to_sidecar_w),
            // Sidecar side: reads from client, writes to client.
            (BufReader::new(client_to_sidecar_r), sidecar_to_client_w),
        )
    }

    /// Round-trip: client sends `compile`, fake sidecar echoes back a
    /// canned `CompileResult` with one diagnostic, client decodes it.
    #[tokio::test]
    async fn compile_request_response_roundtrip() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            let mut line = String::new();
            s_r.read_line(&mut line).await.unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(req.method, methods::COMPILE);

            let resp = Response {
                id: req.id,
                result: Some(serde_json::json!({
                    "ast": {"files": []},
                    "diagnostics": [{
                        "path": "a.sv",
                        "range": {"start": {"line": 0, "character": 0},
                                  "end":   {"line": 0, "character": 4}},
                        "severity": "error",
                        "code": "ExpectedSemicolon",
                        "message": "expected ;"
                    }]
                })),
                error: None,
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            s_w.write_all(out.as_bytes()).await.unwrap();
        });

        let mut conn = Connection::new(c_r, c_w);
        let params = ElaborateParams {
            files: vec![SourceFile {
                path: "a.sv".into(),
                text: "module m endmodule".into(),
                is_compilation_unit: true,
            }],
            include_dirs: vec![],
            defines: vec![],
            top: None,
            extra_args: vec![],
            single_unit: false,
            timescale: None,
        };
        let result = conn.compile(&params).await.expect("compile ok");
        sidecar.await.unwrap();

        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code, "ExpectedSemicolon");
    }

    /// Sidecar returns a wire-level error → client surfaces it as
    /// `ConnectionError::Sidecar`.
    #[tokio::test]
    async fn sidecar_error_response_surfaces_as_error() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            let mut line = String::new();
            s_r.read_line(&mut line).await.unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            let resp = Response {
                id: req.id,
                result: None,
                error: Some(ResponseError {
                    code: -32602,
                    message: "no files provided".into(),
                }),
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            s_w.write_all(out.as_bytes()).await.unwrap();
        });

        let mut conn = Connection::new(c_r, c_w);
        let params = ElaborateParams {
            files: vec![],
            include_dirs: vec![],
            defines: vec![],
            top: None,
            extra_args: vec![],
            single_unit: false,
            timescale: None,
        };
        let err = conn.compile(&params).await.unwrap_err();
        sidecar.await.unwrap();

        match err {
            ConnectionError::Sidecar(e) => {
                assert_eq!(e.code, -32602);
                assert!(e.message.contains("no files"));
            }
            other => panic!("expected Sidecar error, got {other:?}"),
        }
    }

    /// Sidecar drops the connection (closes its write end) without
    /// responding → client surfaces `Closed`, and `is_terminal` agrees.
    #[tokio::test]
    async fn closed_pipe_surfaces_as_closed() {
        let ((c_r, c_w), (mut s_r, s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            let mut line = String::new();
            s_r.read_line(&mut line).await.unwrap();
            // Close the write half by dropping it before responding.
            drop(s_w);
        });

        let mut conn = Connection::new(c_r, c_w);
        let params = ElaborateParams {
            files: vec![],
            include_dirs: vec![],
            defines: vec![],
            top: None,
            extra_args: vec![],
            single_unit: false,
            timescale: None,
        };
        let err = conn.compile(&params).await.unwrap_err();
        sidecar.await.unwrap();

        assert!(matches!(err, ConnectionError::Closed));
        assert!(err.is_terminal());
    }

    /// Sidecar returns a response with an id *ahead* of what we sent
    /// (id > expected) — genuine protocol violation → `IdMismatch`.
    #[tokio::test]
    async fn id_ahead_surfaces_as_id_mismatch() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            let mut line = String::new();
            s_r.read_line(&mut line).await.unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            let resp = Response {
                id: req.id.wrapping_add(999), // jump ahead → protocol error
                result: Some(serde_json::json!({"ast": {"files": []}, "diagnostics": []})),
                error: None,
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            s_w.write_all(out.as_bytes()).await.unwrap();
        });

        let mut conn = Connection::new(c_r, c_w);
        let err = conn
            .compile(&ElaborateParams {
                files: vec![],
                include_dirs: vec![],
                defines: vec![],
                top: None,
                extra_args: vec![],
                single_unit: false,
                timescale: None,
            })
            .await
            .unwrap_err();
        sidecar.await.unwrap();

        assert!(matches!(err, ConnectionError::IdMismatch { .. }));
    }

    /// When a previous task was aborted after sending its request, the
    /// sidecar still writes back a stale response. The next `request` call
    /// should drain the stale response and return the fresh one.
    ///
    /// This reproduces the "response id mismatch: expected 2, got 1" error
    /// that appeared when `did_change` cancelled a pending elaborate that
    /// had already been sent to the sidecar.
    #[tokio::test]
    async fn stale_response_drained_transparently() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        // The "sidecar" reads one request (id=2) and first sends back a
        // stale id=1 response (simulating the buffered response from a prior
        // cancelled task), then the fresh id=2 response.
        let sidecar = tokio::spawn(async move {
            let mut line = String::new();
            s_r.read_line(&mut line).await.unwrap();

            // Stale response for the prior cancelled request.
            let stale = Response {
                id: 1,
                result: Some(serde_json::json!({"ast": {"files": []}, "diagnostics": []})),
                error: None,
            };
            let mut out = serde_json::to_string(&stale).unwrap();
            out.push('\n');
            s_w.write_all(out.as_bytes()).await.unwrap();
            s_w.flush().await.unwrap();

            // Fresh response for the current request.
            let fresh = Response {
                id: 2,
                result: Some(serde_json::json!({"ast": {"files": []}, "diagnostics": []})),
                error: None,
            };
            let mut out = serde_json::to_string(&fresh).unwrap();
            out.push('\n');
            s_w.write_all(out.as_bytes()).await.unwrap();
        });

        // Start at next_id=2, simulating a prior request (id=1) that was
        // written but never read (Tokio task aborted before read_line).
        let mut conn = Connection::with_next_id(c_r, c_w, 2);
        let result = conn
            .compile(&ElaborateParams {
                files: vec![],
                include_dirs: vec![],
                defines: vec![],
                top: None,
                extra_args: vec![],
                single_unit: false,
                timescale: None,
            })
            .await;
        sidecar.await.unwrap();

        // Stale id=1 is drained; id=2 matches → success.
        assert!(result.is_ok(), "expected ok, got {result:?}");
    }

    /// Two sequential requests get sequential ids and both round-trip.
    #[tokio::test]
    async fn id_increments_across_requests() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            for _ in 0..2 {
                let mut line = String::new();
                s_r.read_line(&mut line).await.unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let resp = Response {
                    id: req.id,
                    result: Some(serde_json::json!({"ast": {"files": []}, "diagnostics": []})),
                    error: None,
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                s_w.write_all(out.as_bytes()).await.unwrap();
            }
        });

        let mut conn = Connection::new(c_r, c_w);
        let p = ElaborateParams {
            files: vec![],
            include_dirs: vec![],
            defines: vec![],
            top: None,
            extra_args: vec![],
            single_unit: false,
            timescale: None,
        };
        let _ = conn.compile(&p).await.unwrap();
        let _ = conn.compile(&p).await.unwrap();
        sidecar.await.unwrap();
    }

    /// A sidecar that never answers makes `request_with_deadline` return
    /// `Timeout` instead of hanging forever — the bug this deadline exists
    /// to prevent.
    #[tokio::test]
    async fn silent_sidecar_surfaces_as_timeout() {
        let ((c_r, c_w), (mut s_r, _s_w)) = pair();

        // The "sidecar" reads the request and then goes silent (but keeps
        // its write end open, so the client sees neither data nor EOF).
        let sidecar = tokio::spawn(async move {
            let mut line = String::new();
            s_r.read_line(&mut line).await.unwrap();
            // Hold the write end open until the client has timed out.
            tokio::time::sleep(Duration::from_millis(500)).await;
        });

        let mut conn = Connection::new(c_r, c_w);
        let err = conn
            .request_with_deadline::<_, CompileResult>(
                methods::COMPILE,
                &serde_json::json!({"files": []}),
                Duration::from_millis(50),
            )
            .await
            .unwrap_err();
        sidecar.await.unwrap();

        assert!(matches!(err, ConnectionError::Timeout { .. }), "got {err:?}");
    }

    /// After a timed-out request — including one cancelled in the middle of
    /// reading a *partial* response line — the connection re-synchronises:
    /// the next request finishes and discards the leftover line, drains the
    /// stale response by id, and succeeds.
    #[tokio::test]
    async fn connection_resyncs_after_timed_out_request() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            // Request 1: send only *half* the response line, then stall past
            // the client's deadline so the cancelled read leaves a partial
            // line in the client's buffer — and only then send the rest, the
            // way a briefly-stalled (but alive) sidecar would.
            let mut line = String::new();
            s_r.read_line(&mut line).await.unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            let full = {
                let resp = Response {
                    id: req.id,
                    result: Some(serde_json::json!({"ast": {"files": []}, "diagnostics": []})),
                    error: None,
                };
                let mut s = serde_json::to_string(&resp).unwrap();
                s.push('\n');
                s
            };
            let (head, tail) = full.split_at(full.len() / 2);
            s_w.write_all(head.as_bytes()).await.unwrap();
            s_w.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            s_w.write_all(tail.as_bytes()).await.unwrap();
            s_w.flush().await.unwrap();

            // Request 2: answer it properly.
            let mut line2 = String::new();
            s_r.read_line(&mut line2).await.unwrap();
            let req2: Request = serde_json::from_str(&line2).unwrap();
            let resp2 = Response {
                id: req2.id,
                result: Some(serde_json::json!({"ast": {"files": []}, "diagnostics": []})),
                error: None,
            };
            let mut out = serde_json::to_string(&resp2).unwrap();
            out.push('\n');
            s_w.write_all(out.as_bytes()).await.unwrap();
        });

        let mut conn = Connection::new(c_r, c_w);
        let params = serde_json::json!({"files": []});

        let first = conn
            .request_with_deadline::<_, CompileResult>(
                methods::COMPILE,
                &params,
                Duration::from_millis(50),
            )
            .await;
        assert!(
            matches!(first, Err(ConnectionError::Timeout { .. })),
            "first request should time out, got {first:?}",
        );

        // Second request must succeed despite the partial + stale bytes.
        let second = conn
            .request_with_deadline::<_, CompileResult>(
                methods::COMPILE,
                &params,
                Duration::from_secs(5),
            )
            .await;
        sidecar.await.unwrap();
        assert!(second.is_ok(), "expected resync + success, got {second:?}");
    }

    /// Regression: a request cancelled *while its bytes were still being
    /// written* (debounce abort or deadline on a multi-megabyte `compile`)
    /// used to leave half a JSON line in the sidecar's stdin. The next
    /// request's line was appended straight onto it, the sidecar saw one
    /// unparseable line, answered nothing, and the client sat on the
    /// connection until the 300 s compile deadline.
    ///
    /// The connection must finish flushing an interrupted request before it
    /// sends the next one, so the sidecar only ever sees whole lines.
    #[tokio::test]
    async fn regression_request_cancelled_mid_write_does_not_corrupt_framing() {
        // A tiny client→sidecar pipe: the large first request can't fit, so
        // its write is still in flight when the deadline cancels it.
        let (client_to_sidecar_w, client_to_sidecar_r) = duplex(64);
        let (mut sidecar_to_client_w, sidecar_to_client_r) = duplex(64 * 1024);
        let mut conn = Connection::new(BufReader::new(sidecar_to_client_r), client_to_sidecar_w);

        let big = serde_json::json!({ "files": [], "padding": "x".repeat(16 * 1024) });
        let first = conn
            .request_with_deadline::<_, CompileResult>(
                methods::COMPILE,
                &big,
                Duration::from_millis(50),
            )
            .await;
        assert!(
            matches!(first, Err(ConnectionError::Timeout { .. })),
            "nobody is reading, so the first request must time out mid-write; got {first:?}",
        );

        // Only now does the "sidecar" start reading. It behaves like the
        // real one: a line that isn't valid JSON gets no reply at all.
        let sidecar = tokio::spawn(async move {
            let mut s_r = BufReader::new(client_to_sidecar_r);
            let mut bad_lines = 0usize;
            let mut seen_ids: Vec<u64> = Vec::new();
            loop {
                let mut line = String::new();
                if s_r.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let Ok(req) = serde_json::from_str::<Request>(&line) else {
                    bad_lines += 1;
                    continue;
                };
                seen_ids.push(req.id);
                let resp = Response {
                    id: req.id,
                    result: Some(serde_json::json!({"ast": {"files": []}, "diagnostics": []})),
                    error: None,
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                sidecar_to_client_w.write_all(out.as_bytes()).await.unwrap();
            }
            (bad_lines, seen_ids)
        });

        let small = serde_json::json!({ "files": [] });
        let second = conn
            .request_with_deadline::<_, CompileResult>(
                methods::COMPILE,
                &small,
                Duration::from_secs(5),
            )
            .await;
        assert!(
            second.is_ok(),
            "the request after a mid-write cancellation must still succeed, got {second:?}",
        );

        drop(conn); // closes the pipe so the fake sidecar's loop ends
        let (bad_lines, seen_ids) = sidecar.await.unwrap();
        assert_eq!(bad_lines, 0, "sidecar received a corrupted (spliced) request line");
        assert_eq!(seen_ids, vec![1, 2], "both requests must arrive whole and in order");
    }

    /// One canned `ExpandMacroParams` for the negotiation tests.
    fn expand_params() -> ExpandMacroParams {
        ExpandMacroParams {
            files: vec![SourceFile {
                path: "/proj/a.sv".into(),
                text: "`uvm_info(\"T\", \"hi\", UVM_LOW)".into(),
                is_compilation_unit: true,
            }],
            include_dirs: vec!["/uvm/src".into()],
            defines: vec![],
            extra_args: vec![],
            single_unit: true,
            timescale: None,
            target_path: "/proj/a.sv".into(),
            position: mimir_core::Position::new(0, 3),
            input_hash: None,
        }
    }

    fn found_expansion_json() -> serde_json::Value {
        serde_json::json!({
            "found": true,
            "expanded_text": "x",
            "macro_name": "uvm_info",
            "line_count": 1,
            "diagnostics": []
        })
    }

    /// First expand sends the file payloads + hash; a repeat with the same
    /// inputs sends a *slim* request (no files) carrying the same hash.
    #[tokio::test]
    async fn expand_negotiation_goes_slim_on_repeat() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            let mut seen: Vec<Request> = Vec::new();
            for _ in 0..2 {
                let mut line = String::new();
                s_r.read_line(&mut line).await.unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let resp = Response {
                    id: req.id,
                    result: Some(found_expansion_json()),
                    error: None,
                };
                seen.push(req);
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                s_w.write_all(out.as_bytes()).await.unwrap();
            }
            seen
        });

        let mut conn = Connection::new(c_r, c_w);
        let mut last_hash: Option<String> = None;
        let p = expand_params();
        expand_with_cache(&mut conn, &mut last_hash, &p).await.expect("first expand");
        expand_with_cache(&mut conn, &mut last_hash, &p).await.expect("second expand");
        let seen = sidecar.await.unwrap();

        // First request: full payloads + hash.
        let first = &seen[0].params;
        assert!(!first["files"].as_array().unwrap().is_empty(), "first request carries files");
        let hash1 = first["input_hash"].as_str().unwrap().to_owned();
        // Second request: slim — no files on the wire, same hash.
        let second = &seen[1].params;
        let slim_files = second.get("files").and_then(|f| f.as_array()).map(|a| a.len());
        assert_eq!(slim_files, Some(0), "repeat request must not carry file payloads");
        assert_eq!(second["input_hash"].as_str().unwrap(), hash1);
    }

    /// A slim request the sidecar can't serve (stale cache) is retried once
    /// with full payloads, transparently to the caller.
    #[tokio::test]
    async fn expand_negotiation_retries_full_on_stale_cache() {
        let ((c_r, c_w), (mut s_r, mut s_w)) = pair();

        let sidecar = tokio::spawn(async move {
            let mut seen: Vec<Request> = Vec::new();
            // Request 1 (full) → ok. Request 2 (slim) → stale-cache error.
            // Request 3 (full retry) → ok.
            for i in 0..3 {
                let mut line = String::new();
                s_r.read_line(&mut line).await.unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let resp = if i == 1 {
                    Response {
                        id: req.id,
                        result: None,
                        error: Some(ResponseError {
                            code: EXPAND_CACHE_STALE_CODE,
                            message: "expand cache stale".into(),
                        }),
                    }
                } else {
                    Response { id: req.id, result: Some(found_expansion_json()), error: None }
                };
                seen.push(req);
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                s_w.write_all(out.as_bytes()).await.unwrap();
            }
            seen
        });

        let mut conn = Connection::new(c_r, c_w);
        let mut last_hash: Option<String> = None;
        let p = expand_params();
        expand_with_cache(&mut conn, &mut last_hash, &p).await.expect("first expand");
        // The stale-cache retry must be invisible to the caller.
        expand_with_cache(&mut conn, &mut last_hash, &p)
            .await
            .expect("second expand (with retry)");
        let seen = sidecar.await.unwrap();

        assert_eq!(seen.len(), 3);
        assert_eq!(
            seen[1].params["files"].as_array().map(|a| a.len()),
            Some(0),
            "second wire request is slim",
        );
        assert!(!seen[2].params["files"].as_array().unwrap().is_empty(),
            "retry carries file payloads again");
    }

    /// Different inputs produce different hashes; identical inputs match.
    #[test]
    fn expand_input_hash_tracks_inputs() {
        let p = expand_params();
        let mut q = expand_params();
        assert_eq!(expand_input_hash(&p), expand_input_hash(&q));
        q.files[0].text.push_str("\n// edit");
        assert_ne!(expand_input_hash(&p), expand_input_hash(&q));
        // Cursor position must NOT affect the hash — that's per-request.
        let mut r = expand_params();
        r.position = mimir_core::Position::new(5, 1);
        assert_eq!(expand_input_hash(&p), expand_input_hash(&r));
    }

    /// Spawning a non-existent program surfaces as `ClientError::Spawn`,
    /// not a panic. This exercises the process-layer code without needing
    /// a real sidecar binary on disk.
    #[tokio::test]
    async fn spawn_missing_binary_returns_spawn_error() {
        let result = Client::spawn(
            "/this/path/definitely/does/not/exist/mimir-slang-fake",
            std::iter::empty::<&str>(),
        )
        .await;
        match result {
            Err(ClientError::Spawn { program, .. }) => {
                assert!(program.contains("does/not/exist"));
            }
            Ok(_) => panic!("expected spawn to fail"),
            Err(other) => panic!("expected Spawn error, got {other:?}"),
        }
    }

    /// Regression: the sidecar processes were spawned once. After a crash
    /// every later request failed immediately (and after a timeout queued
    /// behind the hung one), so all slang features stayed dead until the
    /// editor restarted the server. A dead sidecar must be replaced before
    /// the next request.
    #[cfg(unix)]
    #[tokio::test]
    async fn regression_crashed_sidecar_is_respawned() {
        // A stand-in sidecar: the first process to receive a request exits
        // without answering (a crash); every later one answers `compile`.
        const SCRIPT: &str = r#"
read -r line
if [ ! -e "$1" ]; then : > "$1"; exit 1; fi
while :; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{"id":%s,"result":{"ast":{"files":[]},"diagnostics":[]}}\n' "$id"
  read -r line || exit 0
done
"#;
        let dir = std::env::temp_dir().join(format!("mimir-respawn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flag = dir.join("crashed-once");
        let _ = std::fs::remove_file(&flag);
        let client = Client::spawn(
            "/bin/sh",
            ["-c", SCRIPT, "fake-sidecar", flag.to_str().unwrap()],
        )
        .await
        .expect("spawn");
        let params = ElaborateParams {
            files: vec![],
            include_dirs: vec![],
            defines: vec![],
            top: None,
            extra_args: vec![],
            single_unit: false,
            timescale: None,
        };

        let first = client.compile(&params).await;
        assert!(
            matches!(&first, Err(ClientError::Connection(e)) if e.is_terminal()),
            "the crash surfaces as a terminal error, got {first:?}",
        );
        let second = client.compile(&params).await;
        assert!(second.is_ok(), "the next request goes to a fresh sidecar, got {second:?}");
        assert_eq!(client.restart_count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A timeout means a hung sidecar: it must be replaced too, or every
    /// later request queues behind the stuck one.
    #[test]
    fn regression_timeout_requires_a_restart() {
        assert!(ConnectionError::Timeout { secs: 1 }.needs_restart());
        assert!(ConnectionError::Closed.needs_restart());
        assert!(!ConnectionError::EmptyResponse { id: 1 }.needs_restart());
    }

}
