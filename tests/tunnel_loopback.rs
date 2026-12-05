//! Run HTTP/2 with `node tests/fixtures/tunnel-loopback.mjs` and HTTP/3 with
//! `uv run tests/fixtures/tunnel-http3.py`. Set CRONET_154_LIBRARY for a
//! dynamic build, or pass `--features static-link` for a configured static build.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use libcronet::{BidirectionalConn, CronetError, NaiveClient, NaiveClientConfig};

#[test]
#[ignore = "run through the HTTP/2 or HTTP/3 loopback fixture"]
fn connect_lifecycle() {
    // Bound the entire test, including waits for native callbacks and shutdown.
    let (done, result) = mpsc::channel();
    let worker = thread::spawn(move || {
        exercise_tunnels();
        done.send(()).unwrap();
    });
    if let Err(mpsc::RecvTimeoutError::Timeout) = result.recv_timeout(Duration::from_secs(45)) {
        panic!("local CONNECT lifecycle timed out");
    }
    worker.join().unwrap();
}

fn exercise_tunnels() {
    if !libcronet::sys::STATIC_LINKED {
        let path = std::env::var("CRONET_154_LIBRARY").expect("path to the native library");
        unsafe { libcronet::sys::load_library(&path) }.unwrap();
    }
    let address = format!("127.0.0.1:{}", std::env::var("CRONET_TEST_PORT").unwrap());
    let protocol = std::env::var("CRONET_TEST_PROTOCOL").unwrap();
    let quic_enabled = match protocol.as_str() {
        "h2" => false,
        "h3" => true,
        other => panic!("unexpected test protocol {other:?}"),
    };
    let config = NaiveClientConfig {
        server_address: address.clone(),
        server_name: Some(address.clone()),
        trusted_root_certificates: Some(std::env::var("CRONET_TEST_CA").unwrap()),
        quic_enabled,
        ..Default::default()
    };
    let mut client = NaiveClient::new(config.clone()).unwrap();
    client.start().unwrap();

    let response = get_status(&client, &address, &protocol);
    if !quic_enabled {
        assert_windows(&response, 128 << 20, 64 << 20);
        let mut custom = NaiveClient::new(NaiveClientConfig {
            receive_window: 32 << 20,
            ..config
        })
        .unwrap();
        custom.start().unwrap();
        assert_windows(
            &get_status(&custom, &address, &protocol),
            32 << 20,
            16 << 20,
        );
        custom.close().unwrap();
    }

    {
        let mut conn = client.dial("echo.test:443").unwrap();
        assert_eq!(conn.handshake().unwrap(), 200);
        let (mut rx, mut tx, _cancel) = conn.into_split().unwrap();
        let message = b"split stream";
        for _ in 0..10 {
            tx.write_all(message).unwrap();
        }
        tx.shutdown().unwrap();
        tx.shutdown().unwrap();
        assert_eq!(tx.write(b"x").unwrap_err().kind(), ErrorKind::BrokenPipe);
        let mut data = Vec::new();
        rx.read_to_end(&mut data).unwrap();
        assert_eq!(data, message.repeat(10));
        assert_eq!(rx.read(&mut [0]).unwrap(), 0);
    }

    {
        let mut conn = client.dial("reject.test:443").unwrap();
        for _ in 0..2 {
            assert!(matches!(conn.handshake(), Err(CronetError::BadStatus(s)) if s == "407"));
        }
        for error in [
            conn.read(&mut [0]).unwrap_err(),
            conn.write(b"x").unwrap_err(),
        ] {
            assert!(
                matches!(error.get_ref().and_then(|e| e.downcast_ref::<CronetError>()),
                Some(CronetError::BadStatus(s)) if s == "407")
            );
        }
        assert!(matches!(conn.into_split(), Err(CronetError::BadStatus(s)) if s == "407"));
    }

    {
        let conn = client.dial_and_handshake("idle.test:443").unwrap();
        let (mut rx, _tx, cancel) = conn.into_split().unwrap();
        let (started, ready) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let read = thread::spawn(move || {
            started.send(()).unwrap();
            finished.send(rx.read(&mut [0])).unwrap();
        });
        ready.recv().unwrap();
        assert!(matches!(
            result.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        cancel.cancel();
        cancel.cancel();
        let error = result.recv().unwrap().unwrap_err();
        read.join().unwrap();
        assert!(matches!(
            error
                .get_ref()
                .and_then(|e| e.downcast_ref::<CronetError>()),
            Some(CronetError::Canceled)
        ));
    }
    #[cfg(feature = "tokio")]
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(exercise_async_tunnels(&client));
    client.close().unwrap();
    client.close().unwrap();
}

#[cfg(feature = "tokio")]
async fn exercise_async_tunnels(client: &NaiveClient) {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Poll once with a real task waker, then cancel the future at Pending.
    async fn pending_once(future: impl Future) {
        let mut future = std::pin::pin!(future);
        poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    assert!(
        tokio::time::timeout(
            Duration::from_millis(25),
            client.dial_async("no-headers.test:443")
        )
        .await
        .is_err()
    );
    assert!(matches!(client.dial_async("reject.test:443").await,
        Err(CronetError::BadStatus(status)) if status == "407"));

    let mut conn = client.dial_async("echo.test:443").await.unwrap();
    // The native read survives this future and its one-byte destination.
    pending_once(conn.read(&mut [0])).await;
    let (mut reader, mut writer) = tokio::io::split(conn);
    let payload: Vec<u8> = (0..180_000).map(|n| (n % 251) as u8).collect();
    let send = async {
        for chunk in payload.chunks(73).take(9) {
            writer.write_all(chunk).await?;
        }
        writer.write_all(&payload[73 * 9..]).await?;
        writer.flush().await?;
        writer.shutdown().await?;
        writer.shutdown().await?;
        assert_eq!(
            writer.write(b"x").await.unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        Ok::<_, std::io::Error>(())
    };
    let receive = async {
        let mut received = Vec::new();
        reader.read_to_end(&mut received).await?;
        assert_eq!(received, payload);
        assert_eq!(reader.read(&mut [0]).await?, 0);
        Ok(())
    };
    tokio::try_join!(send, receive).unwrap();

    let mut idle = client.dial_async("idle.test:443").await.unwrap();
    pending_once(idle.read(&mut [0])).await;
    idle.close().await;
    let err = idle.read(&mut [0]).await.unwrap_err();
    assert!(matches!(
        err.get_ref().and_then(|e| e.downcast_ref::<CronetError>()),
        Some(CronetError::Canceled)
    ));

    // Drop both directions with a native buffer outstanding, then immediately
    // shut down the client. Teardown must keep the engine and buffer alive.
    let mut abandoned = client.dial_async("idle.test:443").await.unwrap();
    pending_once(abandoned.read(&mut [0])).await;
    abandoned.write_all(b"pending").await.unwrap();
}

fn get_status(client: &NaiveClient, address: &str, protocol: &str) -> HashMap<String, String> {
    let mut conn = BidirectionalConn::new(&client.engine().unwrap().stream_engine());
    let mut headers = HashMap::new();
    if protocol == "h3" {
        // NaiveClient::dial sets this for CONNECT. This raw GET needs it too.
        headers.insert("-force-quic".into(), "true".into());
    }
    conn.start(
        "GET",
        &format!("https://{address}/status"),
        &headers,
        0,
        true,
    )
    .unwrap();
    let response = conn.wait_for_headers().unwrap();
    assert_eq!(response[":status"], "200");
    assert_eq!(response["x-loopback-alpn"], protocol);
    let mut body = String::new();
    conn.read_to_string(&mut body).unwrap();
    assert_eq!(body, "local response");
    response
}

fn assert_windows(headers: &HashMap<String, String>, connection: u32, stream: u32) {
    assert_eq!(headers["x-connection-window"], connection.to_string());
    assert_eq!(headers["x-stream-window"], stream.to_string());
}
