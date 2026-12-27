//! End-to-end test: the real client against the in-process mock console.
//!
//! Covers session request, CTRL handshake + PIN, Takion handshake,
//! BIG/BANG/STREAMINFO, encrypted video frames and OpenH264 decoding.

use std::time::{Duration, Instant};

use kairo_client::{ConnectConfig, Event, Session, VideoEvent};
use kairo_core::{Target, VideoProfile};
use kairo_media::audio::AudioDecoder;
use kairo_media::{OpenH264Decoder, VideoDecoder};
use kairo_mock::{MockConfig, MockConsole};

#[test]
fn full_session_against_mock_console() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug"))
        .is_test(true)
        .try_init();
    // Send enough frames for the 80 ms (8-frame) audio jitter prefill to
    // release audio events before the mock disconnects.
    let cfg = MockConfig {
        frames: 12,
        ..MockConfig::default()
    };
    let mock = MockConsole::start(cfg.clone()).expect("start mock console");
    // Give the listener threads a moment to bind.
    std::thread::sleep(Duration::from_millis(150));

    let connect = ConnectConfig {
        host: "127.0.0.1".into(),
        target: Target::Ps4_10,
        regist_key: cfg.regist_key,
        morning: cfg.morning,
        video_profile: VideoProfile::default(),
        enable_dualsense: false,
        enable_keyboard: true,
        enable_idr_on_fec_failure: true,
        mtu: 1454,
        rtt_ms: 1,
        connect_timeout: Duration::from_secs(5),
        psn: None,
    };
    let session = Session::connect(connect).expect("spawn session");
    let mut decoder = OpenH264Decoder::new().expect("decoder");
    let mut audio_decoder: Option<AudioDecoder> = None;
    let mut audio_packets_decoded = 0u64;
    let mut audio_samples = 0usize;
    let mut audio_peak = 0i16;

    let mut connected = false;
    let mut pin_requests = 0;
    let mut frames = 0u64;
    let mut decoded = 0u64;
    let mut audio_frames = 0u64;
    let mut disconnected_reason: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(20);

    while Instant::now() < deadline {
        let Some(event) = session.recv_timeout(Duration::from_millis(250)) else {
            continue;
        };
        match event {
            Event::PinRequest { incorrect } => {
                assert!(!incorrect, "first PIN prompt must not be marked incorrect");
                pin_requests += 1;
                session.send_pin(cfg.pin.clone());
            }
            Event::Connected {
                session_id,
                video_profiles,
                audio_header,
            } => {
                assert_eq!(session_id, cfg.session_id);
                assert_eq!(video_profiles.len(), 1);
                assert_eq!(video_profiles[0].width, cfg.width as u32);
                assert_eq!(video_profiles[0].height, cfg.height as u32);
                assert_eq!(audio_header.rate, 48000);
                connected = true;
            }
            Event::Video(VideoEvent::ProfileSwitched { header, .. }) => {
                decoder.reset();
                let _ = decoder.decode(&header);
            }
            Event::Video(VideoEvent::Frame { data, .. }) => {
                frames += 1;
                match decoder.decode(&data) {
                    Ok(Some(frame)) => {
                        assert_eq!(
                            (frame.width, frame.height),
                            (cfg.width as u32, cfg.height as u32)
                        );
                        assert_eq!(frame.rgba.len(), cfg.width * cfg.height * 4);
                        // The synthetic video is not black.
                        assert!(
                            frame
                                .rgba
                                .chunks_exact(4)
                                .any(|p| p[0] > 0 || p[1] > 0 || p[2] > 0)
                        );
                        decoded += 1;
                    }
                    Ok(None) => {}
                    Err(e) => panic!("decode failed: {e}"),
                }
            }
            Event::Audio(a) => {
                audio_frames += 1;
                let dec = audio_decoder
                    .get_or_insert_with(|| AudioDecoder::new(48000, 2).expect("opus decoder"));
                match a {
                    kairo_client::AudioEvent::Frame { data, .. } => {
                        let pcm = dec.decode_vec(&data).expect("decode Opus frame");
                        audio_packets_decoded += 1;
                        audio_samples += pcm.len() / 2;
                        audio_peak = audio_peak.max(pcm.iter().map(|s| s.abs()).max().unwrap_or(0));
                    }
                    kairo_client::AudioEvent::Conceal { .. } => {}
                }
            }
            Event::Disconnected { reason } => {
                disconnected_reason = Some(reason);
                break;
            }
            _ => {}
        }
    }

    assert_eq!(pin_requests, 1, "client must answer the PIN prompt");
    assert!(connected, "session must connect");
    assert_eq!(
        frames, cfg.frames as u64,
        "all mock frames must be received"
    );
    assert_eq!(decoded, cfg.frames as u64, "all mock frames must decode");
    assert!(audio_frames > 0, "mock audio should be received");
    assert!(audio_packets_decoded > 0, "mock Opus audio should decode");
    assert!(
        audio_samples >= 480,
        "decoded PCM should contain audio frames"
    );
    assert!(
        audio_peak > 1000,
        "decoded tone should be audible, peak {audio_peak}"
    );
    let reason = disconnected_reason.expect("mock console should disconnect");
    assert!(
        reason.contains("Mock console"),
        "unexpected reason: {reason}"
    );
    mock.stop();
}
