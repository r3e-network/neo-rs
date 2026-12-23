using System.Collections.Immutable;
using System.Numerics;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using Neo;
using Neo.Cryptography.ECC;
using Neo.Extensions;
using Neo.IO;
using Neo.Ledger;
using Neo.Network.P2P.Payloads;
using Neo.Persistence;
using Neo.Persistence.Providers;
using Neo.SmartContract;
using Neo.SmartContract.Manifest;
using Neo.SmartContract.Native;
using Neo.VM;
using Neo.VM.Types;
using Boolean = Neo.VM.Types.Boolean;
using VMArray = Neo.VM.Types.Array;

namespace CSharpParityOracle;

internal static class Program
{
    internal const ulong DefaultTimestampMs = 1_700_000_000_000UL;
    private const long DefaultGasLimit = 20_000_000_000L;

    private static readonly string[] MainnetCommitteeHex =
    {
        "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
        "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
        "03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
        "02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
        "024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
        "02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
        "02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
    };

    private static readonly byte[] OnPersistScript;
    private static readonly byte[] PostPersistScript;

    static Program()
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

    private static int Main()
    {
        Console.InputEncoding = Encoding.UTF8;
        Console.OutputEncoding = Encoding.UTF8;
        ApplicationEngine.Provider = new CoverageEngineProvider();

        string? line;
        while ((line = Console.In.ReadLine()) != null)
        {
            if (string.IsNullOrWhiteSpace(line)) continue;
            JsonObject response;
            try
            {
                using var doc = JsonDocument.Parse(line);
                response = HandleRequest(doc.RootElement);
            }
            catch (Exception ex)
            {
                response = new JsonObject
                {
                    ["harness_error"] = $"{ex.GetType().Name}: {ex.Message}",
                };
            }
            Console.Out.WriteLine("@PARITY@" + response.ToJsonString());
            Console.Out.Flush();
        }
        return 0;
    }

    private static JsonObject HandleRequest(JsonElement req)
    {
        var op = req.GetProperty("op").GetString() ?? "";
        return op switch
        {
            "capabilities" => HandleCapabilities(),
            "native_surface" => HandleNativeSurface(req),
            "exec_script" => HandleExecScript(req),
            "exec_trace" => HandleExecTrace(req),
            "exec_block" => HandleExecBlock(req),
            "exec_blocks" => HandleExecBlocks(req),
            "parse_manifest" => HandleParseManifest(req),
            "verify_signer" => HandleVerifySigner(req),
            "verify_tx" => HandleVerifyTx(req),
            "verify_header" => HandleVerifyHeader(req),
            "coverage" => CoverageEngine.Dump(req.TryGetProperty("reset", out var rEl) && rEl.GetBoolean()),
            "p2p_decode" => HandleP2PDecode(req),
            "dbft_decode" => HandleDbftDecode(req),
            "rpc_batch" => RpcOps.HandleRpcBatch(req),
            "state_rpc_batch" => StateOps.HandleStateRpcBatch(req),
            "mempool_sim" => MempoolOps.HandleMempoolSim(req),
            "oracle_filter" => OracleOps.HandleOracleFilter(req),
            "oracle_policy" => OracleOps.HandleOraclePolicy(req),
            "consensus_fsm" => ConsensusFsmOps.HandleConsensusFsm(req),
            "plugins_rpc_batch" => PluginsRpcOps.HandlePluginsRpcBatch(req),
            _ => new JsonObject { ["harness_error"] = $"unknown op: {op}" },
        };
    }

    private static JsonObject HandleCapabilities() => new()
    {
        ["client"] = "csharp-neo",
        ["version"] = "3.11.6",
        ["hardfork_schedule"] = true,
        ["hardforks"] = new JsonArray(
            "pre_aspidochelone", "aspidochelone", "basilisk", "cockatrice",
            "domovoi", "echidna", "faun", "gorgon", "huyao", "iara"
        ),
        ["ops"] = new JsonArray(
            "capabilities", "native_surface", "exec_script", "exec_trace", "exec_block", "exec_blocks",
            "parse_manifest", "verify_signer", "verify_tx", "verify_header",
            "p2p_decode", "dbft_decode", "consensus_fsm", "mempool_sim",
            "oracle_filter", "oracle_policy", "rpc_batch", "state_rpc_batch",
            "plugins_rpc_batch"
        ),
    };

    internal static (ProtocolSettings settings, bool activateIara) BuildSettings(string hardfork)
    {
        var maxConfigFork = hardfork switch
        {
            "pre_aspidochelone" => -1,
            "aspidochelone" => (int)Hardfork.HF_Aspidochelone,
            "basilisk" => (int)Hardfork.HF_Basilisk,
            "cockatrice" => (int)Hardfork.HF_Cockatrice,
            "domovoi" => (int)Hardfork.HF_Domovoi,
            "echidna" => (int)Hardfork.HF_Echidna,
            "faun" => (int)Hardfork.HF_Faun,
            "gorgon" => (int)Hardfork.HF_Gorgon,
            "huyao" => (int)Hardfork.HF_Huyao,
            "iara" => (int)Hardfork.HF_Huyao,
            _ => throw new ArgumentException($"unknown hardfork preset: {hardfork}"),
        };

        var forks = ImmutableDictionary.CreateBuilder<Hardfork, uint>();
        for (int i = 0; i <= (int)Hardfork.HF_Huyao; i++)
        {
            var hf = (Hardfork)i;
            forks[hf] = i <= maxConfigFork ? 0u : uint.MaxValue;
        }

        var committee = MainnetCommitteeHex
            .Select(h => ECPoint.FromBytes(Convert.FromHexString(h), ECCurve.Secp256r1))
            .ToArray();

        var settings = ProtocolSettings.Default with
        {
            Network = 860833102u,
            AddressVersion = 0x35,
            StandbyCommittee = committee,
            ValidatorsCount = 7,
            MillisecondsPerBlock = 15000,
            MaxTransactionsPerBlock = 512,
            MaxValidUntilBlockIncrement = 5760,
            MemoryPoolMaxTransactions = 50_000,
            MaxTraceableBlocks = 2_102_400,
            InitialGasDistribution = 52_000_000_00000000L,
            Hardforks = forks.ToImmutable(),
        };
        return (settings, hardfork == "iara");
    }

    internal static (ProtocolSettings settings, bool activateIara) BuildSettingsFromReq(JsonElement req)
    {
        var hardfork = req.TryGetProperty("hardfork", out var hfEl) ? (hfEl.GetString() ?? "huyao") : "huyao";
        var (settings, activateIara) = BuildSettings(hardfork);
        if (req.TryGetProperty("hardfork_schedule", out var schedEl) && schedEl.ValueKind == JsonValueKind.Object)
        {
            var forks = ImmutableDictionary.CreateBuilder<Hardfork, uint>();
            for (int i = 0; i <= (int)Hardfork.HF_Huyao; i++)
                forks[(Hardfork)i] = uint.MaxValue;
            foreach (var prop in schedEl.EnumerateObject())
            {
                var hf = prop.Name switch
                {
                    "aspidochelone" => Hardfork.HF_Aspidochelone,
                    "basilisk" => Hardfork.HF_Basilisk,
                    "cockatrice" => Hardfork.HF_Cockatrice,
                    "domovoi" => Hardfork.HF_Domovoi,
                    "echidna" => Hardfork.HF_Echidna,
                    "faun" => Hardfork.HF_Faun,
                    "gorgon" => Hardfork.HF_Gorgon,
                    "huyao" => Hardfork.HF_Huyao,
                    _ => throw new ArgumentException($"unknown hardfork in hardfork_schedule: {prop.Name}"),
                };
                forks[hf] = prop.Value.GetUInt32();
            }
            settings = settings with { Hardforks = forks.ToImmutable() };
            activateIara = false;
        }
        return (settings, activateIara);
    }

    private static (MemoryStore store, Block genesis) CreateGenesisStore(
        ProtocolSettings settings,
        bool activateIara)
    {
        var store = new MemoryStore();
        var genesis = NeoSystem.CreateGenesisBlock(settings);
        var snapshot = new StoreCache(store.GetSnapshot());
        if (activateIara)
        {
            var hfKey = Encoding.ASCII.GetBytes("Iara");
            snapshot.Add(
                StorageKey.Create(NativeContract.Policy.Id, 25, hfKey),
                new StorageItem { Value = BitConverter.GetBytes(0u) });
        }
        RunSystemHook(TriggerType.OnPersist, snapshot, genesis, settings);
        RunSystemHook(TriggerType.PostPersist, snapshot, genesis, settings);
        snapshot.Commit();
        return (store, genesis);
    }

    private static void RunSystemHook(
        TriggerType trigger,
        DataCache snapshot,
        Block block,
        ProtocolSettings settings)
    {
        using var engine = ApplicationEngine.Create(trigger, null, snapshot, block, settings, 0);
        engine.LoadScript(trigger == TriggerType.OnPersist ? OnPersistScript : PostPersistScript);
        if (engine.Execute() != VMState.HALT)
            throw new InvalidOperationException(
                $"{trigger} faulted: {engine.FaultException?.GetBaseException().Message}");
    }

    private static Block BuildPersistingBlock(ProtocolSettings settings, UInt256 prevHash, uint index, ulong timestamp)
    {
        return new Block
        {
            Header = new Header
            {
                Version = 0,
                PrevHash = prevHash,
                MerkleRoot = UInt256.Zero,
                Timestamp = timestamp,
                Nonce = 0,
                Index = index,
                PrimaryIndex = 0,
                NextConsensus = Contract.GetBFTAddress(settings.StandbyValidators),
                Witness = new Witness
                {
                    InvocationScript = ReadOnlyMemory<byte>.Empty,
                    VerificationScript = new[] { (byte)OpCode.PUSH1 },
                },
            },
            Transactions = System.Array.Empty<Transaction>(),
        };
    }

    private static JsonObject HandleNativeSurface(JsonElement req)
    {
        var hardfork = req.GetProperty("hardfork").GetString() ?? "huyao";
        var (settings, activateIara) = BuildSettings(hardfork);
        var (store, genesis) = CreateGenesisStore(settings, activateIara);

        if (activateIara)
        {
            var block1 = BuildPersistingBlock(settings, genesis.Hash, 1, DefaultTimestampMs);
            var b1Cache = new StoreCache(store.GetSnapshot());
            RunSystemHook(TriggerType.OnPersist, b1Cache, block1, settings);
            RunSystemHook(TriggerType.PostPersist, b1Cache, block1, settings);
            b1Cache.Commit();
        }

        var readSnap = new StoreCache(store.GetSnapshot());
        var contracts = NativeContract.ContractManagement
            .ListContracts(readSnap)
            .OrderBy(c => c.Id)
            .ToArray();

        var contractsJson = new JsonArray();
        foreach (var c in contracts)
        {
            var itemBytes = BinarySerializer.Serialize(c.ToStackItem(), ExecutionEngineLimits.Default);
            ReadOnlyMemory<byte> scriptMem = c.Nef.Script;
            contractsJson.Add(new JsonObject
            {
                ["id"] = c.Id,
                ["name"] = c.Manifest.Name,
                ["hash"] = c.Hash.ToString(),
                ["update_counter"] = c.UpdateCounter,
                ["nef_script_hex"] = ToHex(scriptMem.Span),
                ["nef_checksum"] = c.Nef.CheckSum,
                ["stack_item_hex"] = ToHex(itemBytes),
            });
        }

        var entriesJson = new JsonArray();
        foreach (var entry in readSnap
            .Find(null, SeekDirection.Forward)
            .Select(kv => (id: kv.Key.Id, key: ToHex(kv.Key.Key.Span), val: ToHex(kv.Value.Value.Span)))
            .OrderBy(e => e.id)
            .ThenBy(e => e.key, StringComparer.Ordinal))
        {
            entriesJson.Add(new JsonObject
            {
                ["id"] = entry.id,
                ["key_hex"] = entry.key,
                ["value_hex"] = entry.val,
            });
        }

        return new JsonObject
        {
            ["contracts"] = contractsJson,
            ["storage"] = entriesJson,
        };
    }

    private static JsonObject HandleExecScript(JsonElement req) => HandleExecScriptInner(req, trace: false);

    private static JsonObject HandleExecTrace(JsonElement req) => HandleExecScriptInner(req, trace: true);

    private sealed class TraceEngine : ApplicationEngine
    {
        private readonly int _maxSteps;
        private readonly JsonArray _steps = new();
        private JsonObject? _pending;
        internal bool Truncated { get; private set; }
        internal JsonArray Steps => _steps;

        internal TraceEngine(TriggerType trigger, IVerifiable? container, DataCache snapshot, Block? persistingBlock,
            ProtocolSettings settings, long gas, IDiagnostic? diagnostic, JumpTable jumpTable, int maxSteps)
            : base(trigger, container, snapshot, persistingBlock, settings, gas, diagnostic, jumpTable)
        {
            _maxSteps = maxSteps;
        }

        protected override void PreExecuteInstruction(Instruction instruction)
        {
            if (_steps.Count < _maxSteps)
            {
                _pending = new JsonObject
                {
                    ["step"] = _steps.Count,
                    ["ip"] = CurrentContext?.InstructionPointer ?? 0,
                    ["opcode"] = (int)(byte)instruction.OpCode,
                    ["call_depth"] = InvocationStack.Count,
                    ["gas_before"] = FeeConsumed,
                };
            }
            else
            {
                Truncated = true;
                _pending = null;
            }
            base.PreExecuteInstruction(instruction);
        }

        protected override void PostExecuteInstruction(Instruction? instruction, RunStats priceArgs)
        {
            base.PostExecuteInstruction(instruction, priceArgs);
            if (_pending is not null)
            {
                var p = _pending;
                _pending = null;
                p["gas_after"] = FeeConsumed;
                if (State == VMState.FAULT)
                {
                    p["estack_depth"] = 0;
                    p["top_item"] = null;
                }
                else if (CurrentContext is not null)
                {
                    p["estack_depth"] = CurrentContext.EvaluationStack.Count;
                    p["top_item"] = CurrentContext.EvaluationStack.Count > 0
                        ? EncodeTraceItem(CurrentContext.EvaluationStack.Peek(0), 2)
                        : null;
                }
                else
                {
                    p["estack_depth"] = ResultStack.Count;
                    p["top_item"] = ResultStack.Count > 0
                        ? EncodeTraceItem(ResultStack.Peek(0), 2)
                        : null;
                }
                p["state_after"] = State switch
                {
                    VMState.HALT => "HALT",
                    VMState.FAULT => "FAULT",
                    VMState.BREAK => "BREAK",
                    _ => "NONE",
                };
                _steps.Add(p);
            }
        }

        protected override void OnFault(Exception ex)
        {
            base.OnFault(ex);
            if (_pending is not null)
            {
                var p = _pending;
                _pending = null;
                p["gas_after"] = FeeConsumed;
                p["estack_depth"] = 0;
                p["top_item"] = null;
                p["state_after"] = "FAULT";
                _steps.Add(p);
            }
        }
    }

    private sealed class TraceEngineProvider(int maxSteps) : IApplicationEngineProvider
    {
        public ApplicationEngine Create(TriggerType trigger, IVerifiable? container, DataCache snapshot, Block? persistingBlock,
            ProtocolSettings settings, long gas, IDiagnostic? diagnostic, JumpTable jumpTable)
            => new TraceEngine(trigger, container, snapshot, persistingBlock, settings, gas, diagnostic, jumpTable, maxSteps);
    }

    private static JsonObject HandleExecScriptInner(JsonElement req, bool trace)
    {
        var scriptBytes = Convert.FromHexString(req.GetProperty("script_hex").GetString() ?? "");
        var gasLimit = req.TryGetProperty("gas_limit", out var gasEl) ? gasEl.GetInt64() : DefaultGasLimit;
        var blockIndex = req.TryGetProperty("block_index", out var idxEl) ? idxEl.GetUInt32() : 1u;
        var timestamp = req.TryGetProperty("timestamp", out var tsEl) ? tsEl.GetUInt64() : DefaultTimestampMs;
        var withContainer = !req.TryGetProperty("with_container", out var wcEl) || wcEl.GetBoolean();
        var maxSteps = req.TryGetProperty("max_steps", out var msEl)
            ? Math.Clamp(msEl.GetInt32(), 1, 4096)
            : 512;

        var (settings, activateIara) = BuildSettingsFromReq(req);
        var (store, genesis) = CreateGenesisStore(settings, activateIara);

        if (req.TryGetProperty("pre_storage", out var preEl) && preEl.ValueKind == JsonValueKind.Array)
        {
            var seedCache = new StoreCache(store.GetSnapshot());
            foreach (var entry in preEl.EnumerateArray())
            {
                var id = entry.GetProperty("id").GetInt32();
                var key = Convert.FromHexString(entry.GetProperty("key_hex").GetString() ?? "");
                var val = Convert.FromHexString(entry.GetProperty("value_hex").GetString() ?? "");
                var sk = new StorageKey { Id = id, Key = key };
                if (seedCache.Contains(sk))
                    seedCache.GetAndChange(sk)!.Value = val;
                else
                    seedCache.Add(sk, new StorageItem { Value = val });
            }
            seedCache.Commit();
        }

        Transaction? tx = null;
        if (withContainer)
        {
            var signers = new List<Signer>();
            if (req.TryGetProperty("signers", out var signersEl) && signersEl.ValueKind == JsonValueKind.Array)
            {
                foreach (var s in signersEl.EnumerateArray())
                {
                    var acctBytes = Convert.FromHexString(s.GetProperty("account").GetString() ?? "");
                    var scopes = s.TryGetProperty("scopes", out var scEl)
                        ? (WitnessScope)scEl.GetByte()
                        : WitnessScope.CalledByEntry;
                    var allowedContracts = System.Array.Empty<UInt160>();
                    if (s.TryGetProperty("allowed_contracts", out var acEl) && acEl.ValueKind == JsonValueKind.Array)
                    {
                        allowedContracts = acEl.EnumerateArray()
                            .Select(x => new UInt160(Convert.FromHexString(x.GetString() ?? "")))
                            .ToArray();
                    }
                    var allowedGroups = System.Array.Empty<ECPoint>();
                    if (s.TryGetProperty("allowed_groups", out var agEl) && agEl.ValueKind == JsonValueKind.Array)
                    {
                        allowedGroups = agEl.EnumerateArray()
                            .Select(x => ECPoint.FromBytes(Convert.FromHexString(x.GetString() ?? ""), ECCurve.Secp256r1))
                            .ToArray();
                    }
                    var rules = System.Array.Empty<WitnessRule>();
                    if (s.TryGetProperty("rules_hex", out var rEl) && rEl.ValueKind == JsonValueKind.Array)
                    {
                        rules = rEl.EnumerateArray()
                            .Select(x => Convert.FromHexString(x.GetString() ?? "").AsSerializable<WitnessRule>())
                            .ToArray();
                    }
                    signers.Add(new Signer
                    {
                        Account = new UInt160(acctBytes),
                        Scopes = scopes,
                        AllowedContracts = allowedContracts,
                        AllowedGroups = allowedGroups,
                        Rules = rules,
                    });
                }
            }
            tx = new Transaction
            {
                Version = 0,
                Nonce = 0,
                SystemFee = 0,
                NetworkFee = 0,
                ValidUntilBlock = blockIndex + 100,
                Signers = signers.ToArray(),
                Attributes = System.Array.Empty<TransactionAttribute>(),
                Script = new[] { (byte)OpCode.RET },
                Witnesses = signers.Select(_ => new Witness
                {
                    InvocationScript = ReadOnlyMemory<byte>.Empty,
                    VerificationScript = ReadOnlyMemory<byte>.Empty,
                }).ToArray(),
            };
        }

        var block = BuildPersistingBlock(settings, genesis.Hash, blockIndex, timestamp);
        var execCache = new StoreCache(store.GetSnapshot());

        var prevProvider = ApplicationEngine.Provider;
        ApplicationEngine engine;
        if (trace)
            ApplicationEngine.Provider = new TraceEngineProvider(maxSteps);
        try
        {
            engine = ApplicationEngine.Create(
                TriggerType.Application,
                tx,
                execCache,
                block,
                settings,
                gasLimit);
        }
        finally
        {
            if (trace)
                ApplicationEngine.Provider = prevProvider;
        }
        using var _engineDispose = engine;
        engine.LoadScript(new Script(scriptBytes), -1, 0);
        var vmState = engine.Execute();

        var stateStr = vmState switch
        {
            VMState.HALT => "HALT",
            VMState.FAULT => "FAULT",
            VMState.BREAK => "BREAK",
            _ => "NONE",
        };

        var stackJson = new JsonArray();
        if (vmState == VMState.HALT)
        {
            foreach (var item in engine.ResultStack)
                stackJson.Add(EncodeStackItem(item));
        }

        var notifJson = new JsonArray();
        if (vmState == VMState.HALT)
        {
            foreach (var n in engine.Notifications)
            {
                var stateArr = new JsonArray();
                foreach (var arg in n.State)
                    stateArr.Add(EncodeStackItem(arg));
                notifJson.Add(new JsonObject
                {
                    ["hash"] = n.ScriptHash.ToString(),
                    ["event_name"] = n.EventName,
                    ["state"] = stateArr,
                });
            }
        }

        var diffJson = new JsonArray();
        if (vmState == VMState.HALT)
        {
            var changes = execCache.GetChangeSet()
                .Select(kv => (
                    id: kv.Key.Id,
                    key: ToHex(kv.Key.Key.Span),
                    state: kv.Value.State.ToString(),
                    val: kv.Value.State == TrackState.Deleted ? "" : ToHex(kv.Value.Item.Value.Span)))
                .Where(x => x.state is "Added" or "Changed" or "Deleted")
                .OrderBy(x => x.id)
                .ThenBy(x => x.key, StringComparer.Ordinal);
            foreach (var c in changes)
            {
                diffJson.Add(new JsonObject
                {
                    ["id"] = c.id,
                    ["key_hex"] = c.key,
                    ["state"] = c.state,
                    ["value_hex"] = c.val,
                });
            }
        }

        var resultObj = new JsonObject
        {
            ["vm_state"] = stateStr,
            ["fee_consumed"] = engine.FeeConsumed,
            ["gas_left"] = engine.GasLeft,
            ["fault"] = vmState == VMState.FAULT
                ? engine.FaultException?.GetBaseException().Message
                : null,
            ["result_stack"] = stackJson,
            ["notifications"] = notifJson,
            ["storage_diff"] = diffJson,
        };
        if (trace && engine is TraceEngine te)
        {
            resultObj["truncated"] = te.Truncated;
            resultObj["steps"] = te.Steps;
        }
        return resultObj;
    }

    private static JsonObject HandleParseManifest(JsonElement req)
    {
        var bytes = Convert.FromHexString(req.GetProperty("manifest_hex").GetString() ?? "");
        try
        {
            var manifest = ContractManifest.Parse(bytes);
            var serialized = BinarySerializer.Serialize(manifest.ToStackItem(), ExecutionEngineLimits.Default);
            return new JsonObject
            {
                ["ok"] = true,
                ["stack_item_hex"] = ToHex(serialized),
            };
        }
        catch (Exception ex)
        {
            return new JsonObject
            {
                ["ok"] = false,
                ["error"] = ex.GetBaseException().Message,
            };
        }
    }

    private static JsonObject HandleVerifySigner(JsonElement req)
    {
        var bytes = Convert.FromHexString(req.GetProperty("signer_hex").GetString() ?? "");
        try
        {
            var signer = bytes.AsSerializable<Signer>();
            return new JsonObject
            {
                ["ok"] = true,
                ["roundtrip_hex"] = ToHex(signer.ToArray()),
            };
        }
        catch (Exception ex)
        {
            return new JsonObject
            {
                ["ok"] = false,
                ["error"] = ex.GetBaseException().Message,
            };
        }
    }

    private static JsonObject HandleVerifyTx(JsonElement req)
    {
        var hardfork = req.TryGetProperty("hardfork", out var hfEl) ? (hfEl.GetString() ?? "huyao") : "huyao";
        var txBytes = Convert.FromHexString(req.GetProperty("tx_hex").GetString() ?? "");
        var (settings, activateIara) = BuildSettings(hardfork);

        Transaction tx;
        try
        {
            tx = txBytes.AsSerializable<Transaction>();
        }
        catch (Exception ex)
        {
            return new JsonObject
            {
                ["deserialize_ok"] = false,
                ["error"] = ex.GetBaseException().Message,
            };
        }

        var (store, genesis) = CreateGenesisStore(settings, activateIara);
        var cache = new StoreCache(store.GetSnapshot());

        if (req.TryGetProperty("block_index", out var idxEl))
        {
            var blockIdx = idxEl.GetUInt32();
            if (blockIdx > 0)
            {
                var currentBlockKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)12);
                var hashIndexState = new Struct
                {
                    new ByteString(genesis.Hash.ToArray()),
                    new Integer(blockIdx),
                };
                var encoded = BinarySerializer.Serialize(hashIndexState, ExecutionEngineLimits.Default);
                cache.GetAndChange(currentBlockKey)!.Value = encoded;
            }
        }

        if (req.TryGetProperty("gas_balances", out var balEl) && balEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var entry in balEl.EnumerateArray())
            {
                var acct = Convert.FromHexString(entry.GetProperty("account").GetString() ?? "");
                var amount = BigInteger.Parse(entry.GetProperty("amount").GetString() ?? "0");
                var sk = StorageKey.Create(NativeContract.GAS.Id, 20, acct);
                var accountStruct = new Struct { new Integer(amount) };
                var val = BinarySerializer.Serialize(accountStruct, ExecutionEngineLimits.Default);
                if (cache.Contains(sk))
                    cache.GetAndChange(sk)!.Value = val;
                else
                    cache.Add(sk, new StorageItem { Value = val });
            }
        }

        if (req.TryGetProperty("blocked_accounts", out var blkEl) && blkEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var entry in blkEl.EnumerateArray())
            {
                var acct = Convert.FromHexString(entry.GetString() ?? "");
                var sk = StorageKey.Create(NativeContract.Policy.Id, 15, acct);
                if (!cache.Contains(sk))
                    cache.Add(sk, new StorageItem { Value = new byte[8] });
            }
        }

        if (req.TryGetProperty("pre_storage", out var preEl) && preEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var entry in preEl.EnumerateArray())
            {
                var id = entry.GetProperty("id").GetInt32();
                var key = Convert.FromHexString(entry.GetProperty("key_hex").GetString() ?? "");
                var val = Convert.FromHexString(entry.GetProperty("value_hex").GetString() ?? "");
                var sk = new StorageKey { Id = id, Key = key };
                if (cache.Contains(sk))
                    cache.GetAndChange(sk)!.Value = val;
                else
                    cache.Add(sk, new StorageItem { Value = val });
            }
        }

        var independent = tx.VerifyStateIndependent(settings);
        var dependent = independent == VerifyResult.Succeed
            ? tx.VerifyStateDependent(settings, cache, new TransactionVerificationContext(), System.Array.Empty<Transaction>())
            : independent;

        JsonNode? networkFee;
        try
        {
            networkFee = Neo.Wallets.Helper.CalculateNetworkFee(tx, cache, settings, (Func<UInt160, byte[]?>?)null);
        }
        catch (Exception)
        {
            networkFee = "error";
        }

        return new JsonObject
        {
            ["deserialize_ok"] = true,
            ["hash"] = tx.Hash.ToString(),
            ["state_independent"] = independent.ToString(),
            ["state_dependent"] = dependent.ToString(),
            ["network_fee"] = networkFee,
        };
    }

    private static JsonObject HandleP2PDecode(JsonElement req)
    {
        var bytes = Convert.FromHexString(req.GetProperty("msg_hex").GetString() ?? "");
        try
        {
            var msg = new ReadOnlyMemory<byte>(bytes).AsSerializable<Neo.Network.P2P.Message>();
            return new JsonObject
            {
                ["ok"] = true,
                ["flags"] = (int)(byte)msg.Flags,
                ["command"] = (int)(byte)msg.Command,
                ["payload_hex"] = msg.Payload is null ? "" : Convert.ToHexString(msg.Payload.ToArray()).ToLowerInvariant(),
            };
        }
        catch (Exception ex)
        {
            return new JsonObject { ["ok"] = false, ["error"] = $"{ex.GetType().Name}: {ex.Message}" };
        }
    }

    private static JsonObject HandleDbftDecode(JsonElement req)
    {
        var bytes = Convert.FromHexString(req.GetProperty("data_hex").GetString() ?? "");
        var validators = req.TryGetProperty("validators_count", out var vEl) ? vEl.GetInt32() : 7;
        var maxTx = req.TryGetProperty("max_transactions_per_block", out var mEl) ? mEl.GetUInt32() : 512u;
        var settings = ProtocolSettings.Default with { ValidatorsCount = validators, MaxTransactionsPerBlock = maxTx };
        try
        {
            var msg = Neo.Plugins.DBFTPlugin.Messages.ConsensusMessage.DeserializeFrom(bytes);
            var obj = new JsonObject
            {
                ["ok"] = true,
                ["type"] = (int)(byte)msg.Type,
                ["block_index"] = msg.BlockIndex,
                ["validator_index"] = (int)msg.ValidatorIndex,
                ["view_number"] = (int)msg.ViewNumber,
                ["verify"] = msg.Verify(settings),
                ["canonical_hex"] = Convert.ToHexString(msg.ToArray()).ToLowerInvariant(),
            };
            if (msg is Neo.Plugins.DBFTPlugin.Messages.RecoveryMessage rec)
            {
                var cvs = new JsonArray();
                foreach (var c in rec.ChangeViewMessages.Values.OrderBy(x => x.ValidatorIndex))
                {
                    cvs.Add(new JsonObject
                    {
                        ["validator_index"] = (int)c.ValidatorIndex,
                        ["original_view_number"] = (int)c.OriginalViewNumber,
                        ["timestamp"] = c.Timestamp,
                        ["invocation_script_hex"] = ToHex(c.InvocationScript.Span),
                    });
                }
                var preps = new JsonArray();
                foreach (var p in rec.PreparationMessages.Values.OrderBy(x => x.ValidatorIndex))
                {
                    preps.Add(new JsonObject
                    {
                        ["validator_index"] = (int)p.ValidatorIndex,
                        ["invocation_script_hex"] = ToHex(p.InvocationScript.Span),
                    });
                }
                var commits = new JsonArray();
                foreach (var cm in rec.CommitMessages.Values.OrderBy(x => x.ValidatorIndex))
                {
                    commits.Add(new JsonObject
                    {
                        ["view_number"] = (int)cm.ViewNumber,
                        ["validator_index"] = (int)cm.ValidatorIndex,
                        ["signature_hex"] = ToHex(cm.Signature.Span),
                        ["invocation_script_hex"] = ToHex(cm.InvocationScript.Span),
                    });
                }
                obj["recovery"] = new JsonObject
                {
                    ["change_view_messages"] = cvs,
                    ["prepare_request_hex"] = rec.PrepareRequestMessage is null
                        ? null
                        : ToHex(rec.PrepareRequestMessage.ToArray()),
                    ["preparation_hash_hex"] = rec.PreparationHash is null
                        ? null
                        : ToHex(rec.PreparationHash.ToArray()),
                    ["preparation_messages"] = preps,
                    ["commit_messages"] = commits,
                };
            }
            return obj;
        }
        catch (Exception ex)
        {
            return new JsonObject { ["ok"] = false, ["error"] = $"{ex.GetType().Name}: {ex.Message}" };
        }
    }

    private static UInt256? ApplyMptChanges(MemoryStore mptStore, UInt256? rootHash, DataCache cache)
    {
        var changes = cache.GetChangeSet()
            .Where(p => p.Value.State != TrackState.None && p.Key.Id != NativeContract.Ledger.Id)
            .OrderBy(p => p.Key.Id)
            .ThenBy(p => ToHex(p.Key.Key.Span), StringComparer.Ordinal)
            .ToList();
        if (changes.Count == 0)
            return rootHash;

        using var mptSnap = mptStore.GetSnapshot();
        var trie = new Neo.Cryptography.MPTTrie.Trie(mptSnap, rootHash, true);
        foreach (var kv in changes)
        {
            if (kv.Value.State == TrackState.Deleted)
                trie.Delete(kv.Key.ToArray());
            else
                trie.Put(kv.Key.ToArray(), kv.Value.Item.ToArray());
        }
        trie.Commit();
        mptSnap.Commit();
        return trie.Root.Hash;
    }

    private static void AdjustTotalSupply(DataCache cache, int contractId, BigInteger delta)
    {
        if (delta.IsZero) return;
        var totalKey = StorageKey.Create(contractId, (byte)11);
        var cur = cache.TryGet(totalKey, out var item) ? (BigInteger)item : BigInteger.Zero;
        var next = cur + delta;
        if (cache.Contains(totalKey))
            cache.GetAndChange(totalKey)!.Set(next);
        else
            cache.Add(totalKey, new StorageItem(next));
    }

    private static JsonObject HandleExecBlock(JsonElement req)
    {
        var hardfork = req.TryGetProperty("hardfork", out var hfEl) ? (hfEl.GetString() ?? "huyao") : "huyao";
        var blockIndex = req.TryGetProperty("block_index", out var idxEl) ? idxEl.GetUInt32() : 1u;
        var timestamp = req.TryGetProperty("timestamp", out var tsEl) ? tsEl.GetUInt64() : DefaultTimestampMs;
        var primaryIndex = req.TryGetProperty("primary_index", out var piEl) ? piEl.GetByte() : (byte)0;

        var (settings, activateIara) = BuildSettingsFromReq(req);
        var store = new MemoryStore();
        var mptStore = new MemoryStore();
        UInt256? mptRoot = null;

        var genesis = NeoSystem.CreateGenesisBlock(settings);
        using (var genCache = new StoreCache(store.GetSnapshot()))
        {
            RunSystemHook(TriggerType.OnPersist, genCache, genesis, settings);
            RunSystemHook(TriggerType.PostPersist, genCache, genesis, settings);
            mptRoot = ApplyMptChanges(mptStore, mptRoot, genCache);
            genCache.Commit();
        }

        using (var seedCache = new StoreCache(store.GetSnapshot()))
        {
            if (activateIara)
            {
                var hfKey = Encoding.ASCII.GetBytes("Iara");
                seedCache.Add(
                    StorageKey.Create(NativeContract.Policy.Id, 25, hfKey),
                    new StorageItem { Value = BitConverter.GetBytes(1u) });
            }
            if (req.TryGetProperty("gas_balances", out var gasEl) && gasEl.ValueKind == JsonValueKind.Array)
            {
                foreach (var entry in gasEl.EnumerateArray())
                {
                    var acct = Convert.FromHexString(entry.GetProperty("account").GetString() ?? "");
                    var amount = BigInteger.Parse(entry.GetProperty("amount").GetString() ?? "0");
                    var sk = StorageKey.Create(NativeContract.GAS.Id, 20, acct);
                    var oldAmt = seedCache.TryGet(sk, out var prev)
                        ? prev.GetInteroperable<AccountState>().Balance
                        : BigInteger.Zero;
                    var val = BinarySerializer.Serialize(new Struct { new Integer(amount) }, ExecutionEngineLimits.Default);
                    if (seedCache.Contains(sk))
                        seedCache.GetAndChange(sk)!.Value = val;
                    else
                        seedCache.Add(sk, new StorageItem { Value = val });
                    AdjustTotalSupply(seedCache, NativeContract.GAS.Id, amount - oldAmt);
                }
            }
            if (req.TryGetProperty("neo_balances", out var neoEl) && neoEl.ValueKind == JsonValueKind.Array)
            {
                foreach (var entry in neoEl.EnumerateArray())
                {
                    var acct = Convert.FromHexString(entry.GetProperty("account").GetString() ?? "");
                    var amount = BigInteger.Parse(entry.GetProperty("amount").GetString() ?? "0");
                    var sk = StorageKey.Create(NativeContract.NEO.Id, 20, acct);
                    var oldAmt = seedCache.TryGet(sk, out var prev)
                        ? prev.GetInteroperable<NeoToken.NeoAccountState>().Balance
                        : BigInteger.Zero;
                    var stateStruct = new Struct { new Integer(amount), new Integer(0), StackItem.Null, new Integer(0) };
                    var val = BinarySerializer.Serialize(stateStruct, ExecutionEngineLimits.Default);
                    if (seedCache.Contains(sk))
                        seedCache.GetAndChange(sk)!.Value = val;
                    else
                        seedCache.Add(sk, new StorageItem { Value = val });
                    AdjustTotalSupply(seedCache, NativeContract.NEO.Id, amount - oldAmt);
                }
            }
            if (req.TryGetProperty("blocked_accounts", out var blkEl) && blkEl.ValueKind == JsonValueKind.Array)
            {
                foreach (var entry in blkEl.EnumerateArray())
                {
                    var acct = Convert.FromHexString(entry.GetString() ?? "");
                    var sk = StorageKey.Create(NativeContract.Policy.Id, 15, acct);
                    if (!seedCache.Contains(sk))
                        seedCache.Add(sk, new StorageItem { Value = new byte[8] });
                }
            }
            mptRoot = ApplyMptChanges(mptStore, mptRoot, seedCache);
            seedCache.Commit();
        }

        var txList = new List<Transaction>();
        if (req.TryGetProperty("txs", out var txsEl) && txsEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var t in txsEl.EnumerateArray())
            {
                var txBytes = Convert.FromHexString(t.GetString() ?? "");
                txList.Add(txBytes.AsSerializable<Transaction>());
            }
        }
        var txs = txList.ToArray();
        var merkle = txs.Length > 0
            ? Neo.Cryptography.MerkleTree.ComputeRoot(txs.Select(t => t.Hash).ToArray())
            : UInt256.Zero;
        var block = new Block
        {
            Header = new Header
            {
                Version = 0,
                PrevHash = genesis.Hash,
                MerkleRoot = merkle,
                Timestamp = timestamp,
                Nonce = 0,
                Index = blockIndex,
                PrimaryIndex = primaryIndex,
                NextConsensus = Contract.GetBFTAddress(settings.StandbyValidators),
                Witness = new Witness
                {
                    InvocationScript = ReadOnlyMemory<byte>.Empty,
                    VerificationScript = new[] { (byte)OpCode.PUSH1 },
                },
            },
            Transactions = txs,
        };

        var txResultsJson = new JsonArray();
        using (var blockCache = new StoreCache(store.GetSnapshot()))
        {
            TransactionState[] transactionStates;
            using (var onPersist = ApplicationEngine.Create(TriggerType.OnPersist, null, blockCache, block, settings, 0))
            {
                onPersist.LoadScript(OnPersistScript);
                if (onPersist.Execute() != VMState.HALT)
                    throw new InvalidOperationException($"OnPersist faulted: {onPersist.FaultException?.GetBaseException().Message}");
                transactionStates = onPersist.GetState<TransactionState[]>()!;
            }

            var clonedSnapshot = blockCache.CloneCache();
            var persistTransactionVMState = settings.IsHardforkEnabled(Hardfork.HF_Huyao, block.Index);
            foreach (var transactionState in transactionStates)
            {
                var tx = transactionState.Transaction!;
                using var engine = ApplicationEngine.Create(TriggerType.Application, tx, clonedSnapshot, block, settings, tx.SystemFee);
                engine.LoadScript(tx.Script);
                transactionState.State = engine.Execute();
                if (persistTransactionVMState)
                {
                    var txStateKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)11, tx.Hash);
                    blockCache.GetAndChange(txStateKey)!.GetInteroperable<TransactionState>().State = transactionState.State;
                }

                var stateStr = transactionState.State switch
                {
                    VMState.HALT => "HALT",
                    VMState.FAULT => "FAULT",
                    VMState.BREAK => "BREAK",
                    _ => "NONE",
                };
                var stackJson = new JsonArray();
                if (transactionState.State == VMState.HALT)
                {
                    foreach (var item in engine.ResultStack)
                        stackJson.Add(EncodeStackItem(item));
                }
                var notifJson = new JsonArray();
                if (transactionState.State == VMState.HALT)
                {
                    foreach (var n in engine.Notifications)
                    {
                        var stateArr = new JsonArray();
                        foreach (var arg in n.State)
                            stateArr.Add(EncodeStackItem(arg));
                        notifJson.Add(new JsonObject
                        {
                            ["hash"] = n.ScriptHash.ToString(),
                            ["event_name"] = n.EventName,
                            ["state"] = stateArr,
                        });
                    }
                }
                txResultsJson.Add(new JsonObject
                {
                    ["vm_state"] = stateStr,
                    ["fee_consumed"] = engine.FeeConsumed,
                    ["fault"] = transactionState.State == VMState.FAULT
                        ? engine.FaultException?.GetBaseException().Message
                        : null,
                    ["result_stack"] = stackJson,
                    ["notifications"] = notifJson,
                });

                if (transactionState.State == VMState.HALT)
                {
                    clonedSnapshot.Commit();
                }
                else
                {
                    clonedSnapshot = blockCache.CloneCache();
                }
            }

            using (var postPersist = ApplicationEngine.Create(TriggerType.PostPersist, null, blockCache, block, settings, 0))
            {
                postPersist.LoadScript(PostPersistScript);
                if (postPersist.Execute() != VMState.HALT)
                    throw new InvalidOperationException($"PostPersist faulted: {postPersist.FaultException?.GetBaseException().Message}");
            }

            mptRoot = ApplyMptChanges(mptStore, mptRoot, blockCache);
            blockCache.Commit();
        }

        var readSnap = new StoreCache(store.GetSnapshot());
        var entriesJson = new JsonArray();
        foreach (var entry in readSnap
            .Find(null, SeekDirection.Forward)
            .Select(kv => (id: kv.Key.Id, key: ToHex(kv.Key.Key.Span), val: ToHex(kv.Value.Value.Span)))
            .OrderBy(e => e.id)
            .ThenBy(e => e.key, StringComparer.Ordinal))
        {
            entriesJson.Add(new JsonObject
            {
                ["id"] = entry.id,
                ["key_hex"] = entry.key,
                ["value_hex"] = entry.val,
            });
        }

        return new JsonObject
        {
            ["tx_results"] = txResultsJson,
            ["state_root"] = ToHex((mptRoot ?? UInt256.Zero).ToArray()),
            ["storage"] = entriesJson,
        };
    }

    private static readonly System.Reflection.MethodInfo HeaderVerifyMethod = typeof(Header).GetMethod(
        "Verify",
        System.Reflection.BindingFlags.Instance | System.Reflection.BindingFlags.NonPublic,
        binder: null,
        types: new[] { typeof(ProtocolSettings), typeof(DataCache) },
        modifiers: null)!;

    private static JsonObject HandleVerifyHeader(JsonElement req)
    {
        var hardfork = req.TryGetProperty("hardfork", out var hfEl) ? (hfEl.GetString() ?? "huyao") : "huyao";
        var headerBytes = Convert.FromHexString(req.GetProperty("header_hex").GetString() ?? "");
        var (settings, activateIara) = BuildSettings(hardfork);

        Header header;
        try
        {
            header = headerBytes.AsSerializable<Header>();
        }
        catch (Exception ex)
        {
            return new JsonObject
            {
                ["deserialize_ok"] = false,
                ["error"] = ex.GetBaseException().Message,
            };
        }

        var (store, _) = CreateGenesisStore(settings, activateIara);
        var cache = new StoreCache(store.GetSnapshot());

        if (req.TryGetProperty("prev_header_hex", out var prevEl) && prevEl.ValueKind == JsonValueKind.String)
        {
            var prevBytes = Convert.FromHexString(prevEl.GetString() ?? "");
            var prevHeader = prevBytes.AsSerializable<Header>();
            var trimmed = TrimmedBlock.Create(prevHeader, System.Array.Empty<UInt256>());
            var blockKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)5, prevHeader.Hash);
            var hashKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)9, prevHeader.Index);
            var curKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)12);
            var hashIndexStruct = new Struct
            {
                new ByteString(prevHeader.Hash.ToArray()),
                new Integer(prevHeader.Index),
            };
            cache.Add(hashKey, new StorageItem(prevHeader.Hash.ToArray()));
            cache.Add(blockKey, new StorageItem(trimmed.ToArray()));
            if (prevHeader.Version == 1 && !prevHeader.Witness.VerificationScript.IsEmpty)
            {
                var lastScriptKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)13);
                cache.GetAndChange(lastScriptKey, () => new StorageItem())!.Value = prevHeader.Hash.ToArray();
            }
            cache.GetAndChange(curKey)!.Value = BinarySerializer.Serialize(
                hashIndexStruct,
                ExecutionEngineLimits.Default);
        }

        var ok = (bool)HeaderVerifyMethod.Invoke(header, new object[] { settings, cache })!;
        return new JsonObject
        {
            ["deserialize_ok"] = true,
            ["hash"] = header.Hash.ToString(),
            ["verify_ok"] = ok,
        };
    }

    private static JsonObject HandleExecBlocks(JsonElement req)
    {
        var hardfork = req.TryGetProperty("hardfork", out var hfEl) ? (hfEl.GetString() ?? "huyao") : "huyao";
        var mode = req.TryGetProperty("mode", out var modeEl) ? (modeEl.GetString() ?? "single") : "single";
        var (settings, _) = BuildSettingsFromReq(req);

        var store = new MemoryStore();
        var (perBlockJson, _) = PersistChainIntoStore(store, settings, req, includeMpt: true, includeTxResults: mode != "batch");

        var readSnap = new StoreCache(store.GetSnapshot());
        var entriesJson = new JsonArray();
        foreach (var entry in readSnap
            .Find(null, SeekDirection.Forward)
            .Select(kv => (id: kv.Key.Id, key: ToHex(kv.Key.Key.Span), val: ToHex(kv.Value.Value.Span)))
            .OrderBy(e => e.id)
            .ThenBy(e => e.key, StringComparer.Ordinal))
        {
            entriesJson.Add(new JsonObject
            {
                ["id"] = entry.id,
                ["key_hex"] = entry.key,
                ["value_hex"] = entry.val,
            });
        }

        return new JsonObject
        {
            ["per_block"] = perBlockJson,
            ["final_storage"] = entriesJson,
        };
    }

    internal static (JsonArray perBlockJson, UInt256? mptRoot) PersistChainIntoStore(
        MemoryStore store,
        ProtocolSettings settings,
        JsonElement req,
        bool includeMpt,
        bool includeTxResults,
        MemoryStore? externalMptStore = null,
        List<UInt256?>? rootsByHeight = null)
    {
        var mptStore = externalMptStore ?? (includeMpt ? new MemoryStore() : null);
        UInt256? mptRoot = null;

        var genesis = NeoSystem.CreateGenesisBlock(settings);
        using (var genCache = new StoreCache(store.GetSnapshot()))
        {
            RunSystemHook(TriggerType.OnPersist, genCache, genesis, settings);
            RunSystemHook(TriggerType.PostPersist, genCache, genesis, settings);
            if (mptStore is not null)
                mptRoot = ApplyMptChanges(mptStore, mptRoot, genCache);
            genCache.Commit();
        }
        rootsByHeight?.Add(mptRoot);

        var perBlockJson = new JsonArray
        {
            new JsonObject
            {
                ["index"] = 0,
                ["hash"] = genesis.Hash.ToString(),
                ["state_root"] = ToHex((mptRoot ?? UInt256.Zero).ToArray()),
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
                    : DefaultTimestampMs + blockIndex * 15_000UL;
                var primaryIndex = bSpec.TryGetProperty("primary_index", out var piEl)
                    ? piEl.GetByte()
                    : (byte)0;

                var txList = new List<Transaction>();
                if (bSpec.TryGetProperty("txs", out var txsEl) && txsEl.ValueKind == JsonValueKind.Array)
                {
                    foreach (var t in txsEl.EnumerateArray())
                    {
                        var txBytes = Convert.FromHexString(t.GetString() ?? "");
                        txList.Add(txBytes.AsSerializable<Transaction>());
                    }
                }
                var txs = txList.ToArray();
                var block = BuildBlock(settings, prevHash, blockIndex, timestamp, primaryIndex, txs);
                (var txResultsJson, mptRoot) = PersistSingleBlock(store, settings, block, mptStore, mptRoot, includeTxResults);
                rootsByHeight?.Add(mptRoot);

                var blockObj = new JsonObject
                {
                    ["index"] = (int)blockIndex,
                    ["hash"] = block.Hash.ToString(),
                    ["state_root"] = ToHex((mptRoot ?? UInt256.Zero).ToArray()),
                };
                if (includeTxResults)
                    blockObj["tx_results"] = txResultsJson;
                perBlockJson.Add(blockObj);

                prevHash = block.Hash;
                blockIndex++;
            }
        }

        return (perBlockJson, mptRoot);
    }

    internal static Block BuildBlock(
        ProtocolSettings settings,
        UInt256 prevHash,
        uint blockIndex,
        ulong timestamp,
        byte primaryIndex,
        Transaction[] txs)
    {
        var merkle = txs.Length > 0
            ? Neo.Cryptography.MerkleTree.ComputeRoot(txs.Select(t => t.Hash).ToArray())
            : UInt256.Zero;
        return new Block
        {
            Header = new Header
            {
                Version = 0,
                PrevHash = prevHash,
                MerkleRoot = merkle,
                Timestamp = timestamp,
                Nonce = 0,
                Index = blockIndex,
                PrimaryIndex = primaryIndex,
                NextConsensus = Contract.GetBFTAddress(settings.StandbyValidators),
                Witness = new Witness
                {
                    InvocationScript = ReadOnlyMemory<byte>.Empty,
                    VerificationScript = new[] { (byte)OpCode.PUSH1 },
                },
            },
            Transactions = txs,
        };
    }

    internal static (JsonArray txResultsJson, UInt256? mptRoot) PersistSingleBlock(
        MemoryStore store,
        ProtocolSettings settings,
        Block block,
        MemoryStore? mptStore,
        UInt256? mptRoot,
        bool includeTxResults)
    {
        var txResultsJson = new JsonArray();
        using (var blockCache = new StoreCache(store.GetSnapshot()))
        {
            TransactionState[] transactionStates;
            using (var onPersist = ApplicationEngine.Create(TriggerType.OnPersist, null, blockCache, block, settings, 0))
            {
                onPersist.LoadScript(OnPersistScript);
                if (onPersist.Execute() != VMState.HALT)
                    throw new InvalidOperationException($"OnPersist faulted: {onPersist.FaultException?.GetBaseException().Message}");
                transactionStates = onPersist.GetState<TransactionState[]>()!;
            }

            var clonedSnapshot = blockCache.CloneCache();
            var persistTransactionVMState = settings.IsHardforkEnabled(Hardfork.HF_Huyao, block.Index);
            foreach (var transactionState in transactionStates)
            {
                var tx = transactionState.Transaction!;
                using var engine = ApplicationEngine.Create(TriggerType.Application, tx, clonedSnapshot, block, settings, tx.SystemFee);
                engine.LoadScript(tx.Script);
                transactionState.State = engine.Execute();
                if (persistTransactionVMState)
                {
                    var txStateKey = StorageKey.Create(NativeContract.Ledger.Id, (byte)11, tx.Hash);
                    blockCache.GetAndChange(txStateKey)!.GetInteroperable<TransactionState>().State = transactionState.State;
                }

                if (includeTxResults)
                {
                    var stateStr = transactionState.State switch
                    {
                        VMState.HALT => "HALT",
                        VMState.FAULT => "FAULT",
                        VMState.BREAK => "BREAK",
                        _ => "NONE",
                    };
                    var stackJson = new JsonArray();
                    if (transactionState.State == VMState.HALT)
                    {
                        foreach (var item in engine.ResultStack)
                            stackJson.Add(EncodeStackItem(item));
                    }
                    var notifJson = new JsonArray();
                    if (transactionState.State == VMState.HALT)
                    {
                        foreach (var n in engine.Notifications)
                        {
                            var stateArr = new JsonArray();
                            foreach (var arg in n.State)
                                stateArr.Add(EncodeStackItem(arg));
                            notifJson.Add(new JsonObject
                            {
                                ["hash"] = n.ScriptHash.ToString(),
                                ["event_name"] = n.EventName,
                                ["state"] = stateArr,
                            });
                        }
                    }
                    txResultsJson.Add(new JsonObject
                    {
                        ["vm_state"] = stateStr,
                        ["fee_consumed"] = engine.FeeConsumed,
                        ["fault"] = transactionState.State == VMState.FAULT
                            ? engine.FaultException?.GetBaseException().Message
                            : null,
                        ["result_stack"] = stackJson,
                        ["notifications"] = notifJson,
                    });
                }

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
            }

            if (mptStore is not null)
                mptRoot = ApplyMptChanges(mptStore, mptRoot, blockCache);
            blockCache.Commit();
        }
        return (txResultsJson, mptRoot);
    }

    private static JsonNode EncodeTraceItem(StackItem item, int depth)
    {
        switch (item)
        {
            case Neo.VM.Types.Null:
                return new JsonObject { ["t"] = "Null" };
            case Boolean b:
                return new JsonObject { ["t"] = "Boolean", ["v"] = b.GetBoolean() };
            case Integer i:
                return new JsonObject { ["t"] = "Integer", ["v"] = i.GetInteger().ToString() };
            case ByteString bs:
            {
                var span = bs.GetSpan();
                return new JsonObject { ["t"] = "ByteString", ["v"] = ToHex(span[..Math.Min(span.Length, 64)]) };
            }
            case Neo.VM.Types.Buffer buf:
            {
                var span = buf.GetSpan();
                return new JsonObject { ["t"] = "Buffer", ["v"] = ToHex(span[..Math.Min(span.Length, 64)]) };
            }
            case Struct s:
                if (depth <= 0) return new JsonObject { ["t"] = "Struct", ["len"] = s.Count };
                return new JsonObject { ["t"] = "Struct", ["v"] = new JsonArray(s.Take(8).Select(c => EncodeTraceItem(c, depth - 1)).ToArray()) };
            case VMArray a:
                if (depth <= 0) return new JsonObject { ["t"] = "Array", ["len"] = a.Count };
                return new JsonObject { ["t"] = "Array", ["v"] = new JsonArray(a.Take(8).Select(c => EncodeTraceItem(c, depth - 1)).ToArray()) };
            case Map m:
                return new JsonObject { ["t"] = "Map", ["len"] = m.Count };
            case Pointer p:
                return new JsonObject { ["t"] = "Pointer", ["v"] = p.Position };
            default:
                return new JsonObject { ["t"] = "Interop" };
        }
    }

    private static JsonNode EncodeStackItem(StackItem item)
    {
        return item switch
        {
            Neo.VM.Types.Null => new JsonObject { ["t"] = "Null" },
            Boolean b => new JsonObject { ["t"] = "Boolean", ["v"] = b.GetBoolean() },
            Integer i => new JsonObject { ["t"] = "Integer", ["v"] = i.GetInteger().ToString() },
            ByteString bs => new JsonObject { ["t"] = "ByteString", ["v"] = ToHex(bs.GetSpan()) },
            Neo.VM.Types.Buffer buf => new JsonObject { ["t"] = "Buffer", ["v"] = ToHex(buf.GetSpan()) },
            Struct s => EncodeSequence("Struct", s),
            VMArray a => EncodeSequence("Array", a),
            Map m => EncodeMap(m),
            Pointer p => new JsonObject { ["t"] = "Pointer", ["v"] = p.Position },
            _ => new JsonObject { ["t"] = "Interop" },
        };
    }

    private static JsonObject EncodeSequence(string tag, VMArray seq)
    {
        var arr = new JsonArray();
        foreach (var child in seq)
            arr.Add(EncodeStackItem(child));
        return new JsonObject { ["t"] = tag, ["v"] = arr };
    }

    private static JsonObject EncodeMap(Map map)
    {
        var pairs = new JsonArray();
        foreach (var (k, v) in map)
            pairs.Add(new JsonArray { EncodeStackItem(k), EncodeStackItem(v) });
        return new JsonObject { ["t"] = "Map", ["v"] = pairs };
    }

    private static string ToHex(ReadOnlySpan<byte> bytes) => Convert.ToHexStringLower(bytes);
}
