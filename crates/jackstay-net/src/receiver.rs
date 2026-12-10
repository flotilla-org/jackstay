//! The receiving half: decodes what arrives over the link and republishes it
//! as a local Jackstay CPU source ([`crate::republish`]).
//!
//! The link's peer speaks first: its hello, then ours, then both sides run
//! the same codec decision. The publication is bound when the first codec
//! configuration arrives, sized from it. Frames wait for a keyframe after a
//! start, a sequence gap or a decode error, and each wait sends one keyframe
//! request. Republished frames keep the source's sequence and carry its
//! timestamp mapped onto this host's clock by the ping estimate (or this
//! host's time until the first pong).
//!
//! Threads: the caller's thread reads media, decodes and publishes (libvpx
//! is synchronous); a control writer sends the target, pings once a second
//! and forwards keyframe requests; a control reader takes the pongs; a
//! maintenance thread polls the arena's cleanup.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use jackstay::acquisition::arena::{ArenaConfig, PublishOutcome};
use jackstay_graph::{ChromaPolicy, Codec, CodecCapabilities, CodecDecision, Target, decide};

use crate::{
    clock::{ClockEstimator, Estimate, Sample},
    convert::Rgb,
    link::LinkStream,
    republish::{self, Publication, PublishError},
    scope::Scope,
    vp9::{self, Decoder},
    wire::{self, CodecConfig, FrameBody, Hello, Kind, Message, Op, Role, flags},
};

#[derive(Debug, thiserror::Error)]
pub enum ReceiverError {
    #[error("publication: {0}")]
    Publish(#[from] PublishError),
    #[error("vp9: {0}")]
    Vp9(#[from] vp9::Vp9Error),
    #[error("wire: {0}")]
    Wire(#[from] wire::WireError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("codec decision: {0}")]
    Decision(#[from] jackstay_graph::DecisionError),
    #[error("decided on {0:?}, which this receiver cannot decode")]
    Codec(Codec),
    #[error("peer configured {got:?} but the decision was {want:?}")]
    Mismatch {
        got: (Codec, jackstay_graph::Chroma),
        want: (Codec, jackstay_graph::Chroma),
    },
    #[error("peer sent {0:?} where a hello was expected")]
    BadHello(Kind),
    #[error("peer token does not match the export grant")]
    Token,
    #[error("link closed before the peer's hello")]
    NoHello,
}

#[derive(Debug, Clone)]
pub struct ReceiverConfig {
    /// Where to bind the republished source. Must not exist.
    pub publish: PathBuf,
    /// The source label the republished offer carries.
    pub label: String,
    pub chroma_policy: ChromaPolicy,
    pub token: String,
    /// Sent to the peer once, at the start.
    pub target: Target,
    pub arena: ArenaConfig,
    /// Offer 4:4:4 (VP9 profile 1). The sender must offer it too.
    pub accept_444: bool,
    pub decoder_threads: u32,
}

impl ReceiverConfig {
    #[must_use]
    pub fn new(publish: PathBuf) -> Self {
        Self {
            label: publish.display().to_string(),
            publish,
            chroma_policy: ChromaPolicy::Prefer444,
            token: String::new(),
            target: Target {
                holding: Some(2),
                ..Target::default()
            },
            arena: ArenaConfig {
                resource_capacity: 8,
                retained_history: 2,
                producer_reserve: 1,
                payload_capacity: 0,
                memory_budget: 512 * 1024 * 1024,
                max_incarnations: 4,
                drain_timeout: Duration::from_secs(5),
            },
            accept_444: true,
            decoder_threads: std::thread::available_parallelism().map_or(2, |n| n.get().min(4)) as u32,
        }
    }

    fn capabilities(&self) -> CodecCapabilities {
        CodecCapabilities {
            vp9_420_software: true,
            vp9_444_software: self.accept_444,
            ..CodecCapabilities::default()
        }
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReceiverReport {
    pub decision: Option<CodecDecision>,
    pub frames_received: u64,
    pub frames_decoded: u64,
    pub frames_published: u64,
    pub frames_dropped_by_arena: u64,
    /// Frames skipped while waiting for a keyframe.
    pub frames_skipped: u64,
    pub decode_errors: u64,
    pub keyframe_requests: u64,
    pub configurations: u64,
    pub bytes_received: u64,
    pub clock: Option<Estimate>,
    /// Why the media loop ended.
    pub ended: String,
}

fn exchange_hello<S: LinkStream>(control: &S, config: &ReceiverConfig) -> Result<CodecDecision, ReceiverError> {
    let mut reader = control.try_clone_link()?;
    let peer = Message::read_from(&mut reader)?.ok_or(ReceiverError::NoHello)?;
    if peer.header.kind != Kind::Hello {
        return Err(ReceiverError::BadHello(peer.header.kind));
    }
    let peer: Hello = wire::json_body(&peer)?;
    if !wire::token_matches(&config.token, &peer.token) {
        return Err(ReceiverError::Token);
    }
    let mine = config.capabilities();
    let mut writer = control.try_clone_link()?;
    wire::json_message(
        Kind::Hello,
        0,
        &Hello {
            role: Role::Ingress,
            protocol_version: wire::VERSION,
            capabilities: mine,
            chroma_policy: config.chroma_policy,
            token: config.token.clone(),
        },
    )?
    .write_to(&mut writer)?;
    // Both ends decide with the sender's policy, so they agree.
    let decision = decide(peer.chroma_policy, peer.capabilities, mine)?;
    if decision.codec != Codec::Vp9 {
        return Err(ReceiverError::Codec(decision.codec));
    }
    Ok(decision)
}

/// Sends the target, then a clock ping once a second and each keyframe request.
fn control_writer<S: LinkStream>(
    mut writer: S,
    target: Target,
    pending_ping: Arc<Mutex<Option<u64>>>,
    keyframe_requests: mpsc::Receiver<()>,
    stop: Arc<AtomicBool>,
) {
    let mut seq = 0u64;
    let mut send = |kind: Kind, body: Vec<u8>, writer: &mut S| {
        seq += 1;
        Message::new(kind, seq, body).write_to(writer).is_ok()
    };
    let Ok(target) = serde_json::to_vec(&target) else { return };
    if !send(Kind::Target, target, &mut writer) {
        stop.store(true, Ordering::Relaxed);
        return;
    }
    let mut last_ping: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        if last_ping.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            last_ping = Some(Instant::now());
            let t1 = crate::host_now_ns();
            *pending_ping.lock().expect("ping poisoned") = Some(t1);
            if !send(Kind::ClockPing, wire::ClockPing { t1 }.encode(), &mut writer) {
                break;
            }
        }
        match keyframe_requests.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => {
                if !send(Kind::KeyframeRequest, Vec::new(), &mut writer) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    stop.store(true, Ordering::Relaxed);
}

/// Reads the peer's control messages: clock pongs feed the estimator.
fn control_reader<S: LinkStream>(
    mut reader: S,
    pending_ping: Arc<Mutex<Option<u64>>>,
    clock: Arc<Mutex<ClockEstimator>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        let Ok(Some(m)) = Message::read_from(&mut reader) else { break };
        if m.header.kind == Kind::ClockPong {
            let t4 = crate::host_now_ns();
            let Ok(pong) = wire::ClockPong::decode(&m.body) else { continue };
            if pending_ping.lock().expect("ping poisoned").take() == Some(pong.t1) {
                clock.lock().expect("clock poisoned").add(Sample {
                    t1: pong.t1,
                    t2: pong.t2,
                    t3: pong.t3,
                    t4,
                });
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
}

/// Runs the receiving half until the link closes or `stop` is set. `on_ready`
/// is called once, when the republished source is bound. Blocks the calling
/// thread.
pub fn run<S: LinkStream>(
    mut media: S,
    control: S,
    config: ReceiverConfig,
    stop: Arc<AtomicBool>,
    on_ready: Box<dyn FnOnce(&std::path::Path) + Send>,
) -> Result<ReceiverReport, ReceiverError> {
    let mut scope = Scope::new(stop.clone(), &media, &control)?;
    let mut report = ReceiverReport::default();

    // 1. hello in both directions, then the decision
    let decision = exchange_hello(&control, &config)?;
    report.decision = Some(decision.clone());

    // 2. control threads
    let clock = Arc::new(Mutex::new(ClockEstimator::default()));
    let pending_ping = Arc::new(Mutex::new(None));
    let (keyframe_tx, keyframe_rx) = mpsc::channel::<()>();
    {
        let writer = control.try_clone_link()?;
        let pending = pending_ping.clone();
        let stop = stop.clone();
        let target = config.target;
        scope.spawn("jackstay-net-recv-control-out", move || {
            control_writer(writer, target, pending, keyframe_rx, stop)
        })?;
    }
    {
        let pending = pending_ping.clone();
        let clock = clock.clone();
        let stop = stop.clone();
        scope.spawn("jackstay-net-recv-control-in", move || {
            control_reader(control, pending, clock, stop)
        })?;
    }

    // 3. the media loop; the publication appears with the first configuration
    let publication: Arc<Mutex<Option<Publication>>> = Arc::new(Mutex::new(None));
    {
        let publication = publication.clone();
        let stop = stop.clone();
        scope.spawn("jackstay-net-recv-maintain", move || {
            while !stop.load(Ordering::Relaxed) {
                if let Some(p) = publication.lock().expect("publication poisoned").as_mut() {
                    p.maintain();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })?;
    }
    let mut decoder = Decoder::new(config.decoder_threads)?;
    let mut pixels = Vec::new();
    let mut on_ready = Some(on_ready);
    let mut last_seq: Option<u64> = None;
    let mut waiting_for_keyframe = true;
    // Whether this wait for a keyframe has asked for one: one request each.
    let mut requested = false;
    let request_keyframe = |report: &mut ReceiverReport| {
        report.keyframe_requests += 1;
        let _ = keyframe_tx.send(());
    };
    let outcome = (|| -> Result<(), ReceiverError> {
        loop {
            if stop.load(Ordering::Relaxed) {
                report.ended = "stopped (control link or interrupt)".into();
                return Ok(());
            }
            let message = match Message::read_from(&mut media) {
                Ok(Some(m)) => m,
                Ok(None) => {
                    report.ended = "media link closed".into();
                    return Ok(());
                }
                Err(_) if stop.load(Ordering::Relaxed) => {
                    report.ended = "stopped (control link or interrupt)".into();
                    return Ok(());
                }
                Err(e) => {
                    // Keep the report: what arrived before the failure counts.
                    report.ended = format!("media link failed: {e}");
                    return Ok(());
                }
            };
            report.bytes_received += (message.body.len() + wire::HEADER_LEN) as u64;
            match message.header.kind {
                Kind::CodecConfig => {
                    let cfg: CodecConfig = wire::json_body(&message)?;
                    if (cfg.codec, cfg.chroma) != (decision.codec, decision.chroma) {
                        return Err(ReceiverError::Mismatch {
                            got: (cfg.codec, cfg.chroma),
                            want: (decision.codec, decision.chroma),
                        });
                    }
                    republish::frame_bytes(cfg.width, cfg.height)?;
                    report.configurations += 1;
                    // A later configuration with another size needs nothing
                    // here: the decoder follows the stream, and publishing a
                    // frame of a new size reconfigures the arena.
                    let mut slot = publication.lock().expect("publication poisoned");
                    if slot.is_none() {
                        *slot = Some(Publication::bind(
                            &config.publish,
                            &config.label,
                            &config.arena,
                            cfg.width,
                            cfg.height,
                        )?);
                        drop(slot);
                        if let Some(ready) = on_ready.take() {
                            ready(&config.publish);
                        }
                    }
                }
                Kind::Frame => {
                    report.frames_received += 1;
                    let keyframe = message.header.flags & flags::KEYFRAME != 0;
                    let gap = last_seq.is_some_and(|s| message.header.seq != s + 1);
                    last_seq = Some(message.header.seq);
                    if keyframe {
                        waiting_for_keyframe = false;
                        requested = false;
                    } else if gap || waiting_for_keyframe {
                        if !requested {
                            request_keyframe(&mut report);
                            requested = true;
                        }
                        waiting_for_keyframe = true;
                        report.frames_skipped += 1;
                        continue;
                    }
                    if publication.lock().expect("publication poisoned").is_none() {
                        // A sender always configures before its first
                        // keyframe; a frame without one has nothing to decode
                        // with, so this is still a wait for a keyframe.
                        if !requested {
                            request_keyframe(&mut report);
                            requested = true;
                        }
                        waiting_for_keyframe = true;
                        report.frames_skipped += 1;
                        continue;
                    }
                    let body = FrameBody::decode(&message.body)?;
                    let ops = body.ops.len();
                    for (i, op) in body.ops.into_iter().enumerate() {
                        let Op::Video { access_unit, .. } = op;
                        // A bad op ends the frame: wait for a keyframe, and
                        // count the ops it leaves behind as skipped.
                        let mut resync = |e: &dyn std::fmt::Display, report: &mut ReceiverReport| {
                            report.decode_errors += 1;
                            report.frames_skipped += (ops - i - 1) as u64;
                            eprintln!("jackstay-net receiver: {e}");
                            waiting_for_keyframe = true;
                            requested = true;
                            request_keyframe(report);
                        };
                        let decoded = match decoder.decode(&access_unit, Rgb::Bgra, &mut pixels) {
                            Ok(Some(decoded)) => decoded,
                            Ok(None) => continue,
                            Err(e) => {
                                resync(&e, &mut report);
                                break;
                            }
                        };
                        report.frames_decoded += 1;
                        let timestamp = clock
                            .lock()
                            .expect("clock poisoned")
                            .estimate()
                            .map_or_else(crate::host_now_ns, |e| e.local_from_remote(body.descriptor.timestamp_ns));
                        let mut slot = publication.lock().expect("publication poisoned");
                        let p = slot.as_mut().expect("bound before any decode");
                        match p.publish(&pixels, decoded.width, decoded.height, body.descriptor.sequence, timestamp) {
                            Ok(PublishOutcome::Published { .. }) => report.frames_published += 1,
                            Ok(PublishOutcome::Dropped) => report.frames_dropped_by_arena += 1,
                            // A decoded size this side will not publish
                            // rejects the frame, like a decode error.
                            Err(e @ (PublishError::Size { .. } | PublishError::Short { .. })) => {
                                resync(&e, &mut report);
                                break;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                Kind::Hello | Kind::Target | Kind::Release | Kind::KeyframeRequest | Kind::ClockPing | Kind::ClockPong | Kind::Input => {}
            }
        }
    })();

    // 4. stop the threads, then the publication
    scope.finish();
    report.clock = clock.lock().expect("clock poisoned").estimate();
    if let Some(mut p) = publication.lock().expect("publication poisoned").take() {
        p.shutdown();
    }
    outcome.map(|()| report)
}
