using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
using Neo;
using Neo.Extensions;
using Neo.IO;
using Neo.Ledger;
using Neo.Network.P2P.Payloads;
using Neo.Persistence;
using Neo.Persistence.Providers;
using Neo.SmartContract.Native;

namespace CSharpParityOracle;

internal static class MempoolOps
{
    private static readonly MethodInfo MemPoolTryAddMethod = typeof(MemoryPool).GetMethod(
        "TryAdd",
        BindingFlags.Instance | BindingFlags.NonPublic,
        null,
        [typeof(Transaction), typeof(DataCache)],
        null)!;

    private static readonly MethodInfo MemPoolUpdateMethod = typeof(MemoryPool).GetMethod(
        "UpdatePoolForBlockPersisted",
        BindingFlags.Instance | BindingFlags.NonPublic,
        null,
        [typeof(Block), typeof(DataCache)],
        null)!;

    internal static JsonObject HandleMempoolSim(JsonElement req)
    {
        var hardfork = req.TryGetProperty("hardfork", out var hfEl) ? (hfEl.GetString() ?? "huyao") : "huyao";
        var maxTransactions = req.TryGetProperty("max_transactions", out var capEl) ? capEl.GetInt32() : 50_000;
        var (baseSettings, _) = Program.BuildSettings(hardfork);
        var settings = baseSettings with { MemoryPoolMaxTransactions = maxTransactions };

        var store = new MemoryStore();
        Program.PersistChainIntoStore(store, settings, req, includeMpt: false, includeTxResults: false);

        using var system = new NeoSystem(settings, new SingleMemoryStoreProvider(store));
        var results = new JsonArray();

        if (req.TryGetProperty("steps", out var stepsEl) && stepsEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var step in stepsEl.EnumerateArray())
            {
                var action = step.GetProperty("action").GetString() ?? "";
                switch (action)
                {
                    case "try_add":
                    {
                        var txBytes = Convert.FromHexString(step.GetProperty("tx_hex").GetString() ?? "");
                        Transaction tx;
                        try
                        {
                            tx = txBytes.AsSerializable<Transaction>();
                        }
                        catch
                        {
                            results.Add(new JsonObject { ["action"] = "try_add", ["result"] = nameof(VerifyResult.Invalid) });
                            break;
                        }

                        VerifyResult res;
                        UInt256 hash;
                        try
                        {
                            hash = tx.Hash;
                        }
                        catch
                        {
                            results.Add(new JsonObject { ["action"] = "try_add", ["result"] = nameof(VerifyResult.Invalid) });
                            break;
                        }
                        if (system.ContainsTransaction(hash) is var ct && ct != ContainsTransactionType.NotExist)
                        {
                            res = ct == ContainsTransactionType.ExistsInPool
                                ? VerifyResult.AlreadyInPool
                                : VerifyResult.AlreadyExists;
                        }
                        else if (system.ContainsConflictHash(hash, tx.Signers.Select(s => s.Account)))
                        {
                            res = VerifyResult.HasConflicts;
                        }
                        else
                        {
                            res = tx.VerifyStateIndependent(settings);
                            if (res == VerifyResult.Succeed)
                            {
                                try
                                {
                                    res = (VerifyResult)MemPoolTryAddMethod.Invoke(system.MemPool, [tx, system.StoreView])!;
                                }
                                catch (TargetInvocationException tie) when (tie.InnerException is not null)
                                {
                                    return new JsonObject { ["harness_error"] = $"{tie.InnerException.GetType().Name}: {tie.InnerException.Message}\n{tie.InnerException.StackTrace}" };
                                }
                            }
                        }
                        results.Add(new JsonObject { ["action"] = "try_add", ["result"] = res.ToString() });
                        break;
                    }
                    case "persist_block":
                    {
                        var snap = system.StoreView;
                        var prevHash = NativeContract.Ledger.CurrentHash(snap);
                        var nextIndex = NativeContract.Ledger.CurrentIndex(snap) + 1;
                        var timestamp = step.TryGetProperty("timestamp", out var tsEl)
                            ? tsEl.GetUInt64()
                            : Program.DefaultTimestampMs + nextIndex * 15_000UL;
                        var txList = new List<Transaction>();
                        if (step.TryGetProperty("txs", out var txsEl) && txsEl.ValueKind == JsonValueKind.Array)
                        {
                            foreach (var t in txsEl.EnumerateArray())
                                txList.Add(Convert.FromHexString(t.GetString() ?? "").AsSerializable<Transaction>());
                        }
                        var block = Program.BuildBlock(settings, prevHash, nextIndex, timestamp, 0, txList.ToArray());
                        Program.PersistSingleBlock(store, settings, block, null, null, false);
                        try
                        {
                            MemPoolUpdateMethod.Invoke(system.MemPool, [block, system.StoreView]);
                        }
                        catch (TargetInvocationException tie) when (tie.InnerException is not null)
                        {
                            return new JsonObject { ["harness_error"] = $"{tie.InnerException.GetType().Name}: {tie.InnerException.Message}\n{tie.InnerException.StackTrace}" };
                        }
                        results.Add(new JsonObject { ["action"] = "persist_block", ["index"] = (int)nextIndex });
                        break;
                    }
                    case "sorted_verified":
                    {
                        var maxCount = step.TryGetProperty("max_count", out var mcEl) ? mcEl.GetInt32() : -1;
                        var sorted = system.MemPool.GetSortedVerifiedTransactions(maxCount);
                        var hashes = new JsonArray();
                        foreach (var t in sorted)
                            hashes.Add(t.Hash.ToString());
                        results.Add(new JsonObject { ["action"] = "sorted_verified", ["hashes"] = hashes });
                        break;
                    }
                    case "snapshot_state":
                    {
                        system.MemPool.GetVerifiedAndUnverifiedTransactions(out var verified, out var unverified);
                        var vHashes = new JsonArray();
                        foreach (var t in verified)
                            vHashes.Add(t.Hash.ToString());
                        var uHashes = new JsonArray();
                        foreach (var t in unverified)
                            uHashes.Add(t.Hash.ToString());
                        results.Add(new JsonObject
                        {
                            ["action"] = "snapshot_state",
                            ["count"] = system.MemPool.Count,
                            ["verified_count"] = system.MemPool.VerifiedCount,
                            ["unverified_count"] = system.MemPool.UnVerifiedCount,
                            ["verified_hashes"] = vHashes,
                            ["unverified_hashes"] = uHashes,
                        });
                        break;
                    }
                    default:
                        return new JsonObject { ["harness_error"] = $"unknown mempool_sim action: {action}" };
                }
            }
        }

        return new JsonObject { ["results"] = results };
    }
}
