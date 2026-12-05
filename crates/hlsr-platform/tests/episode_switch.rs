//! Проверки протокола и моста присутствия для переключения эпизодов Ghosting из главного меню.

use hlsr_platform::game_presence::protocol::{
    self, Message, encode_episode_switching, encode_episodes, parse_line,
};
use hlsr_platform::game_presence::{BridgeOptions, GamePresenceBridge};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[test]
fn parses_valid_and_rejects_invalid_episode_switch() {
    for target in ["hl2", "ep1", "ep2"] {
        let line = format!(
            r#"{{"v":1,"type":"episode.switch","session":"0123456789abcdef","target":"{target}"}}"#
        );
        let parsed = parse_line(&line).expect("валидный episode.switch");
        assert_eq!(
            parsed,
            Message::EpisodeSwitch {
                session: "0123456789abcdef".to_owned(),
                target: target.to_owned(),
            }
        );
        assert!(parsed.to_chat().is_none());
    }

    let bad_target =
        r#"{"v":1,"type":"episode.switch","session":"0123456789abcdef","target":"ep3"}"#;
    assert_eq!(parse_line(bad_target).unwrap_err(), "BAD_TARGET");

    let extra_field =
        r#"{"v":1,"type":"episode.switch","session":"0123456789abcdef","target":"ep1","x":1}"#;
    assert_eq!(parse_line(extra_field).unwrap_err(), "UNKNOWN_FIELD:x");

    let eps = encode_episodes(true, false, true);
    assert!(eps.ends_with('\n'));
    assert!(eps.contains(r#""type":"episodes""#));
    assert!(eps.contains(r#""ep1":true"#));
    assert!(eps.contains(r#""ep2":false"#));
    assert!(eps.contains(r#""canSwitch":true"#));

    let switching = encode_episode_switching("ep1");
    assert!(switching.ends_with('\n'));
    assert!(switching.contains(r#""type":"episode.switching""#));
    assert!(switching.contains(r#""target":"ep1""#));
}

#[tokio::test]
async fn bridge_exchanges_episodes_and_episode_switch() {
    let token = "a".repeat(64);
    let session = "0123456789abcdef";
    let switched: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let slot: Arc<std::sync::OnceLock<std::sync::Weak<GamePresenceBridge>>> =
        Arc::new(std::sync::OnceLock::new());

    let bridge = GamePresenceBridge::new(BridgeOptions {
        platform: Some(hlsr_core::js::Platform::Linux),
        token: Some(token.clone()),
        on_game_ready: Some({
            let slot = slot.clone();
            Arc::new(move || {
                if let Some(b) = slot.get().and_then(std::sync::Weak::upgrade) {
                    b.send_episodes(true, false, true);
                }
            })
        }),
        on_episode_switch: Some({
            let switched = switched.clone();
            let slot = slot.clone();
            Arc::new(move |target: &str| {
                switched.lock().unwrap().push(target.to_owned());
                if let Some(b) = slot.get().and_then(std::sync::Weak::upgrade) {
                    b.send_episode_switching(target);
                }
            })
        }),
        ..BridgeOptions::default()
    });
    let _ = slot.set(Arc::downgrade(&bridge));
    bridge.start();

    let port = bridge.endpoint().port.expect("TCP port on Linux");
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let hello = format!(
        r#"{{"v":{},"type":"hello","token":"{token}","session":"{session}"}}"#,
        protocol::PROTOCOL_VERSION
    ) + "\n";
    write_half.write_all(hello.as_bytes()).await.unwrap();

    // Expect discord ack and episodes status
    let mut got_episodes = false;
    for _ in 0..3 {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if line.contains(r#""type":"episodes""#) {
            assert!(line.contains(r#""ep1":true"#));
            assert!(line.contains(r#""ep2":false"#));
            assert!(line.contains(r#""canSwitch":true"#));
            got_episodes = true;
            break;
        }
    }
    assert!(got_episodes, "episodes status must be sent after hello");

    let req = format!(
        r#"{{"v":{},"type":"episode.switch","session":"{session}","target":"ep1"}}"#,
        protocol::PROTOCOL_VERSION
    ) + "\n";
    write_half.write_all(req.as_bytes()).await.unwrap();

    let mut reply = String::new();
    reader.read_line(&mut reply).await.unwrap();
    assert!(reply.contains(r#""type":"episode.switching""#));
    assert!(reply.contains(r#""target":"ep1""#));
    assert_eq!(*switched.lock().unwrap(), vec!["ep1".to_owned()]);

    bridge.shutdown();
}
