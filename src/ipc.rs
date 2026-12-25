use std::fs;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc, Condvar, Mutex, MutexGuard,
};
use std::time::Instant;

#[cfg(unix)]
use interprocess::local_socket::traits::Stream as _;

pub(crate) type LocalListener = interprocess::local_socket::Listener;
pub(crate) type LocalStream = interprocess::local_socket::Stream;
#[cfg(unix)]
type PrivateLocalListener = LocalListener;
#[cfg(windows)]
type PrivateLocalListener = crate::platform::PrivateLocalListener;

#[cfg(unix)]
pub(crate) enum LocalStreamRead {
    Data,
    Pending,
    Closed,
}

pub(crate) enum LocalStreamReadCount {
    Data(usize),
    Pending,
    Closed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SocketFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    marker: Vec<u8>,
}

pub(crate) fn connect_local_stream(path: &Path) -> io::Result<LocalStream> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::{prelude::*, GenericFilePath};

        let name = path.to_fs_name::<GenericFilePath>()?;
        LocalStream::connect(name)
    }

    #[cfg(windows)]
    {
        use interprocess::local_socket::{prelude::*, GenericNamespaced};

        let name = path.to_string_lossy().to_string();
        let name = name.to_ns_name::<GenericNamespaced>()?;
        LocalStream::connect(name).map_err(crate::platform::local_server_connection_error)
    }
}

pub(crate) fn connect_local_stream_cancellable(
    path: &Path,
    stopped: &std::sync::atomic::AtomicBool,
    deadline: std::time::Instant,
) -> io::Result<LocalStream> {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    loop {
        if stopped.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "connection attempt cancelled",
            ));
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "endpoint connection timed out")
            })?;
        let timeout = remaining.min(Duration::from_millis(100));
        #[cfg(unix)]
        let result = {
            use interprocess::local_socket::{ConnectOptions, GenericFilePath, ToFsName as _};
            ConnectOptions::new()
                .name(path.to_fs_name::<GenericFilePath>()?)
                .wait_mode(interprocess::ConnectWaitMode::Timeout(timeout))
                .connect_sync()
        };
        #[cfg(windows)]
        let result = crate::platform::connect_local_stream_with_timeout(path, timeout);
        match result {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) => {}
            result => return result,
        }
    }
}

pub(crate) fn bind_local_listener(path: &Path) -> io::Result<LocalListener> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::{prelude::*, GenericFilePath, ListenerOptions};

        let name = path.to_fs_name::<GenericFilePath>()?;
        ListenerOptions::new()
            .name(name)
            .reclaim_name(false)
            .create_sync()
    }

    #[cfg(windows)]
    {
        use interprocess::local_socket::{prelude::*, GenericNamespaced, ListenerOptions};
        use interprocess::os::windows::local_socket::ListenerOptionsExt as _;

        let name = path.to_string_lossy().to_string();
        let name = name.to_ns_name::<GenericNamespaced>()?;
        let listener = ListenerOptions::new()
            .name(name)
            .reclaim_name(false)
            .security_descriptor(crate::platform::local_server_security_descriptor()?)
            .create_sync()?;
        fs::write(path, windows_socket_marker())?;
        Ok(listener)
    }
}

pub(crate) fn prepare_socket_path(
    path: &Path,
    busy_message: impl FnOnce(&Path) -> String,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    if !path.exists() {
        return Ok(());
    }

    match connect_local_stream(path) {
        Ok(_) => {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, busy_message(path)));
        }
        Err(err) if stale_socket_connect_error(err.kind()) => {}
        Err(err) => return Err(err),
    }

    if let Err(err) = fs::remove_file(path) {
        if err.kind() != io::ErrorKind::NotFound {
            return Err(err);
        }
    }

    Ok(())
}

fn stale_socket_connect_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    ) || (cfg!(windows) && matches!(kind, io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock))
}

pub(crate) fn local_stream_peer_closed(stream: &mut LocalStream) -> io::Result<bool> {
    probe_stream_closed(stream)
}

/// A connection's event sources and disconnect monitor share this notification.
#[derive(Debug, Default)]
pub(crate) struct WaitSignal {
    generation: Mutex<u64>,
    changed: Condvar,
}

impl WaitSignal {
    fn lock(&self) -> MutexGuard<'_, u64> {
        self.generation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn generation(&self) -> u64 {
        *self.lock()
    }

    pub(crate) fn notify(&self) {
        *self.lock() += 1;
        self.changed.notify_one();
    }

    /// The caller takes `seen` before checking its work and stop predicates.
    pub(crate) fn wait_after(&self, seen: u64, deadline: Option<Instant>) {
        let generation = self.lock();
        if let Some(deadline) = deadline {
            let _ = self.changed.wait_timeout_while(
                generation,
                deadline.saturating_duration_since(Instant::now()),
                |generation| *generation == seen,
            );
        } else {
            let _guard = self
                .changed
                .wait_while(generation, |generation| *generation == seen);
        }
    }
}

const CHECK_PEER: u8 = 0;
#[cfg(unix)]
const MONITOR_PEER: u8 = 1;
const PEER_CLOSED: u8 = 2;

struct WaitingPeer {
    signal: Arc<WaitSignal>,
    mode: AtomicU8,
    #[cfg(unix)]
    fd: Option<std::os::fd::OwnedFd>,
}

#[derive(Default)]
struct WaitConnectionsState {
    stopped: bool,
    peers: std::collections::HashMap<usize, Arc<WaitingPeer>>,
    #[cfg(unix)]
    wake_monitor: Option<std::os::unix::net::UnixStream>,
    #[cfg(unix)]
    monitor_failed: bool,
}

#[cfg(unix)]
impl WaitConnectionsState {
    fn wake_monitor(&mut self) -> bool {
        let Some(wake) = &self.wake_monitor else {
            return false;
        };
        if wake_peer_monitor(wake).is_ok() {
            return true;
        }
        self.disable_monitor();
        false
    }

    fn disable_monitor(&mut self) {
        self.monitor_failed = true;
        drop(self.wake_monitor.take());
        for peer in self.peers.values() {
            if peer
                .mode
                .compare_exchange(
                    MONITOR_PEER,
                    CHECK_PEER,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                peer.signal.notify();
            }
        }
    }
}

/// One lazily started monitor per API listener. A stopped listener wakes every
/// connection, including those for which the OS cannot monitor disconnects.
#[derive(Default)]
pub(crate) struct WaitConnections(Arc<Mutex<WaitConnectionsState>>);

impl WaitConnections {
    pub(crate) fn stop(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stopped = true;
        #[cfg(unix)]
        drop(state.wake_monitor.take());
        for peer in state.peers.values() {
            peer.signal.notify();
        }
    }
}

impl Drop for WaitConnections {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Drops the registration before the connection releases its stream.
pub(crate) struct PeerWatch<'a> {
    connections: Option<&'a WaitConnections>,
    peer: Arc<WaitingPeer>,
}

impl<'a> PeerWatch<'a> {
    pub(crate) fn register(connections: Option<&'a WaitConnections>, stream: &LocalStream) -> Self {
        #[cfg(windows)]
        let _ = stream;
        let peer = Arc::new(WaitingPeer {
            signal: Arc::new(WaitSignal::default()),
            mode: AtomicU8::new(CHECK_PEER),
            // A poll snapshot owns this duplicate until poll returns, even if
            // the worker concurrently deregisters and closes the original fd.
            #[cfg(unix)]
            fd: connections.and_then(|_| unix_stream_fd(stream).try_clone_to_owned().ok()),
        });
        if let Some(connections) = connections {
            let mut state = connections
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.stopped {
                #[cfg(unix)]
                if peer.fd.is_some() {
                    if state.wake_monitor.is_none() && !state.monitor_failed {
                        state.wake_monitor = start_peer_monitor(Arc::clone(&connections.0)).ok();
                    }
                    if state.wake_monitor() {
                        peer.mode.store(MONITOR_PEER, Ordering::Release);
                    }
                }
                // The monitor cannot take a snapshot until this insert releases the lock.
                state
                    .peers
                    .insert(Arc::as_ptr(&peer) as usize, Arc::clone(&peer));
            }
        }
        Self { connections, peer }
    }

    pub(crate) fn signal(&self) -> &Arc<WaitSignal> {
        &self.peer.signal
    }

    pub(crate) fn needs_poll(&self) -> bool {
        self.peer.mode.load(Ordering::Acquire) == CHECK_PEER
    }

    pub(crate) fn closed(&self) -> bool {
        self.peer.mode.load(Ordering::Acquire) == PEER_CLOSED
    }
}

impl Drop for PeerWatch<'_> {
    fn drop(&mut self) {
        if let Some(connections) = self.connections {
            let mut state = connections
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.peers.remove(&(Arc::as_ptr(&self.peer) as usize));
            #[cfg(unix)]
            if self.peer.mode.load(Ordering::Acquire) == MONITOR_PEER {
                state.wake_monitor();
            }
        }
    }
}

#[cfg(unix)]
fn unix_stream_fd(stream: &LocalStream) -> std::os::fd::BorrowedFd<'_> {
    use std::os::fd::AsFd as _;
    let LocalStream::UdSocket(stream) = stream;
    stream.as_fd()
}

#[cfg(unix)]
fn start_peer_monitor(
    state: Arc<Mutex<WaitConnectionsState>>,
) -> io::Result<std::os::unix::net::UnixStream> {
    let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;
    crate::thread_spawn::spawn_named("herdr-api-peer-watch", move || {
        monitor_peers(&state, reader);
    })?;
    Ok(writer)
}

#[cfg(unix)]
fn wake_peer_monitor(mut wake: &std::os::unix::net::UnixStream) -> io::Result<()> {
    use std::io::Write as _;
    // A full socket is already readable; don't wait for the monitor under the lock.
    match wake.write_all(&[1]) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        result => result,
    }
}

#[cfg(unix)]
fn monitor_peers(state: &Mutex<WaitConnectionsState>, mut wake: std::os::unix::net::UnixStream) {
    use std::os::fd::{AsFd as _, AsRawFd as _};
    let mut fds = Vec::new();
    let mut peers = Vec::<Arc<WaitingPeer>>::new();
    loop {
        fds.clear();
        peers.clear();
        fds.push(libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        {
            let state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.stopped || state.wake_monitor.is_none() {
                return;
            }
            for peer in state.peers.values() {
                if peer.mode.load(Ordering::Relaxed) == MONITOR_PEER {
                    if let Some(fd) = &peer.fd {
                        fds.push(libc::pollfd {
                            fd: fd.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        peers.push(Arc::clone(peer));
                    }
                }
            }
        }
        // The wake stream and every peer fd remain owned until poll returns.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .disable_monitor();
            return;
        }
        if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            // The wake stream is normally closed only on stop.
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .disable_monitor();
            return;
        }
        if fds[0].revents != 0 {
            let _ = wake.read(&mut [0; 256]);
        }
        for (fd, peer) in fds[1..].iter().zip(&peers) {
            if fd.revents == 0 {
                continue;
            }
            let mode = if fd.revents & libc::POLLHUP != 0 {
                PEER_CLOSED
            } else if let Some(socket) = &peer.fd {
                match unix_peer_readiness(socket.as_fd()) {
                    Ok(PeerReadiness::Closed) => PEER_CLOSED,
                    // Whatever keeps this socket ready would wake every poll.
                    // Check it on the timer instead.
                    _ => CHECK_PEER,
                }
            } else {
                CHECK_PEER
            };
            if peer
                .mode
                .compare_exchange(MONITOR_PEER, mode, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                peer.signal.notify();
            }
        }
    }
}

pub(crate) fn set_local_stream_polling(stream: &mut LocalStream, enabled: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        stream.set_nonblocking(enabled)
    }

    #[cfg(windows)]
    {
        let _ = (stream, enabled);
        Ok(())
    }
}

/// Binds a listener for private terminal traffic. Unix callers restrict the
/// socket file after binding; Windows must set the named-pipe DACL at creation.
pub(crate) fn bind_private_local_listener(path: &Path) -> io::Result<PrivateLocalListener> {
    #[cfg(unix)]
    {
        bind_local_listener(path)
    }

    #[cfg(windows)]
    {
        let listener = PrivateLocalListener::bind(path)?;
        fs::write(path, windows_socket_marker())?;
        Ok(listener)
    }
}

#[cfg(unix)]
pub(crate) fn poll_local_stream_read(
    stream: &mut LocalStream,
    buf: &mut [u8],
) -> io::Result<LocalStreamRead> {
    match poll_local_stream_read_count(stream, buf)? {
        LocalStreamReadCount::Data(read) => {
            let _ = read;
            Ok(LocalStreamRead::Data)
        }
        LocalStreamReadCount::Pending => Ok(LocalStreamRead::Pending),
        LocalStreamReadCount::Closed => Ok(LocalStreamRead::Closed),
    }
}

pub(crate) fn poll_local_stream_read_count(
    stream: &mut LocalStream,
    buf: &mut [u8],
) -> io::Result<LocalStreamReadCount> {
    #[cfg(unix)]
    {
        match stream.read(buf) {
            Ok(0) => Ok(LocalStreamReadCount::Closed),
            Ok(read) => Ok(LocalStreamReadCount::Data(read)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                Ok(LocalStreamReadCount::Pending)
            }
            Err(err) => Err(err),
        }
    }

    #[cfg(windows)]
    {
        match windows_named_pipe_available(stream)? {
            None => Ok(LocalStreamReadCount::Closed),
            Some(0) => Ok(LocalStreamReadCount::Pending),
            Some(_) => match stream.read(buf) {
                Ok(0) => Ok(LocalStreamReadCount::Closed),
                Ok(read) => Ok(LocalStreamReadCount::Data(read)),
                Err(err) if is_connection_closed_error(&err) => Ok(LocalStreamReadCount::Closed),
                Err(err) => Err(err),
            },
        }
    }
}

/// Reads queued bytes up to and including the first newline, leaving anything
/// after it on the stream.
pub(crate) fn poll_local_stream_read_line(
    stream: &mut LocalStream,
    buf: &mut [u8],
) -> io::Result<LocalStreamReadCount> {
    #[cfg(unix)]
    let limit = match crate::platform::peek_stream(stream, buf) {
        Ok(0) => return Ok(LocalStreamReadCount::Closed),
        Ok(peeked) => buf[..peeked]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(peeked, |newline| newline + 1),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            return Ok(LocalStreamReadCount::Pending)
        }
        Err(err) => return Err(err),
    };
    #[cfg(windows)]
    let limit = 1;

    poll_local_stream_read_count(stream, &mut buf[..limit])
}

#[cfg(unix)]
enum PeerReadiness {
    Closed,
    Pending,
    Data,
}

#[cfg(unix)]
fn unix_peer_readiness(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<PeerReadiness> {
    use std::os::fd::AsRawFd as _;
    let mut byte = 0u8;
    let read = unsafe {
        libc::recv(
            fd.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_DONTWAIT | libc::MSG_PEEK,
        )
    };
    match read {
        0 => Ok(PeerReadiness::Closed),
        1 => Ok(PeerReadiness::Data),
        _ => {
            let error = io::Error::last_os_error();
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                Ok(PeerReadiness::Pending)
            } else if is_connection_closed_error(&error) {
                Ok(PeerReadiness::Closed)
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(unix)]
fn probe_stream_closed(stream: &mut LocalStream) -> io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    let fd = unix_stream_fd(stream);
    match unix_peer_readiness(fd)? {
        PeerReadiness::Closed => Ok(true),
        PeerReadiness::Pending => Ok(false),
        PeerReadiness::Data => {
            // With unread data, only a hang-up (not POLLIN) means the peer closed.
            let mut pollfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                // Darwin needs a read filter to report hang-up here.
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                let ready = unsafe { libc::poll(&mut pollfd, 1, 0) };
                if ready >= 0 {
                    return Ok(pollfd.revents & libc::POLLHUP != 0);
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

#[cfg(windows)]
fn probe_stream_closed(stream: &mut LocalStream) -> io::Result<bool> {
    Ok(windows_named_pipe_available(stream)?.is_none())
}

#[cfg(windows)]
fn windows_named_pipe_available(stream: &mut LocalStream) -> io::Result<Option<u32>> {
    use std::os::windows::io::{AsHandle, AsRawHandle};

    let LocalStream::NamedPipe(pipe) = stream;
    let mut available = 0;
    let ok = unsafe {
        windows_sys::Win32::System::Pipes::PeekNamedPipe(
            pipe.as_handle().as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Ok(Some(available));
    }

    let err = io::Error::last_os_error();
    if is_connection_closed_error(&err) || windows_named_pipe_closed_error(&err) {
        return Ok(None);
    }
    Err(err)
}

pub(crate) fn is_connection_closed_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WriteZero
    )
}

#[cfg(windows)]
fn windows_named_pipe_closed_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(6 | 109 | 232 | 233))
}

pub(crate) fn socket_file_identity(path: &Path) -> io::Result<SocketFileIdentity> {
    #[cfg(windows)]
    {
        Ok(SocketFileIdentity {
            marker: fs::read(path)?,
        })
    }

    #[cfg(unix)]
    {
        let metadata = fs::metadata(path)?;
        Ok(SocketFileIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
}

pub(crate) fn remove_socket_file_if_owned(
    path: &Path,
    identity: &SocketFileIdentity,
) -> io::Result<()> {
    let current = match socket_file_identity(path) {
        Ok(current) => current,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };

    if current != *identity {
        return Ok(());
    }

    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
fn windows_socket_marker() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}:{now}", std::process::id())
}

#[cfg(unix)]
pub(crate) fn restrict_socket_permissions(path: &Path, mode: u32) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)
}

#[cfg(windows)]
pub(crate) fn restrict_socket_permissions(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use interprocess::local_socket::traits::Listener as _;
    #[cfg(windows)]
    use std::path::PathBuf;

    #[test]
    fn stale_socket_connect_errors_keep_unix_would_block_strict() {
        assert!(stale_socket_connect_error(io::ErrorKind::ConnectionRefused));
        assert!(stale_socket_connect_error(io::ErrorKind::NotFound));
        assert_eq!(
            stale_socket_connect_error(io::ErrorKind::TimedOut),
            cfg!(windows)
        );
        assert_eq!(
            stale_socket_connect_error(io::ErrorKind::WouldBlock),
            cfg!(windows)
        );
    }

    #[cfg(windows)]
    #[test]
    fn private_named_pipe_transfers_surface_bursts_without_waiting_for_peer() {
        use interprocess::local_socket::traits::Stream as _;
        use std::io::Write as _;

        let path = temp_socket_marker_path("private-pipe");
        let _ = fs::remove_file(&path);
        let listener = bind_private_local_listener(&path).unwrap();
        listener
            .set_nonblocking(interprocess::local_socket::ListenerNonblockingMode::Accept)
            .unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut client = connect_local_stream(&path).unwrap();
        let mut server = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        client.set_nonblocking(true).unwrap();

        // A screen update must fit before the peer's next poll in either direction.
        let payload = vec![b'x'; 48 * 1024];
        let mut received = vec![0; payload.len()];
        assert_eq!(server.write(&payload).unwrap(), payload.len());
        client.read_exact(&mut received).unwrap();
        assert_eq!(received, payload);
        assert_eq!(client.write(&payload).unwrap(), payload.len());
        server.read_exact(&mut received).unwrap();
        assert_eq!(received, payload);

        drop(client);
        drop(server);
        drop(listener);
        let _ = fs::remove_file(path);
    }

    #[cfg(windows)]
    #[test]
    fn remove_socket_file_if_owned_compares_windows_marker_contents() {
        let path = temp_socket_marker_path("same-len-marker");
        let _ = fs::remove_file(&path);

        fs::write(&path, b"marker-aa").expect("write first marker");
        let identity = socket_file_identity(&path).expect("read first identity");
        fs::write(&path, b"marker-bb").expect("replace with same-length marker");

        remove_socket_file_if_owned(&path, &identity).expect("remove owned marker");

        assert!(path.exists(), "same-length replacement marker must survive");

        let _ = fs::remove_file(&path);
    }

    #[cfg(windows)]
    #[test]
    fn idle_named_pipe_peer_is_not_treated_as_closed() {
        let path = temp_socket_marker_path("idle-pipe");
        let listener = bind_local_listener(&path).unwrap();
        let _client = connect_local_stream(&path).unwrap();
        let mut server = listener.accept().unwrap();

        assert!(!local_stream_peer_closed(&mut server).unwrap());

        let _ = fs::remove_file(path);
    }

    #[cfg(windows)]
    #[test]
    fn disconnected_named_pipe_peer_is_treated_as_closed() {
        let path = temp_socket_marker_path("disconnected-pipe");
        let listener = bind_local_listener(&path).unwrap();
        let client = connect_local_stream(&path).unwrap();
        let mut server = listener.accept().unwrap();

        drop(client);

        assert!(local_stream_peer_closed(&mut server).unwrap());

        let _ = fs::remove_file(path);
    }

    #[cfg(windows)]
    fn temp_socket_marker_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("herdr-{name}-{}.sock", std::process::id()))
    }
}
