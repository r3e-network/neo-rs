using Neo;
using Neo.Plugins.DBFTPlugin.Types;
using Serilog;
using Serilog.Core;
using Serilog.Events;

// Install before NeoSystem loads the plugin. Neo caches each source's logger
// for the life of the process, which hosts just one disposable network.
internal sealed class ConsensusLog : IDisposable
{
    private sealed class Sink(Action<LogEvent> record) : ILogEventSink
    {
        public void Emit(LogEvent entry) => record(entry);
    }

    private readonly Neo.LoggerFactory? previous = Logs.LoggerFactory;
    private readonly Logger logger;
    private readonly List<(DateTime Time, string Summary, int Count)> recent = [];

    public ConsensusLog(Rejoin? rejoin)
    {
        var fallback = Logs.RuntimeLogger;
        logger = new LoggerConfiguration().WriteTo.Sink(new Sink(entry =>
        {
            Record(entry);
            rejoin?.ObservePlugin(entry);
        })).CreateLogger();
        Logs.LoggerFactory = source => source == "Plugin_DBFTPlugin"
            ? logger : previous?.Invoke(source) ?? fallback;
    }

    public void Dispose()
    {
        Logs.LoggerFactory = previous;
        logger.Dispose();
    }

    private void Record(LogEvent entry)
    {
        // Never render an event. Some plugin templates include the full transaction.
        string Number(string key, string label) =>
            entry.Properties.GetValueOrDefault(key) is ScalarValue { Value: byte or int or uint } n
                ? $"{label}{n.Value}" : "";
        var stage = entry.MessageTemplate.Text.Split(':', 2)[0] switch
        {
            "Initialize" => entry.Properties.GetValueOrDefault("Role") switch
            {
                ScalarValue { Value: "WatchOnly" } => "watch",
                ScalarValue { Value: "Primary" } => "primary",
                ScalarValue { Value: "Backup" } => "backup",
                _ => "init"
            },
            "Sending RecoveryRequest" => "askRecovery",
            "OnRecoveryMessageReceived" => "rxRecovery",
            "Recovery finished" => "reverified" + Number("ValidChangeViews", " changes=") + Number("TotalChangeViews", "/")
                + Number("ValidPrepReq", " req=") + Number("TotalPrepReq", "/")
                + Number("ValidPrepResponses", " votes=") + Number("TotalPrepResponses", "/")
                + Number("ValidCommits", " commits=") + Number("TotalCommits", "/"),
            "Sending PrepareRequest" => "txProposal",
            "OnPrepareRequestReceived" => "rxProposal" + Number("TransactionHashesLength", " tx="),
            "Sending PrepareResponse height={Index} view={ViewNumber}" => "txPrepare",
            "OnPrepareResponseReceived" => "rxPrepare",
            "Sending ChangeView" => "txChange",
            "OnChangeViewReceived" => "rxChange",
            "Sending Commit" => "txCommit",
            "OnCommitReceived" => "rxCommit",
            "Sending RecoveryMessage to resend Commit" => "retryCommit",
            "Sending Block" => "txBlock",
            "Persisted Block" => "persisted",
            "ConsensusService stopped" => "stopped",
            _ => null
        };
        if (stage == null) return;
        var summary = stage + Number("BlockIndex", " h") + Number("Index", " h")
            + Number("ViewNumber", " v") + Number("NewViewNumber", "->") + Number("ValidatorIndex", " i")
            + Number("CountCommitted", " commits=") + Number("CountFailed", " failed=");
        if (entry.Properties.GetValueOrDefault("Reason") is ScalarValue { Value: ChangeViewReason reason })
            summary += $" reason={reason}";

        // A long series of Commit retries must not evict the event that led to it.
        lock (recent)
        {
            if (recent.Count > 0 && recent[^1].Summary == summary)
                recent[^1] = (recent[^1].Time, summary, recent[^1].Count + 1);
            else
            {
                if (recent.Count == 12) recent.RemoveAt(0);
                recent.Add((entry.Timestamp.UtcDateTime, summary, 1));
            }
        }
    }

    public string Describe()
    {
        lock (recent)
            return recent.Count == 0 ? "C# dBFT: no events" : "C# dBFT UTC " + string.Join(" | ",
                recent.Select(e => $"{e.Time:HH:mm:ss.fff} {e.Summary}" + (e.Count > 1 ? $" x{e.Count}" : "")));
    }
}
