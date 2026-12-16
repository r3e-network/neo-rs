//! NeoFS archive block sync.
//!
//! One-shot chain bootstrap from a NeoFS container of block objects, ported
//! from neo-go's blockfetcher service (`pkg/services/blockfetcher`): the
//! container holds one serialized block per object, indexed by a numeric
//! attribute (default `Block`), and the container itself carries a `Magic`
//! attribute that must match the local network. When enabled (via
//! `[neofs_sync]` in the profile or `--neofs-sync`), the node, before
//! joining the network:
//!
//! 1. connects to the configured storage nodes and fails fast unless the
//!    container's `Magic` attribute matches the configured network;
//! 2. searches the container for objects with `attribute >= local_height + 1`
//!    (numeric GE search, one page at a time so the object list is never
//!    fully materialized);
//! 3. downloads the objects with a bounded worker pool (each request
//!    rotates to the pool's next node on failure) and applies them in
//!    strict height order through the regular persistence path
//!    (`persist_block_without_runtime_cache`), which performs the full
//!    ledger validation of every block;
//! 4. repeats until the archive has no object above the local tip, then
//!    continues into normal P2P start for the tail sync.
//!
//! Like the NGD package fast sync, this requires the rocksdb backend and a
//! storage path. Archive containers are public, so the (mandatory) NeoFS
//! request signatures are produced with a fresh ephemeral key: the signer
//! identity is unconstrained for public containers and nothing secret is
//! persisted. The network code requires the `neofs-sync` build feature.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use futures::stream;
use neo_codec::{MemoryReader, Serializable};
use neo_fs::grpc::{NeoFsClient, NeoFsObject, SearchResultItem, get_from_pool, number_ge_filter};
use neo_fs::{ContainerId, NeoFsError, NeoFsSigner, ObjectAddress, Pool};
use neo_protocol::payloads::block::Block;
use neo_system::NeoSystem;
use tracing::{info, warn};

use crate::config::NeoFsSyncSection;

/// Container attribute that must carry the decimal network magic (the
/// fetchers' fail-fast gate, neo-go `containerMagic` check).
const MAGIC_ATTRIBUTE: &str = "Magic";
/// Progress log interval in applied blocks.
const PROGRESS_INTERVAL: u64 = 500;
/// Rounds of dial-request-rotate before an archive request gives up (each
/// RPC additionally retries internally per node).
const REQUEST_ATTEMPTS: u32 = 3;

/// Validation and parsing of the operator configuration, before any network
/// call is made.
fn validate_config(settings: &NeoFsSyncSection) -> Result<ContainerId> {
    if settings.addresses.iter().all(|a| a.trim().is_empty()) {
        bail!("neofs sync: [neofs_sync] addresses must list at least one storage node endpoint");
    }
    if settings.container_id.is_empty() {
        bail!("neofs sync: [neofs_sync] container_id must be set");
    }
    let container = ContainerId::from_base58(&settings.container_id).map_err(|err| {
        anyhow!(
            "neofs sync: invalid container_id '{}': {err}",
            settings.container_id
        )
    })?;
    if settings.workers == 0 {
        bail!("neofs sync: [neofs_sync] workers must be at least 1");
    }
    Ok(container)
}

/// Runs the NeoFS archive bootstrap on the live system.
///
/// No-op when the archive has no object above the local height; fails when
/// the container magic mismatches or any block fails to download, decode,
/// or pass ledger validation (like neo-go, the fetcher stops on the first
/// error instead of skipping it).
pub(crate) async fn run_neofs_block_sync(
    system: &Arc<NeoSystem>,
    settings: &NeoFsSyncSection,
    network: u32,
) -> Result<()> {
    let container = validate_config(settings)?;
    let pool = Pool::new(settings.addresses.clone())
        .context("neofs sync: failed to build the storage node pool")?;
    // Public archive containers do not constrain the signer identity, so a
    // fresh ephemeral key authenticates every request (NeoFS rejects
    // unsigned requests) without persisting any secret.
    let signer = NeoFsSigner::new(&neo_primitives::random::random_array::<32>())
        .context("neofs sync: failed to derive the ephemeral request signer")?;

    let definition = pool_attempt(&pool, "container get", |client| {
        let signer = &signer;
        let container = &container;
        async move {
            let mut client = client;
            client.container_get(signer, container).await
        }
    })
    .await?;
    match definition.attribute(MAGIC_ATTRIBUTE) {
        Some(value) if value == network.to_string() => {}
        Some(value) => {
            bail!("neofs sync: container magic mismatch: expected {network}, got {value}")
        }
        None => bail!("neofs sync: container does not carry the '{MAGIC_ATTRIBUTE}' attribute"),
    }

    let attribute = settings.block_attribute.clone();
    let attributes = vec![attribute.clone()];
    let page_size = settings.search_page_size;
    let workers = settings.workers.clamp(1, 64);
    let started = Instant::now();
    let mut applied_total: u64 = 0;

    loop {
        let start_height = system.current_block_index().saturating_add(1);
        if start_height == u32::MAX && system.current_block_index() == u32::MAX {
            break;
        }
        if settings.stop_at > 0 && start_height > settings.stop_at {
            info!(
                target: "neo::neofs_sync",
                stop_at = settings.stop_at,
                "neofs sync: reached the configured stop height"
            );
            break;
        }

        let filters = vec![number_ge_filter(&attribute, &start_height.to_string())];
        let (page, _cursor) = pool_attempt(&pool, "object search", |client| {
            let signer = &signer;
            let container = &container;
            let filters = &filters;
            let attributes = &attributes;
            async move {
                let mut client = client;
                client
                    .search_page(
                        signer,
                        container,
                        filters.clone(),
                        attributes.clone(),
                        page_size,
                        // A fresh page per loop pass: the search snapshot only
                        // needs objects above the local tip, no cursor
                        // continuation.
                        "",
                    )
                    .await
            }
        })
        .await?;
        let targets: Vec<(u32, neo_fs::ObjectId)> =
            index_objects(page, start_height, settings.stop_at);
        if targets.is_empty() {
            // The archive has nothing above the local tip: bootstrap done.
            break;
        }

        // Download concurrently, apply in height order (`buffered` keeps
        // the output ordered, so no reorder buffer is needed).
        let mut fetched = stream::iter(targets.into_iter().map(|(index, object)| {
            let address = ObjectAddress { container, object };
            let pool = &pool;
            let signer = &signer;
            async move { (index, get_from_pool(pool, signer, &address).await) }
        }))
        .buffered(workers);
        let mut applied_in_page: u64 = 0;
        while let Some((index, result)) = fetched.next().await {
            let object = result.with_context(|| {
                format!("neofs sync: failed to download the block object for height {index}")
            })?;
            let system_for_apply = Arc::clone(system);
            tokio::task::spawn_blocking(move || -> Result<()> {
                let block = decode_block_object(&object).with_context(|| {
                    format!("neofs sync: failed to decode the block object for height {index}")
                })?;
                apply_block_object(&system_for_apply, index, block)
            })
            .await
            .context("neofs sync: apply block task failed")??;
            applied_in_page += 1;
            applied_total += 1;
            if applied_total.is_multiple_of(PROGRESS_INTERVAL) {
                info!(
                    target: "neo::neofs_sync",
                    applied = applied_total,
                    height = system.current_block_index(),
                    elapsed_secs = started.elapsed().as_secs_f64(),
                    "neofs sync: blocks applied"
                );
            }
        }
        if applied_in_page == 0 {
            // Defensive stop: the page had targets but none advanced the
            // chain, so looping again would search the same range forever.
            break;
        }
    }

    info!(
        target: "neo::neofs_sync",
        applied = applied_total,
        final_height = system.current_block_index(),
        elapsed_secs = started.elapsed().as_secs_f64(),
        "neofs sync: archive bootstrap complete"
    );
    Ok(())
}

/// Filters a search page into `(height, object)` targets above the local
/// tip: stale results (the archive may lag the chain) and rows without a
/// parsable numeric attribute are skipped, and `stop_at` caps the range.
fn index_objects(
    page: Vec<SearchResultItem>,
    start_height: u32,
    stop_at: u32,
) -> Vec<(u32, neo_fs::ObjectId)> {
    let mut targets: Vec<(u32, neo_fs::ObjectId)> = page
        .into_iter()
        .filter_map(|item| {
            let index: u32 = item.attributes.first()?.parse().ok()?;
            let in_range = index >= start_height && (stop_at == 0 || index <= stop_at);
            in_range.then_some((index, item.id))
        })
        .collect();
    targets.sort_unstable_by_key(|(index, _)| *index);
    targets.dedup_by_key(|(index, _)| *index);
    targets
}

/// Decodes one archive object payload into a block (the fetchers'
/// `readBlock`: the object body is the raw serialized block).
fn decode_block_object(object: &NeoFsObject) -> Result<Block> {
    let mut reader = MemoryReader::new(&object.payload);
    <Block as Serializable>::deserialize(&mut reader)
        .context("neofs sync: object payload is not a serialized block")
}

/// Verifies one fetched block against the chain frontier and persists it
/// through the regular import path (full ledger validation).
fn apply_block_object(system: &Arc<NeoSystem>, index: u32, block: Block) -> Result<()> {
    if block.index() != index {
        bail!(
            "neofs sync: block index mismatch: object carries {index}, decoded {}",
            block.index()
        );
    }
    let height = system.current_block_index();
    let expected_height = height
        .checked_add(1)
        .context("neofs sync: chain height overflow")?;
    if block.index() != expected_height {
        bail!(
            "neofs sync: block sequence gap: expected {}, got {}",
            expected_height,
            block.index()
        );
    }
    if let Some(prev) = system.block_hash_at(height)
        && *block.prev_hash() != prev
    {
        bail!(
            "neofs sync: block {index} does not extend the chain tip (expected prev hash {prev})"
        );
    }
    // Objects come from public storage nodes, so the block is only as
    // trustworthy as its validator signature.
    system
        .verify_imported_block(None, &block)
        .map_err(anyhow::Error::msg)?;
    system
        .persist_block_without_runtime_cache(block)
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .with_context(|| format!("neofs sync: failed to persist block {index}"))?;
    Ok(())
}

/// Runs one archive RPC, retrying against the pool with rotation: each
/// attempt dials the pool's current node and moves to the next node on any
/// failure (`get_from_pool` semantics, generalized to every archive
/// request in this module). The call receives a freshly dialed client whose
/// ownership moves into the returned future, so the closure borrows only
/// outer state by reference and stays callable across attempts.
async fn pool_attempt<T, Fut>(
    pool: &Pool,
    what: &str,
    call: impl Fn(NeoFsClient) -> Fut,
) -> Result<T>
where
    Fut: Future<Output = Result<T, NeoFsError>>,
{
    let mut last_error: Option<NeoFsError> = None;
    for attempt in 1..=REQUEST_ATTEMPTS {
        let endpoint = pool.current_endpoint().to_string();
        let dial_timeout = pool.config().dial_timeout;
        let result = match NeoFsClient::connect_with_timeout(&endpoint, dial_timeout).await {
            Ok(client) => call(client).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(value) => return Ok(value),
            Err(error) => {
                warn!(
                    target: "neo::neofs_sync",
                    attempt,
                    total = REQUEST_ATTEMPTS,
                    endpoint = %endpoint,
                    what,
                    error = %error,
                    "neofs sync: archive request failed; rotating to the next storage node"
                );
                pool.rotate();
                last_error = Some(error);
            }
        }
    }
    bail!(
        "neofs sync: {what} failed after {REQUEST_ATTEMPTS} attempts: {}",
        last_error.expect("recorded on every failed attempt")
    );
}

#[cfg(test)]
mod tests;
