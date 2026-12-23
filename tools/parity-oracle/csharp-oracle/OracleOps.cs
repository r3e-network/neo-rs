using System.Net;
using System.Net.Http.Headers;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using Neo.Extensions;
using Neo.Json;
using Neo.Network.P2P.Payloads;
using Neo.Plugins.OracleService;
using Neo.Plugins.OracleService.Protocols;
using Serilog;

namespace Neo.Plugins.OracleService
{
    // Minimal shim so OracleHttpsProtocol.cs compiles directly from neo-node v3.11.3
    // without pulling Neo.FileStorage.API gRPC dependencies from OracleNeoFSProtocol.cs.
    // `Filter` matches OracleService.cs:593-600 line-for-line.
    public sealed class OracleService
    {
        internal static ILogger? PluginLogger => null;

        public static byte[] Filter(string input, string? filterArgs)
        {
            if (string.IsNullOrEmpty(filterArgs))
                return input.ToStrictUtf8Bytes();

            JToken? beforeObject = JToken.Parse(input);
            if (beforeObject is null)
                throw new FormatException("Cannot apply JSONPath filter to null JSON root.");
            JArray afterObjects = beforeObject.JsonPath(filterArgs);
            return afterObjects.ToByteArray(false);
        }
    }
}

namespace CSharpParityOracle
{
    internal static class OracleOps
    {
        internal static JsonObject HandleOracleFilter(JsonElement req)
        {
            var input = req.GetProperty("input").GetString() ?? "";
            string? filter = null;
            if (req.TryGetProperty("filter", out var fEl) && fEl.ValueKind == JsonValueKind.String)
                filter = fEl.GetString();

            try
            {
                var bytes = Neo.Plugins.OracleService.OracleService.Filter(input, filter);
                if (bytes.Length > OracleResponse.MaxResultSize)
                {
                    return new JsonObject
                    {
                        ["code"] = nameof(OracleResponseCode.ResponseTooLarge),
                        ["result_hex"] = "",
                    };
                }
                return new JsonObject
                {
                    ["code"] = nameof(OracleResponseCode.Success),
                    ["result_hex"] = Convert.ToHexStringLower(bytes),
                };
            }
            catch (Exception ex)
            {
                return new JsonObject
                {
                    ["code"] = nameof(OracleResponseCode.Error),
                    ["result_hex"] = "",
                    ["error"] = $"{ex.GetType().Name}: {ex.Message}",
                };
            }
        }

        internal static JsonObject HandleOraclePolicy(JsonElement req)
        {
            var kind = req.GetProperty("kind").GetString() ?? "";
            switch (kind)
            {
                case "scheme":
                {
                    var url = req.GetProperty("url").GetString() ?? "";
                    if (!Uri.TryCreate(url, UriKind.Absolute, out var uri))
                        return new JsonObject { ["code"] = nameof(OracleResponseCode.Error) };
                    // OracleService.cs registers only "https" and "neofs".
                    bool ok = uri.Scheme == "https" || uri.Scheme == "neofs";
                    return new JsonObject
                    {
                        ["code"] = ok ? "Supported" : nameof(OracleResponseCode.ProtocolNotSupported),
                    };
                }
                case "redirect":
                {
                    var current = new Uri(req.GetProperty("current").GetString() ?? "");
                    var location = new Uri(req.GetProperty("location").GetString() ?? "", UriKind.RelativeOrAbsolute);
                    bool ok = OracleHttpsProtocol.TryResolveHttpsRedirect(current, location, out var next);
                    return new JsonObject
                    {
                        ["allowed"] = ok,
                        ["code"] = ok ? "Allowed" : nameof(OracleResponseCode.ProtocolNotSupported),
                        ["next"] = ok ? next.AbsoluteUri : null,
                    };
                }
                case "content_type":
                {
                    var headerVal = req.GetProperty("header").GetString() ?? "";
                    var allowed = new List<string>();
                    if (req.TryGetProperty("allowed", out var aEl) && aEl.ValueKind == JsonValueKind.Array)
                    {
                        foreach (var item in aEl.EnumerateArray())
                            allowed.Add(item.GetString() ?? "");
                    }
                    else
                    {
                        allowed.Add("application/json");
                    }

                    using var content = new ByteArrayContent(Array.Empty<byte>());
                    content.Headers.ContentType = null;
                    if (!string.IsNullOrEmpty(headerVal))
                    {
                        if (!MediaTypeHeaderValue.TryParse(headerVal, out var parsed))
                        {
                            return new JsonObject
                            {
                                ["code"] = nameof(OracleResponseCode.ContentTypeNotSupported),
                            };
                        }
                        content.Headers.ContentType = parsed;
                    }

                    if (!OracleHttpsProtocol.IsSupportedContentType(content.Headers, allowed))
                    {
                        return new JsonObject
                        {
                            ["code"] = nameof(OracleResponseCode.ContentTypeNotSupported),
                        };
                    }
                    try
                    {
                        var enc = OracleHttpsProtocol.GetEncoding(content.Headers);
                        return new JsonObject
                        {
                            ["code"] = enc.Equals(Encoding.UTF8)
                                ? nameof(OracleResponseCode.Success)
                                : nameof(OracleResponseCode.Error),
                        };
                    }
                    catch
                    {
                        return new JsonObject
                        {
                            ["code"] = nameof(OracleResponseCode.Error),
                        };
                    }
                }
                case "is_internal_ip":
                {
                    var ipText = req.GetProperty("ip").GetString() ?? "";
                    var ip = IPAddress.Parse(ipText);
                    return new JsonObject
                    {
                        ["is_internal"] = ip.IsInternal(),
                    };
                }
                default:
                    return new JsonObject { ["harness_error"] = $"unknown oracle_policy kind: {kind}" };
            }
        }
    }
}
