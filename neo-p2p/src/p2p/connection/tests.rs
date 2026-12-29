use super::*;
use crate::p2p::ProtocolMessage;
use crate::p2p::payloads::ping_payload::PingPayload;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

async fn tcp_pair() -> Option<(TcpStream, TcpStream)> {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return None,
        Err(err) => panic!("bind listener: {err}"),
    };
    let addr = listener.local_addr().expect("listener addr");
    let client = TcpStream::connect(addr);
    let server = listener.accept();
    let (client_stream, server_stream) = tokio::join!(client, server);
    let client_stream = client_stream.expect("client stream");
    let (server_stream, _) = server_stream.expect("server stream");
    Some((client_stream, server_stream))
}

#[tokio::test]
async fn send_message_fails_when_connection_inactive() {
    let Some((client_stream, _server_stream)) = tcp_pair().await else {
        return;
    };
    let addr = "127.0.0.1:0".parse().expect("valid socket address");
    let mut connection = PeerConnection::from_channels_config(
        client_stream,
        addr,
        false,
        &ChannelsConfig::default(),
    );
    connection.set_state(ConnectionState::Disconnected);

    let ping = ProtocolMessage::Ping(PingPayload::create_with_nonce(0, 0));
    let message = NetworkMessage::new(ping);
    let result = connection.send_message(&message).await;

    assert!(matches!(
        result,
        Err(NetworkError::ConnectionError(msg)) if msg.contains("Connection not active")
    ));
}

#[tokio::test]
async fn from_channels_config_applies_frame_config() {
    let Some((client_stream, _server_stream)) = tcp_pair().await else {
        return;
    };
    let config = ChannelsConfig {
        write_timeout: Duration::from_millis(5),
        ..ChannelsConfig::default()
    };
    let addr = "127.0.0.1:0".parse().expect("valid socket address");
    let connection = PeerConnection::from_channels_config(client_stream, addr, false, &config);

    assert_eq!(connection.frame_config.write_timeout, config.write_timeout);
}

#[tokio::test]
async fn stats_updated_after_send() {
    let Some((client_stream, server_stream)) = tcp_pair().await else {
        return;
    };

    let addr = "127.0.0.1:0".parse().expect("valid socket address");

    // Set up server to receive
    let server_handle = tokio::spawn(async move {
        let mut connection = PeerConnection::from_channels_config(
            server_stream,
            addr,
            true,
            &ChannelsConfig::default(),
        );
        connection.receive_message(false).await.ok()
    });

    let mut connection = PeerConnection::from_channels_config(
        client_stream,
        addr,
        false,
        &ChannelsConfig::default(),
    );

    let initial_stats = connection.stats();

    let ping = ProtocolMessage::Ping(PingPayload::create_with_nonce(0, 0));
    let message = NetworkMessage::new(ping);

    // Send should work even though server isn't reading (TCP buffering)
    let _ = connection.send_message(&message).await;

    let stats_after_send = connection.stats();
    assert_eq!(
        stats_after_send.messages_sent,
        initial_stats.messages_sent + 1
    );

    // Clean up
    drop(connection);
    server_handle.abort();
}

#[tokio::test]
async fn flush_sends_buffered_small_message() {
    let Some((client_stream, server_stream)) = tcp_pair().await else {
        return;
    };
    let addr = "127.0.0.1:0".parse().expect("valid socket address");
    let mut client = PeerConnection::from_channels_config(
        client_stream,
        addr,
        false,
        &ChannelsConfig::default(),
    );
    let mut server =
        PeerConnection::from_channels_config(server_stream, addr, true, &ChannelsConfig::default());

    let message = NetworkMessage::new(ProtocolMessage::Ping(PingPayload::create_with_nonce(7, 77)));

    client.send_message(&message).await.expect("send buffers");
    client.flush().await.expect("flush writes buffered message");

    let received = tokio::time::timeout(Duration::from_secs(1), server.receive_message(false))
        .await
        .expect("server receive timed out")
        .expect("server receives flushed message");

    assert_ping(&received, 7, 77);
}

#[tokio::test]
async fn receive_message_preserves_second_frame_from_single_tcp_write() {
    let Some((client_stream, mut server_stream)) = tcp_pair().await else {
        return;
    };
    let addr = "127.0.0.1:0".parse().expect("valid socket address");
    let mut connection = PeerConnection::from_channels_config(
        client_stream,
        addr,
        false,
        &ChannelsConfig::default(),
    );

    let first = NetworkMessage::new(ProtocolMessage::Ping(PingPayload::create_with_nonce(
        11, 101,
    )));
    let second = NetworkMessage::new(ProtocolMessage::Ping(PingPayload::create_with_nonce(
        22, 202,
    )));
    let mut wire = first.to_bytes(false).expect("first message serializes");
    wire.extend(second.to_bytes(false).expect("second message serializes"));

    server_stream
        .write_all(&wire)
        .await
        .expect("server writes both frames together");

    let received_first = connection
        .receive_message(false)
        .await
        .expect("first frame");
    let received_second = connection
        .receive_message(false)
        .await
        .expect("second buffered frame");

    assert_ping(&received_first, 11, 101);
    assert_ping(&received_second, 22, 202);
    assert_eq!(connection.stats().messages_received, 2);
}

#[tokio::test]
async fn send_messages_batch_writes_every_frame_in_order_with_one_write_call() {
    let Some((client_stream, server_stream)) = tcp_pair().await else {
        return;
    };
    let addr = "127.0.0.1:0".parse().expect("valid socket address");
    let mut client = PeerConnection::from_channels_config(
        client_stream,
        addr,
        false,
        &ChannelsConfig::default(),
    );
    let mut server =
        PeerConnection::from_channels_config(server_stream, addr, true, &ChannelsConfig::default());

    let messages: Vec<NetworkMessage> = (1..=3u32)
        .map(|nonce| {
            NetworkMessage::new(ProtocolMessage::Ping(PingPayload::create_with_nonce(
                nonce,
                nonce * 10,
            )))
        })
        .collect();
    let expected_bytes: usize = messages
        .iter()
        .map(|message| message.to_bytes(false).expect("frame serializes").len())
        .sum();

    let before = client.stats();
    client
        .send_messages_batch(&messages)
        .await
        .expect("batch write succeeds");
    let after = client.stats();

    assert_eq!(after.messages_sent, before.messages_sent + 3);
    assert_eq!(after.direct_writes, before.direct_writes + 1);
    assert_eq!(after.buffered_writes, before.buffered_writes);
    assert_eq!(after.bytes_sent, before.bytes_sent + expected_bytes as u64);

    for nonce in 1..=3u32 {
        let received = tokio::time::timeout(Duration::from_secs(1), server.receive_message(false))
            .await
            .expect("server receive timed out")
            .expect("server receives batched frame");
        assert_ping(&received, nonce, nonce * 10);
    }
}

#[tokio::test]
async fn send_messages_batch_rejects_inactive_connection() {
    let Some((client_stream, _server_stream)) = tcp_pair().await else {
        return;
    };
    let addr = "127.0.0.1:0".parse().expect("valid socket address");
    let mut connection = PeerConnection::from_channels_config(
        client_stream,
        addr,
        false,
        &ChannelsConfig::default(),
    );
    connection.set_state(ConnectionState::Disconnected);
    let messages = [NetworkMessage::new(ProtocolMessage::Ping(
        PingPayload::create_with_nonce(0, 0),
    ))];

    let result = connection.send_messages_batch(&messages).await;

    assert!(matches!(
        result,
        Err(NetworkError::ConnectionError(msg)) if msg.contains("Connection not active")
    ));
}

#[tokio::test]
async fn send_messages_batch_with_no_messages_does_not_write() {
    let Some((client_stream, _server_stream)) = tcp_pair().await else {
        return;
    };
    let addr = "127.0.0.1:0".parse().expect("valid socket address");
    let mut connection = PeerConnection::from_channels_config(
        client_stream,
        addr,
        false,
        &ChannelsConfig::default(),
    );
    let before = connection.stats();

    connection
        .send_messages_batch(&[])
        .await
        .expect("empty batch is a no-op");

    let after = connection.stats();
    assert_eq!(after.messages_sent, before.messages_sent);
    assert_eq!(after.direct_writes, before.direct_writes);
    assert_eq!(after.bytes_sent, before.bytes_sent);
}

#[test]
fn connection_stats_default() {
    let stats = ConnectionStats::default();
    assert_eq!(stats.messages_sent, 0);
    assert_eq!(stats.messages_received, 0);
    assert_eq!(stats.bytes_sent, 0);
    assert_eq!(stats.bytes_received, 0);
}

#[test]
fn offload_decode_covers_large_and_compressed_frames() {
    let mut small_plain = vec![crate::MessageFlags::NONE.to_byte(); 128];
    assert!(!should_offload_decode(&small_plain));
    small_plain[0] = crate::MessageFlags::COMPRESSED.to_byte();
    assert!(should_offload_decode(&small_plain));
    let large_plain = vec![crate::MessageFlags::NONE.to_byte(); 64 * 1024 + 1];
    assert!(should_offload_decode(&large_plain));
}

fn assert_ping(message: &NetworkMessage, height: u32, nonce: u32) {
    match &message.payload {
        ProtocolMessage::Ping(payload) => {
            assert_eq!(payload.last_block_index, height);
            assert_eq!(payload.nonce, nonce);
        }
        other => panic!("expected ping payload, got {other:?}"),
    }
}
