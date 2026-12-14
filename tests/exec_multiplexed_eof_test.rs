//! `start_exec` on a multiplexed stream that ends inside a frame must report an
//! error instead of ending as if the command had no output.
//!
//! Runs without a Docker daemon: a listener on a Unix socket answers the
//! upgrade, writes a body and closes the connection.
#![cfg(all(unix, feature = "pipe"))]

use bollard::container::LogOutput;
use bollard::exec::{StartExecOptions, StartExecResults};
use bollard::{Docker, API_DEFAULT_VERSION};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

/// Serves one upgraded `POST /exec/{id}/start` with a multiplexed stream whose
/// body is `body`, closes the connection, and collects what `start_exec` yields.
async fn collect(
    label: &str,
    body: &'static [u8],
) -> Vec<Result<LogOutput, bollard::errors::Error>> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{label}.sock"));
    let listener = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 1024];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).await.unwrap();
            req.extend_from_slice(&buf[..n]);
        }
        sock.write_all(
            b"HTTP/1.1 101 UPGRADED\r\n\
              Content-Type: application/vnd.docker.multiplexed-stream\r\n\
              Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
        )
        .await
        .unwrap();
        sock.write_all(body).await.unwrap();
        sock.shutdown().await.unwrap();
    });

    let docker =
        Docker::connect_with_unix(path.to_str().unwrap(), 10, API_DEFAULT_VERSION).unwrap();
    let options = StartExecOptions {
        tty: false,
        ..Default::default()
    };
    let started = docker.start_exec("x", Some(options)).await.unwrap();
    let StartExecResults::Attached { mut output, .. } = started else {
        panic!("detached");
    };
    let mut items = Vec::new();
    while let Some(item) = output.next().await {
        items.push(item);
    }
    items
}

fn assert_unexpected_eof(item: &Result<LogOutput, bollard::errors::Error>) {
    match item {
        Err(bollard::errors::Error::IOError { err }) => {
            assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof)
        }
        other => panic!("expected an unexpected EOF error, got {other:?}"),
    }
}

#[tokio::test]
async fn whole_frame_then_clean_eof_ends_normally() {
    let items = collect("whole", b"\x01\x00\x00\x00\x00\x00\x00\x05hello").await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(matches!(
        &items[0],
        Ok(LogOutput::StdOut { message }) if &message[..] == b"hello"
    ));
}

#[tokio::test]
async fn no_output_ends_normally() {
    assert!(collect("empty", b"").await.is_empty());
}

#[tokio::test]
async fn header_only_is_an_error() {
    let items = collect("header", b"\x01\x00\x00\x00\x00\x00\x00\x05").await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_unexpected_eof(&items[0]);
}

#[tokio::test]
async fn partial_header_is_an_error() {
    let items = collect("partial", b"\x01\x00\x00").await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_unexpected_eof(&items[0]);
}

#[tokio::test]
async fn truncated_payload_is_an_error() {
    let items = collect("short", b"\x01\x00\x00\x00\x00\x00\x00\x05he").await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_unexpected_eof(&items[0]);
}

#[tokio::test]
async fn frame_before_the_cut_is_still_delivered() {
    let items = collect(
        "after",
        b"\x01\x00\x00\x00\x00\x00\x00\x05hello\x02\x00\x00\x00\x00\x00\x00\x05he",
    )
    .await;
    assert_eq!(items.len(), 2, "{items:?}");
    assert!(matches!(
        &items[0],
        Ok(LogOutput::StdOut { message }) if &message[..] == b"hello"
    ));
    assert_unexpected_eof(&items[1]);
}
