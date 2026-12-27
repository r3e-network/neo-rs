//! Exercise the whole operator path, including the actual native dispatch in
//! a disposable VM snapshot. A static decoder alone cannot validate call order.
use super::*;
use crate::admin::council_analysis::CouncilSample;
use neo_execution::Contract;
use neo_execution::native::{ContractManagement, NativeContract, Notary, PolicyContract};
use neo_primitives::CallFlags;
use neo_vm::ScriptBuilder;

fn proposal(system: &NeoSystem, reverse: bool) -> Value {
    let settings = system.settings();
    let committee =
        Contract::try_create_multi_sig_contract(3, &settings.standby_committee).unwrap();
    let mut tx = council_transaction(committee.script_hash());
    tx.set_system_fee(75_000_000);
    let mut script = ScriptBuilder::new();
    let policy = PolicyContract::new().hash();
    let mut calls: [(_, &str, &[i64]); 6] = [
        (policy, "setMaxValidUntilBlockIncrement", &[2_880]),
        (policy, "setMaxTraceableBlocks", &[5_760]),
        (Notary::new().hash(), "setMaxNotValidBeforeDelta", &[120]),
        (policy, "setAttributeFee", &[34, 5_000_000]),
        (
            ContractManagement::new().hash(),
            "setMinimumDeploymentFee",
            &[100_000_000],
        ),
        (policy, "setTemporaryStorageMaxTTL", &[2_400_000]),
    ];
    if reverse {
        calls.swap(0, 1);
    }
    for (contract, method, arguments) in calls {
        for value in arguments.iter().rev() {
            script.emit_push_int(*value);
        }
        script
            .emit_push_int(i64::try_from(arguments.len()).unwrap())
            .emit_pack();
        crate::rpc_helpers::emit_contract_invocation(
            &mut script,
            &contract,
            method,
            CallFlags::STATES,
        )
        .unwrap();
    }
    tx.set_script(script.to_array());
    json!({"kind":"council","source":"manual","payload":tx.to_json(settings).to_string()})
}

#[tokio::test]
async fn combined_native_policy_changes_require_the_proposed_order_and_preserve_committed_values() {
    let (system, _) = council_draft();
    let inspect = |reverse| {
        crate::RpcServerWallet::inspect_council(&system, &proposal(&system, reverse), 100_000_000)
    };
    let reviewed = inspect(false).unwrap();
    assert_eq!(reviewed["simulation"]["vmstate"], "HALT");
    let calls = &reviewed["calls"];
    assert_eq!(calls[0]["current"], "5760");
    assert_eq!(calls[0]["arguments"], json!(["2880"]));
    assert_eq!(calls[3]["arguments"], json!(["34", "5000000"]));
    let sample = CouncilSample::from_preview(&reviewed).unwrap();
    let evidence = sample.evidence["council"]["changes"].as_array().unwrap();
    let topics: Vec<_> = evidence
        .iter()
        .map(|item| item["topic"].as_str().unwrap())
        .collect();
    assert_eq!(
        topics,
        [
            "validity_window",
            "traceability",
            "notary_window",
            "attribute_fee",
            "deployment_fee",
            "temporary_storage",
        ]
    );
    assert_eq!(evidence[0]["delta_band"], -2);
    for entry in evidence {
        assert_eq!(entry.as_object().unwrap().len(), 3);
        assert_eq!(entry["targets"], 0);
        assert!(entry.get("delta_band").is_some());
    }
    // In the opposite order the proposed history window is equal to the
    // current validity increment, which the native contract forbids.
    let error = inspect(true).unwrap_err();
    assert!(error.contains("failed local VM simulation"), "{error}");
    assert_eq!(&inspect(false).unwrap()["calls"], calls);
    assert_eq!(system.current_block_index(), 0);
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}
