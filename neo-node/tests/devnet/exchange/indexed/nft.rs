//! One token, with its owner stored under its token ID. The transfer reads
//! the old owner and writes the new one, so the same key tests both the
//! block's first read and two different historical MPT proofs.
use super::*;
use neo_execution::{ContractManagement, Helper, NefFile};
use neo_primitives::{CallFlags, WitnessScope};
use neo_protocol::payloads::{Signer, Transaction};
use neo_vm::{OpCode, ScriptBuilder, StackItemType};

pub(super) const ID: &[u8] = b"one";

fn write_owner(code: &mut ScriptBuilder, mint: bool) -> Result<usize> {
    let offset = code.len();
    code.emit_instruction(OpCode::INITSLOT, &[1, if mint { 2 } else { 3 }]);
    code.emit_opcode(OpCode::LDARG1)
        .emit_push(ID)
        .emit_opcode(OpCode::EQUAL)
        .emit_opcode(OpCode::ASSERT)
        .emit_opcode(OpCode::LDARG1)
        .emit_syscall("System.Storage.GetReadOnlyContext")?
        .emit_syscall("System.Storage.Get")?
        .emit_opcode(OpCode::STLOC0)
        .emit_opcode(OpCode::LDLOC0);
    if mint {
        code.emit_opcode(OpCode::ISNULL);
    } else {
        code.emit_syscall("System.Runtime.CheckWitness")?;
    }
    code.emit_opcode(OpCode::ASSERT)
        .emit_opcode(OpCode::LDARG0)
        .emit_opcode(OpCode::LDARG1)
        .emit_syscall("System.Storage.GetContext")?
        .emit_syscall("System.Storage.Put")?
        .emit_opcode(OpCode::LDARG1)
        .emit_push_int(1)
        .emit_opcode(OpCode::LDARG0)
        .emit_opcode(OpCode::LDLOC0)
        .emit_push_int(4)
        .emit_pack()
        .emit_push_string("Transfer")
        .emit_syscall("System.Runtime.Notify")?
        .emit_push_bool(true)
        .emit_opcode(OpCode::RET);
    Ok(offset)
}

fn contract() -> Result<(NefFile, Vec<u8>)> {
    let mut code = ScriptBuilder::new();
    code.emit_push_string("ONE").emit_opcode(OpCode::RET);
    let decimals = code.len();
    code.emit_push_int(0).emit_opcode(OpCode::RET);
    let balance = code.len();
    code.emit_instruction(OpCode::INITSLOT, &[0, 1])
        .emit_opcode(OpCode::LDARG0)
        .emit_push(ID)
        .emit_syscall("System.Storage.GetReadOnlyContext")?
        .emit_syscall("System.Storage.Get")?
        .emit_opcode(OpCode::EQUAL)
        .emit_instruction(OpCode::CONVERT, &[StackItemType::Integer.to_byte()])
        .emit_opcode(OpCode::RET);
    let owner = code.len();
    code.emit_instruction(OpCode::INITSLOT, &[0, 1])
        .emit_opcode(OpCode::LDARG0)
        .emit_syscall("System.Storage.GetReadOnlyContext")?
        .emit_syscall("System.Storage.Get")?
        .emit_opcode(OpCode::RET);
    let mint = write_owner(&mut code, true)?;
    let transfer = write_owner(&mut code, false)?;
    let to = json!({"name":"to","type":"Hash160"});
    let id = json!({"name":"tokenId","type":"ByteArray"});
    let manifest = json!({
        "name":"ArchiveNFT","groups":[],"features":{},"supportedstandards":["NEP-11"],
        "abi":{"methods":[
            {"name":"symbol","offset":0,"returntype":"String","safe":true,"parameters":[]},
            {"name":"decimals","offset":decimals,"returntype":"Integer","safe":true,"parameters":[]},
            {"name":"balanceOf","offset":balance,"returntype":"Integer","safe":true,
             "parameters":[{"name":"owner","type":"Hash160"}]},
            {"name":"ownerOf","offset":owner,"returntype":"Hash160","safe":true,"parameters":[id]},
            {"name":"mint","offset":mint,"returntype":"Boolean","safe":false,"parameters":[to,id]},
            {"name":"transfer","offset":transfer,"returntype":"Boolean","safe":false,
             "parameters":[to,id,{"name":"data","type":"Any"}]}
        ],"events":[{"name":"Transfer","parameters":[{"name":"from","type":"Hash160"},
             to,{"name":"amount","type":"Integer"},id]}]},
        "permissions":[],"trusts":[],"extra":null
    });
    Ok((
        NefFile::new("ArchiveNFT".into(), code.to_array()),
        serde_json::to_vec(&manifest)?,
    ))
}

async fn invoke(
    net: &Network,
    payer: UInt160,
    mut script: ScriptBuilder,
    target: UInt160,
    method: &str,
    count: i64,
    nonce: u32,
) -> Result<Confirmed> {
    script
        .emit_push_int(count)
        .emit_pack()
        .emit_push_int(i64::from(CallFlags::ALL.bits()))
        .emit_push_string(method)
        .emit_push(&target.to_bytes())
        .emit_syscall("System.Contract.Call")?;
    if method != "deploy" {
        script.emit_opcode(OpCode::ASSERT);
    }
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(vec![Signer::new(payer, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_nonce(nonce);
    tx.set_valid_until_block(256);
    tx.set_system_fee(if method == "deploy" {
        1_500_000_000
    } else {
        100_000_000
    });
    tx.set_network_fee(30_000_000);
    transfer::sign_payer(net, &mut tx)?;
    confirm(net, &tx)
        .await
        .with_context(|| format!("NFT {method}"))
}

pub(super) async fn issue(net: &Network) -> Result<Transfers> {
    let payer = get_bft_address(&[transfer::committee(net)?.remove(0).0]);
    let recipient = KeyPair::generate()?.get_script_hash();
    let mut gas = transfer::unsigned(payer, recipient, 12345)?;
    transfer::sign_payer(net, &mut gas)?;
    let payment = confirm(net, &gas).await?;

    // Include a later failed credit to the same recipient inside the
    // history range, before the NFT transfers that close the interval.
    let (hash, raw) = transfer::reverted_credit_wire(net, recipient)?;
    net.rpc(1, "sendrawtransaction", json!([raw])).await?;
    let log = net.confirmed_log(1, &hash).await?;
    assert_eq!(log["executions"][0]["vmstate"], "FAULT");
    let height = net
        .rpc(1, "gettransactionheight", json!([hash]))
        .await?
        .as_u64()
        .context("reverted transfer height")?;
    let reverted = Confirmed { hash, raw, height };

    let (nef, manifest) = contract()?;
    let asset = Helper::get_contract_hash(&payer, nef.checksum, "ArchiveNFT");
    let mut deploy = ScriptBuilder::new();
    deploy.emit_push(&manifest).emit_push(&nef.to_bytes());
    invoke(
        net,
        payer,
        deploy,
        ContractManagement::new().hash(),
        "deploy",
        2,
        40,
    )
    .await?;
    let mut mint = ScriptBuilder::new();
    mint.emit_push(ID).emit_push(&payer.to_bytes());
    let minted = invoke(net, payer, mint, asset, "mint", 2, 41).await?;
    let mut send = ScriptBuilder::new();
    send.emit_opcode(OpCode::PUSHNULL)
        .emit_push(ID)
        .emit_push(&recipient.to_bytes());
    let sent = invoke(net, payer, send, asset, "transfer", 3, 42).await?;
    ensure!(payment.height < reverted.height && reverted.height < minted.height);
    ensure!(minted.height < sent.height);
    Ok(Transfers {
        payer,
        recipient,
        asset,
        payment,
        reverted,
        minted,
        sent,
    })
}
