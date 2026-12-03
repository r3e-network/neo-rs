//! Handling for deprecated alert messages and peer reject notifications.

use super::RemoteNode;
use neo_cryptography::Hex;
use tracing::{trace, warn};

impl RemoteNode {
    /// Maximum payload size accepted for alert and reject messages before
    /// dropping them.
    const MAX_NOTICE_PAYLOAD_BYTES: usize = 4 * 1024;
    /// Maximum number of bytes logged from such a payload to avoid log spam.
    const MAX_NOTICE_LOG_BYTES: usize = 256;

    /// Handles reject messages from peers.
    /// Reject messages indicate protocol violations or refused operations.
    pub(super) fn on_reject(&mut self, data: &[u8]) {
        // The body is written to the log, and a peer may send one after every
        // message it dislikes.
        if data.len() > Self::MAX_NOTICE_PAYLOAD_BYTES {
            warn!(
                target: "neo",
                endpoint = %self.endpoint,
                bytes = data.len(),
                limit = Self::MAX_NOTICE_PAYLOAD_BYTES,
                "peer sent an oversized reject message; ignoring the body"
            );
            return;
        }

        warn!(
            target: "neo",
            endpoint = %self.endpoint,
            reason = %reject_reason(data),
            "peer sent reject message"
        );
    }

    /// Handles alert messages from peers.
    /// Alert commands are deprecated on N3, so we validate and drop them.
    pub(super) fn on_alert(&mut self, data: &[u8]) {
        if data.is_empty() {
            trace!(
                target: "neo",
                endpoint = %self.endpoint,
                "dropping empty alert payload"
            );
            return;
        }

        if data.len() > Self::MAX_NOTICE_PAYLOAD_BYTES {
            warn!(
                target: "neo",
                endpoint = %self.endpoint,
                bytes = data.len(),
                limit = Self::MAX_NOTICE_PAYLOAD_BYTES,
                "dropping oversized alert payload"
            );
            return;
        }

        let summary = Self::summarize_payload(data);
        warn!(
            target: "neo",
            endpoint = %self.endpoint,
            bytes = data.len(),
            message = %summary,
            "peer sent deprecated alert command; ignoring message"
        );
    }

    fn summarize_payload(payload: &[u8]) -> String {
        let capture_len = payload.len().min(Self::MAX_NOTICE_LOG_BYTES);
        let slice = &payload[..capture_len];
        let mut summary = match std::str::from_utf8(slice) {
            Ok(text) => text
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
                .collect::<String>()
                .trim()
                .to_string(),
            Err(_) => format!("0x{}", Hex::encode(slice)),
        };

        if payload.len() > capture_len {
            summary.push_str("...");
        }

        summary
    }
}

/// The text logged for a reject message: everything after the command byte.
fn reject_reason(data: &[u8]) -> String {
    if data.len() > 1 {
        RemoteNode::summarize_payload(&data[1..])
    } else if !data.is_empty() {
        format!("Command 0x{:02x} rejected", data[0])
    } else {
        "Unknown rejection".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{RemoteNode, reject_reason};

    #[test]
    fn reject_reason_is_bounded() {
        let mut data = vec![0x03u8];
        data.extend(std::iter::repeat_n(b'x', 1 << 20));

        assert_eq!(
            reject_reason(&data).len(),
            RemoteNode::MAX_NOTICE_LOG_BYTES + 3
        );
        assert_eq!(reject_reason(&[0x03]), "Command 0x03 rejected");
        assert_eq!(reject_reason(&[]), "Unknown rejection");
    }

    #[test]
    fn summarize_alert_payload_strips_control_chars() {
        let payload = b"Node alert:\nRestart\x07 now";
        let summary = RemoteNode::summarize_payload(payload);
        assert_eq!(summary, "Node alert:\nRestart now");
    }

    #[test]
    fn summarize_alert_payload_serializes_binary_as_hex() {
        let payload = [0xFFu8, 0x00, 0x34, 0xAB];
        let summary = RemoteNode::summarize_payload(&payload);
        assert_eq!(summary, "0xff0034ab");
    }

    #[test]
    fn summarize_alert_payload_truncates_output() {
        let payload = vec![b'a'; RemoteNode::MAX_NOTICE_LOG_BYTES + 8];
        let summary = RemoteNode::summarize_payload(&payload);
        assert!(summary.ends_with("..."));
        assert_eq!(
            summary.len(),
            RemoteNode::MAX_NOTICE_LOG_BYTES + 3,
            "appends ellipsis when payload is longer than capture window"
        );
    }
}
