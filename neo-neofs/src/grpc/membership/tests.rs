use super::*;
use crate::grpc::proto::neo::fs::v2::status;
use std::{
    convert::Infallible,
    future::{Ready, ready},
    task::{Context, Poll},
};
use tokio::net::TcpListener;
use tonic::{
    Response, Status,
    body::Body,
    codegen::{BoxFuture, Service, http, tokio_stream::wrappers::TcpListenerStream},
    server::{NamedService, UnaryService},
    transport::Server,
};

fn node(prefix: u8, state: i32) -> netmap::NodeInfo {
    // Public P-256 generator, with the two possible compressed prefixes.
    let mut public_key = neo_cryptography::Hex::try_decode(
        "036b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
    )
    .unwrap();
    public_key[0] = prefix;
    netmap::NodeInfo {
        public_key,
        state,
        addresses: vec!["127.0.0.1:8080".into()],
        ..Default::default()
    }
}

fn local() -> LocalInfo {
    LocalInfo {
        version: Some(API_VERSION),
        node_info: Some(node(3, 2)),
    }
}

fn snapshot(nodes: Vec<netmap::NodeInfo>) -> Snapshot {
    Snapshot {
        netmap: Some(VersionedMap {
            epoch: 2,
            nodes,
            version: 1,
        }),
    }
}

fn network(epoch: u64, version: u64) -> NetworkInfoBody {
    NetworkInfoBody {
        network_info: Some(NetworkInfo {
            current_epoch: epoch,
            netmap_version: version,
        }),
    }
}

#[test]
fn unsigned_request_matches_the_v2_29_wire_format() {
    // The generated session types predate valid_until_time. Pin the tags
    // independently of the Rust types used by the loopback test server.
    let request = ReadRequest {
        meta_header: Some(ReadMeta {
            version: Some(API_VERSION),
            ttl: REQUEST_TTL,
            valid_until_time: 300,
        }),
    };
    assert_eq!(
        request.encode_to_vec(),
        [
            0x12, 11, // request.meta_header
            0x0a, 4, 0x08, 2, 0x10, 29, // version 2.29
            0x18, 2, // ttl
            0x50, 0xac, 0x02, // field 10, varint 300
        ]
    );
}

#[test]
fn requires_a_concrete_loopback_listener() {
    for addr in ["127.0.0.1:1", "[::1]:65535"] {
        assert!(loopback_endpoint(addr.parse().unwrap()).is_ok());
    }
    for addr in [
        "0.0.0.0:1",
        "[::]:1",
        "127.0.0.1:0",
        "192.0.2.1:1",
        "[2001:db8::1]:1",
    ] {
        assert!(loopback_endpoint(addr.parse().unwrap()).is_err());
    }
}

#[test]
fn identity_uses_the_full_key_and_state_comes_from_the_map() {
    use LocalMembership::*;
    for (state, expected) in [(1, Online), (2, Offline), (3, Maintenance)] {
        let map = snapshot(vec![node(2, 1), node(3, state)]);
        assert_eq!(
            classify(local(), map, network(2, 1)).unwrap().state,
            expected
        );
    }
    let map = snapshot(vec![node(2, 1)]);
    assert_eq!(
        classify(local(), map, network(2, 1)).unwrap().state,
        NotListed
    );
}

#[test]
fn an_empty_initial_map_can_span_multiple_epochs() {
    let empty = Snapshot {
        netmap: Some(VersionedMap::default()),
    };
    for current_epoch in [0, 1, 10] {
        assert_eq!(
            classify(local(), empty.clone(), network(current_epoch, 0)).unwrap(),
            MembershipSnapshot {
                current_epoch,
                map_epoch: 0,
                map_version: 0,
                state: LocalMembership::NotListed,
            }
        );
    }
}

#[test]
fn stale_versions_and_future_snapshots_are_unknown() {
    for (current_epoch, version) in [(1, 1), (2, 2), (3, 2), (3, 0)] {
        let map = snapshot(vec![node(3, 1)]);
        assert!(classify(local(), map, network(current_epoch, version)).is_err());
    }
    let mut unversioned = snapshot(vec![node(3, 1)]);
    unversioned.netmap.as_mut().unwrap().version = 0;
    assert!(classify(local(), unversioned, network(2, 0)).is_err());
}

#[test]
fn v2_29_distinguishes_map_version_from_both_epochs() {
    // Netmap.version is field 3, NetworkInfo.netmap_version is field 5.
    // Both messages carry an epoch in field 1, with different meanings.
    let map = Snapshot::decode(&[0x0a, 4, 0x08, 2, 0x18, 1][..]).unwrap();
    let view = NetworkInfoBody::decode(&[0x0a, 4, 0x08, 3, 0x28, 1][..]).unwrap();
    assert_eq!(
        classify(local(), map, view).unwrap(),
        MembershipSnapshot {
            current_epoch: 3,
            map_epoch: 2,
            map_version: 1,
            state: LocalMembership::NotListed,
        }
    );
}

#[test]
fn incomplete_or_ambiguous_replies_are_unknown() {
    assert!(classify(local(), Snapshot::default(), network(2, 1)).is_err());
    assert!(classify(local(), snapshot(vec![]), NetworkInfoBody::default()).is_err());
    assert!(classify(LocalInfo::default(), snapshot(vec![]), network(2, 1)).is_err());
    let mut old = local();
    old.version.as_mut().unwrap().minor = 28;
    assert!(classify(old, snapshot(vec![]), network(2, 1)).is_err());
    let mut invalid_key = local();
    invalid_key.node_info.as_mut().unwrap().public_key[1..].fill(0xff);
    assert!(classify(invalid_key, snapshot(vec![]), network(2, 1)).is_err());
    for nodes in [
        vec![node(3, 0)],
        vec![node(3, 999)],
        vec![node(3, 1), node(3, 1)],
        vec![node(3, 1), node(3, 2)],
        vec![netmap::NodeInfo::default()],
    ] {
        assert!(classify(local(), snapshot(nodes), network(2, 1)).is_err());
    }
}

// Exercise tonic over an ephemeral loopback listener without deploying a
// storage node or constructing a wallet. Fields follow NeoFS API v2.29.
#[derive(Clone, Copy)]
enum Fixture {
    Online,
    ChangedMap,
    ErrorStatus,
    Oversize,
}

impl NamedService for Fixture {
    const NAME: &'static str = "neo.fs.v2.netmap.NetmapService";
}

#[derive(Clone, PartialEq, Message)]
struct WireReply {
    #[prost(bytes = "vec", tag = "1")]
    body: Vec<u8>,
    #[prost(message, optional, tag = "2")]
    meta_header: Option<session::ResponseMetaHeader>,
}

impl UnaryService<ReadRequest> for WireReply {
    type Response = WireReply;
    type Future = Ready<Result<Response<WireReply>, Status>>;

    fn call(&mut self, req: Request<ReadRequest>) -> Self::Future {
        let meta = req.into_inner().meta_header.unwrap();
        assert_eq!(
            meta.version,
            Some(refs::Version {
                major: 2,
                minor: 29
            })
        );
        assert_eq!(meta.ttl, 2);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        assert!(meta.valid_until_time > now.as_secs());
        ready(Ok(Response::new(std::mem::take(self))))
    }
}

impl Service<http::Request<Body>> for Fixture {
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<Body>) -> Self::Future {
        let mut meta = session::ResponseMetaHeader::default();
        let body = match req.uri().path() {
            "/neo.fs.v2.netmap.NetmapService/LocalNodeInfo" => local().encode_to_vec(),
            "/neo.fs.v2.netmap.NetmapService/NetmapSnapshot" => {
                let mut entry = node(3, 1);
                match self {
                    Self::Online | Self::ChangedMap => {}
                    Self::Oversize => entry.addresses.push("x".repeat(MAX_REPLY_BYTES)),
                    Self::ErrorStatus => {
                        meta.status = Some(status::Status {
                            code: 1024,
                            message: "private server message".into(),
                            ..Default::default()
                        });
                    }
                }
                snapshot(vec![entry]).encode_to_vec()
            }
            "/neo.fs.v2.netmap.NetmapService/NetworkInfo" => {
                let version = if matches!(self, Self::ChangedMap) {
                    2
                } else {
                    1
                };
                network(3, version).encode_to_vec()
            }
            _ => panic!("unexpected RPC"),
        };
        let reply = WireReply {
            body,
            meta_header: Some(meta),
        };
        Box::pin(async move {
            let mut server = tonic::server::Grpc::new(ProstCodec::default());
            Ok(server.unary(reply, req).await)
        })
    }
}

async fn probe(fixture: Fixture) -> NeoFsResult<MembershipSnapshot> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Server::builder()
        .add_service(fixture)
        .serve_with_incoming(TcpListenerStream::new(listener));
    tokio::select! {
        result = local_membership(addr) => result,
        result = server => panic!("test server stopped: {result:?}"),
    }
}

#[tokio::test]
async fn online_after_epoch_change_requires_the_live_map_version() {
    assert_eq!(
        probe(Fixture::Online).await.unwrap(),
        MembershipSnapshot {
            current_epoch: 3,
            map_epoch: 2,
            map_version: 1,
            state: LocalMembership::Online,
        }
    );
    for fixture in [Fixture::ChangedMap, Fixture::ErrorStatus, Fixture::Oversize] {
        assert_eq!(probe(fixture).await.unwrap_err(), unavailable());
    }
}

#[tokio::test]
async fn times_out_when_the_listener_never_responds() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let result = tokio::time::timeout(TIMEOUT + Duration::from_secs(2), local_membership(addr))
        .await
        .expect("probe exceeded the overall timeout");
    assert_eq!(result.unwrap_err(), unavailable());
}
