//! Raw H.264 TCP video source (scrcpy-server `raw_stream=true`).

use std::time::{Duration, Instant};

use device_farm_protocol::frame::VideoNal;
use tokio::{io::AsyncReadExt, sync::mpsc, task::JoinHandle};

use crate::splitter::NalSplitter;

/// Consume raw H.264 from a TCP socket and forward Annex-B NALs into `tx`.
///
/// Retries every 500 ms on connect/read failure and exits as soon as `tx`'s
/// receiver is gone, even while waiting to connect or blocked on a read.
pub fn spawn_tcp_source(addr: String, tx: mpsc::Sender<VideoNal>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let started = Instant::now();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let connected = tokio::select! {
                _ = tx.closed() => return,
                result = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::TcpStream::connect(&addr),
                ) => result,
            };
            match connected {
                Ok(Ok(mut stream)) => {
                    let _ = stream.set_nodelay(true);
                    tracing::info!(%addr, "raw TCP stream connected");
                    let mut splitter = NalSplitter::new();
                    loop {
                        let read = tokio::select! {
                            _ = tx.closed() => return,
                            result = stream.read(&mut buf) => result,
                        };
                        match read {
                            Ok(0) => break,
                            Ok(n) => {
                                for nal in splitter.feed(&buf[..n]) {
                                    let video = VideoNal {
                                        data: nal.data,
                                        pts_us: started.elapsed().as_micros() as u64,
                                        is_keyframe: nal.is_keyframe,
                                    };
                                    if tx.send(video).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(%err, %addr, "raw TCP stream read error");
                                break;
                            }
                        }
                    }
                    tracing::warn!(%addr, "raw TCP stream ended; reconnecting");
                }
                Ok(Err(err)) => tracing::warn!(%err, %addr, "raw TCP connect failed"),
                Err(_) => tracing::warn!(%addr, "raw TCP connect timed out"),
            }
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    #[tokio::test]
    async fn splits_nals_reconnects_and_keeps_pts_monotonic() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, mut rx) = mpsc::channel::<VideoNal>(16);
        let handle = spawn_tcp_source(addr, tx);

        let first: Vec<u8> = [
            &[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e][..],
            &[0, 0, 1, 0x68, 0xce][..],
            &[0, 0, 0, 1, 0x65, 0x88, 0x84][..],
            &[0, 0, 1][..],
        ]
        .concat();
        let (mut conn, _) = listener.accept().await.unwrap();
        // Split inside a start code to exercise chunk boundaries.
        conn.write_all(&first[..2]).await.unwrap();
        conn.write_all(&first[2..]).await.unwrap();

        let mut got = Vec::new();
        while got.len() < 3 {
            let video = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            got.push(video);
        }
        assert_eq!(got[0].data, vec![0x67, 0x42, 0x00, 0x1e]);
        assert!(!got[0].is_keyframe);
        assert_eq!(got[1].data, vec![0x68, 0xce]);
        assert_eq!(got[2].data, vec![0x65, 0x88, 0x84]);
        assert!(got[2].is_keyframe);

        drop(conn);
        let (mut conn, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let second: Vec<u8> = [
            &[0, 0, 0, 1, 0x65, 0xaa][..],
            &[0, 0, 1, 0x41, 0xbb][..],
            &[0, 0, 1][..],
        ]
        .concat();
        conn.write_all(&second).await.unwrap();

        let mut later = Vec::new();
        while later.len() < 2 {
            let video = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            later.push(video);
        }
        assert_eq!(later[0].data, vec![0x65, 0xaa]);
        assert!(later[0].is_keyframe);
        assert_eq!(later[1].data, vec![0x41, 0xbb]);
        assert!(later[1].pts_us >= got[2].pts_us);

        drop(rx);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn exits_when_receiver_drops_while_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::channel::<VideoNal>(4);
        let handle = spawn_tcp_source(addr, tx);
        let (_conn, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(rx);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }
}
