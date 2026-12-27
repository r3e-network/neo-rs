//! Read only the local NeoFS v0.59.0 exporter. Its health gauge describes
//! the process. Both a candidate and an ONLINE member can report health 2.

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};
use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

const MAX_BODY: usize = 512 * 1024;
const MAX_EXACT_INTEGER: u64 = (1 << 53) - 1;

pub(super) async fn sample(endpoint: SocketAddr) -> Result<Value> {
    ensure!(
        endpoint.ip().is_loopback() && endpoint.port() != 0,
        "NeoFS metrics require a loopback listener"
    );
    // Keep transport errors local. reqwest's default error includes the URL.
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_millis(600))
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|_| anyhow!("NeoFS metrics client unavailable"))?;
    let mut response = client
        .get(format!("http://{endpoint}/metrics"))
        .header(header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|_| anyhow!("NeoFS metrics unavailable"))?;
    ensure!(
        response.status() == StatusCode::OK
            && response
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_none_or(|v| v.as_bytes().eq_ignore_ascii_case(b"identity"))
            && response
                .content_length()
                .is_none_or(|n| n <= MAX_BODY as u64),
        "unexpected NeoFS metrics response"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("incomplete NeoFS metrics response"))?
    {
        ensure!(
            chunk.len() <= MAX_BODY - body.len(),
            "oversized NeoFS metrics"
        );
        body.extend_from_slice(&chunk);
    }
    parse(std::str::from_utf8(&body).map_err(|_| anyhow!("invalid NeoFS metrics text"))?)
}

#[derive(Default)]
struct Shard {
    capacity: Option<u64>,
    payload: Option<u64>,
    read_only: Option<u64>,
    physical: Option<u64>,
    roots: Option<u64>,
}

// v0.59.0 emits labels in this order. A shard identifier is used only to
// check coverage and uniqueness within one response. Never serialize labels.
fn shard_field<'a, 's>(
    shards: &'a mut BTreeMap<&'s str, Shard>,
    series: &'s str,
) -> Option<&'a mut Option<u64>> {
    let (metric, labels) = series.split_once("{shard=\"")?;
    let (id, rest) = labels.split_once('"')?;
    if id.is_empty() {
        return None;
    }
    Some(match (metric, rest) {
        ("engine_capacity", "}") => &mut shards.entry(id).or_default().capacity,
        ("engine_payload_size", "}") => &mut shards.entry(id).or_default().payload,
        ("object_readonly", "}") => &mut shards.entry(id).or_default().read_only,
        ("object_counter", ",type=\"phy\"}") => &mut shards.entry(id).or_default().physical,
        ("object_counter", ",type=\"root\"}") => &mut shards.entry(id).or_default().roots,
        _ => return None,
    })
}

// Prometheus renders large byte gauges in scientific notation. Keep integer
// precision through the JSON round trip to a JavaScript administrator client.
fn integer(raw: &str) -> Option<u64> {
    let (mantissa, exponent) = raw.split_once(['e', 'E']).unwrap_or((raw, "0"));
    let (whole, fractional) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() {
        return None;
    }
    // A fractional value must never round to a valid status such as 0 or 1.
    let fractional = fractional.trim_end_matches('0');
    let zeros = exponent
        .parse::<u32>()
        .ok()?
        .checked_sub(u32::try_from(fractional.len()).ok()?)?;
    let value = whole
        .chars()
        .chain(fractional.chars())
        .try_fold(0u64, |acc, c| {
            acc.checked_mul(10)?.checked_add(u64::from(c.to_digit(10)?))
        })?;
    value
        .checked_mul(10u64.checked_pow(zeros)?)
        .filter(|n| *n <= MAX_EXACT_INTEGER)
}

fn parse(body: &str) -> Result<Value> {
    let mut health = None;
    let mut epoch = None;
    let mut consistent = None;
    let mut optimal = None;
    let mut cycles = None;
    let mut puts = None;
    let mut put_ok = None;
    let mut gets = None;
    let mut get_ok = None;
    let mut shards = BTreeMap::new();
    for line in body.lines() {
        let Some((series, raw)) = line
            .trim()
            .strip_prefix("neofs_node_")
            .and_then(|s| s.rsplit_once([' ', '\t']))
        else {
            continue;
        };
        let slot = match series.trim_end() {
            "state_health" => &mut health,
            "state_epoch" => &mut epoch,
            "state_policer_consistency_state" => &mut consistent,
            "state_policer_optimal_placement" => &mut optimal,
            "state_policer_cycle_count" => &mut cycles,
            "object_put_req_count" => &mut puts,
            "object_put_req_count_success" => &mut put_ok,
            "object_get_req_count" => &mut gets,
            "object_get_req_count_success" => &mut get_ok,
            key => match shard_field(&mut shards, key) {
                Some(slot) => slot,
                None => continue,
            },
        };
        let value = integer(raw).context("invalid NeoFS metric value")?;
        ensure!(slot.replace(value).is_none(), "duplicate NeoFS metric");
    }
    ensure!(
        health.is_some() || epoch.is_some(),
        "missing NeoFS node metrics"
    );
    ensure!(
        consistent.is_none_or(|n| n <= 1)
            && optimal.is_none_or(|n| n <= 1)
            && shards.values().all(|s| s.read_only.is_none_or(|n| n <= 1)),
        "invalid NeoFS status"
    );
    // Partial totals would make a missing shard look empty or writable.
    let count = (!shards.is_empty()).then_some(shards.len());
    let sum = |field: fn(&Shard) -> Option<u64>| {
        count?;
        shards
            .values()
            .try_fold(0u64, |total, s| total.checked_add(field(s)?))
            .filter(|n| *n <= MAX_EXACT_INTEGER)
    };
    Ok(json!({
        "epoch": epoch,
        "health_code": health,
        // Membership needs an independent netmap observation for this node.
        "netmap_online": null,
        "shards": count,
        "read_only_shards": sum(|s| s.read_only),
        "capacity_bytes": sum(|s| s.capacity),
        "payload_bytes": sum(|s| s.payload),
        "physical_objects": sum(|s| s.physical),
        "root_objects": sum(|s| s.roots),
        "put_requests": puts, "put_successes": put_ok,
        "get_requests": gets, "get_successes": get_ok,
        // Zero also covers unknown state, e.g. immediately after restart.
        "policer_consistent": consistent,
        "placement_optimal": optimal,
        "policer_cycles": cycles,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_health_and_policer_are_not_membership_checks() {
        // These values were observed on a private v0.59.0 network before
        // selection, after inclusion in the netmap, and after restart.
        for (epoch, consistent) in [(1, 1), (3, 1), (3, 0)] {
            let data = parse(&format!(
                "neofs_node_state_health 2\nneofs_node_state_epoch {epoch}\n\
                 neofs_node_state_policer_consistency_state {consistent}\n\
                 neogo_block_height 0\nneogo_peers_connected 0\n"
            ))
            .unwrap();
            assert_eq!(data["health_code"], 2);
            assert_eq!(data["epoch"], epoch);
            assert!(data["netmap_online"].is_null());
            assert!(data["shards"].is_null());
            assert!(data["physical_objects"].is_null());
            assert!(data.get("height").is_none());
        }
    }

    #[test]
    fn shard_totals_are_complete_and_exclude_labels_and_overlapping_object_types() {
        let data = parse(
            r#"
neofs_node_state_epoch 3
neofs_node_engine_capacity{shard="private-a"} 1.081101176832e+12
neofs_node_engine_capacity{shard="private-b"} 1000
neofs_node_engine_payload_size{shard="private-a"} 131887
neofs_node_object_counter{shard="private-a",type="phy"} 1
neofs_node_object_counter{shard="private-b",type="phy"} 2
neofs_node_object_counter{shard="private-a",type="root"} 1
neofs_node_object_counter{shard="private-b",type="root"} 0
neofs_node_object_counter{shard="private-a",type="gc"} 9
neofs_node_object_readonly{shard="private-a"} 0
neofs_node_object_readonly{shard="private-b"} 1
neofs_node_object_put_req_count 7
neofs_node_object_put_req_count_success 5
neofs_node_object_get_req_count 0
neofs_node_unknown{endpoint="private-c"} 9
neofs_node_state_health{address="private-d"} 2
"#,
        )
        .unwrap();
        assert_eq!(data["shards"], 2);
        assert_eq!(data["read_only_shards"], 1);
        assert_eq!(data["capacity_bytes"], 1_081_101_177_832u64);
        assert!(data["payload_bytes"].is_null());
        assert_eq!(data["physical_objects"], 3);
        assert_eq!(data["root_objects"], 1);
        assert_eq!(data["put_requests"], 7);
        assert_eq!(data["put_successes"], 5);
        assert_eq!(data["get_requests"], 0);
        assert!(data["get_successes"].is_null());
        assert!(data["health_code"].is_null());
        assert!(!data.to_string().contains("private-"));
    }

    #[test]
    fn rejects_invalid_samples_without_echoing_input() {
        assert!(parse("neogo_block_height 42").is_err());
        for line in [
            "state_epoch 7",
            "state_health -1",
            "state_health NaN",
            "state_policer_consistency_state 2",
            "state_policer_consistency_state 1.00000000000000001",
            "object_get_req_count 1.5",
            "object_put_req_count +Inf",
            "object_put_req_count 9.5e+15",
            "object_readonly{shard=\"private\"} 3",
        ] {
            let err = parse(&format!("neofs_node_state_epoch 1\nneofs_node_{line}")).unwrap_err();
            assert!(!format!("{err:#}").contains("private"));
        }
    }

    #[tokio::test]
    async fn only_accepts_loopback_and_a_bounded_direct_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert!(sample(([0, 0, 0, 0], 9191).into()).await.is_err());
        assert!(sample(([127, 0, 0, 1], 0).into()).await.is_err());
        let good = "neofs_node_state_health 2\n";
        for (index, reply) in [
            format!("200 OK\r\nContent-Length: {}\r\n\r\n{good}", good.len()),
            "302 Found\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n".to_string(),
            format!("200 OK\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1),
            format!(
                "200 OK\r\nConnection: close\r\n\r\nneofs_node_state_epoch 3\n#{}",
                "x".repeat(MAX_BODY)
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = server.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let (mut stream, _) = server.accept().await.unwrap();
                let mut buf = [0; 1024];
                let _ = stream.read(&mut buf).await.unwrap();
                let _ = stream
                    .write_all(format!("HTTP/1.1 {reply}").as_bytes())
                    .await;
            });
            let result = sample(addr).await;
            if index == 0 {
                assert_eq!(result.unwrap()["health_code"], 2);
            } else {
                let err = result.unwrap_err();
                assert!(!format!("{err:#}").contains(&addr.to_string()));
                if index == 1 {
                    assert_eq!(err.to_string(), "unexpected NeoFS metrics response");
                }
            }
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap();
        }
    }
}
