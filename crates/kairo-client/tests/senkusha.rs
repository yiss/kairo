//! Senkusha probe test: the real UDP 9297 probe against the mock console's
//! Senkusha responder.

use std::time::Duration;

use kairo_client::probe_senkusha;
use kairo_core::Target;
use kairo_mock::{MockConfig, MockConsole};

#[test]
fn senkusha_probe_against_mock_console() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug"))
        .is_test(true)
        .try_init();
    let cfg = MockConfig::default();
    let mock = MockConsole::start(cfg.clone()).expect("start mock console");
    std::thread::sleep(Duration::from_millis(150));

    let result = probe_senkusha("127.0.0.1", Target::Ps4_10).expect("senkusha probe");
    assert_eq!(result.mtu_in, 1454, "inbound MTU");
    assert_eq!(result.mtu_out, 1454, "outbound MTU");
    assert!(
        result.rtt_us > 0,
        "RTT should be measured, got {}",
        result.rtt_us
    );

    drop(mock);
}
