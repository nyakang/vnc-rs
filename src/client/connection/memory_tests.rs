use crate::client::connection::VncClient;
use crate::event_memory::DECODED_PIXEL_BUDGET;
use crate::{ClientKeyEvent, PixelFormat, VncEncoding, VncEvent, VncLimits, X11Event};
use std::time::Duration;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

#[tokio::test]
async fn retained_pixels_block_next_decode_without_blocking_input_or_close() {
    let (stream, mut server) = duplex(4096);
    server.write_u16(4096).await.unwrap();
    server.write_u16(4096).await.unwrap();
    server
        .write_all(&Vec::<u8>::from(PixelFormat::rgba()))
        .await
        .unwrap();
    server.write_u32(0).await.unwrap();
    let client = VncClient::new(
        stream,
        true,
        Some(PixelFormat::rgba()),
        vec![VncEncoding::Tight, VncEncoding::Raw],
        VncLimits::default(),
    )
    .await
    .unwrap();
    // ClientInit, SetPixelFormat, two SetEncodings, initial full request.
    server.read_exact(&mut [0; 43]).await.unwrap();
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::SetResolution(_)
    ));
    // A three-byte Tight fill expands to the entire 64 MiB pixel budget.
    server
        .write_all(&[
            0, 0, 0, 1, 0, 0, 0, 0, 16, 0, 16, 0, 0, 0, 0, 7, 0x80, 1, 2, 3,
        ])
        .await
        .unwrap();
    let first = timeout(Duration::from_secs(10), client.recv_event_with_lease())
        .await
        .unwrap()
        .unwrap();
    let (event, lease) = first.into_parts();
    assert_eq!(lease.as_ref().unwrap().bytes(), DECODED_PIXEL_BUDGET);
    assert!(matches!(event, VncEvent::RawImage(_, _)));
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::FramebufferUpdateComplete
    ));
    server
        .write_all(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 1, 2, 3, 255])
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(30), client.recv_event_with_lease())
            .await
            .is_err()
    );
    client
        .input(X11Event::KeyEvent(ClientKeyEvent {
            keycode: 65,
            down: true,
        }))
        .await
        .unwrap();
    let mut key = [0; 8];
    timeout(Duration::from_secs(1), server.read_exact(&mut key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 65]);
    timeout(Duration::from_secs(1), client.close())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), server.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    drop(event);
    drop(lease);
}

#[tokio::test]
async fn trle_tiles_share_one_rectangle_charge_and_preserve_update_order() {
    let (stream, mut server) = duplex(4096);
    server.write_u16(128).await.unwrap();
    server.write_u16(64).await.unwrap();
    server
        .write_all(&Vec::<u8>::from(PixelFormat::rgba()))
        .await
        .unwrap();
    server.write_u32(0).await.unwrap();
    let client = VncClient::new(
        stream,
        true,
        Some(PixelFormat::rgba()),
        vec![VncEncoding::Trle],
        VncLimits::default(),
    )
    .await
    .unwrap();
    server.read_exact(&mut [0; 39]).await.unwrap();
    client.recv_event().await.unwrap();
    server
        .write_all(&[
            0, 0, 0, 1, 0, 0, 0, 0, 0, 128, 0, 64, 0, 0, 0, 15, 1, 1, 2, 3, 1, 4, 5, 6,
        ])
        .await
        .unwrap();
    let mut leases = Vec::new();
    for x in [0, 64] {
        let (event, lease) = timeout(Duration::from_secs(1), client.recv_event_with_lease())
            .await
            .unwrap()
            .unwrap()
            .into_parts();
        assert!(
            matches!(event, VncEvent::RawImage(rect, pixels) if rect.x == x && pixels.len() == 64 * 64 * 4)
        );
        assert_eq!(lease.as_ref().unwrap().bytes(), 128 * 64 * 4);
        leases.push(lease);
    }
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::FramebufferUpdateComplete
    ));
    client.close().await.unwrap();
}

#[tokio::test]
async fn raw_zrle_tight_jpeg_and_cursor_leases_cover_decoded_pixels() {
    use flate2::{write::ZlibEncoder, Compression};
    use image::{codecs::jpeg::JpegEncoder, ColorType, ImageEncoder};
    use std::io::Write;

    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
    zlib.write_all(&[1, 1, 2, 3]).unwrap();
    let compressed = zlib.finish().unwrap();
    let mut zrle = (compressed.len() as u32).to_be_bytes().to_vec();
    zrle.extend(compressed);
    let mut jpeg = Vec::new();
    JpegEncoder::new(&mut jpeg)
        .write_image(&[1, 2, 3], 1, 1, ColorType::Rgb8.into())
        .unwrap();
    let len = jpeg.len();
    assert!(len < 16384);
    let mut tight_jpeg = vec![0x90, (len as u8 & 0x7f) | 0x80, (len >> 7) as u8];
    tight_jpeg.extend(jpeg);
    for (encoding, body) in [
        (VncEncoding::Raw, vec![1, 2, 3, 255]),
        (VncEncoding::Tight, vec![0x80, 1, 2, 3]),
        (VncEncoding::Tight, tight_jpeg),
        (VncEncoding::Zrle, zrle),
        (VncEncoding::CursorPseudo, vec![1, 2, 3, 255, 0x80]),
    ] {
        let (stream, mut server) = duplex(4096);
        server.write_u16(1).await.unwrap();
        server.write_u16(1).await.unwrap();
        server
            .write_all(&Vec::<u8>::from(PixelFormat::rgba()))
            .await
            .unwrap();
        server.write_u32(0).await.unwrap();
        let client = VncClient::new(
            stream,
            true,
            Some(PixelFormat::rgba()),
            vec![encoding],
            VncLimits::default(),
        )
        .await
        .unwrap();
        server.read_exact(&mut [0; 39]).await.unwrap();
        client.recv_event().await.unwrap();
        let mut update = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1];
        update.extend(u32::from(encoding).to_be_bytes());
        update.extend(body);
        server.write_all(&update).await.unwrap();
        let (event, lease) = timeout(Duration::from_secs(1), client.recv_event_with_lease())
            .await
            .unwrap()
            .unwrap()
            .into_parts();
        let lease = lease.unwrap();
        let metrics = lease.metrics();
        assert_eq!(lease.bytes(), 4);
        match event {
            VncEvent::RawImage(_, pixels) | VncEvent::SetCursor(_, pixels) => {
                assert_eq!(pixels.len(), 4)
            }
            other => panic!("unexpected event kind {:?}", std::mem::discriminant(&other)),
        }
        assert!(matches!(
            client.recv_event().await.unwrap(),
            VncEvent::FramebufferUpdateComplete
        ));
        assert_eq!(metrics.snapshot().current_bytes, 4);
        drop(lease);
        assert_eq!(metrics.snapshot().current_bytes, 0);
        assert_eq!(metrics.snapshot().peak_bytes, 4);
        client.close().await.unwrap();
    }
}
