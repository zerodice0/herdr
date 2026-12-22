use std::io;
use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};

use interprocess::local_socket::traits::{Listener as _, Stream as _};
use tokio::sync::mpsc;
use tracing::{debug, error, warn};

use crate::ipc::LocalListener;
use crate::server::client_transport::{self, ServerEvent};

/// Wakes the server loop when a client connection is pending on the nonblocking listener.
pub(crate) struct ListenerReadiness(Option<tokio::io::unix::AsyncFd<std::os::fd::RawFd>>);

impl ListenerReadiness {
    /// Must be called inside the runtime, and dropped before `listener` closes.
    pub(crate) fn new(listener: &LocalListener) -> Self {
        use std::os::fd::{AsFd as _, AsRawFd as _};
        let LocalListener::UdSocket(socket) = listener;
        let registered = tokio::io::unix::AsyncFd::with_interest(
            socket.as_fd().as_raw_fd(),
            tokio::io::Interest::READABLE,
        );
        if let Err(err) = &registered {
            warn!(err = %err, "client listener readiness unavailable; polling for connections");
        }
        Self(registered.ok())
    }

    /// Resolves once per arrival. The caller must then accept until the listener would block.
    pub(crate) async fn ready(&self) {
        if let Some(listener) = &self.0 {
            if let Ok(mut guard) = listener.readable().await {
                guard.clear_ready();
                return;
            }
        }
        std::future::pending().await
    }
}

/// Accepts pending thin-client connections and starts their handshake readers.
pub(crate) fn accept_pending_client_connections(
    listener: &LocalListener,
    next_client_id: &mut u64,
    should_quit: &Arc<AtomicBool>,
    server_event_tx: &mpsc::Sender<ServerEvent>,
) -> io::Result<()> {
    loop {
        if should_quit.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok(stream) => {
                let client_id = *next_client_id;
                *next_client_id = next_client_id.saturating_add(1);

                if let Err(err) = stream.set_nonblocking(true) {
                    warn!(err = %err, "failed to set client stream nonblocking");
                    continue;
                }

                let should_quit = should_quit.clone();
                let server_event_tx = server_event_tx.clone();
                let spawned = crate::thread_spawn::spawn_named("herdr-client-conn", move || {
                    if let Err(err) = client_transport::handle_client_handshake(
                        stream,
                        client_id,
                        &server_event_tx,
                        &should_quit,
                    ) {
                        debug!(client_id, err = %err, "client handshake failed");
                    }
                });
                if let Err(err) = spawned {
                    warn!(client_id, err = %err, "failed to spawn client connection thread; dropping connection");
                }
            }
            Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => {
                error!(err = %err, "client listener accept failed");
                break;
            }
        }
    }

    Ok(())
}

/// Drains pending thin-client connections without starting handshakes.
///
/// During live handoff the old server must not let clients sit in the Unix
/// listener backlog waiting for a welcome frame that will never be sent.
pub(crate) fn reject_pending_client_connections(listener: &LocalListener) -> io::Result<()> {
    loop {
        match listener.accept() {
            Ok(_stream) => {}
            Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => {
                error!(err = %err, "client listener reject failed");
                break;
            }
        }
    }

    Ok(())
}
