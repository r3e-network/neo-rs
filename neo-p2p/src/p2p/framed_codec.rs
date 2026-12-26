use super::error::{P2PError, P2PResult};
use super::message::PAYLOAD_MAX_SIZE;
use super::{MessageCommand, MessageFlags};
use bytes::{BufMut, Bytes, BytesMut};
use neo_primitives::codec::var_int::{encoded_len, read_var_int_prefix, write_var_int};
use neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;
use tokio_util::codec::{Decoder, Encoder};

const FRAME_HEADER_LEN: usize = 2;

/// Neo P2P message codec for flags + command + var-bytes payload frames.
#[derive(Clone, Debug)]
pub struct NeoMessageCodec {
    max_payload_size: usize,
}

impl NeoMessageCodec {
    /// Creates a codec that rejects frames whose payload exceeds `max_payload_size` bytes.
    pub fn new(max_payload_size: usize) -> Self {
        Self { max_payload_size }
    }

    /// Returns the configured default maximum payload size.
    pub fn max_payload_size(&self) -> usize {
        self.max_payload_size
    }

    /// Decodes a single frame enforcing `effective_max` tightened by per-command wire bounds.
    pub fn decode_with_max_payload(
        &mut self,
        src: &mut BytesMut,
        effective_max: usize,
    ) -> P2PResult<Option<Bytes>> {
        self.decode_with_max_payload_and_handshake(src, effective_max, true)
    }

    /// Decodes a single frame enforcing `effective_max` and handshake-aware per-command wire bounds.
    pub fn decode_with_max_payload_and_handshake(
        &mut self,
        src: &mut BytesMut,
        effective_max: usize,
        handshake_complete: bool,
    ) -> P2PResult<Option<Bytes>> {
        if src.len() < FRAME_HEADER_LEN + 1 {
            return Ok(None);
        }

        let Some((payload_length, varint_len)) = read_var_int_prefix(&src[FRAME_HEADER_LEN..])
        else {
            return Ok(None);
        };

        let command_limit =
            command_wire_max_payload(src[1], src[0], effective_max, handshake_complete);
        if payload_length > command_limit as u64 {
            return Err(P2PError::invalid_message(format!(
                "Payload length {payload_length} exceeds maximum {command_limit}"
            )));
        }

        let payload_length = usize::try_from(payload_length).map_err(|_| {
            P2PError::invalid_message(format!(
                "Payload length {payload_length} exceeds maximum {command_limit}"
            ))
        })?;
        let frame_len = FRAME_HEADER_LEN
            .checked_add(varint_len)
            .and_then(|len| len.checked_add(payload_length))
            .ok_or_else(|| P2PError::invalid_message("Frame length overflow".to_string()))?;

        if src.len() < frame_len {
            return Ok(None);
        }

        let frame = src.split_to(frame_len);
        if varint_len == encoded_len(payload_length as u64) {
            return Ok(Some(frame.freeze()));
        }

        let mut message = Vec::with_capacity(
            FRAME_HEADER_LEN + encoded_len(payload_length as u64) + payload_length,
        );
        message.extend_from_slice(&frame[..FRAME_HEADER_LEN]);
        write_var_int(payload_length as u64, &mut message);
        message.extend_from_slice(&frame[FRAME_HEADER_LEN + varint_len..]);
        Ok(Some(Bytes::from(message)))
    }
}

fn command_payload_budget(
    command: MessageCommand,
    handshake_complete: bool,
    default_max: usize,
) -> usize {
    let cap = match command {
        MessageCommand::Transaction => MAX_TRANSACTION_SIZE,
        MessageCommand::Version => 8 * 1024,
        MessageCommand::Verack
        | MessageCommand::GetAddr
        | MessageCommand::Mempool
        | MessageCommand::FilterClear
        | MessageCommand::Reject
        | MessageCommand::Alert => 0,
        MessageCommand::Ping
        | MessageCommand::Pong
        | MessageCommand::GetHeaders
        | MessageCommand::GetBlockByIndex
        | MessageCommand::GetBlocks => 64,
        MessageCommand::FilterAdd => 1024,
        MessageCommand::FilterLoad | MessageCommand::Addr => 64 * 1024,
        MessageCommand::Inv | MessageCommand::GetData | MessageCommand::NotFound => 32 * 1024,
        MessageCommand::Block
        | MessageCommand::Headers
        | MessageCommand::MerkleBlock
        | MessageCommand::Extensible => {
            if handshake_complete {
                default_max
            } else {
                16 * 1024
            }
        }
        MessageCommand::Unknown(_) => {
            if handshake_complete {
                4 * 1024
            } else {
                0
            }
        }
    };
    if !handshake_complete {
        cap.min(16 * 1024).min(default_max)
    } else {
        cap.min(default_max)
    }
}

pub(crate) fn command_max_uncompressed_payload_size(
    command: MessageCommand,
    handshake_complete: bool,
) -> usize {
    command_payload_budget(command, handshake_complete, PAYLOAD_MAX_SIZE)
}

fn command_wire_max_payload(
    command_byte: u8,
    flags_byte: u8,
    default_max: usize,
    handshake_complete: bool,
) -> usize {
    let Ok(command) = MessageCommand::from_byte(command_byte) else {
        return 0;
    };
    if !handshake_complete && !command.is_known() {
        return 0;
    }
    let compressed = MessageFlags::from_byte(flags_byte).is_compressed();
    let uncompressed_cap = command_payload_budget(command, handshake_complete, default_max);
    if command == MessageCommand::Transaction && compressed {
        uncompressed_cap + (uncompressed_cap / 255) + 64
    } else {
        uncompressed_cap
    }
}

impl Default for NeoMessageCodec {
    fn default() -> Self {
        Self::new(PAYLOAD_MAX_SIZE)
    }
}

impl Decoder for NeoMessageCodec {
    type Item = Bytes;
    type Error = P2PError;

    fn decode(&mut self, src: &mut BytesMut) -> P2PResult<Option<Self::Item>> {
        self.decode_with_max_payload(src, self.max_payload_size)
    }
}

impl Encoder<&[u8]> for NeoMessageCodec {
    type Error = P2PError;

    fn encode(&mut self, item: &[u8], dst: &mut BytesMut) -> P2PResult<()> {
        dst.reserve(item.len());
        dst.put_slice(item);
        Ok(())
    }
}

#[cfg(test)]
#[path = "framed_codec_tests.rs"]
mod tests;
