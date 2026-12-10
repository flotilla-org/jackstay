//! The byte streams a link runs over, and the error both halves report.
//! The host opens the streams (a forwarded Unix socket, a TCP connection)
//! and hands them in; the halves only read, write, clone a handle for a
//! second thread, and shut them down to wake a blocked reader when stopping.

use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// How long a peer has to open the media connection after control.
pub const SECOND_CONNECTION: Duration = Duration::from_secs(10);
/// How long a peer has to send its hello once the link is open.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a half's run ended in failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("wire: {0}")]
    Wire(#[from] crate::wire::WireError),
    #[error("link closed before the peer's hello")]
    NoHello,
    #[error("peer sent {0:?} where a hello was expected")]
    BadHello(crate::wire::Kind),
    #[error("peer token does not match the export grant")]
    Token,
    #[error("codec decision: {0}")]
    Decision(#[from] jackstay_graph::DecisionError),
    #[error("decided on {0:?}, which this half cannot handle")]
    Codec(jackstay_graph::Codec),
    #[error("peer configured {got:?} but the decision was {want:?}")]
    Mismatch {
        got: (jackstay_graph::Codec, jackstay_graph::Chroma),
        want: (jackstay_graph::Codec, jackstay_graph::Chroma),
    },
    #[error("{width}x{height} is not a size this receiver republishes")]
    Size { width: u32, height: u32 },
    #[error("source: {0}")]
    Source(String),
    #[cfg(feature = "vp9")]
    #[error("vp9: {0}")]
    Vp9(#[from] crate::vp9::Vp9Error),
}

/// One of a link's two byte streams: a Unix socket or a TCP connection.
#[derive(Debug)]
pub enum Socket {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

impl Socket {
    /// Another handle on the same stream, for a second thread.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Unix(s) => Self::Unix(s.try_clone()?),
            Self::Tcp(s) => Self::Tcp(s.try_clone()?),
        })
    }

    /// Ends both directions, waking any thread blocked on the stream.
    pub fn shutdown(&self) {
        let _ = match self {
            Self::Unix(s) => s.shutdown(Shutdown::Both),
            Self::Tcp(s) => s.shutdown(Shutdown::Both),
        };
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.set_read_timeout(timeout),
            Self::Tcp(s) => s.set_read_timeout(timeout),
        }
    }
}

/// Where a link is opened: `unix:<path>` or `tcp:<host>:<port>`.
///
/// A link is two connections to the same address, control first and media
/// second: the connecting side opens them in that order and the listening
/// side accepts them in that order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    Unix(PathBuf),
    Tcp(String),
}

impl Address {
    /// Whether every address this names is on this host: a Unix socket, or
    /// TCP that resolves only to loopback.
    #[must_use]
    pub fn is_local(&self) -> bool {
        match self {
            Self::Unix(_) => true,
            Self::Tcp(addr) => {
                use std::net::ToSocketAddrs;
                addr.to_socket_addrs().is_ok_and(|mut addrs| addrs.all(|a| a.ip().is_loopback()))
            }
        }
    }
}

impl std::str::FromStr for Address {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        if let Some(path) = s.strip_prefix("unix:") {
            Ok(Self::Unix(path.into()))
        } else if let Some(addr) = s.strip_prefix("tcp:") {
            Ok(Self::Tcp(addr.into()))
        } else {
            Err(format!("{s}: expected unix:<path> or tcp:<host>:<port>"))
        }
    }
}

/// A bound link address. A Unix socket path is bound fresh (an existing path
/// is refused), made owner-only, and unlinked on drop.
pub enum LinkListener {
    Unix(UnixListener, PathBuf),
    Tcp(TcpListener),
}

impl LinkListener {
    pub fn bind(address: &Address) -> io::Result<Self> {
        match address {
            Address::Unix(path) => {
                let listener = bind_private(path)?;
                listener.set_nonblocking(true)?;
                Ok(Self::Unix(listener, path.clone()))
            }
            Address::Tcp(addr) => {
                let listener = TcpListener::bind(addr)?;
                listener.set_nonblocking(true)?;
                Ok(Self::Tcp(listener))
            }
        }
    }

    /// The next connection, or `None` once `stop` is set or `deadline` passes. The listener is
    /// polled rather than blocked on, so a signal handler that sets `stop`
    /// ends the wait (std retries an accept interrupted by a signal).
    fn accept_one(&self, stop: &AtomicBool, deadline: Option<Instant>) -> io::Result<Option<Socket>> {
        loop {
            if stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            let accepted = match self {
                Self::Unix(l, _) => l.accept().map(|(s, _)| Socket::Unix(s)),
                Self::Tcp(l) => l.accept().map(|(s, _)| Socket::Tcp(s)),
            };
            match accepted {
                Ok(socket) => {
                    // Accepted sockets can inherit the listener's O_NONBLOCK.
                    match &socket {
                        Socket::Unix(s) => s.set_nonblocking(false)?,
                        Socket::Tcp(s) => {
                            s.set_nonblocking(false)?;
                            s.set_nodelay(true)?;
                        }
                    }
                    return Ok(Some(socket));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => return Err(e),
            }
        }
    }

    /// Accepts one link, `(control, media)`, or `None` once `stop` is set.
    /// A peer gets [`SECOND_CONNECTION`] to open media after control; one
    /// that doesn't is dropped and the wait starts over, so an idle client
    /// cannot hold the listener. One link at a time: two peers connecting at
    /// once can be paired wrongly, and their hellos then fail.
    pub fn accept(&self, stop: &AtomicBool) -> io::Result<Option<(Socket, Socket)>> {
        loop {
            let Some(control) = self.accept_one(stop, None)? else {
                return Ok(None);
            };
            match self.accept_one(stop, Some(Instant::now() + SECOND_CONNECTION))? {
                Some(media) => return Ok(Some((control, media))),
                None if stop.load(Ordering::Relaxed) => return Ok(None),
                None => drop(control),
            }
        }
    }
}

impl Drop for LinkListener {
    fn drop(&mut self) {
        if let Self::Unix(_, path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Binds a Unix socket at `path` that only this user can ever reach, and
/// never replaces an existing path.
///
/// The socket is bound inside a fresh owner-only directory beside `path`,
/// made owner-only itself, and then hard-linked into place, which fails if
/// `path` exists. So no peer can connect while the socket still has the
/// umask's permissions, and two binders cannot both win.
pub fn bind_private(path: &Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no file name"))?;
    let staging = parent.join(format!(
        ".{}.{}-{}",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let staged = staging.join("s");
    let result = (|| {
        let listener = UnixListener::bind(&staged)?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
        std::fs::hard_link(&staged, path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                io::Error::new(io::ErrorKind::AlreadyExists, format!("{}: path exists", path.display()))
            } else {
                e
            }
        })?;
        Ok(listener)
    })();
    let _ = std::fs::remove_file(&staged);
    let _ = std::fs::remove_dir(&staging);
    result
}

/// Opens one link to `address`: `(control, media)`.
pub fn connect(address: &Address) -> io::Result<(Socket, Socket)> {
    let one = || -> io::Result<Socket> {
        match address {
            Address::Unix(path) => Ok(Socket::Unix(UnixStream::connect(path)?)),
            Address::Tcp(addr) => {
                let s = TcpStream::connect(addr)?;
                s.set_nodelay(true)?;
                Ok(Socket::Tcp(s))
            }
        }
    };
    let control = one()?;
    let media = one()?;
    Ok((control, media))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_control_then_media_on_one_address() {
        let dir = std::env::temp_dir().join(format!("jsn-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for address in [Address::Unix(dir.join("l")), "tcp:127.0.0.1:0".parse().unwrap()] {
            let listener = LinkListener::bind(&address).unwrap();
            let address = match &listener {
                LinkListener::Tcp(l) => Address::Tcp(l.local_addr().unwrap().to_string()),
                LinkListener::Unix(..) => address,
            };
            let far = std::thread::spawn(move || listener.accept(&AtomicBool::new(false)).unwrap().unwrap());
            let (mut control, mut media) = connect(&address).unwrap();
            let (mut far_control, mut far_media) = far.join().unwrap();
            control.write_all(b"c").unwrap();
            media.write_all(b"m").unwrap();
            let mut buf = [0; 1];
            far_control.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"c");
            far_media.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"m");
        }
        assert!(!dir.join("l").exists(), "the listener unlinks its socket");
        let listener = LinkListener::bind(&Address::Unix(dir.join("s"))).unwrap();
        assert!(listener.accept(&AtomicBool::new(true)).unwrap().is_none(), "stop ends the wait");
        drop(listener);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing left behind");
        assert!("ws://x".parse::<Address>().is_err());
        assert!(Address::Unix("/x".into()).is_local());
        assert!("tcp:127.0.0.1:1".parse::<Address>().unwrap().is_local());
        assert!("tcp:[::1]:1".parse::<Address>().unwrap().is_local());
        assert!(!"tcp:0.0.0.0:1".parse::<Address>().unwrap().is_local());
        assert!(!"tcp:192.0.2.1:1".parse::<Address>().unwrap().is_local());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_sockets_are_owner_only_and_never_replace_a_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("jsn-private-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.sock");
        let listener = bind_private(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _client = UnixStream::connect(&path).unwrap();
        assert!(listener.accept().is_ok(), "the linked path reaches the listener");
        let again = bind_private(&path).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "only the socket remains");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutting_a_socket_wakes_its_other_handles() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let b = Socket::Tcp(listener.accept().unwrap().0);
        let mut b2 = b.try_clone().unwrap();
        a.write_all(b"hi").unwrap();
        let mut buf = [0; 2];
        b2.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hi");
        b.shutdown();
        assert_eq!(b2.read(&mut buf).unwrap(), 0);
    }
}
