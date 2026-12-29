using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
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
using Neo.Persistence;
using Neo.Persistence.Providers;
using Neo.Plugins.DBFTPlugin;
using Neo.Plugins.DBFTPlugin.Consensus;
using Neo.Plugins.DBFTPlugin.Messages;
using Neo.Sign;
using Neo.SmartContract;
using Neo.SmartContract.Native;
using Neo.VM;
using NeoTimeProvider = Neo.TimeProvider;

namespace CSharpParityOracle;

internal static class ConsensusFsmOps
{
    private sealed class FakeTimeProvider : NeoTimeProvider
    {
        public DateTime Now { get; set; } = DateTimeOffset.FromUnixTimeMilliseconds((long)Program.DefaultTimestampMs).UtcDateTime;
        public override DateTime UtcNow => Now;
    }

    private sealed class KeySigner(byte[] privKey) : ISigner
    {
        private readonly Neo.Wallets.KeyPair _kp = new(privKey);
        public ECPoint PublicKey => _kp.PublicKey;

        public bool ContainsSignable(ECPoint publicKey) => publicKey.Equals(_kp.PublicKey);

        public ReadOnlyMemory<byte> SignBlock(Block block, ECPoint publicKey, uint network)
        {
            if (!publicKey.Equals(_kp.PublicKey)) throw new SignException("wrong key");
            return Crypto.Sign(block.GetSignData(network), _kp.PrivateKey);
        }

        public Witness SignExtensiblePayload(ExtensiblePayload payload, DataCache snapshot, uint network)
        {
            var sig = Crypto.Sign(payload.GetSignData(network), _kp.PrivateKey);
            using var sb = new ScriptBuilder();
            sb.EmitPush(sig);
            return new Witness
            {
                InvocationScript = sb.ToArray(),
                VerificationScript = Contract.CreateSignatureRedeemScript(_kp.PublicKey),
            };
        }
    }

    private sealed class CaptureActor(NeoSystem sys, List<ExtensiblePayload> payloads, List<Block> blocks) : UntypedActor
    {
        protected override void OnReceive(object message)
        {
            switch (message)
            {
                case Barrier:
                    Sender.Tell("ok");
                    break;
                case Blockchain.Reverify rv:
                    sys.Blockchain.Forward(rv);
                    break;
                case LocalNode.SendDirectly sd when sd.Inventory is ExtensiblePayload ep && ep.Category == "dBFT":
                    payloads.Add(ep);
                    break;
                case Block b:
                    blocks.Add(b);
                    break;
            }
        }
    }

    private sealed record Barrier;
    private sealed record ManualTimer(object InnerTimer);

    private sealed class HarnessConsensusService : ConsensusService
    {
        public HarnessConsensusService(NeoSystem sys, DbftSettings settings, ConsensusContext ctx, IActorRef capture)
            : base(sys, settings, ctx)
        {
            var flags = BindingFlags.Instance | BindingFlags.NonPublic;
            typeof(ConsensusService).GetField("localNode", flags)!.SetValue(this, capture);
            typeof(ConsensusService).GetField("blockchain", flags)!.SetValue(this, capture);
            typeof(ConsensusService).GetField("taskManager", flags)!.SetValue(this, capture);
        }

        protected override void OnReceive(object message)
        {
            if (message is Barrier)
            {
                Sender.Tell("ok");
                return;
            }
            if (message is ManualTimer mt)
            {
                base.OnReceive(mt.InnerTimer);
                return;
            }
            // Ignore Akka's wall-clock background scheduler timers so stepping is 100% deterministic.
            if (message.GetType() == TimerType)
            {
                return;
            }
            base.OnReceive(message);
        }
    }

    private static readonly FieldInfo ContextField = typeof(ConsensusService).GetField("context", BindingFlags.Instance | BindingFlags.NonPublic)!;
    private static readonly MethodInfo OnTimerMethod = typeof(ConsensusService).GetMethod("OnTimer", BindingFlags.Instance | BindingFlags.NonPublic)!;
    private static readonly Type TimerType = typeof(ConsensusService).GetNestedType("Timer", BindingFlags.NonPublic)!;

    private static object MakeTimer(uint height, byte viewNumber)
    {
        var t = Activator.CreateInstance(TimerType)!;
        TimerType.GetField("Height", BindingFlags.Instance | BindingFlags.Public | BindingFlags.NonPublic)!.SetValue(t, height);
        TimerType.GetField("ViewNumber", BindingFlags.Instance | BindingFlags.Public | BindingFlags.NonPublic)!.SetValue(t, viewNumber);
        return t;
    }

    internal static JsonObject HandleConsensusFsm(JsonElement req)
    {
        var hardfork = req.TryGetProperty("hardfork", out var hfEl) ? (hfEl.GetString() ?? "huyao") : "huyao";
        var myIndex = req.GetProperty("my_index").GetInt32();
        var startTs = req.TryGetProperty("start_timestamp", out var tsEl) ? tsEl.GetUInt64() : Program.DefaultTimestampMs;
        var baseKeys = req.GetProperty("validator_privkeys_hex").EnumerateArray()
            .Select(e => Convert.FromHexString(e.GetString() ?? ""))
            .ToArray();

        var (baseSettings, _) = Program.BuildSettings(hardfork);
        var validatorPoints = baseKeys.Select(k => new Neo.Wallets.KeyPair(k).PublicKey).ToArray();
        var settings = baseSettings with
        {
            StandbyCommittee = validatorPoints,
            ValidatorsCount = validatorPoints.Length,
        };

        var store = new MemoryStore();
        Program.PersistChainIntoStore(store, settings, req, includeMpt: false, includeTxResults: false);

        using var system = new NeoSystem(settings, new SingleMemoryStoreProvider(store));
        var prevTimeProvider = NeoTimeProvider.Current;
        var fakeTime = new FakeTimeProvider
        {
            Now = DateTimeOffset.FromUnixTimeMilliseconds((long)startTs).UtcDateTime,
        };
        var timeProp = typeof(NeoTimeProvider).GetProperty("Current", BindingFlags.Static | BindingFlags.Public)!;
        timeProp.SetValue(null, fakeTime);

        var capturedPayloads = new List<ExtensiblePayload>();
        var capturedBlocks = new List<Block>();
        var captureRef = system.ActorSystem.ActorOf(Props.Create(() => new CaptureActor(system, capturedPayloads, capturedBlocks)));

        var config = new ConfigurationBuilder()
            .AddInMemoryCollection(new Dictionary<string, string?>
            {
                ["Dbft:IgnoreRecoveryLogs"] = "true",
                ["Dbft:AutoStart"] = "false",
                ["Dbft:MaxBlockSize"] = "262144",
                ["Dbft:MaxBlockSystemFee"] = "2000000000",
            })
            .Build();
        var dbftSettings = new DbftSettings(config.GetSection("Dbft"));
        var keysByPub = baseKeys.ToDictionary(k => new Neo.Wallets.KeyPair(k).PublicKey, k => k);
        var sortedValidators = NativeContract.NEO.GetNextBlockValidators(system.StoreView, settings.ValidatorsCount);
        if (myIndex < 0 || myIndex >= sortedValidators.Length)
        {
            return new JsonObject
            {
                ["harness_error"] = $"my_index {myIndex} out of bounds for {sortedValidators.Length} validators",
            };
        }
        if (!keysByPub.TryGetValue(sortedValidators[myIndex], out var myKey))
        {
            return new JsonObject
            {
                ["harness_error"] = $"no private key matching validator {myIndex}",
            };
        }
        var signer = new KeySigner(myKey);
        var ctx = new ConsensusContext(system, dbftSettings, signer);

        var serviceRef = system.ActorSystem.ActorOf(Props.Create<HarnessConsensusService>(system, dbftSettings, ctx, captureRef));

        void Sync()
        {
            serviceRef.Ask<string>(new Barrier(), TimeSpan.FromSeconds(5)).GetAwaiter().GetResult();
            captureRef.Ask<string>(new Barrier(), TimeSpan.FromSeconds(5)).GetAwaiter().GetResult();
        }

        JsonObject Snapshot(int emittedStart, int blockStart)
        {
            var emittedTypes = new JsonArray();
            var emittedChangeViews = new JsonArray();
            for (int i = emittedStart; i < capturedPayloads.Count; i++)
            {
                var ep = capturedPayloads[i];
                var msg = ConsensusMessage.DeserializeFrom(ep.Data);
                emittedTypes.Add(msg.Type.ToString());
                if (msg is ChangeView cv)
                {
                    emittedChangeViews.Add(new JsonObject
                    {
                        ["new_view_number"] = (int)cv.NewViewNumber,
                        ["reason"] = cv.Reason.ToString(),
                    });
                }
            }
            return new JsonObject
            {
                ["block_index"] = ctx.Block.Index,
                ["view_number"] = (int)ctx.ViewNumber,
                ["primary_index"] = (int)ctx.Block.PrimaryIndex,
                ["validator_count"] = ctx.Validators.Length,
                ["next_consensus"] = ctx.Block.NextConsensus.ToString(),
                ["request_received"] = ctx.RequestSentOrReceived,
                ["response_count"] = ctx.PreparationPayloads.Count(p => p is not null),
                ["commit_count"] = ctx.CountCommitted,
                ["view_changing"] = ctx.ViewChanging,
                ["block_committed"] = capturedBlocks.Count > blockStart,
                ["emitted_types"] = emittedTypes,
                ["emitted_change_views"] = emittedChangeViews,
            };
        }

        try
        {
            // Start consensus service (ignore startup RecoveryRequest in snapshot delta)
            serviceRef.Tell(new ConsensusService.Start());
            Sync();

            var stepResults = new JsonArray();
            if (req.TryGetProperty("steps", out var stepsEl) && stepsEl.ValueKind == JsonValueKind.Array)
            {
                foreach (var step in stepsEl.EnumerateArray())
                {
                    var action = step.GetProperty("action").GetString() ?? "";
                    int emittedStart = capturedPayloads.Count;
                    int blockStart = capturedBlocks.Count;
                    switch (action)
                    {
                        case "set_time":
                        {
                            var ts = step.GetProperty("timestamp").GetUInt64();
                            fakeTime.Now = DateTimeOffset.FromUnixTimeMilliseconds((long)ts).UtcDateTime;
                            break;
                        }
                        case "timer":
                        {
                            var ts = step.GetProperty("timestamp").GetUInt64();
                            fakeTime.Now = DateTimeOffset.FromUnixTimeMilliseconds((long)ts).UtcDateTime;
                            var timerObj = MakeTimer(ctx.Block.Index, ctx.ViewNumber);
                            serviceRef.Tell(new ManualTimer(timerObj));
                            Sync();
                            break;
                        }
                        case "message":
                        {
                            var payloadHex = step.GetProperty("payload_hex").GetString() ?? "";
                            var payload = Convert.FromHexString(payloadHex).AsSerializable<ExtensiblePayload>();
                            serviceRef.Tell(new Blockchain.RelayResult(payload, VerifyResult.Succeed));
                            Sync();
                            break;
                        }
                        case "snapshot":
                            break;
                        default:
                            return new JsonObject { ["harness_error"] = $"unknown consensus_fsm action: {action}" };
                    }
                    stepResults.Add(Snapshot(emittedStart, blockStart));
                }
            }

            return new JsonObject
            {
                ["steps"] = stepResults,
            };
        }
        finally
        {
            timeProp.SetValue(null, prevTimeProvider);
        }
    }
}
