//! Overlap one bounded NCSP frame read and decompression with ordered record decoding.

use crate::sync::ncsp::format::{TAG_EOF, TAG_SECTION4_STATE_FRAME};
use crate::sync::ncsp::state_snapshot::bootstrap::read_frame_after_tag;
use anyhow::{Context, Result, anyhow, bail};
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread;

fn reject_trailing_bytes(reader: &mut impl Read) -> Result<()> {
    let mut extra = [0u8; 1];
    match reader.read(&mut extra) {
        Ok(0) => Ok(()),
        Ok(_) => bail!("NCSP v3 package has trailing bytes after TAG_EOF"),
        Err(error) => Err(error).context("read NCSP v3 trailing bytes"),
    }
}

fn read_frames(mut reader: impl Read, frames: SyncSender<(u8, u8, Vec<u8>)>) -> Result<()> {
    let mut section = TAG_SECTION4_STATE_FRAME;
    loop {
        let mut tag = [0u8; 1];
        reader.read_exact(&mut tag)?;
        let tag = tag[0];
        if tag == TAG_EOF {
            return reject_trailing_bytes(&mut reader);
        }
        if tag < section {
            bail!("NCSP v3 out-of-order section tag {tag:#04x} after {section:#04x}");
        }
        section = tag;
        let (kind, raw) = read_frame_after_tag(&mut reader, tag)?;
        if frames.send((tag, kind, raw)).is_err() {
            return Ok(()); // The visitor already rejected an earlier frame.
        }
    }
}

/// Call after manifest and trust checks. Only the reader crosses a thread boundary.
pub(in crate::sync::ncsp) fn for_each_frame<R: Read + Send>(
    reader: R,
    mut visit: impl FnMut(u8, u8, Vec<u8>) -> Result<()>,
) -> Result<()> {
    thread::scope(|scope| {
        // Rendezvous before starting the next read. While the visitor works, the
        // producer can prepare one frame, with the existing compressed and raw caps.
        let (tx, rx) = sync_channel(0);
        let producer = thread::Builder::new()
            .name("ncsp-reader".into())
            .spawn_scoped(scope, move || read_frames(reader, tx))
            .context("start NCSP v3 frame reader")?;

        // Consume the receiver so it disconnects before join even on early return.
        // The first rejected frame takes precedence over a later read-ahead error.
        let consumed = catch_unwind(AssertUnwindSafe(|| {
            rx.into_iter()
                .try_for_each(|(tag, kind, raw)| visit(tag, kind, raw))
        }))
        .unwrap_or_else(|_| Err(anyhow!("NCSP v3 frame visitor panicked")));
        let read = producer
            .join()
            .unwrap_or_else(|_| Err(anyhow!("NCSP v3 frame reader panicked")));
        consumed.and(read)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::ncsp::format::{
        MAX_FRAME_UNCOMPRESSED_BYTES, TAG_SECTION5_ANCHOR_FRAME, TAG_SECTION7_TAIL_BLOCKS_FRAME,
        compress_payload, sha256_prefix4,
    };
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;

    fn frame(tag: u8, kind: u8, raw: &[u8]) -> Vec<u8> {
        let compressed = compress_payload(raw, 1).unwrap();
        let mut bytes = vec![tag, kind];
        bytes.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&sha256_prefix4(&compressed));
        bytes.extend_from_slice(&compressed);
        bytes
    }

    #[test]
    fn visits_verified_frames_in_order_and_requires_clean_eof() {
        let cases = [
            (TAG_SECTION4_STATE_FRAME, 0, b"one".to_vec()),
            (TAG_SECTION4_STATE_FRAME, 0, b"two".to_vec()),
            (TAG_SECTION5_ANCHOR_FRAME, 3, b"three".to_vec()),
            (TAG_SECTION7_TAIL_BLOCKS_FRAME, 0, b"four".to_vec()),
        ];
        let mut bytes: Vec<_> = cases
            .iter()
            .flat_map(|(t, k, v)| frame(*t, *k, v))
            .collect();
        let mut seen = Vec::new();
        assert!(for_each_frame(bytes.as_slice(), |_, _, _| Ok(())).is_err());
        bytes.push(TAG_EOF);
        for_each_frame(bytes.as_slice(), |tag, kind, raw| {
            seen.push((tag, kind, raw));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, cases);
        bytes.push(0);
        let err = for_each_frame(bytes.as_slice(), |_, _, _| Ok(())).unwrap_err();
        assert!(err.to_string().contains("trailing bytes"));
    }

    #[test]
    fn rejects_reversed_sections_before_payload_and_checks_each_frame() {
        let first = frame(TAG_SECTION5_ANCHOR_FRAME, 1, b"first");
        let valid = frame(TAG_SECTION5_ANCHOR_FRAME, 3, b"second");
        let mut bad_digest = valid.clone();
        bad_digest[10] ^= 1;
        let mut bad_length = valid.clone();
        bad_length[2..6].copy_from_slice(&7u32.to_le_bytes());
        let mut oversized = valid;
        oversized[6..10].copy_from_slice(&(MAX_FRAME_UNCOMPRESSED_BYTES as u32 + 1).to_le_bytes());
        for (second, message) in [
            (vec![TAG_SECTION4_STATE_FRAME], "out-of-order"),
            (bad_digest, "tag mismatch"),
            (bad_length, "length mismatch"),
            (oversized, "size limit"),
        ] {
            let bytes = [first.as_slice(), &second, &[TAG_EOF]].concat();
            let mut visits = 0;
            let err = for_each_frame(bytes.as_slice(), |_, _, _| {
                visits += 1;
                Ok(())
            })
            .unwrap_err();
            assert_eq!(visits, 1);
            assert!(err.to_string().contains(message), "{err}");
        }
    }

    #[test]
    fn early_rejection_joins_reader_with_only_one_frame_ahead() {
        struct Probe<'a> {
            remaining: &'a [u8],
            boundary: usize,
            ready: mpsc::Sender<()>,
        }
        impl Read for Probe<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.remaining.read(buf)?;
                if self.remaining.len() == self.boundary {
                    self.ready.send(()).unwrap();
                }
                Ok(n)
            }
        }

        let part = frame(TAG_SECTION4_STATE_FRAME, 0, b"state");
        let bytes = [part.as_slice(), &part, &part, &[TAG_EOF]].concat();
        let (ready, received) = mpsc::channel();
        let mut reader = Probe {
            remaining: &bytes,
            boundary: part.len() + 1,
            ready,
        };
        let err = for_each_frame(&mut reader, |_, _, _| {
            received.recv_timeout(Duration::from_secs(5))?;
            bail!("visitor rejected first frame")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "visitor rejected first frame");
        assert_eq!(reader.remaining.len(), reader.boundary);
    }

    #[test]
    fn visitor_error_precedes_a_later_stream_error() {
        let bytes = frame(TAG_SECTION4_STATE_FRAME, 0, b"state"); // Missing EOF.
        let err = for_each_frame(bytes.as_slice(), |_, _, _| bail!("invalid record")).unwrap_err();
        assert_eq!(err.to_string(), "invalid record");
    }

    #[test]
    fn panics_are_not_mistaken_for_a_clean_end_of_stream() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("reader")
            }
        }
        let err = for_each_frame(Broken, |_, _, _| Ok(())).unwrap_err();
        assert!(err.to_string().contains("reader panicked"));
        let bytes = frame(TAG_SECTION4_STATE_FRAME, 0, b"state");
        let err = for_each_frame(bytes.as_slice(), |_, _, _| panic!("visitor")).unwrap_err();
        assert!(err.to_string().contains("visitor panicked"));
    }
}
