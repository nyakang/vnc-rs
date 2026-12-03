use crate::client::connection::VncClient;
use crate::{PixelFormat, VncEncoding, VncError, VncEvent, VncLimits, X11Event};
use std::time::Duration;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::time::timeout;

async fn connected(encodings: Vec<VncEncoding>) -> (VncClient, DuplexStream) {
    let (stream, mut server) = duplex(4096);
    server.write_u16(80).await.unwrap();
    server.write_u16(60).await.unwrap();
    server
        .write_all(&Vec::<u8>::from(PixelFormat::rgba()))
        .await
        .unwrap();
    server.write_u32(0).await.unwrap();
    let count = encodings.len();
    let client = VncClient::new(
        stream,
        true,
        Some(PixelFormat::rgba()),
        encodings,
        VncLimits::default(),
    )
    .await
    .unwrap();
    let mut initial = vec![0; 35 + 4 * count];
    server.read_exact(&mut initial).await.unwrap();
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::SetResolution(_)
    ));
    (client, server)
}

async fn event(client: &VncClient) -> VncEvent {
    timeout(Duration::from_secs(1), client.recv_event())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn continuous_support_requires_confirmation_and_end_resets_enabled_state() {
    let (client, mut server) = connected(vec![
        VncEncoding::ContinuousUpdatesPseudo,
        VncEncoding::Raw,
        VncEncoding::DesktopSizePseudo,
    ])
    .await;
    assert!(!client.supports_continuous_updates());
    assert!(matches!(
        client.set_continuous_updates(true).await,
        Err(VncError::ContinuousUpdatesUnavailable)
    ));
    assert!(timeout(Duration::from_millis(20), server.read_u8())
        .await
        .is_err());
    server.write_u8(150).await.unwrap();
    assert!(matches!(
        event(&client).await,
        VncEvent::EndOfContinuousUpdates
    ));
    assert!(client.supports_continuous_updates());
    client.set_continuous_updates(true).await.unwrap();
    let mut enable = [0; 10];
    server.read_exact(&mut enable).await.unwrap();
    assert_eq!(enable, [150, 1, 0, 0, 0, 0, 0, 80, 0, 60]);
    assert!(client.continuous_updates_enabled());
    client.input(X11Event::FullRefresh).await.unwrap();
    server.read_exact(&mut enable).await.unwrap();
    assert_eq!(enable, [3, 0, 0, 0, 0, 0, 0, 80, 0, 60]);
    // Legacy resize, fragmented across all header bytes.
    let mut resize = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 100, 0, 90];
    resize.extend_from_slice(&(-223i32).to_be_bytes());
    for byte in resize {
        server.write_u8(byte).await.unwrap();
        tokio::task::yield_now().await;
    }
    assert!(
        matches!(event(&client).await, VncEvent::SetResolution(s) if (s.width,s.height)==(100,90))
    );
    assert!(matches!(
        event(&client).await,
        VncEvent::FramebufferUpdateComplete
    ));
    client.set_continuous_updates(true).await.unwrap();
    server.read_exact(&mut enable).await.unwrap();
    assert_eq!(enable, [150, 1, 0, 0, 0, 0, 0, 100, 0, 90]);
    server.write_u8(150).await.unwrap();
    assert!(matches!(
        event(&client).await,
        VncEvent::EndOfContinuousUpdates
    ));
    assert!(!client.continuous_updates_enabled());
    // A caller falling back to polling still uses the current framebuffer.
    client.input(X11Event::Refresh).await.unwrap();
    server.read_exact(&mut enable).await.unwrap();
    assert_eq!(enable, [3, 1, 0, 0, 0, 0, 0, 100, 0, 90]);
    client.close().await.unwrap();
    let (reconnected, _) = connected(vec![VncEncoding::ContinuousUpdatesPseudo]).await;
    assert!(!reconnected.supports_continuous_updates());
    assert!(!reconnected.continuous_updates_enabled());
    reconnected.close().await.unwrap();
}

#[tokio::test]
async fn unsupported_server_keeps_polling_and_unsolicited_extension_is_rejected() {
    let (client, mut server) = connected(vec![VncEncoding::Raw]).await;
    client.input(X11Event::Refresh).await.unwrap();
    let mut request = [0; 10];
    server.read_exact(&mut request).await.unwrap();
    assert_eq!(request[0..2], [3, 1]);
    server.write_u8(150).await.unwrap();
    assert!(matches!(event(&client).await, VncEvent::Error(_)));
    client.close().await.unwrap();
}

#[tokio::test]
async fn continuous_pseudo_is_not_accepted_as_a_pixel_rectangle() {
    let (client, mut server) = connected(vec![VncEncoding::ContinuousUpdatesPseudo]).await;
    let mut rectangle = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1];
    rectangle.extend_from_slice(&(-313i32).to_be_bytes());
    server.write_all(&rectangle).await.unwrap();
    assert!(matches!(event(&client).await, VncEvent::Error(_)));
    client.close().await.unwrap();
}
