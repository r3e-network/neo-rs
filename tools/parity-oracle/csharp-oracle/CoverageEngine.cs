using System.Text.Json.Nodes;
using Neo;
using Neo.Network.P2P.Payloads;
using Neo.Persistence;
using Neo.SmartContract;
using Neo.SmartContract.Native;
using Neo.VM;

namespace CSharpParityOracle;

/// <summary>
/// Dynamic execution coverage on the reference implementation.
///
/// Every engine created through <see cref="ApplicationEngine.Create"/> records the opcodes,
/// syscalls and native ABI methods it actually executes. When the engine is disposed the
/// sets are merged into the HALT bucket if the engine finished in HALT (its success path was
/// produced and compared), otherwise into the executed-only bucket.
/// </summary>
internal sealed class CoverageEngine : ApplicationEngine
{
    internal static readonly HashSet<byte> HaltOpcodes = new();
    internal static readonly HashSet<string> HaltSyscalls = new();
    internal static readonly HashSet<string> HaltNatives = new();
    internal static readonly HashSet<byte> FaultOpcodes = new();
    internal static readonly HashSet<string> FaultSyscalls = new();
    internal static readonly HashSet<string> FaultNatives = new();
    internal static readonly HashSet<byte> AnyOpcodes = new();
    internal static readonly HashSet<string> AnySyscalls = new();
    internal static readonly HashSet<string> AnyNatives = new();

    private static readonly uint CallNativeHash = ApplicationEngine.System_Contract_CallNative.Hash;

    private readonly HashSet<byte> _opcodes = new();
    private readonly HashSet<string> _syscalls = new();
    private readonly HashSet<string> _natives = new();

    internal CoverageEngine(TriggerType trigger, IVerifiable? container, DataCache snapshot, Block? persistingBlock,
        ProtocolSettings settings, long gas, IDiagnostic? diagnostic, JumpTable jumpTable)
        : base(trigger, container, snapshot, persistingBlock, settings, gas, diagnostic, jumpTable)
    {
    }

    protected override void PreExecuteInstruction(Instruction instruction)
    {
        base.PreExecuteInstruction(instruction);
        _opcodes.Add((byte)instruction.OpCode);
        if (instruction.OpCode != OpCode.SYSCALL) return;
        var id = instruction.TokenU32;
        if (Services.TryGetValue(id, out var descriptor))
            _syscalls.Add(descriptor.Name);
        if (id != CallNativeHash || CurrentContext is null) return;
        var hash = CurrentScriptHash;
        if (hash is null) return;
        var native = NativeContract.GetContract(hash);
        if (native is null) return;
        var state = NativeContract.ContractManagement.GetContract(SnapshotCache, hash);
        if (state is null) return;
        var ip = CurrentContext.InstructionPointer;
        string? best = null;
        var bestOffset = -1;
        foreach (var m in state.Manifest.Abi.Methods)
        {
            if (m.Offset <= ip && m.Offset > bestOffset)
            {
                bestOffset = m.Offset;
                best = m.Name;
            }
        }
        if (best is not null) _natives.Add($"{native.Name}.{best}");
    }

    protected override void Dispose(bool disposing)
    {
        var halted = State == VMState.HALT;
        var faulted = State == VMState.FAULT;
        lock (HaltOpcodes)
        {
            AnyOpcodes.UnionWith(_opcodes);
            AnySyscalls.UnionWith(_syscalls);
            AnyNatives.UnionWith(_natives);
            if (halted)
            {
                HaltOpcodes.UnionWith(_opcodes);
                HaltSyscalls.UnionWith(_syscalls);
                HaltNatives.UnionWith(_natives);
            }
            else if (faulted)
            {
                FaultOpcodes.UnionWith(_opcodes);
                FaultSyscalls.UnionWith(_syscalls);
                FaultNatives.UnionWith(_natives);
            }
        }
        base.Dispose(disposing);
    }

    internal static JsonObject Dump(bool reset)
    {
        JsonArray Ops(HashSet<byte> s) => new(s.OrderBy(b => b).Select(b => (JsonNode)((OpCode)b).ToString()).ToArray());
        JsonArray Strs(HashSet<string> s) => new(s.OrderBy(x => x, StringComparer.Ordinal).Select(x => (JsonNode)x).ToArray());
        JsonObject result;
        lock (HaltOpcodes)
        {
            result = new JsonObject
            {
                ["halt_opcodes"] = Ops(HaltOpcodes),
                ["halt_syscalls"] = Strs(HaltSyscalls),
                ["halt_natives"] = Strs(HaltNatives),
                ["fault_opcodes"] = Ops(FaultOpcodes),
                ["fault_syscalls"] = Strs(FaultSyscalls),
                ["fault_natives"] = Strs(FaultNatives),
                ["any_opcodes"] = Ops(AnyOpcodes),
                ["any_syscalls"] = Strs(AnySyscalls),
                ["any_natives"] = Strs(AnyNatives),
            };
            if (reset)
            {
                HaltOpcodes.Clear(); HaltSyscalls.Clear(); HaltNatives.Clear();
                FaultOpcodes.Clear(); FaultSyscalls.Clear(); FaultNatives.Clear();
                AnyOpcodes.Clear(); AnySyscalls.Clear(); AnyNatives.Clear();
            }
        }
        return result;
    }
}

internal sealed class CoverageEngineProvider : IApplicationEngineProvider
{
    public ApplicationEngine Create(TriggerType trigger, IVerifiable? container, DataCache snapshot, Block? persistingBlock,
        ProtocolSettings settings, long gas, IDiagnostic? diagnostic, JumpTable jumpTable)
        => new CoverageEngine(trigger, container, snapshot, persistingBlock, settings, gas, diagnostic, jumpTable);
}
