using System.IO;
using System.Text.Json;
using System.Text.Json.Serialization;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

/// <summary>
/// Bounded durable metadata, independent of Apple's backend. No dispatch, removal, credentials,
/// entitlement or completion API exists here. Unknown running attempts can never be retried.
/// </summary>
public sealed class DownloadIntentStore
{
    public const int CurrentVersion = 1;
    public const int MaximumJobs = 1024;
    public const int MaximumJournalBytes = 4 * 1024 * 1024;
    private readonly string _path;
    private static readonly JsonSerializerOptions Options = CreateOptions();

    public DownloadIntentStore(string? journalPath = null)
    {
        _path = Path.GetFullPath(journalPath ?? Path.Combine(AppDataPaths.RootDirectory, "download-intents.json"));
        if (!string.Equals(Path.GetExtension(_path), ".json", StringComparison.OrdinalIgnoreCase))
            throw new ArgumentException("A .json download intent journal is required.", nameof(journalPath));
    }

    public string JournalPath => _path;

    public DownloadPlanningSnapshot Read() => Transaction(snapshot => snapshot);

    /// <summary>Persists an intention, never an authorization to execute it.</summary>
    public DownloadPlanningIntent Enqueue(DownloadPlanningIdentity identity, DownloadPlanningQuality target,
        DownloadPlanningQuality? previousQuality = null, bool requireUnmeteredWifi = false,
        DateTimeOffset? now = null)
    {
        if (identity?.IsValid != true || target?.IsValid != true ||
            previousQuality is not null && !target.Improves(previousQuality))
            throw new ArgumentException("Invalid download intent binding or quality.");
        DownloadPlanningIntent? result = null;
        Transaction(snapshot =>
        {
            var same = snapshot.Jobs.Where(j => j.Identity == identity).ToArray();
            var existing = same.FirstOrDefault(j => j.TargetQuality == target && j.PreviousQuality == previousQuality);
            if (existing is not null)
            {
                if (existing.RequireUnmeteredWifi != requireUnmeteredWifi)
                    throw new InvalidOperationException("A conflicting network policy already exists for this intent.");
                result = existing;
                return snapshot;
            }
            if (same.Any(j => j.State != DownloadPlanningIntentState.Cancelled))
                throw new InvalidOperationException("A different intent already exists for this account and recording.");
            if (snapshot.Jobs.Count >= MaximumJobs) throw new InvalidOperationException("The download intent queue is full.");
            var time = now ?? DateTimeOffset.UtcNow;
            ValidateTime(time, snapshot);
            result = new(Guid.NewGuid(), identity, target, previousQuality, requireUnmeteredWifi,
                DownloadPlanningIntentState.Pending, time, time);
            return Changed(snapshot, snapshot.Jobs.Append(result!).ToArray());
        });
        return result!;
    }

    public DownloadPlanningIntent Pause(Guid id, DateTimeOffset? now = null) => SetState(id, DownloadPlanningIntentState.Paused, now);
    public DownloadPlanningIntent Resume(Guid id, DateTimeOffset? now = null) => SetState(id, DownloadPlanningIntentState.Pending, now);
    public DownloadPlanningIntent Cancel(Guid id, DateTimeOffset? now = null) => SetState(id, DownloadPlanningIntentState.Cancelled, now);
    /// <summary>Reopens a cancelled local intention. Never rearms an uncertain/running backend attempt.</summary>
    public DownloadPlanningIntent Retry(Guid id, DateTimeOffset? now = null) => SetState(id, DownloadPlanningIntentState.Pending, now, retry: true);

    private DownloadPlanningIntent SetState(Guid id, DownloadPlanningIntentState state, DateTimeOffset? now, bool retry = false)
    {
        DownloadPlanningIntent? result = null;
        Transaction(snapshot =>
        {
            var job = snapshot.Jobs.SingleOrDefault(j => j.Id == id) ?? throw new KeyNotFoundException("Download intent not found.");
            if (job.State is DownloadPlanningIntentState.InFlight or DownloadPlanningIntentState.Uncertain)
                throw new InvalidOperationException("A running or uncertain attempt requires backend reconciliation; local commands cannot change it.");
            if (job.State == state) { result = job; return snapshot; }
            var allowed = state switch
            {
                DownloadPlanningIntentState.Paused => job.State == DownloadPlanningIntentState.Pending,
                DownloadPlanningIntentState.Pending => retry
                    ? job.State == DownloadPlanningIntentState.Cancelled
                    : job.State == DownloadPlanningIntentState.Paused,
                DownloadPlanningIntentState.Cancelled => job.State is DownloadPlanningIntentState.Pending or DownloadPlanningIntentState.Paused,
                _ => false,
            };
            if (!allowed) throw new InvalidOperationException("This local intent transition is unavailable.");
            if (state == DownloadPlanningIntentState.Pending && snapshot.Jobs.Any(j => j.Id != id && j.Identity == job.Identity && j.State != DownloadPlanningIntentState.Cancelled))
                throw new InvalidOperationException("Another intent already exists for this account and recording.");
            var time = now ?? DateTimeOffset.UtcNow;
            ValidateTime(time, snapshot);
            result = job with { State = state, UpdatedAt = time };
            return Changed(snapshot, snapshot.Jobs.Select(j => j.Id == id ? result! : j).ToArray());
        });
        return result!;
    }

    private DownloadPlanningSnapshot Transaction(Func<DownloadPlanningSnapshot, DownloadPlanningSnapshot> operation)
    {
        var directory = Path.GetDirectoryName(_path)!;
        RejectReparseAncestors(directory);
        Directory.CreateDirectory(directory);
        RejectReparse(_path);
        var lockPath = _path + ".lock";
        RejectReparse(lockPath);
        // A stable separate file is locked, so replacing the journal cannot replace the lock.
        // FileShare.None also releases automatically when a writer process crashes.
        using var writer = new FileStream(lockPath, FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None);
        RejectReparse(_path);
        var snapshot = Load();
        if (snapshot.Jobs.Any(j => j.State == DownloadPlanningIntentState.InFlight))
        {
            snapshot = Changed(snapshot, snapshot.Jobs.Select(j => j.State == DownloadPlanningIntentState.InFlight
                ? j with { State = DownloadPlanningIntentState.Uncertain } : j).ToArray());
            Save(snapshot); // Persist uncertainty even if the requested subsequent operation is rejected.
        }
        var next = operation(snapshot);
        Validate(next);
        if (!ReferenceEquals(next, snapshot)) Save(next);
        return Freeze(next);
    }

    private DownloadPlanningSnapshot Load()
    {
        if (!File.Exists(_path)) return new(CurrentVersion, 0, Array.Empty<DownloadPlanningIntent>());
        try
        {
            using var file = new FileStream(_path, FileMode.Open, FileAccess.Read, FileShare.Read);
            if (file.Length > MaximumJournalBytes) throw InvalidJournal();
            var bytes = new byte[checked((int)file.Length)];
            file.ReadExactly(bytes);
            if (file.ReadByte() != -1) throw InvalidJournal();
            using var document = JsonDocument.Parse(bytes, new() { MaxDepth = 24 });
            UniqueFields(document.RootElement);
            var snapshot = JsonSerializer.Deserialize<DownloadPlanningSnapshot>(bytes, Options) ?? throw InvalidJournal();
            Validate(snapshot);
            return Freeze(snapshot);
        }
        catch (Exception ex) when (ex is JsonException or InvalidDataException or OverflowException or EndOfStreamException or ArgumentException)
        {
            // Do not echo persisted account labels, identifiers, paths or unknown JSON fields.
            throw InvalidJournal();
        }
    }

    private void Save(DownloadPlanningSnapshot snapshot)
    {
        Validate(snapshot);
        var bytes = JsonSerializer.SerializeToUtf8Bytes(snapshot, Options);
        if (bytes.Length > MaximumJournalBytes) throw InvalidJournal();
        var temporary = _path + "." + Guid.NewGuid().ToString("N") + ".pending";
        try
        {
            using (var file = new FileStream(temporary, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                file.Write(bytes);
                file.Flush(flushToDisk: true);
            }
            RejectReparse(_path);
            if (File.Exists(_path)) File.Replace(temporary, _path, null);
            else File.Move(temporary, _path);
        }
        finally
        {
            if (File.Exists(temporary)) File.Delete(temporary);
        }
    }

    private static DownloadPlanningSnapshot Changed(DownloadPlanningSnapshot previous, DownloadPlanningIntent[] jobs) =>
        new(CurrentVersion, checked(previous.Revision + 1), Array.AsReadOnly(jobs));

    private static DownloadPlanningSnapshot Freeze(DownloadPlanningSnapshot snapshot) =>
        snapshot with { Jobs = Array.AsReadOnly(snapshot.Jobs.ToArray()) };

    private static void ValidateTime(DateTimeOffset time, DownloadPlanningSnapshot snapshot)
    {
        if (time <= DateTimeOffset.UnixEpoch || snapshot.Jobs.Any(j => j.UpdatedAt > time))
            throw new InvalidOperationException("The download intent clock moved backwards or is invalid.");
    }

    private static void Validate(DownloadPlanningSnapshot snapshot)
    {
        if (snapshot.Version != CurrentVersion || snapshot.Revision < 0 || snapshot.Jobs is null || snapshot.Jobs.Count > MaximumJobs)
            throw InvalidJournal();
        var ids = new HashSet<Guid>();
        var activeBindings = new HashSet<DownloadPlanningIdentity>();
        foreach (var job in snapshot.Jobs)
        {
            if (job is null || job.Id == Guid.Empty || !ids.Add(job.Id) || job.Identity?.IsValid != true ||
                job.TargetQuality?.IsValid != true || !Enum.IsDefined(job.State) ||
                job.PreviousQuality is not null && !job.TargetQuality.Improves(job.PreviousQuality) ||
                job.CreatedAt <= DateTimeOffset.UnixEpoch || job.UpdatedAt < job.CreatedAt ||
                (job.State is DownloadPlanningIntentState.InFlight or DownloadPlanningIntentState.Uncertain
                    ? job.AttemptId is null || job.AttemptId == Guid.Empty : job.AttemptId is not null) ||
                job.State != DownloadPlanningIntentState.Cancelled && !activeBindings.Add(job.Identity))
                throw InvalidJournal();
        }
    }

    private static void UniqueFields(JsonElement element)
    {
        if (element.ValueKind == JsonValueKind.Object)
        {
            var fields = new HashSet<string>(StringComparer.Ordinal);
            foreach (var property in element.EnumerateObject())
            {
                if (!fields.Add(property.Name)) throw InvalidJournal();
                UniqueFields(property.Value);
            }
        }
        else if (element.ValueKind == JsonValueKind.Array)
            foreach (var item in element.EnumerateArray()) UniqueFields(item);
    }

    private static void RejectReparseAncestors(string directory)
    {
        for (var current = new DirectoryInfo(directory); current is not null; current = current.Parent)
            if (current.Exists && (current.Attributes & FileAttributes.ReparsePoint) != 0)
                throw new IOException("Download intent directories cannot use reparse points.");
    }

    private static void RejectReparse(string path)
    {
        try
        {
            // Query attributes directly: File.Exists may hide a dangling link.
            if ((File.GetAttributes(path) & (FileAttributes.ReparsePoint | FileAttributes.Directory)) != 0)
                throw new IOException("Download intent files must be regular files.");
        }
        catch (FileNotFoundException) { }
        catch (DirectoryNotFoundException) { }
    }

    private static InvalidDataException InvalidJournal() => new("Invalid download intent journal; existing data was preserved.");

    private static JsonSerializerOptions CreateOptions()
    {
        var options = new JsonSerializerOptions
        {
            PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
            UnmappedMemberHandling = JsonUnmappedMemberHandling.Disallow,
            MaxDepth = 24,
        };
        options.Converters.Add(new JsonStringEnumConverter(allowIntegerValues: false));
        return options;
    }
}
