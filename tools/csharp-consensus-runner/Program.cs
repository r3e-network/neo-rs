// Exercise the real validator plugin in an independent process, with no
// coverage hooks, injected timers, RPC signing service or public peers.
using System.Net;
using System.Text.Json;
using Akka.Actor;
using Microsoft.Extensions.Configuration;
using Neo;
using Neo.Cryptography;
using Neo.Cryptography.ECC;
using Neo.Extensions;
using Neo.IO;
using Neo.Ledger;
using Neo.Network.P2P;
using Neo.Network.P2P.Payloads;
using Neo.Plugins.DBFTPlugin;
using Neo.SmartContract;
using Neo.SmartContract.Native;
using Neo.VM;

if (args.Length is not (2 or 3) || (args.Length == 3 && args[2] is not ("--iara" or "--rejoin")) ||
    !File.Exists(args[0]) || !int.TryParse(args[1], out var seats) || seats is not (4 or 7))
{
    Console.Error.WriteLine("Usage: csharp-consensus-runner <path-to-neo-node> <4|7> [--iara|--rejoin]");
    return 2;
}

const int amount = 12_345;
const uint delay = 4;
var scheduleIara = args.Length == 3 && args[2] == "--iara";
var rejoin = args.Length == 3 && args[2] == "--rejoin" ? new Rejoin(seats) : null;
uint? activation = null;
using var deadline = new CancellationTokenSource(TimeSpan.FromMinutes(6));
Console.CancelKeyPress += (_, e) =>
{
    e.Cancel = true;
    deadline.Cancel();
};
var timeout = deadline.Token;
using var progress = new ConsensusLog(rejoin);
try
{
    // Only report success once every temporary validator has shut down.
    Console.WriteLine(await RunAsync());
    return 0;
}
catch (OperationCanceledException) when (timeout.IsCancellationRequested)
{
    Console.Error.WriteLine("Consensus check cancelled or six-minute budget exhausted.");
    Console.Error.WriteLine(progress.Describe());
    return 1;
}
catch (Exception ex)
{
    Console.Error.WriteLine(progress.Describe());
    Console.Error.WriteLine(ex);
    return 1;
}

async Task<string> RunAsync()
{
    await using var net = new PrivateNetwork(Path.GetFullPath(args[0]), seats, timeout);
    var settings = await net.Initialize(rejoin != null);
    var committee = settings.StandbyCommittee;
    var live = net.RustSlots.Append(net.CSharpSlot).ToArray();
    var active = live.Select(slot => committee[slot - 1]).Order().ToArray();
    var multisig = Contract.CreateMultiSigContract(live.Length, committee);
    // For seven members a committee majority is four signatures. The funded
    // genesis account and the block witness instead require five.
    var majority = Contract.CreateMultiSigContract(seats / 2 + 1, committee);
    var gas = NativeContract.GAS.Hash;
    // Use a separate, initially empty script hash. Committee and primary
    // rewards could otherwise satisfy a lower-bound balance check by themselves.
    var recipient = UInt160.Parse("0x1234567890123456789012345678901234567890");
    var config = new ConfigurationBuilder().AddInMemoryCollection(new Dictionary<string, string?> {
        ["Dbft:AutoStart"] = "false",
        ["Dbft:IgnoreRecoveryLogs"] = "true"
    }).Build();
    var dbft = new DBFTPlugin(new DbftSettings(config.GetSection("Dbft")));
    using var neo = new NeoSystem(settings);
    var local = committee[net.CSharpSlot - 1];

    ECPoint[] validators;
    using (var view = neo.GetSnapshotCache())
    {
        Check(NativeContract.Ledger.CurrentIndex(view) == 0, "Unexpected chain tip before quorum");
        Check(NativeContract.GAS.BalanceOf(view, recipient).IsZero, "Recipient already funded");
        validators = NativeContract.NEO.GetNextBlockValidators(view, seats).ToArray();
        Check(validators.Order().SequenceEqual(committee.Order()), "Genesis committee differs");
        if (scheduleIara)
        {
            Check(NativeContract.NEO.GetCommitteeAddress(view) == majority.ScriptHash, "Wrong committee witness");
            Check(!NativeContract.Policy.TryGetActivationHeightFromStorage(view, Hardfork.HF_Iara, out _),
                "Unexpected existing Iara schedule");
        }
    }
    // Completing the mesh lets the Rust seats begin their first round. Do all
    // wallet work first so a slow key derivation cannot make C# join mid-view.
    var wallet = net.Wallet(net.CSharpSlot, settings);
    var payment = SignTransfer(0x12345678, scheduleIara);
    Transaction? afterRestart = null;
    rejoin?.ObserveNetwork(neo, net, validators, payment.Hash);
    await net.StartRust(neo.GenesisBlock.Hash, net.RustSlots);
    neo.StartNode(new ChannelsConfig {
        Tcp = new IPEndPoint(IPAddress.Loopback, net.BasePort + net.CSharpSlot),
        MinDesiredConnections = net.RustCount, MaxConnections = 10, MaxConnectionsPerAddress = 10
    });
    if (rejoin == null) dbft.Start(wallet);
    var node = await neo.LocalNode.Ask<LocalNode>(new LocalNode.GetInstance(), timeout);
    await ConnectValidators();
    await Submit(payment);
    if (rejoin != null)
    {
        await rejoin.WaitForStall(neo, net, node, timeout);
        dbft.Start(wallet);
    }
    Console.WriteLine($"{net.RustCount} Rust + 1 C# (index {Array.IndexOf(validators, local)}) of {seats} seats. Genesis {neo.GenesisBlock.Hash}");

    var primaries = new HashSet<ECPoint>();
    var blocks = new List<Block>();
    var target = rejoin != null ? (uint)seats + 1 : (uint)(2 * seats) + (scheduleIara ? delay + 2 : 0);
    while (blocks.Count < target)
    {
        await Task.Delay(250, timeout);
        rejoin?.CheckFirstCommit();
        ReadCommitted();
        if (activation is uint fork && blocks.Count > fork && afterRestart == null)
        {
            // Exercise recovery from a persisted header with the verification
            // script omitted. This quorum cannot advance without the restarted seat.
            var tip = blocks[^1];
            var previous = node.GetRemoteNodes()
                .Where(peer => peer.ListenerTcpPort == net.BasePort + net.RustCount)
                .ToArray();
            await net.RestartLast(tip.Index, tip.Hash);
            await ConnectValidators(previous);
            afterRestart = SignTransfer(0x12345679, false);
            await Submit(afterRestart);
            using var resumed = neo.GetSnapshotCache();
            target = Math.Max(target, NativeContract.Ledger.CurrentIndex(resumed) + (uint)seats + 2);
            Console.WriteLine($"Restored node-{net.RustCount} at #{tip.Index}. Submitted {afterRestart.Hash}");
        }
    }
    Check(primaries.Contains(local) && primaries.Count > 1, "Expected both C# and Rust primaries");
    var expectedBalance = afterRestart == null ? amount : 2 * amount;
    using (var view = neo.GetSnapshotCache())
    {
        var included = CheckReceipt(payment);
        Check(NativeContract.GAS.BalanceOf(view, recipient) == expectedBalance, "Unexpected C# balance");
        if (scheduleIara)
        {
            Check(activation == included + delay && activation < target, "Missing Iara transition");
            Check(NativeContract.Ledger.GetLastHeaderWithScript(view)?.Index == activation,
                "Unexpected persisted C# witness reference");
            Check(afterRestart != null && CheckReceipt(afterRestart) > activation + 1, "Missing post-restart transfer");
        }

        uint CheckReceipt(Transaction tx)
        {
            var block = blocks.Single(b => b.Transactions.Any(t => t.Hash == tx.Hash));
            var state = NativeContract.Ledger.GetTransactionState(view, tx.Hash);
            Check(state?.State == VMState.HALT && state.BlockIndex == block.Index, "Unexpected C# receipt");
            Console.WriteLine($"{tx.Hash} HALT at #{block.Index}");
            return block.Index;
        }
    }

    // Keep dBFT alive until even the last Rust member has persisted the tail.
    // Compare full wire bytes because block hashes omit witnesses.
    await Task.WhenAll(net.RustSlots.Select(CheckRust));
    rejoin?.Verify(blocks);
    return $"Verified {target} blocks, every witness, application logs, balance {expectedBalance}";

    void ReadCommitted()
    {
        using var view = neo.GetSnapshotCache();
        var height = NativeContract.Ledger.CurrentIndex(view);
        while (blocks.Count < Math.Min(height, target))
        {
            var index = (uint)blocks.Count + 1;
            var block = NativeContract.Ledger.GetBlock(view, index) ?? throw new InvalidDataException($"Missing block {index}");
            Check(block.Index == index && block.PrevHash == (blocks.Count == 0 ? neo.GenesisBlock.Hash : blocks[^1].Hash),
                $"Broken chain at {index}");
            Check(block.PrimaryIndex < validators.Length && active.Contains(validators[block.PrimaryIndex]),
                $"Offline primary at {index}");
            if (scheduleIara && block.Transactions.Any(tx => tx.Hash == payment.Hash))
            {
                activation = index + delay;
                Check(NativeContract.Policy.TryGetActivationHeightFromStorage(view, Hardfork.HF_Iara, out var stored)
                    && activation == stored, $"Iara not scheduled at {activation}");
            }
            CheckQuorum(block);
            primaries.Add(validators[block.PrimaryIndex]);
            blocks.Add(block);
            Console.WriteLine($"#{index} v{block.Version} primary {block.PrimaryIndex} [{live.Length}/{seats}] " +
                $"script={block.Witness.VerificationScript.Length} {block.Hash}");
        }
    }

    static void Check(bool ok, string what)
    {
        if (!ok) throw new InvalidDataException(what);
    }

    async Task ConnectValidators(RemoteNode[]? previous = null)
    {
        // TCP actor counts include connections before Version and transient
        // duplicates. Require each expected validator's own announced endpoint.
        var expected = net.RustSlots.Select(slot => net.BasePort + slot).ToArray();
        for (var poll = 0; ; poll++)
        {
            var connected = node.GetRemoteNodes()
                .Where(peer => peer.IsFullNode && peer.Version?.Network == settings.Network)
                .Where(peer => previous == null || !previous.Any(old => ReferenceEquals(peer, old)))
                .Select(peer => peer.ListenerTcpPort);
            var missing = expected.Except(connected).ToArray();
            if (missing.Length == 0) return;
            if (poll % 12 == 0)
                foreach (var port in missing)
                    neo.LocalNode.Tell(new Peer.Connect(new IPEndPoint(IPAddress.Loopback, port), false));
            await Task.Delay(250, timeout);
        }
    }

    async Task Submit(Transaction tx)
    {
        var result = await neo.Blockchain.Ask<Blockchain.RelayResult>(tx, timeout);
        Check(result.Result == VerifyResult.Succeed, $"C# admission: {result.Result}");
    }

    Transaction SignTransfer(uint nonce, bool govern)
    {
        using var view = neo.GetSnapshotCache();
        using var script = new ScriptBuilder();
        var addCommittee = govern && majority.ScriptHash != multisig.ScriptHash;
        script.EmitDynamicCall(gas, "transfer", multisig.ScriptHash, recipient, new System.Numerics.BigInteger(amount), null!);
        script.Emit(OpCode.ASSERT);
        if (govern)
            script.EmitDynamicCall(NativeContract.Policy.Hash, "activateHardfork", "Iara", new System.Numerics.BigInteger(delay));
        var signers = new List<Signer> { new() { Account = multisig.ScriptHash, Scopes = WitnessScope.CalledByEntry } };
        if (addCommittee) signers.Add(new Signer { Account = majority.ScriptHash, Scopes = WitnessScope.CalledByEntry });
        var tx = new Transaction {
            Version = 0, Nonce = nonce, Script = script.ToArray(), ValidUntilBlock = 256,
            Signers = signers.ToArray(),
            Attributes = [], Witnesses = [], SystemFee = 20_000_000, NetworkFee = 30_000_000
        };
        var ctx = new ContractParametersContext(view, tx, settings.Network);
        foreach (var slot in live)
        {
            var signer = net.Wallet(slot, settings);
            signer.CreateAccount(multisig);
            if (addCommittee) signer.CreateAccount(majority);
            Check(signer.Sign(ctx), $"Could not sign transfer with test slot {slot}");
        }
        Check(ctx.Completed, "Incomplete test transfer");
        tx.Witnesses = ctx.GetWitnesses();
        return tx;
    }

    void CheckQuorum(Block block)
    {
        // The committee stays constant. The first v1 block still carries the
        // redeem script. Later v1 blocks omit it, never the signatures.
        var expectedVersion = block.Index >= activation ? 1u : 0u;
        var carried = block.Witness.VerificationScript.Span;
        Check(block.Version == expectedVersion && block.NextConsensus == multisig.ScriptHash &&
            (block.Index > activation ? carried.IsEmpty : carried.SequenceEqual(multisig.Script)),
            $"Unexpected header or verification script at {block.Index}");
        var data = block.GetSignData(settings.Network);
        var script = block.Witness.InvocationScript.Span;
        const int push = 2 + 64;
        Check(script.Length == active.Length * push, $"Unexpected signature count at {block.Index}");
        foreach (var key in active)
        {
            Check(script[0] == (byte)OpCode.PUSHDATA1 && script[1] == 64 &&
                Crypto.VerifySignature(data, script.Slice(2, 64), key), $"Missing vote from {key} at {block.Index}");
            script = script[push..];
        }
    }

    async Task CheckRust(int slot)
    {
        await net.WaitForHeight(slot, target);
        foreach (var block in blocks)
        {
            var wire = await net.Rpc(slot, "getblock", block.Index, false);
            Check(wire.GetString() == Convert.ToBase64String(block.ToArray()), $"Wire mismatch on node-{slot} at {block.Index}");
        }
        await CheckTransfer(slot, payment, scheduleIara);
        if (afterRestart != null) await CheckTransfer(slot, afterRestart, false);
        var balance = await net.Rpc(slot, "invokefunction", gas.ToString(), "balanceOf",
            new[] { new { type = "Hash160", value = recipient.ToString() } });
        Check(balance.GetProperty("state").GetString() == "HALT" &&
            balance.GetProperty("stack")[0].GetProperty("value").GetString() == expectedBalance.ToString(),
            $"Unexpected GAS balance on node-{slot}");
    }

    async Task CheckTransfer(int slot, Transaction tx, bool govern)
    {
        var log = await net.Rpc(slot, "getapplicationlog", tx.Hash.ToString());
        var execution = log.GetProperty("executions").EnumerateArray().Single();
        Check(log.GetProperty("txid").GetString() == tx.Hash.ToString() &&
            execution.GetProperty("vmstate").GetString() == "HALT", $"Unexpected receipt on node-{slot}");
        if (govern)
        {
            var scheduled = execution.GetProperty("notifications").EnumerateArray().Single(n =>
                n.GetProperty("contract").GetString() == NativeContract.Policy.Hash.ToString() &&
                n.GetProperty("eventname").GetString() == "HardforkActivationScheduled");
            var args = scheduled.GetProperty("state").GetProperty("value");
            Check(args.GetArrayLength() == 2 && args[0].GetProperty("value").GetBytesFromBase64().AsSpan().SequenceEqual("Iara"u8)
                && args[1].GetProperty("value").GetString() == activation.ToString(), $"Iara event mismatch on node-{slot}");
        }
        var transfer = execution.GetProperty("notifications").EnumerateArray().Single(n =>
            n.GetProperty("contract").GetString() == gas.ToString() && n.GetProperty("eventname").GetString() == "Transfer");
        var fields = transfer.GetProperty("state").GetProperty("value");
        Check(fields.GetArrayLength() == 3 && Address(fields[0], multisig.ScriptHash) && Address(fields[1], recipient) &&
            fields[2].GetProperty("value").GetString() == amount.ToString(), $"Wrong transfer on node-{slot}");
    }

    static bool Address(JsonElement item, UInt160 address) =>
        item.GetProperty("value").GetBytesFromBase64().AsSpan().SequenceEqual(address.ToArray());
}
