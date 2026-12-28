//! Bounded loopback responses for an origin that caps open-ended ranges.
use super::super::verified_marker_path;
use super::{
    Duration, Path, Phase, SyncProgress, TempDir, download_attempt_single, download_bytes,
    recording_download,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

// A raw ACC header passes the no-digest cache check even with just 100 bytes.
// Transport must establish completeness before that check or marker creation.
fn archive() -> Vec<u8> {
    let mut body: Vec<u8> = (0..300).map(|i| i as u8).collect();
    body[..4].copy_from_slice(&0u32.to_le_bytes());
    body[4..8].copy_from_slice(&1u32.to_le_bytes());
    body[8..12].copy_from_slice(&288u32.to_le_bytes());
    body
}

/// Each response specifies the expected Range, returned Content-Range, and body.
/// An empty string omits that header. Poll both sides together so an early
/// return also drops the listener, including during a failing regression.
async fn resume(
    dest: &Path,
    replies: &[(&str, &str, &[u8])],
    send_length: bool,
    progress: &SyncProgress,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/blocks.acc", listener.local_addr().unwrap());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut served = 0;
    let mirror = async {
        for &(expected, returned, body) in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut headers = BufReader::new(&mut stream).lines();
            let mut range = String::new();
            while let Some(line) = headers.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: ") {
                    range = value.to_owned();
                }
            }
            assert_eq!(range, expected);
            let status = if returned.is_empty() {
                "200 OK"
            } else {
                "206 Partial Content"
            };
            let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
            if !returned.is_empty() {
                head.push_str(&format!("Content-Range: {returned}\r\n"));
            }
            if send_length {
                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            served += 1;
            stream
                .write_all(format!("{head}\r\n").as_bytes())
                .await
                .unwrap();
            let _ = stream.write_all(body).await;
        }
        std::future::pending::<()>().await;
    };
    let result = tokio::select! {
        () = mirror => unreachable!(),
        result = download_attempt_single(&client, &url, dest, None, progress) => result,
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("resume timed out"),
    };
    assert_eq!(served, replies.len(), "{result:?}");
    result
}

#[tokio::test]
async fn download_resume_follows_short_206_windows_to_the_declared_total() {
    let body = archive();
    for send_length in [true, false] {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("blocks.acc");
        std::fs::write(&dest, &body[..100]).unwrap();
        let progress = recording_download();
        resume(
            &dest,
            &[
                ("bytes=100-", "bytes 100-199/300", &body[100..200]),
                ("bytes=200-", "bytes 200-299/300", &body[200..]),
            ],
            send_length,
            &progress,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        let bytes = download_bytes(&progress, Some(300));
        assert_eq!(bytes.first(), Some(&100));
        assert!(bytes.contains(&200));
        assert_eq!(bytes.last(), Some(&300));
        assert!(bytes.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(
            progress
                .events()
                .iter()
                .filter(|e| e.phase == Phase::VerifyingDownload)
                .count(),
            1
        );
        assert!(verified_marker_path(&dest).is_file());
    }
}

#[tokio::test]
async fn download_resume_rejects_inconsistent_206_before_completion() {
    let body = archive();
    for (returned, send_length) in [
        ("bytes 100-200/201", true),  // Content-Length is only 100
        ("bytes 100-200/201", false), // connection closes after 100 bytes
        ("bytes 100-198/199", false), // one byte beyond the stated range
        ("bytes 100-199/199", true),  // last offset must be below total
        ("bytes 100-99/300", true),
        ("bytes 100-199/68719476737", true), // 64 GiB + 1
        ("bytes 99-198/300", true),
    ] {
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("blocks.acc");
        std::fs::write(&dest, &body[..100]).unwrap();
        let progress = recording_download();
        let result = resume(
            &dest,
            &[("bytes=100-", returned, &body[100..200])],
            send_length,
            &progress,
        )
        .await;
        assert!(result.is_err(), "accepted {returned}, length={send_length}");
        assert!(!verified_marker_path(&dest).exists());
    }
}

#[tokio::test]
async fn download_resume_rejects_changed_total_between_206_windows() {
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("blocks.acc");
    let body = archive();
    std::fs::write(&dest, &body[..100]).unwrap();
    let progress = recording_download();
    let result = resume(
        &dest,
        &[
            ("bytes=100-", "bytes 100-199/300", &body[100..200]),
            ("bytes=200-", "bytes 200-299/301", &body[200..]),
        ],
        true,
        &progress,
    )
    .await;
    assert!(result.is_err());
    assert!(!verified_marker_path(&dest).exists());
    assert!(progress.events().iter().all(|e| e.done <= 200));
}

#[tokio::test]
async fn download_resume_replaces_old_prefix_on_later_200() {
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("blocks.acc");
    let body = archive();
    let mut old = body.clone();
    old[12..200].fill(0x42);
    std::fs::write(&dest, &old[..100]).unwrap();
    let progress = recording_download();
    resume(
        &dest,
        &[
            ("bytes=100-", "bytes 100-199/300", &old[100..200]),
            ("bytes=200-", "", &body),
        ],
        true,
        &progress,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    let bytes = download_bytes(&progress, Some(300));
    assert!(bytes.windows(2).any(|w| w == [200, 0]), "{bytes:?}");
    assert_eq!(bytes.last(), Some(&300));
    assert!(verified_marker_path(&dest).is_file());
}

#[tokio::test]
async fn download_resume_unknown_total_needs_fresh_get_without_digest() {
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("blocks.acc");
    let body = archive();
    std::fs::write(&dest, &body[..100]).unwrap();
    let progress = recording_download();
    resume(
        &dest,
        &[
            ("bytes=100-", "bytes 100-199/*", &body[100..200]),
            ("", "", &body),
        ],
        true,
        &progress,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert!(progress.events().iter().all(|e| e.total != Some(200)));
    assert!(
        progress
            .events()
            .iter()
            .any(|e| e.done == 0 && e.total == Some(300))
    );
    assert!(verified_marker_path(&dest).is_file());
}
