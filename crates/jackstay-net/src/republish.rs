//! The receiving half's local publication: a Jackstay CPU source that
//! consumers attach to exactly as they would to katzensteg or Porthole.
//!
//! The socket is bound owner-only at a path, never replacing another
//! publication's ([`crate::link::bind_private`]), and unlinked on shutdown. Each accepted
//! connection gets its own setup thread: the v3 track handshake offers the
//! one video track in host time, and CPU setup continues on the same stream.
//! Each decoded frame is copied into the arena, BGRA, full frame.
//!
//! Adapted from Porthole's `cpu_publication`, without the IOSurface readback.

use std::{
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use jackstay::{
    acquisition::{
        arena::{ArenaConfig, ArenaProducer, FrameDescriptor, PublishOutcome, ReconfigurationStatus},
        socket::serve_cpu_with_doorbell,
    },
    handshake::{self, Bytes, Direction, Kind, Offer, Track},
    model::{ClockDomain, ColorSpace, DamageKind, FrameSyncKind, PayloadKind, PixelFormat},
};

/// The republished video track's id. One track per kind, so it is fixed.
pub const VIDEO: u64 = 1;

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("publication socket {path}: {source}")]
    Bind { path: PathBuf, source: std::io::Error },
    #[error("arena: {0}")]
    Arena(String),
    #[error("{width}x{height} is not a publishable size")]
    Size { width: u32, height: u32 },
    #[error("a {width}x{height} frame needs {need} bytes; {have} given")]
    Short { width: u32, height: u32, need: usize, have: usize },
}

fn arena<E: std::fmt::Display>(e: E) -> PublishError {
    PublishError::Arena(e.to_string())
}

type Producer = Arc<Mutex<ArenaProducer>>;
type Connections = Arc<Mutex<Vec<(UnixStream, std::thread::JoinHandle<()>)>>>;

pub struct Publication {
    path: PathBuf,
    producer: Producer,
    connections: Connections,
    stop: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
    /// Payload size the arena holds, and one waiting on capacity.
    installed: usize,
    pending: Option<usize>,
    drain_timeout: Duration,
    pub published: AtomicU64,
    pub dropped: AtomicU64,
}

impl Publication {
    /// Binds `path`, sized for `width` x `height` BGRA frames, and starts
    /// accepting consumers. Fails if `path` exists. `source` is the label the
    /// offer carries.
    pub fn bind(path: &Path, source: &str, arena_config: &ArenaConfig, width: u32, height: u32) -> Result<Self, PublishError> {
        let payload = frame_bytes(width, height)?;
        let producer = Arc::new(Mutex::new(
            ArenaProducer::new(ArenaConfig {
                payload_capacity: payload,
                ..*arena_config
            })
            .map_err(arena)?,
        ));
        let bind = |source| PublishError::Bind {
            path: path.to_path_buf(),
            source,
        };
        let listener = crate::link::bind_private(path).map_err(bind)?;
        listener.set_nonblocking(true).map_err(bind)?;
        let stop = Arc::new(AtomicBool::new(false));
        let connections: Connections = Arc::new(Mutex::new(Vec::new()));
        let offer = Offer {
            source: source.to_owned(),
            clock: ClockDomain::HostTime,
            tracks: vec![Track {
                id: VIDEO,
                kind: Kind::Video,
                direction: Direction::FromSource,
                label: "default".into(),
                descriptor: Bytes::default(),
            }],
        };
        let accept_thread = {
            let stop = stop.clone();
            let producer = producer.clone();
            let connections = connections.clone();
            std::thread::Builder::new()
                .name("jackstay-net-publish-accept".into())
                .spawn(move || accept_loop(listener, offer, producer, connections, stop))
                .map_err(bind)?
        };
        Ok(Self {
            path: path.to_path_buf(),
            producer,
            connections,
            stop,
            accept_thread: Some(accept_thread),
            installed: payload,
            pending: None,
            drain_timeout: arena_config.drain_timeout,
            published: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Publishes tightly packed BGRA `pixels` as frame `sequence` at
    /// `timestamp_ns` (host time). A size change reconfigures the arena
    /// first; while that waits on capacity the frame is dropped.
    pub fn publish(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        sequence: u64,
        timestamp_ns: u64,
    ) -> Result<PublishOutcome, PublishError> {
        let bytes = frame_bytes(width, height)?;
        if pixels.len() < bytes {
            return Err(PublishError::Short {
                width,
                height,
                need: bytes,
                have: pixels.len(),
            });
        }
        if bytes != self.installed && self.pending != Some(bytes) {
            let mut producer = self.producer.lock().expect("producer poisoned");
            match producer.reconfigure_cpu(bytes).map_err(arena)? {
                ReconfigurationStatus::Ready { .. } => {
                    self.installed = bytes;
                    self.pending = None;
                }
                ReconfigurationStatus::PausedCapacity { .. } => self.pending = Some(bytes),
            }
        }
        if self.pending.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(PublishOutcome::Dropped);
        }
        let descriptor = FrameDescriptor {
            sequence,
            timestamp_ns,
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra8Unorm as u32,
            color_space: ColorSpace::Srgb as u32,
            sync_kind: FrameSyncKind::CpuCopyComplete as u32,
            damage_kind: DamageKind::FullFrame as u32,
            payload_kind: PayloadKind::CpuShm as u32,
            ..FrameDescriptor::default()
        };
        let outcome = self
            .producer
            .lock()
            .expect("producer poisoned")
            .publish(descriptor, &pixels[..bytes])
            .map_err(arena)?;
        match outcome {
            PublishOutcome::Published { .. } => self.published.fetch_add(1, Ordering::Relaxed),
            PublishOutcome::Dropped => self.dropped.fetch_add(1, Ordering::Relaxed),
        };
        Ok(outcome)
    }

    /// Periodic upkeep: retire released resources and retry a paused resize.
    pub fn maintain(&mut self) {
        let mut producer = self.producer.lock().expect("producer poisoned");
        if let Err(e) = producer.poll_cleanup() {
            eprintln!("jackstay-net publication: cleanup: {e}");
        }
        if let Some(pending) = self.pending {
            match producer.advance_reconfiguration() {
                Ok(ReconfigurationStatus::Ready { .. }) => {
                    self.installed = pending;
                    self.pending = None;
                }
                Ok(ReconfigurationStatus::PausedCapacity { .. }) => {}
                Err(e) => eprintln!("jackstay-net publication: reconfiguration: {e}"),
            }
        }
    }

    /// Stops accepting, unlinks the socket, closes setup connections and
    /// drains the arena within its timeout. Idempotent.
    pub fn shutdown(&mut self) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
        let connections = std::mem::take(&mut *self.connections.lock().expect("connections poisoned"));
        for (stream, _) in &connections {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        for (_, thread) in connections {
            let _ = thread.join();
        }
        let mut guard = self.producer.lock().expect("producer poisoned");
        guard.stop();
        let started = Instant::now();
        loop {
            match guard.poll_shutdown_ready() {
                Ok(true) => break,
                Ok(false) if started.elapsed() < self.drain_timeout => {
                    drop(guard);
                    std::thread::sleep(Duration::from_millis(20));
                    guard = self.producer.lock().expect("producer poisoned");
                }
                Ok(false) => {
                    eprintln!("jackstay-net publication: the arena did not drain within the timeout");
                    break;
                }
                Err(e) => {
                    eprintln!("jackstay-net publication: shutdown needs recovery: {e}");
                    break;
                }
            }
        }
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The largest width or height republished; VP9 allows 65536, but a frame
/// that size would be 16 GiB of BGRA.
pub const MAX_DIMENSION: u32 = 16384;

/// Bytes in a `width` x `height` BGRA frame, refusing an empty or oversized
/// one. Sizes come from the peer, so nothing here may overflow.
pub fn frame_bytes(width: u32, height: u32) -> Result<usize, PublishError> {
    let size = PublishError::Size { width, height };
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(size);
    }
    (width as usize)
        .checked_mul(4)
        .and_then(|row| row.checked_mul(height as usize))
        .ok_or(size)
}

fn accept_loop(listener: UnixListener, offer: Offer, producer: Producer, connections: Connections, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let Ok(handle) = stream.try_clone() else { continue };
                let producer = producer.clone();
                let offer = offer.clone();
                let spawned = std::thread::Builder::new()
                    .name("jackstay-net-publish-setup".into())
                    .spawn(move || {
                        // macOS accepted sockets inherit the listener's O_NONBLOCK.
                        if stream.set_nonblocking(false).is_err() {
                            return;
                        }
                        let accepted = match handshake::accept(stream, &offer, None, &[]) {
                            Ok(accepted) => accepted,
                            Err(e) => {
                                eprintln!("jackstay-net publication: track handshake failed: {e}");
                                return;
                            }
                        };
                        let video = accepted.admissions.iter().any(|a| a.id == VIDEO && a.refusal.is_none());
                        // Notices hold the incarnation's doorbell; keep them while serving.
                        let _notices = accepted.notices;
                        if video && let Err(e) = serve_cpu_with_doorbell(accepted.media, producer, accepted.video_bell) {
                            eprintln!("jackstay-net publication: setup connection ended: {e}");
                        }
                    });
                if let Ok(thread) = spawned {
                    let mut connections = connections.lock().expect("connections poisoned");
                    connections.retain(|(_, thread)| !thread.is_finished());
                    connections.push((handle, thread));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                eprintln!("jackstay-net publication: accept: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_sizes_are_checked() {
        assert_eq!(frame_bytes(1280, 720).unwrap(), 1280 * 720 * 4);
        assert_eq!(frame_bytes(MAX_DIMENSION, MAX_DIMENSION).unwrap(), 16384 * 16384 * 4);
        for (w, h) in [(0, 720), (1280, 0), (MAX_DIMENSION + 1, 1), (1, u32::MAX)] {
            assert!(matches!(frame_bytes(w, h), Err(PublishError::Size { .. })), "{w}x{h}");
        }
    }
}
