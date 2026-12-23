using System.Buffers.Binary;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.AspNetCore.Http;
using Neo;
using Neo.Cryptography;
using Neo.Cryptography.MPTTrie;
using Neo.Extensions;
using Neo.IO;
using Neo.Persistence.Providers;
using Neo.Plugins.RpcServer;
using Neo.SmartContract;
using Neo.SmartContract.Native;
using NeoJArray = Neo.Json.JArray;
using NeoJObject = Neo.Json.JObject;
using NeoJToken = Neo.Json.JToken;

namespace CSharpParityOracle;

internal static class StateOps
{
    private const int MaxFindResultItems = 100;

    internal sealed class StateRpcHandler(MemoryStore mptStore, List<UInt256?> rootsByHeight)
    {
        private readonly HashSet<UInt256> _knownRoots = new(rootsByHeight.Where(r => r is not null)!);

        private void CheckRootHash(UInt256 rootHash)
        {
            if (!_knownRoots.Contains(rootHash))
                throw new RpcException(RpcError.UnknownStateRoot);
        }

        private static ContractState? GetHistoricalContractState(Trie trie, UInt160 scriptHash)
        {
            const byte prefix = 8;
            var skey = new KeyBuilder(NativeContract.ContractManagement.Id, prefix).Add(scriptHash);
            byte[]? value;
            try
            {
                if (!trie.TryGetValue(skey.ToArray(), out value)) return null;
            }
            catch (InvalidOperationException ex)
            {
                throw new RpcException(RpcError.UnknownContract.WithData(ex.Message));
            }
            return value.AsSerializable<Neo.SmartContract.StorageItem>().GetInteroperable<ContractState>();
        }

        private static StorageKey ParseStorageKey(byte[] data)
        {
            return new() { Id = BinaryPrimitives.ReadInt32LittleEndian(data), Key = data.AsMemory(sizeof(int)) };
        }

        private static string EncodeProof(Trie trie, int contractId, byte[] key)
        {
            var skey = new StorageKey() { Id = contractId, Key = key };
            trie.TryGetProof(skey.ToArray(), out var proof).True_Or(RpcError.UnknownStorageItem);
            using var ms = new MemoryStream();
            using var writer = new BinaryWriter(ms, Utility.StrictUTF8);
            writer.WriteVarBytes(skey.ToArray());
            writer.WriteVarInt(proof.Count);
            foreach (var item in proof)
                writer.WriteVarBytes(item);
            writer.Flush();
            return Convert.ToBase64String(ms.ToArray());
        }

        [RpcMethod]
        public NeoJToken GetStateHeight()
        {
            int local = rootsByHeight.Count - 1;
            return new NeoJObject
            {
                ["localrootindex"] = local,
                ["validatedrootindex"] = null,
            };
        }

        [RpcMethod]
        public NeoJToken GetStateRoot(uint index)
        {
            if (index >= (uint)rootsByHeight.Count || rootsByHeight[(int)index] is null)
                throw new RpcException(RpcError.UnknownStateRoot);
            return new NeoJObject
            {
                ["version"] = 0,
                ["index"] = index,
                ["roothash"] = rootsByHeight[(int)index]!.ToString(),
                ["witnesses"] = new NeoJArray(),
            };
        }

        [RpcMethod]
        public NeoJToken GetState(UInt256 rootHash, UInt160 scriptHash, byte[] key)
        {
            CheckRootHash(rootHash);
            using var store = mptStore.GetSnapshot();
            var trie = new Trie(store, rootHash);
            var contract = GetHistoricalContractState(trie, scriptHash).NotNull_Or(RpcError.UnknownContract);
            var skey = new StorageKey() { Id = contract.Id, Key = key };
            if (!trie.TryGetValue(skey.ToArray(), out var value))
                throw new RpcException(RpcError.InvalidParams.WithData("Unknown storage key"));
            return Convert.ToBase64String(value);
        }

        [RpcMethod]
        public NeoJToken GetProof(UInt256 rootHash, UInt160 scriptHash, string key)
        {
            var keyBytes = Result.Ok_Or(
                () => Convert.FromBase64String(key),
                RpcError.InvalidParams.WithData($"Invalid key: {key}"));
            CheckRootHash(rootHash);
            using var store = mptStore.GetSnapshot();
            var trie = new Trie(store, rootHash);
            var contract = GetHistoricalContractState(trie, scriptHash).NotNull_Or(RpcError.UnknownContract);
            return EncodeProof(trie, contract.Id, keyBytes);
        }

        [RpcMethod]
        public NeoJToken VerifyProof(UInt256 rootHash, string proof)
        {
            var proofBytes = Result.Ok_Or(
                () => Convert.FromBase64String(proof),
                RpcError.InvalidParams.WithData($"Invalid proof: {proof}"));
            var proofs = new HashSet<byte[]>(ByteArrayEqualityComparer.Default);
            byte[] key;
            try
            {
                using var ms = new MemoryStream(proofBytes, false);
                using var reader = new BinaryReader(ms, Utility.StrictUTF8);
                key = reader.ReadVarBytes(Node.MaxKeyLength);
                var count = reader.ReadVarInt(byte.MaxValue);
                for (ulong i = 0; i < count; i++)
                    proofs.Add(reader.ReadVarBytes());
            }
            catch (Exception ex) when (ex is EndOfStreamException or FormatException)
            {
                throw new RpcException(RpcError.InvalidParams.WithData(ex.Message));
            }

            try
            {
                var value = Trie.VerifyProof(rootHash, key, proofs).NotNull_Or(RpcError.InvalidProof);
                return Convert.ToBase64String(value);
            }
            catch (RpcException)
            {
                throw;
            }
            catch (Exception ex) when (ex is EndOfStreamException or FormatException)
            {
                throw new RpcException(RpcError.InvalidParams.WithData(ex.Message));
            }
        }

        [RpcMethod]
        public NeoJToken FindStates(UInt256 rootHash, UInt160 scriptHash, byte[] prefix, byte[]? key = null, int count = 0)
        {
            CheckRootHash(rootHash);
            key ??= [];
            if (key.Length > 0 && !key.AsSpan().StartsWith(prefix))
                throw new RpcException(RpcError.InvalidParams.WithData("Invalid start key"));
            count = count <= 0 ? MaxFindResultItems : count;
            count = Math.Min(count, MaxFindResultItems);

            using var store = mptStore.GetSnapshot();
            var trie = new Trie(store, rootHash);
            var contract = GetHistoricalContractState(trie, scriptHash).NotNull_Or(RpcError.UnknownContract);
            var pkey = new StorageKey() { Id = contract.Id, Key = prefix };
            var fkey = new StorageKey() { Id = pkey.Id, Key = key };

            var json = new NeoJObject();
            var jarr = new NeoJArray();
            int i = 0;
            foreach (var (ikey, ivalue) in trie.Find(pkey.ToArray(), 0 < key.Length ? fkey.ToArray() : null))
            {
                if (count < i) break;
                if (i < count)
                {
                    jarr.Add(new NeoJObject()
                    {
                        ["key"] = Convert.ToBase64String(ParseStorageKey(ikey.ToArray()).Key.Span),
                        ["value"] = Convert.ToBase64String(ivalue.Span),
                    });
                }
                i++;
            }
            if (0 < jarr.Count)
                json["firstProof"] = EncodeProof(trie, contract.Id, Convert.FromBase64String(jarr.First()!["key"]!.AsString()));
            if (1 < jarr.Count)
                json["lastProof"] = EncodeProof(trie, contract.Id, Convert.FromBase64String(jarr.Last()!["key"]!.AsString()));
            json["truncated"] = count < i;
            json["results"] = jarr;
            return json;
        }
    }

    internal static JsonObject HandleStateRpcBatch(JsonElement req)
    {
        var (settings, _) = Program.BuildSettingsFromReq(req);

        var store = new MemoryStore();
        var mptStore = new MemoryStore();
        var rootsByHeight = new List<UInt256?>();
        var (perBlockJson, _) = Program.PersistChainIntoStore(
            store,
            settings,
            req,
            includeMpt: true,
            includeTxResults: false,
            externalMptStore: mptStore,
            rootsByHeight: rootsByHeight);

        using var system = new NeoSystem(settings, new SingleMemoryStoreProvider(store));
        var rpcSettings = RpcServersSettings.Default;
        using var rpc = new RpcServer(system, rpcSettings);
        rpc.RegisterMethods(new StateRpcHandler(mptStore, rootsByHeight));

        return new JsonObject
        {
            ["per_block"] = perBlockJson,
            ["responses"] = RpcOps.ExecuteRpcCalls(rpc, req, rootsByHeight),
        };
    }
}
