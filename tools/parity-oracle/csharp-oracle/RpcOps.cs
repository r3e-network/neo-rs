using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.AspNetCore.Http;
using Neo;
using Neo.Persistence;
using Neo.Persistence.Providers;
using Neo.Plugins.RpcServer;
using NeoJArray = Neo.Json.JArray;
using NeoJObject = Neo.Json.JObject;
using NeoJToken = Neo.Json.JToken;

namespace CSharpParityOracle;

internal sealed class SingleMemoryStoreProvider(MemoryStore store) : IStoreProvider
{
    public string Name => nameof(MemoryStore);
    public IStore GetStore(string? path) => store;
}

internal static class RpcOps
{
    internal static JsonObject HandleRpcBatch(JsonElement req)
    {
        var (settings, _) = Program.BuildSettingsFromReq(req);

        var store = new MemoryStore();
        var (perBlockJson, _) = Program.PersistChainIntoStore(store, settings, req, includeMpt: false, includeTxResults: false);

        using var system = new NeoSystem(settings, new SingleMemoryStoreProvider(store));
        bool allowDiagnostic = req.TryGetProperty("allow_diagnostic", out var adEl) && adEl.GetBoolean();
        var rpcSettings = RpcServersSettings.Default with
        {
            SessionEnabled = true,
            AllowDiagnostic = allowDiagnostic,
            MaxGasInvoke = 20_000_000_000L,
        };
        using var rpc = new RpcServer(system, rpcSettings);
        var responses = ExecuteRpcCalls(rpc, req);

        return new JsonObject
        {
            ["per_block"] = perBlockJson,
            ["responses"] = responses,
        };
    }

    internal static JsonArray ExecuteRpcCalls(RpcServer rpc, JsonElement req, List<UInt256?>? rootsByHeight = null)
    {
        var responses = new JsonArray();
        if (req.TryGetProperty("calls", out var callsEl) && callsEl.ValueKind == JsonValueKind.Array)
        {
            int id = 1;
            var rawResponses = new List<JsonObject>();
            foreach (var call in callsEl.EnumerateArray())
            {
                var method = call.GetProperty("method").GetString() ?? "";
                var paramsArray = new JsonArray();
                if (call.TryGetProperty("params", out var pEl) && pEl.ValueKind == JsonValueKind.Array)
                {
                    foreach (var p in pEl.EnumerateArray())
                    {
                        if (p.ValueKind == JsonValueKind.String)
                        {
                            var s = p.GetString() ?? "";
                            var replaced = ResolvePlaceholder(s, rawResponses, rootsByHeight);
                            paramsArray.Add(JsonValue.Create(replaced));
                        }
                        else
                        {
                            paramsArray.Add(JsonNode.Parse(p.GetRawText()));
                        }
                    }
                }
                var paramsNode = NeoJToken.Parse(paramsArray.ToJsonString(), 64);
                var rpcReq = new NeoJObject
                {
                    ["jsonrpc"] = "2.0",
                    ["id"] = id++,
                    ["method"] = method,
                    ["params"] = paramsNode,
                };
                var httpCtx = new DefaultHttpContext();
                var rpcResp = rpc.ProcessRequestAsync(httpCtx, rpcReq).GetAwaiter().GetResult();
                var parsed = rpcResp is null
                    ? new JsonObject()
                    : JsonNode.Parse(rpcResp.ToString())!.AsObject();
                rawResponses.Add(parsed);
                responses.Add(parsed.DeepClone());
            }
        }
        return responses;
    }

    private static string ResolvePlaceholder(string value, List<JsonObject> responses, List<UInt256?>? rootsByHeight)
    {
        if (value.StartsWith("$ROOT:", StringComparison.Ordinal)
            && int.TryParse(value.AsSpan(6), out int rIdx)
            && rootsByHeight is not null
            && rIdx >= 0 && rIdx < rootsByHeight.Count
            && rootsByHeight[rIdx] is not null)
        {
            return rootsByHeight[rIdx]!.ToString();
        }
        if (value.StartsWith("$SESSION:", StringComparison.Ordinal)
            && int.TryParse(value.AsSpan(9), out int sIdx)
            && sIdx >= 0 && sIdx < responses.Count)
        {
            return responses[sIdx]["result"]?["session"]?.GetValue<string>() ?? "";
        }
        if (value.StartsWith("$ITER:", StringComparison.Ordinal)
            && int.TryParse(value.AsSpan(6), out int iIdx)
            && iIdx >= 0 && iIdx < responses.Count)
        {
            return responses[iIdx]["result"]?["stack"]?[0]?["id"]?.GetValue<string>() ?? "";
        }
        return value;
    }
}
