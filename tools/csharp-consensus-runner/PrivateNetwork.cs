// One disposable network per process. Only the Rust --init-only command
// creates accounts. No user data directory or wallet is accepted here.
using System.Diagnostics;
using System.Net;
using System.Net.Http.Json;
using System.Net.Sockets;
using System.Text.Json;
using Neo;
using Neo.Cryptography.ECC;
using Neo.Wallets.NEP6;

internal sealed class PrivateNetwork(string binary, int seats, CancellationToken timeout) : IAsyncDisposable
{
    private readonly DirectoryInfo root = Directory.CreateTempSubdirectory("neo-mixed-");
    private readonly Dictionary<int, Process> members = [];
    private readonly HttpClient http = new(new HttpClientHandler { UseProxy = false, AllowAutoRedirect = false });
    private string Member(int slot) => Path.Combine(root.FullName, "chain", $"node-{slot}");

    public int BasePort { get; private set; }
    public int RustCount => seats - (seats - 1) / 3 - 1;
    public int[] RustSlots { get; private set; } = [];
    public int CSharpSlot { get; private set; }
    public int SpareSlot { get; private set; }

    private int FreePorts()
    {
        for (var attempt = 0; attempt < 64; attempt++)
        {
            var port = Random.Shared.Next(30000, 46000);
            var reserved = new List<TcpListener>();
            try
            {
                foreach (var group in new[] { 0, 10, 20 })
                    for (var slot = 1; slot <= seats; slot++)
                    {
                        var listener = new TcpListener(IPAddress.Loopback, port + group + slot);
                        reserved.Add(listener);
                        listener.Start();
                    }
                return port;
            }
            catch (SocketException) { }
            finally { foreach (var listener in reserved) listener.Stop(); }
        }
        throw new IOException("No free devnet port range on loopback");
    }

    private Process Start(string cwd, params string[] args)
    {
        var info = new ProcessStartInfo(binary) {
            WorkingDirectory = cwd, RedirectStandardInput = true,
            CreateNoWindow = true, UseShellExecute = false
        };
        foreach (var arg in args) info.ArgumentList.Add(arg);
        foreach (var key in info.Environment.Keys.ToArray())
            if (key.StartsWith("NEO", StringComparison.OrdinalIgnoreCase) ||
                key is "NOTIFY_SOCKET" or "CREDENTIALS_DIRECTORY" or "WATCHDOG_USEC" or "WATCHDOG_PID")
                info.Environment.Remove(key);
        info.Environment["RAYON_NUM_THREADS"] = "2";
        info.Environment["TOKIO_WORKER_THREADS"] = "2";
        info.Environment["RUST_LOG"] = "error";
        return Process.Start(info) ?? throw new IOException("Cannot start neo-node");
    }

    public async Task<ProtocolSettings> Initialize(bool rejoin)
    {
        BasePort = FreePorts();
        using var init = Start(root.FullName, "devnet", "--nodes", seats.ToString(), "--directory", ".",
            "--base-port", BasePort.ToString(), "--block-time-ms", rejoin ? "4000" : "2500", "--init-only");
        try { await init.WaitForExitAsync(timeout); }
        finally
        {
            if (!init.HasExited)
            {
                init.Kill();
                await init.WaitForExitAsync();
            }
        }
        if (init.ExitCode != 0) throw new IOException("Cannot initialize private network");
        using var file = JsonDocument.Parse(File.ReadAllBytes(Path.Combine(root.FullName, "chain", "network.json")));
        var net = file.RootElement;
        var committee = net.GetProperty("validators").EnumerateArray()
            .Select(v => ECPoint.Parse(v.GetString()!, ECCurve.Secp256r1)).ToArray();
        var magic = net.GetProperty("magic").GetUInt32();
        if (magic is 0 or 0x334F_454E or 0x3554_334E || net.GetProperty("base_port").GetInt32() != BasePort ||
            committee.Length != seats || committee.Distinct().Count() != seats)
            throw new InvalidDataException("Unexpected private committee");
        RustSlots = Enumerable.Range(1, RustCount).ToArray();
        CSharpSlot = seats;
        if (rejoin)
        {
            // H1 primaries in views 0, 1, 2 have indices 1, 0, N-1. Slot
            // numbers name generated wallets, not their sorted dBFT indices.
            var order = Enumerable.Range(1, seats).OrderBy(i => committee[i - 1]).ToArray();
            CSharpSlot = order[1];
            RustSlots = [order[0], .. order.Skip(2).Take(RustCount - 2), order[^1]];
            SpareSlot = order[RustCount];
        }
        return ProtocolSettings.Default with {
            Network = magic,
            MillisecondsPerBlock = net.GetProperty("block_time_ms").GetUInt32(),
            StandbyCommittee = committee,
            ValidatorsCount = seats,
            SeedList = RustSlots.Select(i => $"127.0.0.1:{BasePort + i}").ToArray()
        };
    }

    public NEP6Wallet Wallet(int slot, ProtocolSettings settings)
    {
        var folder = Member(slot);
        var password = File.ReadAllText(Path.Combine(folder, "wallet.password")).Trim();
        var wallet = new NEP6Wallet(Path.Combine(folder, "wallet.json"), password, settings);
        if (!wallet.ContainsSignable(settings.StandbyCommittee[slot - 1]))
            throw new InvalidDataException($"Unexpected test account at slot {slot}");
        return wallet;
    }

    private Process Validator(int slot) => Start(Member(slot), "--devnet-member", "--config", "node.toml",
        "--wallet-password-file", "wallet.password", "--no-fast-sync");

    public async Task StartRust(UInt256 genesis, params int[] slots)
    {
        foreach (var i in slots) members.Add(i, Validator(i));
        foreach (var i in slots)
        {
            await WaitForHeight(i, 0);
            if ((await Rpc(i, "getblockhash", 0)).GetString() != genesis.ToString())
                throw new InvalidDataException($"Genesis mismatch on node-{i}");
        }
    }

    public Task StopRust(int slot)
    {
        var process = members[slot];
        members.Remove(slot);
        return Stop(process);
    }

    public async Task RestartLast(uint height, UInt256 hash)
    {
        await WaitForHeight(RustCount, height);
        await StopRust(RustCount);
        members.Add(RustCount, Validator(RustCount));
        await WaitForHeight(RustCount, 0);
        if ((await Rpc(RustCount, "getblockhash", height)).GetString() != hash.ToString())
            throw new InvalidDataException($"Restart lost block {height}");
    }

    public async Task<JsonElement> Health(int slot)
    {
        if (members[slot].HasExited) throw new IOException($"node-{slot} exited before health sample");
        using var response = await http.GetAsync($"http://127.0.0.1:{BasePort + 20 + slot}/healthz", timeout);
        if (response.StatusCode != HttpStatusCode.ServiceUnavailable) response.EnsureSuccessStatusCode();
        return await response.Content.ReadFromJsonAsync<JsonElement>(timeout);
    }

    public async Task<JsonElement> Rpc(int slot, string method, params object[] values)
    {
        if (members[slot].HasExited) throw new IOException($"node-{slot} exited before {method}");
        var req = new { jsonrpc = "2.0", method, @params = values, id = 1 };
        // The validator RPC listener requires an explicit Content-Length.
        using var body = new StringContent(JsonSerializer.Serialize(req), System.Text.Encoding.UTF8, "application/json");
        using var response = await http.PostAsync($"http://127.0.0.1:{BasePort + 10 + slot}/", body, timeout);
        response.EnsureSuccessStatusCode();
        var json = await response.Content.ReadFromJsonAsync<JsonElement>(timeout);
        if (json.TryGetProperty("error", out var error))
            throw new InvalidDataException($"node-{slot} {method}: {error}");
        return json.GetProperty("result");
    }

    public async Task WaitForHeight(int slot, uint height)
    {
        while (true)
        {
            try { if ((await Rpc(slot, "getblockcount")).GetUInt32() > height) return; }
            catch (HttpRequestException e) when (height == 0 && e.StatusCode == null) { }
            await Task.Delay(250, timeout);
        }
    }

    private static async Task Stop(Process member)
    {
        using (member)
        {
            if (!member.HasExited) member.StandardInput.Close();
            using var grace = new CancellationTokenSource(TimeSpan.FromSeconds(130));
            try { await member.WaitForExitAsync(grace.Token); }
            catch (OperationCanceledException)
            {
                if (!member.HasExited) member.Kill();
                await member.WaitForExitAsync();
                throw new TimeoutException("Private validator did not shut down");
            }
            if (member.ExitCode != 0) throw new IOException($"Private validator exited with {member.ExitCode}");
        }
    }

    public async ValueTask DisposeAsync()
    {
        http.Dispose();
        try { await Task.WhenAll(members.Values.Select(Stop)); }
        finally { root.Delete(recursive: true); }
    }
}
