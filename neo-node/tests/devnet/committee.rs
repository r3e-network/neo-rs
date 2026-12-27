//! Four-seat N3 election. Keep one retained validator offline so that each
//! side of a handover must include the actual incoming or outgoing signer.
use super::{Ballot, confirm, neo_call, vote};
use crate::{Network, member, transfer};
use anyhow::{Context, Result, ensure};
use neo_cryptography::{Base64, ECPoint, Hex};
use neo_primitives::{
    UInt160, WitnessScope,
    codec::{MemoryReader, Serializable},
};
use neo_protocol::{
    ProtocolSettings,
    contract_scripts::{Contract, parse_multi_sig_invocation, verify_witness_multi_signature},
    payloads::{Header, Signer, Transaction, Witness},
};
use neo_vm::ScriptBuilder;
use neo_wallets::{KeyPair, Nep6Wallet, Wallet};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, time::Duration};
use tokio::time::{sleep, timeout};
use zeroize::Zeroizing;

const QUORUM: usize = 3;

// A four-seat election needs four registered candidates. Register nodes 1–3
// without voting, leaving node 4 to be replaced by the independent candidate.
async fn register_incumbents(net: &Network, payer: UInt160, keys: &[ECPoint]) -> Result<u64> {
    let mut script = ScriptBuilder::new();
    script.emit_push_int(100_000_000);
    neo_call(&mut script, b"setRegisterPrice", 1, false)?;
    let mut signers = vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)];
    let contracts: Vec<_> = keys
        .iter()
        .cloned()
        .map(Contract::create_signature_contract)
        .collect();
    for (key, contract) in keys.iter().zip(&contracts) {
        script.emit_push(key.as_bytes());
        neo_call(&mut script, b"registerCandidate", 1, true)?;
        signers.push(Signer::new(
            contract.script_hash(),
            WitnessScope::CALLED_BY_ENTRY,
        ));
    }
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(signers);
    tx.set_valid_until_block(256);
    tx.set_system_fee(500_000_000);
    tx.set_network_fee(30_000_000);
    tx.set_nonce(40);
    transfer::sign_payer(net, &mut tx)?;
    let data = neo_protocol::get_sign_data(&tx, net.magic)?;
    let settings = ProtocolSettings {
        network: net.magic,
        ..ProtocolSettings::default_settings()
    };
    for (i, contract) in contracts.into_iter().enumerate() {
        let dir = net.root.path().join(format!("chain/node-{}", i + 1));
        let password = Zeroizing::new(fs::read_to_string(dir.join("wallet.password"))?);
        let wallet = Nep6Wallet::open(
            dir.join("wallet.json")
                .to_str()
                .context("temporary wallet")?,
            &password,
            settings.clone().into(),
        )?;
        let mut invoke = ScriptBuilder::new();
        invoke.emit_push(&wallet.sign(&data, &contract.script_hash())?);
        wallet.lock();
        tx.add_witness(Witness::new_with_scripts(
            invoke.to_array(),
            contract.script,
        ));
    }
    confirm(net, &tx).await
}

struct Term {
    contract: Contract,
    keys: Vec<Vec<u8>>,
    fourth: ECPoint,
}

impl Term {
    fn new(members: &[ECPoint]) -> Self {
        assert_eq!(members.len(), 4);
        let mut ordered = members.to_vec();
        ordered.sort();
        Self {
            contract: Contract::create_multi_sig_contract(QUORUM, &ordered),
            keys: ordered.iter().map(|key| key.as_bytes().to_vec()).collect(),
            fourth: members[3].clone(),
        }
    }

    fn verify(&self, header: &Header, magic: u32, changes_signers: bool) -> Result<()> {
        let height = header.index();
        let script = header.witness.verification_script();
        if header.version() == 0 || changes_signers {
            assert_eq!(
                script, self.contract.script,
                "verification script at {height}"
            );
        } else {
            // A v1 header with the same validators may reuse the ledger's script.
            assert!(script.is_empty() || script == self.contract.script);
        }
        let signatures = parse_multi_sig_invocation(header.witness.invocation_script(), QUORUM)
            .with_context(|| format!("expected three signatures at {height}"))?;
        let data = neo_protocol::get_sign_data(header, magic)?;
        ensure!(
            verify_witness_multi_signature(
                &data,
                &self.contract.script_hash(),
                QUORUM,
                &self.keys,
                &signatures,
            )
            .map_err(anyhow::Error::msg)?,
            "invalid three-of-four witness at {height}"
        );
        ensure!(
            signatures
                .iter()
                .any(|sig| self.fourth.verify_signature(&data, sig).unwrap_or(false)),
            "the fourth seat did not sign block {height}"
        );
        Ok(())
    }
}

async fn header(net: &Network, height: u64) -> Result<Header> {
    let result = net.rpc(1, "getblockheader", json!([height, false])).await?;
    let bytes = Base64::try_decode(result.as_str().context("encoded header")?)?;
    let mut reader = MemoryReader::new(&bytes);
    let header = Header::deserialize(&mut reader)?;
    assert_eq!(reader.remaining(), 0);
    assert_eq!(u64::from(header.index()), height);
    Ok(header)
}

async fn incumbent(net: &Network, elected: bool, minimum: u64) -> Result<()> {
    let expected = if elected { "validating" } else { "standby" };
    timeout(Duration::from_secs(60), async {
        loop {
            // A consensus node in standby can legitimately return HTTP 503.
            let health: Value = net
                .client
                .get(format!("http://127.0.0.1:{}/healthz", net.base + 24))
                .send()
                .await?
                .json()
                .await?;
            let role = &health["role_status"];
            let h = role["observed_height"].as_u64().unwrap_or_default();
            if role["state"] == expected && h >= minimum && health["sample_status"] == "fresh" {
                assert_eq!(role["committee"], elected);
                assert_eq!(role["validator_for_next_block"], elected);
                assert_eq!(role["signing_height"], json!(elected.then_some(h + 1)));
                return Ok(());
            }
            sleep(Duration::from_millis(400)).await;
        }
    })
    .await
    .with_context(|| format!("node-4 did not return to {expected}"))?
}

async fn handover(net: &Network, voted: u64, from: &Term, to: &Term, entering: bool) -> Result<()> {
    // OnPersist precedes transaction execution. Even a ballot included at
    // height 4k can affect only the following refresh, at 4(k+1).
    let boundary = (voted / 4 + 1) * 4;
    let end = boundary + 2;
    eprintln!("four-seat ballot at {voted}, refresh at {boundary}, entering={entering}");
    let status = member::state(net, if entering { "validating" } else { "standby" }, end).await?;
    assert_eq!(status["registered"], true);
    assert_eq!(status["votes"], if entering { "100000000" } else { "0" });
    assert_eq!(status["committee"], entering);
    assert_eq!(status["validator_for_next_block"], entering);
    let h = status["observed_height"]
        .as_u64()
        .context("candidate height")?;
    assert_eq!(status["signing_height"], json!(entering.then_some(h + 1)));
    incumbent(net, !entering, end).await?;
    let expected: BTreeSet<_> = to.keys.iter().map(Hex::encode).collect();
    for node in [1, 2, 4] {
        timeout(Duration::from_secs(30), async {
            while net
                .rpc(node, "getblockcount", json!([]))
                .await?
                .as_u64()
                .context("block count")?
                <= end
            {
                sleep(Duration::from_millis(300)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let validators = net.rpc(node, "getnextblockvalidators", json!([])).await?;
        let rows = validators.as_array().context("validators")?;
        assert_eq!(rows.len(), 4);
        let actual: BTreeSet<_> = rows
            .iter()
            .filter_map(|row| row["publickey"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(actual, expected, "node {node} next validator set");
    }
    let mut previous = header(net, voted - 1).await?;
    for height in voted..=end {
        let block = header(net, height).await?;
        let signers = if height <= boundary { from } else { to };
        let next = if height < boundary { from } else { to };
        assert_eq!(*block.prev_hash(), previous.hash());
        assert_eq!(*previous.next_consensus(), signers.contract.script_hash());
        assert_eq!(
            *block.next_consensus(),
            next.contract.script_hash(),
            "NextConsensus at {height}"
        );
        signers.verify(&block, net.magic, height == boundary + 1)?;
        previous = block;
    }
    for node in [2, 4] {
        assert_eq!(
            net.rpc(node, "getblockhash", json!([end])).await?,
            previous.hash().to_string()
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "private four-seat election with one retained validator offline"]
async fn fourth_seat_changes_hands_with_three_signatures() -> Result<()> {
    let mut net = Network::init(4)?;
    assert_eq!(neo_consensus::required_signatures(net.size), QUORUM);
    let mut identities = transfer::committee(&net)?;
    identities.sort_by_key(|(_, id)| *id);
    let mut keys: Vec<_> = identities.into_iter().map(|(key, _)| key).collect();
    let original = Term::new(&keys);
    let payer = original.contract.script_hash();
    let challenger = KeyPair::generate()?;
    keys[3] = challenger.get_public_key_point()?;
    let elected = Term::new(&keys);
    net.start().await?;
    net.ready(4, 0).await?;
    let registered = register_incumbents(&net, payer, &keys[..3]).await?;
    let mut candidate = member::launch(
        &net,
        "candidate",
        Some(&challenger),
        r#"
[rpc]
enabled=false
[dbft]
enabled=true
auto_start=true
min_sync_peers=2
"#,
    )?;
    let standby = member::state(&net, "standby", registered).await?;
    assert_eq!(standby["registered"], false);
    let ready = net.ready(4, registered).await?;
    let stopped = net
        .control(&ready["revision"], "stop", Some(3), true, true)
        .await?;
    let active = net
        .ready(3, stopped["height"].as_u64().context("stop height")?)
        .await?;
    incumbent(&net, true, registered).await?;
    let voted = vote(&net, payer, &challenger, Ballot::RegisterAndVote).await?;
    handover(&net, voted, &original, &elected, true).await?;
    let withdrawn = vote(&net, payer, &challenger, Ballot::Withdraw).await?;
    handover(&net, withdrawn, &elected, &original, false).await?;
    net.control(&active["revision"], "start", Some(3), false, true)
        .await?;
    net.ready(4, withdrawn).await?;
    candidate.shutdown()?;
    net.owner.shutdown()
}
