//! The receiver against a sender played by hand, to steer it into the cases
//! a well-behaved sender rarely produces: a frame before any configuration,
//! a sequence gap, and an undecodable frame. Each wait for a keyframe sends
//! one request, and decoding resumes at the next keyframe.
#![cfg(all(unix, feature = "vp9"))]

use std::{
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use jackstay::{acquisition::arena::FrameDescriptor, model::PixelFormat};
use jackstay_graph::{Chroma, ChromaPolicy, Codec};
use jackstay_net::{
    receiver::{self, ReceiverConfig},
    vp9::{self, Encoder, EncoderConfig},
    wire::{self, CodecConfig, FrameBody, Hello, Kind, Message, Op, Rect, Role, flags},
};
use support::pattern;

mod support;

const W: u32 = 160;
const H: u32 = 96;

fn frame(seq: u64, access_unit: Vec<u8>, keyframe: bool) -> Message {
    let descriptor = FrameDescriptor {
        sequence: seq,
        width: W,
        height: H,
        stride: W * 4,
        pixel_format: PixelFormat::Bgra8Unorm as u32,
        ..Default::default()
    };
    let body = FrameBody {
        descriptor,
        ops: vec![Op::Video {
            rect: Rect {
                x: 0,
                y: 0,
                width: W,
                height: H,
            },
            stream_id: 1,
            plane_mask: 0,
            access_unit,
        }],
    };
    let mut m = Message::new(Kind::Frame, seq, body.encode());
    m.header.flags = if keyframe {
        flags::KEYFRAME | flags::CONFIG_CHANGED
    } else {
        flags::DISCARDABLE
    };
    m
}

fn config() -> Message {
    wire::json_message(
        Kind::CodecConfig,
        0,
        &CodecConfig {
            codec: Codec::Vp9,
            chroma: Chroma::Subsampled,
            full_range: false,
            bit_depth: 8,
            width: W,
            height: H,
            profile: EncoderConfig::profile(Chroma::Subsampled).into(),
            colour: (1, 13, 1),
            parameter_sets: Vec::new(),
        },
    )
    .unwrap()
}

#[test]
fn gaps_and_bad_frames_each_ask_for_one_keyframe() {
    let dir = std::env::temp_dir().join(format!("jsn-recv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (media, mut far_media) = UnixStream::pair().unwrap();
    let (control, mut far_control) = UnixStream::pair().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let receiver = {
        let stop = stop.clone();
        let config = ReceiverConfig::new(dir.join("r.sock"));
        std::thread::spawn(move || receiver::run(media, control, config, stop, Box::new(|_| {})))
    };

    // Our hello first, as a sender's; then the receiver's, the target and pings.
    wire::json_message(
        Kind::Hello,
        0,
        &Hello {
            role: Role::Egress,
            protocol_version: wire::VERSION,
            capabilities: vp9::capabilities(&EncoderConfig::default()),
            chroma_policy: ChromaPolicy::Prefer444,
            token: String::new(),
        },
    )
    .unwrap()
    .write_to(&mut far_control)
    .unwrap();
    let hello = Message::read_from(&mut far_control).unwrap().unwrap();
    assert_eq!(wire::json_body::<Hello>(&hello).unwrap().role, Role::Ingress);
    let (requests_tx, requests) = mpsc::channel();
    let control_reader = std::thread::spawn(move || {
        while let Ok(Some(m)) = Message::read_from(&mut far_control) {
            if m.header.kind == Kind::KeyframeRequest {
                requests_tx.send(()).unwrap();
            }
        }
    });
    let expect_requests = |n: usize| {
        let mut got = 0;
        while requests.recv_timeout(Duration::from_millis(300)).is_ok() {
            got += 1;
        }
        assert_eq!(got, n, "keyframe requests");
    };

    let mut encoder = Encoder::new(W, H, Chroma::Subsampled, &EncoderConfig::default()).unwrap();
    let mut encode = |seq: u64, key: bool| {
        let px = pattern(W, H, seq);
        let p = encoder
            .encode(&px, W * 4, PixelFormat::Bgra8Unorm as u32, (W, H), seq * 16_666_667, key)
            .unwrap()
            .remove(0);
        assert_eq!(p.keyframe, key);
        frame(seq, p.data, key)
    };

    // A delta before any configuration is skipped and asks for a keyframe.
    let early = encode(1, true);
    let mut early_delta = early.clone();
    early_delta.header.flags = flags::DISCARDABLE;
    early_delta.write_to(&mut far_media).unwrap();
    expect_requests(1);

    // Configure and decode a keyframe and two deltas.
    config().write_to(&mut far_media).unwrap();
    encode(2, true).write_to(&mut far_media).unwrap();
    encode(3, false).write_to(&mut far_media).unwrap();
    encode(4, false).write_to(&mut far_media).unwrap();
    expect_requests(0);

    // Seq 5 never arrives: 6 and 7 are skipped with one request between them.
    let _lost = encode(5, false);
    encode(6, false).write_to(&mut far_media).unwrap();
    encode(7, false).write_to(&mut far_media).unwrap();
    expect_requests(1);

    // The keyframe resumes decoding; then an undecodable frame asks again.
    config().write_to(&mut far_media).unwrap();
    encode(8, true).write_to(&mut far_media).unwrap();
    encode(9, false).write_to(&mut far_media).unwrap();
    frame(10, vec![0xff; 40], false).write_to(&mut far_media).unwrap();
    expect_requests(1);
    encode(11, false).write_to(&mut far_media).unwrap();
    config().write_to(&mut far_media).unwrap();
    encode(12, true).write_to(&mut far_media).unwrap();
    expect_requests(0);

    drop(far_media);
    let report = receiver.join().unwrap().unwrap();
    stop.store(true, Ordering::Relaxed);
    let _ = control_reader.join();
    // Decoded: 2, 3, 4, 8, 9, 12. Skipped: 1 (no configuration), 6, 7, 11.
    assert_eq!(report.frames_received, 11);
    assert_eq!(report.frames_decoded, 6, "{report:?}");
    assert_eq!(report.frames_published, 6, "{report:?}");
    assert_eq!(report.frames_skipped, 4, "{report:?}");
    assert_eq!(report.decode_errors, 1);
    assert_eq!(report.keyframe_requests, 3);
    assert_eq!(report.ended, "media link closed");
    assert!(!dir.join("r.sock").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
