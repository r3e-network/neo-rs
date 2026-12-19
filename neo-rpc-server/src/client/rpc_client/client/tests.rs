use super::super::RpcClient;

#[test]
fn get_rpc_name_strips_suffixes_only_at_end() {
    assert_eq!(RpcClient::get_rpc_name("GetBlockHexAsync"), "getblock");
    assert_eq!(RpcClient::get_rpc_name("GetBlockHex"), "getblock");
    assert_eq!(
        RpcClient::get_rpc_name("GetAsyncMethodAsync"),
        "getasyncmethod"
    );
    assert_eq!(
        RpcClient::get_rpc_name("CheckBothSidesHex"),
        "checkbothsides"
    );
}

#[test]
fn collect_bounded_chunk_enforces_response_size_cap() {
    let mut buf = Vec::new();
    assert!(RpcClient::collect_bounded_chunk(&mut buf, b"hello", 5).is_ok());
    assert_eq!(buf, b"hello");
    let err = RpcClient::collect_bounded_chunk(&mut buf, b"!", 5)
        .expect_err("oversized chunk must be rejected");
    assert!(err.to_string().contains("exceeds 5 byte limit"));
}
