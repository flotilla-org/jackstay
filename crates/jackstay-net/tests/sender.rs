//! The sender against a synthetic CPU publication, with this test playing
//! the receiving half by hand: the hello and decision, codec configuration
//! before keyframes, decodable frames that match the source, keyframe
//! requests and clock pings.
#![cfg(all(unix, feature = "vp9"))]

use std::{
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use jackstay::{
    acquisition::arena::{ArenaConfig, FrameDescriptor},
    input::{Config, Operation, Outcome, Work},
    local::{self, Endpoint, Scope, Transport},
    model::PixelFormat,
};
use jackstay_graph::{Chroma, ChromaPolicy, Codec};
use jackstay_net::{
    convert::Rgb,
    sender::{self, SenderConfig},
    vp9::{self, Decoder, EncoderConfig},
    wire::{self, ClockPing, ClockPong, CodecConfig, FrameBody, Hello, Kind, Message, Op, Role, flags},
};
use jackstay_producer::{Builder, Frame, Producer};

/// Colour bars with a white block whose column follows the sequence.
fn pattern(width: u32, height: u32, sequence: u64) -> Vec<u8> {
    let block_x = (sequence as u32 * 16) % (width - 32);
    let mut px = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let bar = (x * 4 / width) as u8;
            let block = (block_x..block_x + 32).contains(&x) && (32..64).contains(&y);
            let (r, g, b) = if block {
                (250, 250, 250)
            } else {
                (bar * 60, 200 - bar * 40, 40 + bar * 50)
            };
            px.extend_from_slice(&[b, g, r, 255]);
        }
    }
    px
}

struct Synthetic {
    width: u32,
    height: u32,
    next: u64,
    last: Option<Instant>,
}

impl Producer for Synthetic {
    fn frame(&mut self) -> Option<Frame> {
        if self.last.is_some_and(|t| t.elapsed() < Duration::from_millis(16)) {
            return None;
        }
        self.last = Some(Instant::now());
        self.next += 1;
        Some(Frame {
            descriptor: FrameDescriptor {
                sequence: self.next,
                width: self.width,
                height: self.height,
                stride: self.width * 4,
                pixel_format: PixelFormat::Bgra8Unorm as u32,
                ..Default::default()
            },
            bytes: pattern(self.width, self.height, self.next),
        })
    }
    fn execute(&mut self, work: Work) -> Outcome {
        match work.operation {
            Operation::Cleanup { .. } => Outcome::Executed,
            Operation::Event(_) => Outcome::Unsupported,
        }
    }
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f64 {
    let sum: u64 = a.iter().zip(b).map(|(x, y)| u64::from(x.abs_diff(*y))).sum();
    sum as f64 / a.len() as f64
}

#[test]
fn sends_decodable_vp9_and_answers_control() {
    let (width, height) = (320, 192);
    let endpoint = Endpoint::new(Scope::User, &format!("jsn-sender-{}", std::process::id()), Transport::LocalStream).unwrap();
    let source = Builder::new(
        endpoint.clone(),
        ArenaConfig {
            resource_capacity: 6,
            retained_history: 2,
            producer_reserve: 1,
            payload_capacity: (width * height * 4) as usize,
            memory_budget: 64 << 20,
            max_incarnations: 4,
            drain_timeout: Duration::from_secs(5),
        },
        Config::default(),
        Synthetic {
            width,
            height,
            next: 0,
            last: None,
        },
    )
    .start()
    .unwrap();

    let (media, mut far_media) = UnixStream::pair().unwrap();
    let (control, mut far_control) = UnixStream::pair().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let sender = {
        let stream = local::connect(&endpoint).unwrap().into_stream();
        let stop = stop.clone();
        std::thread::spawn(move || sender::run(stream, media, control, SenderConfig::default(), stop))
    };

    // The receiving half's hello, after the sender's.
    let hello = Message::read_from(&mut far_control).unwrap().unwrap();
    assert_eq!(hello.header.kind, Kind::Hello);
    let hello: Hello = wire::json_body(&hello).unwrap();
    assert_eq!(hello.role, Role::Egress);
    assert!(hello.capabilities.vp9_420_software && !hello.capabilities.vp9_444_software);
    wire::json_message(
        Kind::Hello,
        0,
        &Hello {
            role: Role::Ingress,
            protocol_version: wire::VERSION,
            capabilities: vp9::capabilities(&EncoderConfig::default()),
            chroma_policy: ChromaPolicy::Prefer444,
            token: String::new(),
        },
    )
    .unwrap()
    .write_to(&mut far_control)
    .unwrap();
    // A clock ping is answered on the control stream.
    Message::new(Kind::ClockPing, 1, ClockPing { t1: 42 }.encode())
        .write_to(&mut far_control)
        .unwrap();
    let pong = Message::read_from(&mut far_control).unwrap().unwrap();
    assert_eq!(pong.header.kind, Kind::ClockPong);
    let pong = ClockPong::decode(&pong.body).unwrap();
    assert_eq!(pong.t1, 42);
    assert!(pong.t3 >= pong.t2);

    let mut decoder = Decoder::new(1).unwrap();
    let mut pixels = Vec::new();
    let mut config: Option<CodecConfig> = None;
    let (mut decoded_frames, mut keyframes, mut last_seq, mut requests) = (0, 0, 0, 0);
    let mut waiting_for_key = false;
    let mut requested_at = None;
    let started = Instant::now();
    while decoded_frames < 40 {
        assert!(started.elapsed() < Duration::from_secs(30), "too slow: {decoded_frames} frames");
        let m = Message::read_from(&mut far_media).unwrap().unwrap();
        match m.header.kind {
            Kind::CodecConfig => config = Some(wire::json_body(&m).unwrap()),
            Kind::Frame => {
                let key = m.header.flags & flags::KEYFRAME != 0;
                assert!(m.header.seq > last_seq, "sequence increases");
                let gap = last_seq != 0 && m.header.seq != last_seq + 1;
                last_seq = m.header.seq;
                if key {
                    keyframes += 1;
                    waiting_for_key = false;
                    let c = config.take().expect("a configuration precedes every keyframe");
                    assert_eq!(
                        (c.codec, c.chroma, c.width, c.height),
                        (Codec::Vp9, Chroma::Subsampled, width, height)
                    );
                    assert!(m.header.flags & flags::CONFIG_CHANGED != 0);
                    if let Some(at) = requested_at.take() {
                        assert!(decoded_frames <= at + 10, "the requested keyframe came late");
                    }
                } else {
                    assert!(m.header.flags & flags::DISCARDABLE != 0);
                    if gap || waiting_for_key {
                        // The sender dropped a delta under pressure (a slow
                        // test host): ask for a keyframe, as a receiver does.
                        if !waiting_for_key {
                            Message::new(Kind::KeyframeRequest, 2, Vec::new())
                                .write_to(&mut far_control)
                                .unwrap();
                            requests += 1;
                        }
                        waiting_for_key = true;
                        continue;
                    }
                }
                let body = FrameBody::decode(&m.body).unwrap();
                assert_eq!(m.header.timestamp_ns, body.descriptor.timestamp_ns);
                let Op::Video { access_unit, rect, .. } = &body.ops[0];
                assert_eq!((rect.width, rect.height), (width, height));
                let decoded = decoder.decode(access_unit, Rgb::Bgra, &mut pixels).unwrap().unwrap();
                assert_eq!((decoded.width, decoded.height), (width, height));
                let diff = mean_abs_diff(&pixels, &pattern(width, height, body.descriptor.sequence));
                assert!(diff < 6.0, "source sequence {}: diff {diff}", body.descriptor.sequence);
                decoded_frames += 1;
                if decoded_frames == 10 {
                    Message::new(Kind::KeyframeRequest, 2, Vec::new())
                        .write_to(&mut far_control)
                        .unwrap();
                    requests += 1;
                    requested_at = Some(decoded_frames);
                }
            }
            other => panic!("unexpected {other:?} on media"),
        }
    }
    assert!(keyframes >= 2, "the first frame and the requested one");
    assert!(requested_at.is_none(), "the requested keyframe never came");

    stop.store(true, Ordering::Relaxed);
    let report = sender.join().unwrap().unwrap();
    assert!(report.keyframe_requests >= 1 && report.keyframe_requests <= requests, "{report:?}");
    assert!(report.frames_sent >= 40 && report.keyframes >= 2, "{report:?}");
    assert_eq!(report.decision.unwrap().codec, Codec::Vp9);
    source.stop().unwrap();
}
