// H1 starts with the C# node serving P2P but its validator offline. A Rust
// quorum changes view, then one Rust process exits before the first proposal.
using System.Diagnostics;
using System.Text.Json;
using Akka.Actor;
using Neo;
using Neo.Cryptography.ECC;
using Neo.Extensions;
using Neo.Ledger;
using Neo.Network.P2P;
using Neo.Network.P2P.Payloads;
using Neo.Plugins.DBFTPlugin.Messages;
using Neo.SmartContract;
using Serilog.Events;

internal sealed class Rejoin(int seats)
{
    private readonly int quorum = seats - (seats - 1) / 3;
    private readonly object gate = new();
    private int[] survivors = [];
    private int spare;
    private UInt256 payment = null!;
    private bool proposed, collectReplies, started, requested, advanced;
    private int incoming = -1, recoveredBy = -1, commitView = -1;
    private readonly HashSet<int> cleanReplies = [];

    // Observe only accepted P2P messages. No plugin hooks or injected votes.
    private sealed class Observer : ReceiveActor
    {
        public Observer(Rejoin run, ECPoint[] validators)
        {
            Receive<Blockchain.RelayResult>(rr =>
            {
                if (rr.Result != VerifyResult.Succeed ||
                    rr.Inventory is not ExtensiblePayload { Category: "dBFT", ValidBlockStart: 0, ValidBlockEnd: 1 } payload)
                    return;
                var message = ConsensusMessage.DeserializeFrom(payload.Data);
                if (message.BlockIndex == 1 && message.ValidatorIndex < validators.Length &&
                    payload.Sender == Contract.CreateSignatureRedeemScript(validators[message.ValidatorIndex]).ToScriptHash())
                    run.Observe(message);
            });
        }
    }

    public void ObserveNetwork(NeoSystem neo, PrivateNetwork net, ECPoint[] validators, UInt256 hash)
    {
        int Index(int slot) => Array.IndexOf(validators, neo.Settings.StandbyCommittee[slot - 1]);
        survivors = net.RustSlots.Select(Index).ToArray();
        spare = Index(net.SpareSlot);
        payment = hash;
        if (Index(net.CSharpSlot) != 1 || survivors[0] != 0 || survivors[^1] != seats - 1 ||
            survivors.Length != quorum - 1 || survivors.Append(spare).Append(1).Distinct().Count() != quorum + 1)
            throw new InvalidDataException("Generated validator indices do not match the rejoin schedule");
        var observer = neo.ActorSystem.ActorOf(Props.Create(() => new Observer(this, validators)));
        neo.ActorSystem.EventStream.Subscribe(observer, typeof(Blockchain.RelayResult));
    }

    private void Observe(ConsensusMessage message)
    {
        lock (gate)
        {
            if (message is PrepareRequest { ViewNumber: 1, ValidatorIndex: 0 } proposal)
                proposed = proposal.TransactionHashes.Length == 1 && proposal.TransactionHashes[0] == payment;
            // F+1 responders are selected per requester, but replies are broadcast.
            // For example, in a seven-seat network Rust 0 can answer Rust 6 and
            // C# 1 can use that same proof. The message has no requester field.
            if (collectReplies && message is RecoveryMessage { ViewNumber: 1 } reply &&
                survivors.Contains(reply.ValidatorIndex) &&
                reply.ChangeViewMessages.Keys.Select(i => (int)i).Order().SequenceEqual(survivors.Append(spare).Order()) &&
                reply.ChangeViewMessages.Values.All(c => c.OriginalViewNumber == 0) &&
                reply.PrepareRequestMessage == null && reply.PreparationHash == null &&
                reply.PreparationMessages.Count == 0 && reply.CommitMessages.Count == 0)
                cleanReplies.Add(reply.ValidatorIndex);
        }
    }

    public async Task WaitForStall(NeoSystem neo, PrivateNetwork net, LocalNode node, CancellationToken timeout)
    {
        var elapsed = Stopwatch.StartNew();
        // Ensure the primary can propose a real transaction before enabling
        // the last vote needed for v0 -> v1. No client resubmits it later.
        while (!(await net.Rpc(net.RustSlots[0], "getrawmempool")).EnumerateArray()
            .Any(tx => tx.GetString() == payment.ToString()))
            await Poll("verified transfer at Rust index 0");
        await net.StartRust(neo.GenesisBlock.Hash, net.SpareSlot);
        while (true)
        {
            var sample = await net.Health(net.RustSlots[0]);
            if (InViewOne(sample, 0, out var round))
            {
                if (round.GetProperty("proposal_received").GetBoolean())
                    throw new InvalidDataException("Missed the spare's pre-proposal exit window");
                break;
            }
            await Poll("Rust index 0 to enter H1 v1", 100);
        }
        await net.StopRust(net.SpareSlot);
        var offline = Enumerable.Range(0, seats).Except(survivors).ToArray();
        Console.WriteLine($"H1 v1 Rust [{string.Join(',', survivors)}], offline signers [{string.Join(',', offline)}], stopped Rust {spare}");
        while (true)
        {
            var samples = await Task.WhenAll(net.RustSlots.Select(net.Health));
            var peers = node.GetRemoteNodes().Where(p => p.IsFullNode && p.Version?.Network == neo.Settings.Network)
                .Select(p => (int)p.ListenerTcpPort).ToHashSet();
            var stalled = samples.Select((s, i) => Stalled(s, survivors[i])).Count(ok => ok);
            bool seen;
            lock (gate) seen = proposed;
            if (seen && stalled == survivors.Length && peers.SetEquals(net.RustSlots.Select(i => net.BasePort + i))) break;
            await Poll($"H1 v1 evidence (transfer proposal={seen}, peers={peers.Count}, stalled seats={stalled}/{survivors.Length})");
        }
        // The P2P observer and dBFT plugin run on different actors. Start
        // collecting before the plugin starts, then require its own request
        // and re-verification from the same sender in ObservePlugin and Verify.
        lock (gate) collectReplies = true;
        Console.WriteLine($"Each Rust seat observed {quorum - 1}/{quorum} preparations, {quorum - 1} CVs for v2 > F={seats - quorum}, 0 commits. Starting C# index 1");

        async Task Poll(string evidence, int ms = 250)
        {
            if (elapsed.Elapsed > TimeSpan.FromMinutes(2))
                throw new TimeoutException($"Timed out waiting for {evidence}");
            await Task.Delay(ms, timeout);
        }

        bool InViewOne(JsonElement sample, int seat, out JsonElement round)
        {
            if (sample.GetProperty("current_height").GetInt32() != 0)
                throw new InvalidDataException("A block was committed before rejoin");
            return sample.TryGetProperty("consensus", out round) &&
                sample.GetProperty("sample_status").GetString() == "fresh" &&
                sample.GetProperty("role_sample_current").GetBoolean() &&
                round.GetProperty("height").GetInt32() == 1 && round.GetProperty("view").GetInt32() == 1 &&
                round.GetProperty("primary").GetInt32() == 0 && round.GetProperty("seat").GetInt32() == seat &&
                round.GetProperty("quorum").GetInt32() == quorum;
        }

        bool Stalled(JsonElement sample, int seat) =>
            InViewOne(sample, seat, out var round) && round.GetProperty("proposal_received").GetBoolean() &&
            !round.GetProperty("proposal_rejected").GetBoolean() && !round.GetProperty("block_assembled").GetBoolean() &&
            round.GetProperty("missing_transactions").GetRawText() == "0" &&
            round.GetProperty("preparations").GetInt32() == quorum - 1 &&
            round.GetProperty("height_commits").GetInt32() == 0 && round.GetProperty("waiting_for_view").GetBoolean() &&
            round.GetProperty("requested_view").GetRawText() == "2" &&
            round.GetProperty("change_view_votes").GetInt32() == quorum - 1;
    }

    // The official plugin emits the re-verification totals synchronously at
    // the end of each RecoveryMessage, without repeating its height or sender.
    public void ObservePlugin(LogEvent entry)
    {
        int Number(string key) => (entry.Properties.GetValueOrDefault(key) as ScalarValue)?.Value switch
        {
            byte n => n, int n => n, uint n when n <= int.MaxValue => (int)n, _ => -1
        };
        lock (gate)
        {
            var view = Number("ViewNumber");
            var sender = Number("ValidatorIndex");
            var stage = entry.MessageTemplate.Text.Split(':', 2)[0];
            if (stage == "Recovery finished")
            {
                if (incoming >= 0 && advanced && recoveredBy < 0 && Number("ValidChangeViews") == quorum &&
                    Number("TotalChangeViews") == quorum && Number("TotalPrepReq") == 0 &&
                    Number("TotalPrepResponses") == 0 && Number("TotalCommits") == 0)
                    recoveredBy = incoming;
                incoming = -1;
                advanced = false;
            }
            if (Number("BlockIndex") != 1) return;
            if (stage == "Initialize" && sender == 1)
            {
                if (view == 0) started = true;
                if (view == 1 && incoming >= 0) advanced = true;
            }
            if (stage == "Sending RecoveryRequest" && view == 0 && started) requested = true;
            if (stage == "OnRecoveryMessageReceived" && view == 1 && requested) incoming = sender;
            if (stage == "Sending Commit" && commitView < 0) commitView = view;
        }
    }

    public void CheckFirstCommit()
    {
        lock (gate)
            if (commitView is 0 or 1)
                throw new InvalidDataException($"C# committed in abandoned view {commitView} at H1");
    }

    public void Verify(List<Block> blocks)
    {
        lock (gate)
        {
            if (!cleanReplies.Contains(recoveredBy) || commitView < 2 ||
                blocks[0].PrimaryIndex != (1 + seats - commitView % seats) % seats)
                throw new InvalidDataException($"Missing Rust to C# recovery proof at H1 (sender {recoveredBy}, clean replies [{string.Join(',', cleanReplies.Order())}], Commit v{commitView}, primary {blocks[0].PrimaryIndex})");
            if (blocks[0].Transactions.Length != 1 || blocks[0].Transactions[0].Hash != payment ||
                blocks.Skip(1).Any(b => b.Transactions.Length != 0))
                throw new InvalidDataException("Expected exactly one nonempty block containing the original H1 transfer");
            Console.WriteLine($"Rust {recoveredBy} -> C# 1 reverified {quorum}/{quorum} CVs v0->1, 0 preparations or commits. H1 Commit v{commitView}, one transfer");
        }
    }
}
