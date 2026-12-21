using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.Extensions.Configuration;
using Neo;
using Neo.Cryptography;
using Neo.Extensions;
using Neo.IO;
using Neo.Ledger;
using Neo.Network.P2P.Payloads;
using Neo.Persistence;
using Neo.Persistence.Providers;
using Neo.Plugins.ApplicationLogs;
using Neo.Plugins.ApplicationLogs.Store;
using Neo.Plugins.RpcServer;
using Neo.Plugins.Trackers.NEP_11;
using Neo.Plugins.Trackers.NEP_17;
using Neo.SmartContract;
using Neo.SmartContract.Native;
using Neo.VM;

namespace CSharpParityOracle;

internal static class PluginsRpcOps
{
    private static readonly ConstructorInfo AppExecCtor = typeof(Blockchain.ApplicationExecuted).GetConstructor(
        BindingFlags.Instance | BindingFlags.NonPublic,
        null,
        [typeof(ApplicationEngine)],
        null)!;

    private static Blockchain.ApplicationExecuted WrapExecuted(ApplicationEngine engine) =>
        (Blockchain.ApplicationExecuted)AppExecCtor.Invoke([engine]);

    private static readonly byte[] OnPersistScript;
    private static readonly byte[] PostPersistScript;

    static PluginsRpcOps()
    {
        using (var sb = new ScriptBuilder())
        {
            sb.EmitSysCall(ApplicationEngine.System_Contract_NativeOnPersist);
            OnPersistScript = sb.ToArray();
        }
        using (var sb = new ScriptBuilder())
        {
            sb.EmitSysCall(ApplicationEngine.System_Contract_NativePostPersist);
            PostPersistScript = sb.ToArray();
        }
    }

    internal static JsonObject HandlePluginsRpcBatch(JsonElement req)
    {
        var (settings, _) = Program.BuildSettingsFromReq(req);

        var config = new ConfigurationBuilder()
            .AddInMemoryCollection(new Dictionary<string, string?>
            {
                ["AppLogs:MaxStackSize"] = "65535",
                ["AppLogs:Debug"] = "false",
            })
            .Build();
        ApplicationLogsSettings.Load(config.GetSection("AppLogs"));

        var chainStore = new MemoryStore();
        var logsStore = new MemoryStore();
        var tokensStore = new MemoryStore();
        using var neoStore = new NeoStore(logsStore);

        // Persist genesis into chainStore BEFORE constructing NeoSystem so Blockchain.OnInitialize
        // sees Ledger.Initialized == true and does not re-persist genesis (which would double-apply
        // HF_Faun's 10,000x ExecFeeFactor scaling!).
        var genesis = NeoSystem.CreateGenesisBlock(settings);
        var genesisExecs = new List<Blockchain.ApplicationExecuted>();
        {
            using var gCache = new StoreCache(chainStore.GetSnapshot());
            using (var onPersist = ApplicationEngine.Create(TriggerType.OnPersist, null, gCache, genesis, settings, 0))
            {
                onPersist.LoadScript(OnPersistScript);
                if (onPersist.Execute() != VMState.HALT)
                    throw new InvalidOperationException($"Genesis OnPersist faulted: {onPersist.FaultException?.GetBaseException().Message}");
                genesisExecs.Add(WrapExecuted(onPersist));
            }
            using (var postPersist = ApplicationEngine.Create(TriggerType.PostPersist, null, gCache, genesis, settings, 0))
            {
                postPersist.LoadScript(PostPersistScript);
                if (postPersist.Execute() != VMState.HALT)
                    throw new InvalidOperationException($"Genesis PostPersist faulted: {postPersist.FaultException?.GetBaseException().Message}");
                genesisExecs.Add(WrapExecuted(postPersist));
            }
            neoStore.StartBlockLogBatch();
            neoStore.PutBlockLog(genesis, genesisExecs);
            gCache.Commit();
            neoStore.CommitBlockLog();
        }

        using var system = new NeoSystem(settings, new SingleMemoryStoreProvider(chainStore));
        var nep17 = new Nep17Tracker(tokensStore, 1000, true, system);
        var nep11 = new Nep11Tracker(tokensStore, 1000, true, system);
        // Replay genesis notifications into the token trackers so genesis NEO/GAS
        // balances match NeoGo and neo-rs (which attach trackers before genesis persist).
        using (var genesisTrackerCache = new StoreCache(chainStore.GetSnapshot()))
        {
            nep17.ResetBatch();
            nep17.OnPersist(system, genesis, genesisTrackerCache.CloneCache(), genesisExecs);
            nep11.ResetBatch();
            nep11.OnPersist(system, genesis, genesisTrackerCache.CloneCache(), genesisExecs);
            nep17.Commit();
            nep11.Commit();
        }
        using var logReader = new LogReader();
        typeof(LogReader).GetField("_neostore", BindingFlags.Instance | BindingFlags.NonPublic)!.SetValue(logReader, neoStore);
        typeof(LogReader).GetField("_neosystem", BindingFlags.Instance | BindingFlags.NonPublic)!.SetValue(logReader, system);

        void PersistWithPlugins(Block block)
        {
            var appExecutedList = new List<Blockchain.ApplicationExecuted>();
            using var blockCache = new StoreCache(chainStore.GetSnapshot());

            TransactionState[] transactionStates;
            using (var onPersist = ApplicationEngine.Create(TriggerType.OnPersist, null, blockCache, block, settings, 0))
            {
                onPersist.LoadScript(OnPersistScript);
                if (onPersist.Execute() != VMState.HALT)
                    throw new InvalidOperationException($"OnPersist faulted: {onPersist.FaultException?.GetBaseException().Message}");
                transactionStates = onPersist.GetState<TransactionState[]>()!;
                appExecutedList.Add(WrapExecuted(onPersist));
            }

            var clonedSnapshot = blockCache.CloneCache();
            var persistTxVmState = settings.IsHardforkEnabled(Hardfork.HF_Huyao, block.Index);
            foreach (var transactionState in transactionStates)
            {
                var tx = transactionState.Transaction!;
                using var engine = ApplicationEngine.Create(TriggerType.Application, tx, clonedSnapshot, block, settings, tx.SystemFee);
                engine.LoadScript(tx.Script);
                transactionState.State = engine.Execute();
                if (persistTxVmState)
                {
                    var txStateKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)11, tx.Hash);
                    blockCache.GetAndChange(txStateKey)!.GetInteroperable<TransactionState>().State = transactionState.State;
                }
                appExecutedList.Add(WrapExecuted(engine));
                if (transactionState.State == VMState.HALT)
                    clonedSnapshot.Commit();
                else
                    clonedSnapshot = blockCache.CloneCache();
            }

            using (var postPersist = ApplicationEngine.Create(TriggerType.PostPersist, null, blockCache, block, settings, 0))
            {
                postPersist.LoadScript(PostPersistScript);
                if (postPersist.Execute() != VMState.HALT)
                    throw new InvalidOperationException($"PostPersist faulted: {postPersist.FaultException?.GetBaseException().Message}");
                appExecutedList.Add(WrapExecuted(postPersist));
            }

            neoStore.StartBlockLogBatch();
            neoStore.PutBlockLog(block, appExecutedList);
            nep17.ResetBatch();
            nep17.OnPersist(system, block, blockCache.CloneCache(), appExecutedList);
            nep11.ResetBatch();
            nep11.OnPersist(system, block, blockCache.CloneCache(), appExecutedList);

            blockCache.Commit();
            neoStore.CommitBlockLog();
            nep17.Commit();
            nep11.Commit();
        }

        var perBlockJson = new JsonArray
        {
            new JsonObject
            {
                ["index"] = 0,
                ["hash"] = genesis.Hash.ToString(),
            }
        };

        var prevHash = genesis.Hash;
        uint blockIndex = 1;
        if (req.TryGetProperty("blocks", out var blocksEl) && blocksEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var bSpec in blocksEl.EnumerateArray())
            {
                var timestamp = bSpec.TryGetProperty("timestamp", out var tsEl)
                    ? tsEl.GetUInt64()
                    : Program.DefaultTimestampMs + blockIndex * 15_000UL;
                var txList = new List<Transaction>();
                if (bSpec.TryGetProperty("txs", out var txsEl) && txsEl.ValueKind == JsonValueKind.Array)
                {
                    foreach (var t in txsEl.EnumerateArray())
                        txList.Add(Convert.FromHexString(t.GetString() ?? "").AsSerializable<Transaction>());
                }
                var primaryIndex = bSpec.TryGetProperty("primary_index", out var piEl)
                    ? piEl.GetByte()
                    : (byte)0;
                var block = Program.BuildBlock(settings, prevHash, blockIndex, timestamp, primaryIndex, txList.ToArray());
                PersistWithPlugins(block);
                perBlockJson.Add(new JsonObject
                {
                    ["index"] = (int)blockIndex,
                    ["hash"] = block.Hash.ToString(),
                });
                prevHash = block.Hash;
                blockIndex++;
            }
        }

        var rpcSettings = RpcServersSettings.Default with { MaxGasInvoke = 20_000_000_000L };
        using var rpc = new RpcServer(system, rpcSettings);
        rpc.RegisterMethods(logReader);
        rpc.RegisterMethods(nep17);
        rpc.RegisterMethods(nep11);

        var responses = RpcOps.ExecuteRpcCalls(rpc, req);
        return new JsonObject
        {
            ["per_block"] = perBlockJson,
            ["responses"] = responses,
        };
    }
}
