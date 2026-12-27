//! Read the local storage node's view of the current NeoFS network map.

use super::client::{REQUEST_TTL, STATUS_OK};
use super::proto::neo::fs::v2::{netmap, refs, session};
use crate::error::{NeoFsError, NeoFsResult};
use neo_cryptography::ecc::ECPoint;
use prost::Message;
use std::{
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tonic::{
    Request,
    client::Grpc,
    codec::ProstCodec,
    codegen::http::uri::PathAndQuery,
    transport::{Channel, Endpoint},
};

#[cfg(test)]
mod tests;

const LOCAL_INFO: &str = "/neo.fs.v2.netmap.NetmapService/LocalNodeInfo";
const SNAPSHOT: &str = "/neo.fs.v2.netmap.NetmapService/NetmapSnapshot";
const NETWORK_INFO: &str = "/neo.fs.v2.netmap.NetmapService/NetworkInfo";
const API_VERSION: refs::Version = refs::Version {
    major: 2,
    minor: 29,
};
const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// Membership of the key returned by LocalNodeInfo in a local NetmapSnapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalMembership {
    /// A valid snapshot was returned and did not contain this public key.
    NotListed,
    /// The key has an ONLINE entry.
    Online,
    /// The key has an OFFLINE entry.
    Offline,
    /// The key has a MAINTENANCE entry.
    Maintenance,
}

/// A local storage node's membership in the active version of the network map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MembershipSnapshot {
    /// Current FS chain epoch reported by NetworkInfo.
    pub current_epoch: u64,
    /// Epoch when this node loaded its cached map, possibly an earlier epoch.
    pub map_epoch: u64,
    /// Map version shared by NetworkInfo and NetmapSnapshot.
    pub map_version: u64,
    /// Membership of the key returned by LocalNodeInfo.
    pub state: LocalMembership,
}

// The vendored v2.17 types predate request expiry and versioned maps.
// Keep these v2.29 projections private to the unsigned, read-only calls
// (neofs-node v0.59.0 pkg/services/netmap/server.go, SDK rc.25 proto/netmap).
#[derive(Clone, PartialEq, Message)]
struct ReadMeta {
    #[prost(message, optional, tag = "1")]
    version: Option<refs::Version>,
    #[prost(uint32, tag = "3")]
    ttl: u32,
    #[prost(uint64, tag = "10")]
    valid_until_time: u64,
}

#[derive(Clone, PartialEq, Message)]
struct ReadRequest {
    #[prost(message, optional, tag = "2")]
    meta_header: Option<ReadMeta>,
}

#[derive(Clone, PartialEq, Message)]
struct Reply<T: Message + Default> {
    #[prost(message, optional, tag = "1")]
    body: Option<T>,
    #[prost(message, optional, tag = "2")]
    meta_header: Option<session::ResponseMetaHeader>,
}

#[derive(Clone, PartialEq, Message)]
struct LocalInfo {
    #[prost(message, optional, tag = "1")]
    version: Option<refs::Version>,
    #[prost(message, optional, tag = "2")]
    node_info: Option<netmap::NodeInfo>,
}

#[derive(Clone, PartialEq, Message)]
struct Snapshot {
    #[prost(message, optional, tag = "1")]
    netmap: Option<VersionedMap>,
}

#[derive(Clone, PartialEq, Message)]
struct VersionedMap {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(message, repeated, tag = "2")]
    nodes: Vec<netmap::NodeInfo>,
    #[prost(uint64, tag = "3")]
    version: u64,
}

#[derive(Clone, PartialEq, Message)]
struct NetworkInfoBody {
    #[prost(message, optional, tag = "1")]
    network_info: Option<NetworkInfo>,
}

#[derive(Clone, PartialEq, Message)]
struct NetworkInfo {
    #[prost(uint64, tag = "1")]
    current_epoch: u64,
    #[prost(uint64, tag = "5")]
    netmap_version: u64,
}

fn unavailable() -> NeoFsError {
    // Never surface server status text, endpoints or public keys in the UI.
    NeoFsError::Client("local NeoFS membership unavailable".into())
}

async fn read<T: Message + Default + 'static>(
    client: &mut Grpc<Channel>,
    path: &'static str,
) -> NeoFsResult<T> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| unavailable())?;
    let mut request = Request::new(ReadRequest {
        meta_header: Some(ReadMeta {
            version: Some(API_VERSION),
            ttl: REQUEST_TTL,
            // The storage node validates expiry against FS chain time.
            valid_until_time: now.as_secs().saturating_add(300),
        }),
    });
    request.set_timeout(TIMEOUT);
    client.ready().await.map_err(|_| unavailable())?;
    let reply = client
        .unary(
            request,
            PathAndQuery::from_static(path),
            ProstCodec::<ReadRequest, Reply<T>>::default(),
        )
        .await
        .map_err(|_| unavailable())?
        .into_inner();
    // NeoFS represents OK by omitting the status field.
    if reply
        .meta_header
        .and_then(|m| m.status)
        .is_some_and(|s| s.code != STATUS_OK)
    {
        return Err(unavailable());
    }
    reply.body.ok_or_else(unavailable)
}

fn classify(
    local: LocalInfo,
    snapshot: Snapshot,
    network: NetworkInfoBody,
) -> NeoFsResult<MembershipSnapshot> {
    use netmap::node_info::State;

    let version = local.version.ok_or_else(unavailable)?;
    let key = local.node_info.ok_or_else(unavailable)?.public_key;
    if version.major != API_VERSION.major
        || version.minor < API_VERSION.minor
        || key.len() != 33
        || ECPoint::decode_secp256r1(&key).is_err()
    {
        return Err(unavailable());
    }
    let map = snapshot.netmap.ok_or_else(unavailable)?;
    let info = network.network_info.ok_or_else(unavailable)?;
    // neofs-node caches a map on NewNetmap, whereas NewEpoch advances
    // CurrentEpoch even when membership is unchanged. Only a matching
    // version proves the older snapshot is still current. The contract
    // initializes version zero with an empty map.
    if map.version != info.netmap_version
        || map.epoch > info.current_epoch
        || (map.version == 0 && !map.nodes.is_empty())
    {
        return Err(unavailable());
    }
    let mut membership = LocalMembership::NotListed;
    for node in map.nodes {
        if node.public_key.len() != 33 || !matches!(node.public_key[0], 2 | 3) {
            return Err(unavailable());
        }
        if node.public_key != key {
            continue;
        }
        if membership != LocalMembership::NotListed {
            return Err(unavailable());
        }
        membership = match State::try_from(node.state) {
            Ok(State::Online) => LocalMembership::Online,
            Ok(State::Offline) => LocalMembership::Offline,
            Ok(State::Maintenance) => LocalMembership::Maintenance,
            _ => return Err(unavailable()),
        };
    }
    Ok(MembershipSnapshot {
        current_epoch: info.current_epoch,
        map_epoch: map.epoch,
        map_version: map.version,
        state: membership,
    })
}

fn loopback_endpoint(endpoint: SocketAddr) -> NeoFsResult<Endpoint> {
    if endpoint.port() == 0 || !endpoint.ip().is_loopback() {
        return Err(NeoFsError::Client(
            "expected a loopback NeoFS gRPC port".into(),
        ));
    }
    Endpoint::from_shared(format!("http://{endpoint}")).map_err(|_| unavailable())
}

/// Reads the current epoch from NetworkInfo and the local key's membership
/// in its matching NetmapSnapshot version. A snapshot can span many epochs.
/// This observes the local plaintext loopback gRPC service's view of the FS
/// chain without authenticating the listener or using the operator's wallet.
///
/// # Errors
/// Returns an error for non-loopback endpoints, unavailable or malformed
/// observations, inconsistent map versions or epochs, ambiguous identity,
/// oversized replies or a probe timeout.
pub async fn local_membership(endpoint: SocketAddr) -> NeoFsResult<MembershipSnapshot> {
    let endpoint = loopback_endpoint(endpoint)?;
    tokio::time::timeout(TIMEOUT, async {
        let channel = endpoint.connect().await.map_err(|_| unavailable())?;
        let mut client = Grpc::new(channel).max_decoding_message_size(MAX_REPLY_BYTES);
        let local = read(&mut client, LOCAL_INFO).await?;
        let snapshot = read(&mut client, SNAPSHOT).await?;
        let network = read(&mut client, NETWORK_INFO).await?;
        classify(local, snapshot, network)
    })
    .await
    .map_err(|_| unavailable())?
}
