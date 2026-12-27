// Replay a genesis-based MainNet package using the local Neo reference assemblies.
using System.Diagnostics;
using System.Globalization;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using Akka.Actor;
using Neo;
using Neo.Extensions;
using Neo.IO;
using Neo.Ledger;
using Neo.Network.P2P.Payloads;
using Neo.Persistence;
using Neo.SmartContract.Native;
using Neo.VM;
using TriggerType = Neo.SmartContract.TriggerType;

if (args.Length is not (4 or 5) ||
    !uint.TryParse(args[2], NumberStyles.None, CultureInfo.InvariantCulture, out var target))
{
    Console.Error.WriteLine("Usage: csharp-receipt-runner <config.mainnet.json> <chain.0.acc> <through> <new.jsonl> [new-rocksdb-directory]");
    return 2;
}

string? pending = null;
try
{
    string destination = Path.GetFullPath(args[3]);
    if (Path.Exists(destination)) throw new IOException("Output already exists.");
    if (Directory.Exists(Path.Combine(AppContext.BaseDirectory, "Plugins")))
        throw new InvalidOperationException("Use a clean runner directory without external plugins.");
    var settings = MainNet(args[0]);
    string? storage = args.Length == 5 ? Path.TrimEndingDirectorySeparator(Path.GetFullPath(args[4])) : null;
    if (storage != null && (Path.Exists(storage) || storage.Equals(destination, StringComparison.OrdinalIgnoreCase)))
        throw new IOException("RocksDB requires a separate, new directory.");

    // Publish only after all callbacks, ledger checks, disposal and durable writes succeed.
    string temp = Path.Combine(Path.GetDirectoryName(destination)!, $".{Path.GetRandomFileName()}.partial");
    using (var source = new BinaryReader(File.OpenRead(args[1])))
    using (var stream = new FileStream(temp, FileMode.CreateNew, FileAccess.Write, FileShare.None))
    {
        pending = temp;
        using var output = new StreamWriter(stream, new UTF8Encoding(false), leaveOpen: true) { NewLine = "\n" };
        await Replay(settings, source, target, output, storage);
        output.Flush();
        stream.Flush(flushToDisk: true);
    }
    File.Move(temp, destination);
    return 0;
}
catch (Exception error)
{
    if (pending != null) File.Delete(pending);
    Console.Error.WriteLine($"Receipt export failed: {error.GetBaseException().Message}");
    return 1;
}

static ProtocolSettings MainNet(string config)
{
    using var file = File.OpenRead(config);
    var settings = ProtocolSettings.Load(file) with { SeedList = [] };
    // Genesis commits to just seven validators. Pin all 21 ordered compressed public keys.
    var keys = settings.StandbyCommittee.SelectMany(k => k.EncodePoint(true)).ToArray();
    uint[] forks = [1_730_000, 4_120_000, 5_450_000, 5_570_000, 7_300_000, 8_800_000, 12_020_000, 15_990_000];
    if (settings.Network != 860833102 || settings.ValidatorsCount != 7 || settings.AddressVersion != 53 ||
        settings.MillisecondsPerBlock != 15_000 || settings.InitialGasDistribution != 5_200_000_000_000_000 ||
        settings.MaxTransactionsPerBlock != 200 || settings.MemoryPoolMaxTransactions != 50_000 ||
        settings.MaxTraceableBlocks != 2_102_400 ||
        settings.MaxValidUntilBlockIncrement != 5_760 ||
        !settings.Hardforks.OrderBy(p => p.Key).Select(p => p.Value).SequenceEqual(forks) ||
        Convert.ToHexString(SHA256.HashData(keys)) != "B4DA4B52F634A70883505A0AB127A98971560C5FFF6C492C6B43B23059DB5A51")
        throw new InvalidDataException("Expected the Neo v3.11.6 MainNet protocol configuration.");
    return settings;
}

static NeoSystem Open(ProtocolSettings settings, string? storage)
{
    if (storage == null) return new NeoSystem(settings);
#if ROCKSDB
    // Reserve the directory before handing it to a provider that could reopen an existing store.
    string staging = Path.Combine(Path.GetDirectoryName(storage)!, Path.GetRandomFileName());
    Directory.CreateDirectory(staging);
    try { Directory.Move(staging, storage); }
    catch { Directory.Delete(staging); throw; }
    return new NeoSystem(settings, new Neo.Plugins.Storage.RocksDBStore(), storage);
#else
    throw new InvalidOperationException("Rebuild with -p:EnableRocksDb=true to use RocksDB.");
#endif
}

static Block ReadBlock(BinaryReader source, uint height, UInt256 parent)
{
    int size = source.ReadInt32();
    if (size is < 113 or > 32 * 1024 * 1024 || size > source.BaseStream.Length - source.BaseStream.Position)
        throw new InvalidDataException($"Invalid length at block {height}.");
    var raw = source.ReadBytes(size);
    var block = raw.AsSerializable<Block>();
    // Transaction.Size caches bytes consumed, including non-minimal VarInts.
    if (raw.Length != size || block.Index != height || block.PrevHash != parent ||
        !block.ToArray().AsSpan().SequenceEqual(raw))
        throw new InvalidDataException($"Invalid encoding, height or parent at {height}.");
    return block;
}

static object Receipt(Blockchain.ApplicationExecuted row, TriggerType trigger, Transaction? transaction = null)
{
    if (row.Trigger != trigger || row.Transaction?.Hash != transaction?.Hash ||
        (row.VMState != VMState.HALT && !(transaction != null && row.VMState == VMState.FAULT)))
        throw new InvalidDataException($"Unexpected {trigger} receipt or transaction order.");
    return new
    {
        trigger = row.Trigger.ToString(), vmstate = row.VMState.ToString(),
        gasconsumed = row.GasConsumed.ToString(CultureInfo.InvariantCulture),
        exception = row.Exception == null ? null : "fault"
    };
}

static async Task Replay(ProtocolSettings settings, BinaryReader source, uint target, StreamWriter output, string? storage)
{
    uint first = source.ReadUInt32(), count = source.ReadUInt32();
    // A frame needs four size bytes plus at least 113 bytes for an empty block.
    const long minimumFrame = 4 + 113;
    if (first != 0 || target >= count || source.BaseStream.Length - 8 < minimumFrame * count)
        throw new InvalidDataException("Expected a complete package starting at 0 and containing the requested height.");
    var tip = ReadBlock(source, 0, UInt256.Zero);
    if (!tip.ToArray().AsSpan().SequenceEqual(NeoSystem.CreateGenesisBlock(settings).ToArray()))
        throw new InvalidDataException("Genesis block differs from the reference.");

    var timer = Stopwatch.StartNew();
    long written = 0, transactions = 0, faults = 0;
    Exception? failed = null;
    var expected = new Queue<Block>();
    void Collect(NeoSystem _, Block block, DataCache snapshot, IReadOnlyList<Blockchain.ApplicationExecuted> rows)
    {
        // Keep exceptions on the caller side of the actor boundary. A failed callback invalidates the batch.
        if (failed != null) return;
        try
        {
            var input = expected.Dequeue();
            if (block.Index != written || block.Hash != input.Hash || rows.Count != input.Transactions.Length + 2)
                throw new InvalidDataException($"Unexpected block or receipt count at {written}.");
            var before = Receipt(rows[0], TriggerType.OnPersist);
            var txs = input.Transactions.Select((tx, i) => new
            {
                txid = tx.Hash.ToString(), executions = new[] { Receipt(rows[i + 1], TriggerType.Application, tx) }
            }).ToArray();
            var after = Receipt(rows[^1], TriggerType.PostPersist);
            var blockLog = new { blockhash = block.Hash.ToString(), executions = new[] { before, after } };
            output.WriteLine(JsonSerializer.Serialize(new { height = block.Index, block_log = blockLog, transactions = txs }));
            written++;
            transactions += txs.Length;
            faults += rows.Count(r => r.VMState == VMState.FAULT);
        }
        catch (Exception error) { failed = error; }
    }

    // Initialization imports genesis. Further callbacks run serially before ImportCompleted.
    expected.Enqueue(tip);
    Blockchain.Committing += Collect;
    try
    {
        using var neo = Open(settings, storage);
        while (true)
        {
            if (failed != null) throw new InvalidDataException($"Receipt error at height {written}.", failed);
            using (var snapshot = neo.GetSnapshotCache())
                if (expected.Count != 0 || written != (long)tip.Index + 1 ||
                    NativeContract.Ledger.CurrentIndex(snapshot) != tip.Index || NativeContract.Ledger.CurrentHash(snapshot) != tip.Hash)
                    throw new InvalidDataException($"Incomplete import through {tip.Index}.");

            if (tip.Index == target)
            {
                long remaining = source.BaseStream.Length - source.BaseStream.Position;
                long omitted = count - written;
                if (remaining < minimumFrame * omitted || (omitted == 0 && remaining != 0))
                    throw new InvalidDataException("Package length disagrees with the declared block count.");
            }
            if (tip.Index == target || tip.Index % 5000 == 0)
                Console.WriteLine($"Neo={typeof(NeoSystem).Assembly.GetName().Version} height={tip.Index} rows={written} tx={transactions} faults={faults} elapsed={timer.Elapsed.TotalSeconds:0.0}s");
            if (tip.Index == target) break;

            int length = (int)Math.Min(500L, target - (long)tip.Index);
            var blocks = new Block[length];
            for (int i = 0; i < length; i++)
            {
                tip = ReadBlock(source, tip.Index + 1, tip.Hash);
                blocks[i] = tip;
                expected.Enqueue(tip);
            }
            await neo.Blockchain.Ask<Blockchain.ImportCompleted>(new Blockchain.Import(blocks, Verify: true), TimeSpan.FromMinutes(5));
        }
    }
    finally { Blockchain.Committing -= Collect; }
}
