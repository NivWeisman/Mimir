//! Bounding the LSP session's lifetime by the lifetime of its input stream.
//!
//! `tower_lsp::Server::serve` stops reading at end-of-input but then waits
//! for every in-flight handler, with no time limit. A handler that is
//! itself waiting for the client (the `client/registerCapability` round
//! trips in `initialized`, say) never finishes once the client is gone, so a
//! dropped connection left the process — and its sidecar children — running
//! forever. The two halves here fix that:
//!
//! * [`relay_input`] reads the input on its own task, so end-of-input is
//!   noticed even while (or after) the server has stopped reading;
//! * [`serve_until_input_closes`] gives in-flight handlers a short grace
//!   period from that moment, then abandons them.

use std::future::Future;
use std::time::Duration;

use tokio::io::{AsyncRead, DuplexStream};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// How long in-flight handlers may keep running after the input closes. Long
/// enough for ordinary requests piped in from a file to be answered; short
/// enough that a dead editor's server is gone promptly.
pub const INPUT_CLOSED_GRACE: Duration = Duration::from_secs(2);

/// Bytes buffered between the real input and the server. When it is full the
/// relay stops reading, which preserves the client-visible backpressure.
const RELAY_BUFFER_BYTES: usize = 64 * 1024;

/// How a session came to an end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// The server finished by itself, all handlers included.
    Completed,
    /// The input closed and handlers were still running after the grace
    /// period; they were dropped.
    Abandoned,
}

/// Forward `input` to the returned stream from a background task.
///
/// The task finishes once `input` reaches end-of-file or fails (a hung-up
/// terminal reports an error rather than end-of-file); the server then sees
/// a normal end-of-file on the returned stream.
pub fn relay_input<R>(mut input: R) -> (DuplexStream, JoinHandle<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (server_side, mut relay_side) = tokio::io::duplex(RELAY_BUFFER_BYTES);
    let relay = tokio::spawn(async move {
        match tokio::io::copy(&mut input, &mut relay_side).await {
            Ok(bytes) => debug!(bytes, "LSP input reached end of file"),
            Err(error) => warn!(%error, "LSP input failed; treating it as closed"),
        }
    });
    (server_side, relay)
}

/// Drive `serve` to completion, but no longer than `grace` past the moment
/// `input_closed` resolves.
pub async fn serve_until_input_closes(
    serve: impl Future<Output = ()>,
    input_closed: impl Future,
    grace: Duration,
) -> SessionEnd {
    tokio::pin!(serve);
    tokio::select! {
        () = &mut serve => return SessionEnd::Completed,
        _ = input_closed => {}
    }
    info!("client connection closed; finishing in-flight requests");
    match tokio::time::timeout(grace, serve).await {
        Ok(()) => SessionEnd::Completed,
        Err(_) => {
            info!(
                grace_ms = grace.as_millis() as u64,
                "abandoning requests still running after the client disconnected",
            );
            SessionEnd::Abandoned
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, ReadBuf};

    const GRACE: Duration = Duration::from_secs(2);

    /// The dropped-connection hang: a handler that waits for the client
    /// forever must not outlive the input by more than the grace period.
    #[tokio::test(start_paused = true)]
    async fn regression_stuck_handler_is_abandoned_after_the_input_closes() {
        let start = tokio::time::Instant::now();
        let end = serve_until_input_closes(std::future::pending(), async {}, GRACE).await;
        assert_eq!(end, SessionEnd::Abandoned);
        assert!(start.elapsed() >= GRACE);
    }

    /// Requests already in flight when the input closes still get answered.
    #[tokio::test(start_paused = true)]
    async fn in_flight_work_may_finish_within_the_grace_period() {
        let serve = tokio::time::sleep(GRACE / 2);
        let end = serve_until_input_closes(serve, async {}, GRACE).await;
        assert_eq!(end, SessionEnd::Completed);
    }

    /// The grace period starts at end-of-input, not at startup.
    #[tokio::test(start_paused = true)]
    async fn an_open_input_imposes_no_time_limit() {
        let serve = tokio::time::sleep(GRACE * 100);
        let end = serve_until_input_closes(serve, std::future::pending::<()>(), GRACE).await;
        assert_eq!(end, SessionEnd::Completed);
    }

    /// Everything read before end-of-file reaches the server, then the
    /// server sees end-of-file too.
    #[tokio::test]
    async fn relay_forwards_all_bytes_then_end_of_file() {
        let sent = vec![7_u8; RELAY_BUFFER_BYTES * 3 + 1];
        let (mut server_side, relay) = relay_input(std::io::Cursor::new(sent.clone()));
        let mut got = Vec::new();
        server_side.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, sent);
        relay.await.unwrap();
    }

    /// End-of-input is noticed even if the server never reads again.
    #[tokio::test]
    async fn relay_notices_end_of_file_without_a_reader() {
        let (_server_side, relay) = relay_input(&b"unread"[..]);
        relay.await.unwrap();
    }

    /// A reader that always fails, like a terminal after hang-up.
    struct HungUp;

    impl AsyncRead for HungUp {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::other("hung up")))
        }
    }

    #[tokio::test]
    async fn relay_treats_a_read_error_as_closed() {
        let (mut server_side, relay) = relay_input(HungUp);
        relay.await.unwrap();
        assert_eq!(server_side.read(&mut [0; 8]).await.unwrap(), 0);
    }
}
