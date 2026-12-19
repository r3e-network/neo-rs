//! Capability container implementation (mirrors `NodeCapability.cs`).

use neo_primitives::NodeCapabilityType;
use neo_primitives::codec::serializable::helper;
use neo_primitives::codec::{BinaryWriter, IoError, IoResult, MemoryReader, Serializable};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Maximum number of bytes allowed for unknown capability payloads (matches C# `UnknownCapability.MaxDataSize`).
pub const MAX_UNKNOWN_CAPABILITY_DATA: usize = 1024;

/// Describes the advertised features of a Neo node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeCapability {
    /// The node is listening on a TCP port.
    TcpServer {
        /// Listening TCP port.
        port: u16,
    },
    /// The node is listening on a WebSocket port.
    WsServer {
        /// Listening WebSocket port.
        port: u16,
    },
    /// The node disables peer-to-peer compression.
    DisableCompression,
    /// The node maintains the full current state.
    FullNode {
        /// Earliest block height retained by the full node.
        start_height: u32,
    },
    /// The node stores full historical blocks.
    ArchivalNode,
    /// Any capability not recognised by this implementation.
    Unknown {
        /// Capability type tag.
        ty: NodeCapabilityType,
        /// Opaque capability payload bytes.
        data: Vec<u8>,
    },
}

impl NodeCapability {
    /// Creates a TCP server capability descriptor.
    pub fn tcp_server(port: u16) -> Self {
        Self::TcpServer { port }
    }

    /// Creates a WebSocket server capability descriptor.
    pub fn ws_server(port: u16) -> Self {
        Self::WsServer { port }
    }

    /// Creates a full node capability descriptor.
    pub fn full_node(start_height: u32) -> Self {
        Self::FullNode { start_height }
    }

    /// Creates an archival node capability descriptor.
    pub fn archival_node() -> Self {
        Self::ArchivalNode
    }

    /// Creates a disable-compression capability descriptor.
    pub fn disable_compression() -> Self {
        Self::DisableCompression
    }

    /// Returns the capability type (including unknown identifiers).
    pub fn capability_type(&self) -> NodeCapabilityType {
        match self {
            Self::TcpServer { .. } => NodeCapabilityType::TcpServer,
            Self::WsServer { .. } => NodeCapabilityType::WsServer,
            Self::DisableCompression => NodeCapabilityType::DisableCompression,
            Self::FullNode { .. } => NodeCapabilityType::FullNode,
            Self::ArchivalNode => NodeCapabilityType::ArchivalNode,
            Self::Unknown { ty, .. } => *ty,
        }
    }

    fn ensure_zero_byte(reader: &mut MemoryReader, context: &str) -> IoResult<()> {
        let marker = reader.read_u8()?;
        if marker != 0 {
            return Err(IoError::invalid_data_with_context(
                "NodeCapability::deserialize",
                format!("{context} capability contains unexpected data"),
            ));
        }
        Ok(())
    }
}

/// Computes the serialized byte length of a slice of node capabilities.
pub fn node_capabilities_size(capabilities: &[NodeCapability]) -> usize {
    helper::get_var_size_serializable_slice(capabilities)
}

/// Serializes a list of node capabilities into `writer`.
pub fn serialize_node_capabilities(
    capabilities: &[NodeCapability],
    writer: &mut BinaryWriter,
) -> IoResult<()> {
    helper::serialize_array(capabilities, writer)
}

/// Deserializes up to `max` node capabilities and rejects duplicate known types.
pub fn deserialize_node_capabilities(
    reader: &mut MemoryReader,
    max: usize,
) -> IoResult<Vec<NodeCapability>> {
    let capabilities = helper::deserialize_array(reader, max)?;
    ensure_unique_known_capabilities(&capabilities)?;
    Ok(capabilities)
}

fn ensure_unique_known_capabilities(capabilities: &[NodeCapability]) -> IoResult<()> {
    let mut seen_types = HashSet::new();
    for capability in capabilities {
        if matches!(capability, NodeCapability::Unknown { .. }) {
            continue;
        }

        if !seen_types.insert(capability.capability_type()) {
            return Err(IoError::invalid_data("Duplicate capability type"));
        }
    }
    Ok(())
}

impl Serializable for NodeCapability {
    fn size(&self) -> usize {
        match self {
            Self::TcpServer { .. } | Self::WsServer { .. } => 1 + 2,
            Self::DisableCompression | Self::ArchivalNode => 1 + 1,
            Self::FullNode { .. } => 1 + 4,
            Self::Unknown { data, .. } => 1 + helper::get_var_size_bytes(data),
        }
    }

    fn serialize(&self, writer: &mut BinaryWriter) -> IoResult<()> {
        match self {
            Self::TcpServer { port } => {
                writer.write_u8(NodeCapabilityType::TcpServer.to_byte())?;
                writer.write_u16(*port)?;
            }
            Self::WsServer { port } => {
                writer.write_u8(NodeCapabilityType::WsServer.to_byte())?;
                writer.write_u16(*port)?;
            }
            Self::DisableCompression => {
                writer.write_u8(NodeCapabilityType::DisableCompression.to_byte())?;
                writer.write_u8(0)?;
            }
            Self::FullNode { start_height } => {
                writer.write_u8(NodeCapabilityType::FullNode.to_byte())?;
                writer.write_u32(*start_height)?;
            }
            Self::ArchivalNode => {
                writer.write_u8(NodeCapabilityType::ArchivalNode.to_byte())?;
                writer.write_u8(0)?;
            }
            Self::Unknown { ty, data } => {
                writer.write_u8(ty.to_byte())?;
                writer.write_var_bytes(data)?;
            }
        }
        Ok(())
    }

    fn deserialize(reader: &mut MemoryReader) -> IoResult<Self> {
        let type_byte = reader.read_u8()?;
        let capability_type = NodeCapabilityType::from_byte(type_byte);

        let capability = match capability_type {
            NodeCapabilityType::TcpServer => {
                let port = reader.read_u16()?;
                Self::tcp_server(port)
            }
            NodeCapabilityType::WsServer => {
                let port = reader.read_u16()?;
                Self::ws_server(port)
            }
            NodeCapabilityType::DisableCompression => {
                Self::ensure_zero_byte(reader, "DisableCompression")?;
                Self::disable_compression()
            }
            NodeCapabilityType::FullNode => {
                let start_height = reader.read_u32()?;
                Self::full_node(start_height)
            }
            NodeCapabilityType::ArchivalNode => {
                Self::ensure_zero_byte(reader, "ArchivalNode")?;
                Self::archival_node()
            }
            NodeCapabilityType::Extension0 | NodeCapabilityType::Unknown(_) => {
                let data = reader.read_var_bytes(MAX_UNKNOWN_CAPABILITY_DATA)?;
                Self::Unknown {
                    ty: capability_type,
                    data,
                }
            }
        };

        Ok(capability)
    }
}
