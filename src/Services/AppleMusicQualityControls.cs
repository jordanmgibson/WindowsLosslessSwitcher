using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Windows.Automation;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

/// <summary>Implementations must stop provider work on cancellation and have a bounded lifetime.</summary>
public interface IAppleMusicQualityWorker
{
    Task<AppleMusicQualitySnapshot> ExecuteAsync(AppleMusicQualityWorkerRequest request, CancellationToken cancellationToken);
}

/// <summary>
/// Explicit, previewed edits of Apple's two Playback selectors. Every write is journaled and both
/// selectors and Lossless audio are read back. A retained journal blocks another edit until restored.
/// </summary>
public sealed class AppleMusicQualityControls
{
    public const string WorkerFlag = "--quality-worker";
    private static readonly string[] Labels =
    ["High Quality (AAC 256 kbps)", "Lossless (ALAC up to 24-bit/48 kHz)", "Hi-Res Lossless (ALAC up to 24-bit/192 kHz)"];
    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        UnmappedMemberHandling = JsonUnmappedMemberHandling.Disallow,
        WriteIndented = true,
    };
    private readonly string _journalPath;
    private readonly IAppleMusicQualityWorker _worker;
    private readonly HashSet<AppleMusicQualityPreview> _previews = [];

    public AppleMusicQualityControls(string? journalPath = null, IAppleMusicQualityWorker? worker = null)
    {
        _journalPath = Path.GetFullPath(journalPath ?? Path.Combine(AppDataPaths.RootDirectory, "quality-restore.json"));
        _worker = worker ?? new IsolatedWorker();
    }

    public bool HasRecoveryJournal => File.Exists(_journalPath);
    public string JournalPath => _journalPath;
    public static string Label(AppleMusicQualityTier tier) => Enum.IsDefined(tier) ? Labels[(int)tier] :
        throw new ArgumentOutOfRangeException(nameof(tier));

    public Task<AppleMusicQualitySnapshot> InspectAsync(CancellationToken cancellationToken = default) =>
        LockedAsync(() => ReadAsync(cancellationToken), cancellationToken);

    public Task<AppleMusicQualityPreview> PreviewAsync(AppleMusicQualityTarget target, AppleMusicQualityTier tier,
        CancellationToken cancellationToken = default) => LockedAsync(async () =>
    {
        ValidateTarget(target);
        var label = Label(tier);
        var before = await ReadAsync(cancellationToken).ConfigureAwait(false);
        if (!before.LosslessEnabled)
            throw new InvalidOperationException("Enable Lossless audio in Apple Music before editing quality selectors.");
        var preview = new AppleMusicQualityPreview(before, WithTarget(before, target, label), target, tier);
        if (_previews.Count >= 128) _previews.Clear();
        _previews.Add(preview);
        return preview;
    }, cancellationToken);

    public Task<AppleMusicQualitySnapshot> ApplyAsync(AppleMusicQualityPreview preview,
        CancellationToken cancellationToken = default) => LockedAsync(async () =>
    {
        ArgumentNullException.ThrowIfNull(preview);
        if (!_previews.Remove(preview))
            throw new InvalidOperationException("Inspect and preview this change again before applying it.");
        if (HasRecoveryJournal)
            throw new InvalidOperationException("A quality recovery journal exists. Keep or restore it before another change.");
        var current = await ReadAsync(cancellationToken).ConfigureAwait(false);
        RequireSame(current, preview.Before, "Quality settings changed after preview. Preview the change again.");
        if (!preview.ChangesSettings) return current;
        var recovery = new Recovery(1, preview.Before, preview.Expected, preview.Target);
        PublishJournal(_journalPath, stream => JsonSerializer.Serialize(stream, recovery, JsonOptions));
        cancellationToken.ThrowIfCancellationRequested();
        var after = await ExecuteAsync(new(preview.Before, preview.Expected, preview.Target, _journalPath), cancellationToken).ConfigureAwait(false);
        RequireSame(after, preview.Expected, "Quality read-back differed from the preview. Recovery journal retained.");
        return after;
    }, cancellationToken);

    public Task<AppleMusicQualitySnapshot> RestoreAsync(CancellationToken cancellationToken = default) =>
        LockedAsync(async () =>
        {
            var recovery = ReadRecoveryJournal();
            var current = await ReadAsync(cancellationToken).ConfigureAwait(false);
            if (!current.SameSettings(recovery.Before) && !current.SameSettings(recovery.Expected))
                throw new InvalidOperationException("Quality settings changed outside this operation; journal retained for review.");
            if (!current.SameSettings(recovery.Before))
            {
                // Recover values, not the old PID. Pin this new write to the process just inspected.
                var restoreTo = WithTarget(current, recovery.Target, recovery.Target == AppleMusicQualityTarget.Streaming
                    ? recovery.Before.Streaming : recovery.Before.Download);
                current = await ExecuteAsync(new(current, restoreTo, recovery.Target, _journalPath), cancellationToken).ConfigureAwait(false);
                RequireSame(current, restoreTo, "Restored quality read-back did not match; journal retained.");
            }
            cancellationToken.ThrowIfCancellationRequested();
            File.Delete(_journalPath);
            return current;
        }, cancellationToken);

    /// <summary>Accept a verified change without touching Apple's UI, allowing a second independent edit.</summary>
    public Task<AppleMusicQualitySnapshot> KeepChangesAsync(CancellationToken cancellationToken = default) =>
        LockedAsync(async () =>
        {
            var recovery = ReadRecoveryJournal();
            var current = await ReadAsync(cancellationToken).ConfigureAwait(false);
            if (!current.SameSettings(recovery.Expected))
                throw new InvalidOperationException("Quality settings no longer match the verified change; journal retained for review.");
            cancellationToken.ThrowIfCancellationRequested();
            File.Delete(_journalPath);
            return current;
        }, cancellationToken);

    // Publish only complete journals. Never replace an existing recovery record. A crash before
    // the same-directory rename may leave an unused .tmp file but cannot block the next Apply.
    internal static void PublishJournal(string path, Action<Stream> serialize)
    {
        var temp = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
        var file = new FileStream(temp, FileMode.CreateNew, FileAccess.Write, FileShare.None);
        try
        {
            using (file)
            {
                serialize(file);
                file.Flush(flushToDisk: true);
            }
            File.Move(temp, path, overwrite: false);
        }
        finally
        {
            // Failure to remove an unpublished temp file must not hide the original IO error.
            try { File.Delete(temp); } catch (IOException) { } catch (UnauthorizedAccessException) { }
        }
    }

    private Recovery ReadRecoveryJournal()
    {
        if (!HasRecoveryJournal) throw new InvalidOperationException("There is no quality recovery journal.");
        try
        {
            if (new FileInfo(_journalPath).Length > 16384) throw new JsonException("Oversized journal.");
            using var file = File.OpenRead(_journalPath);
            var recovery = JsonSerializer.Deserialize<Recovery>(file, JsonOptions) ?? throw new JsonException("Empty journal.");
            ValidateRecovery(recovery);
            return recovery;
        }
        catch (Exception ex) when (ex is JsonException or ArgumentException or InvalidOperationException)
        {
            throw new InvalidOperationException("Invalid quality recovery journal; retained for review.", ex);
        }
    }

    private async Task<T> LockedAsync<T>(Func<Task<T>> action, CancellationToken cancellationToken)
    {
        // File sharing exclusion spans async continuations and is released by the OS on a crash.
        // All app instances using the same journal serialize preview, write, read-back and cleanup.
        cancellationToken.ThrowIfCancellationRequested();
        Directory.CreateDirectory(Path.GetDirectoryName(_journalPath)!);
        FileStream lease;
        try { lease = new FileStream(_journalPath + ".lock", FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None); }
        catch (IOException ex) { throw new InvalidOperationException("Another quality operation is running. Wait for it to finish.", ex); }
        using (lease) return await action().ConfigureAwait(false);
    }

    private Task<AppleMusicQualitySnapshot> ReadAsync(CancellationToken cancellationToken) => ExecuteAsync(new(), cancellationToken);
    private async Task<AppleMusicQualitySnapshot> ExecuteAsync(AppleMusicQualityWorkerRequest request, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        var snapshot = await _worker.ExecuteAsync(request, cancellationToken).ConfigureAwait(false);
        cancellationToken.ThrowIfCancellationRequested();
        ValidateSnapshot(snapshot);
        return snapshot;
    }
    private static void ValidateTarget(AppleMusicQualityTarget target)
    { if (!Enum.IsDefined(target)) throw new ArgumentOutOfRangeException(nameof(target)); }
    private static void ValidateSnapshot(AppleMusicQualitySnapshot snapshot)
    {
        if (snapshot is null || snapshot.ProcessId <= 0 || snapshot.ProcessStartedUtcTicks <= 0 ||
            !Labels.Contains(snapshot.Streaming) || !Labels.Contains(snapshot.Download))
            throw new InvalidOperationException("Unrecognized Apple Music quality snapshot.");
    }
    private static void ValidateRecovery(Recovery recovery)
    {
        if (recovery.Version != 1) throw new InvalidOperationException("Unknown journal version.");
        ValidateTarget(recovery.Target);
        ValidateSnapshot(recovery.Before);
        ValidateSnapshot(recovery.Expected);
        if (!recovery.Before.LosslessEnabled || !recovery.Expected.LosslessEnabled ||
            !WithTarget(recovery.Before, recovery.Target,
                recovery.Target == AppleMusicQualityTarget.Streaming ? recovery.Expected.Streaming : recovery.Expected.Download)
                .SameQualityState(recovery.Expected) || recovery.Before.SameQualityState(recovery.Expected))
            throw new InvalidOperationException("Journal does not describe one isolated selector change.");
    }
    private static AppleMusicQualitySnapshot WithTarget(AppleMusicQualitySnapshot before, AppleMusicQualityTarget target, string label) =>
        target == AppleMusicQualityTarget.Streaming ? before with { Streaming = label } : before with { Download = label };
    private static void RequireSame(AppleMusicQualitySnapshot actual, AppleMusicQualitySnapshot expected, string error)
    { if (!actual.SameQualityState(expected)) throw new InvalidOperationException(error); }
    private sealed record Recovery([property: JsonRequired] int Version,
        [property: JsonRequired] AppleMusicQualitySnapshot Before,
        [property: JsonRequired] AppleMusicQualitySnapshot Expected,
        [property: JsonRequired] AppleMusicQualityTarget Target);

    internal static bool IsTrustedAppleMusicPath(string path, string programFiles)
    {
        try
        {
            if (!Path.IsPathFullyQualified(path) || !Path.IsPathFullyQualified(programFiles) ||
                !string.Equals(Path.GetFileName(path), "AppleMusic.exe", StringComparison.OrdinalIgnoreCase)) return false;
            var canonical = Path.GetFullPath(path);
            var package = Path.GetDirectoryName(canonical);
            var packageName = Path.GetFileName(package);
            return packageName is not null && packageName.StartsWith("AppleInc.AppleMusicWin_", StringComparison.Ordinal) &&
                packageName.EndsWith("__nzyj5cx40ttqa", StringComparison.Ordinal) &&
                string.Equals(Path.GetDirectoryName(package), Path.Combine(Path.GetFullPath(programFiles), "WindowsApps"), StringComparison.OrdinalIgnoreCase);
        }
        catch (Exception ex) when (ex is ArgumentException or NotSupportedException or PathTooLongException) { return false; }
    }

    internal static IAppleMusicQualityWorker CreateIsolatedWorkerForTests(string executable, string[] arguments, TimeSpan timeout) =>
        new IsolatedWorker(executable, arguments, timeout);

    /// <summary>Call before constructing App or running the updater. Internal worker invocations never start UI.</summary>
    public static bool TryRunWorker(string[] args)
    {
        if (args.Length == 0 || args[0] != WorkerFlag) return false;
        // Program.Main is STA for WPF. UIA lives on a separate MTA in this disposable child.
        var worker = new Thread(() => RunWorker(args));
        worker.SetApartmentState(ApartmentState.MTA);
        worker.Start();
        worker.Join(); // Only the child waits here; its supervisor always enforces the deadline.
        return true;
    }

    private static void RunWorker(string[] args)
    {
        try
        {
            if (args.Length != 2 || args[1].Length > 16384) throw new InvalidOperationException("Invalid quality worker request.");
            var request = JsonSerializer.Deserialize<AppleMusicQualityWorkerRequest>(Convert.FromBase64String(args[1]), JsonOptions)
                ?? throw new InvalidOperationException("Missing quality worker request.");
            using var mutex = new Mutex(false, "Local\\WindowsLosslessSwitcherAppleQualityWorker");
            bool acquired;
            try { acquired = mutex.WaitOne(0); } catch (AbandonedMutexException) { acquired = true; }
            if (!acquired) throw new InvalidOperationException("Another Apple Music quality worker is running.");
            try
            {
                var snapshot = new PlaybackPage().Execute(request);
                Console.Out.Write(JsonSerializer.Serialize(new AppleMusicQualityWorkerResponse(snapshot), JsonOptions));
            }
            finally { mutex.ReleaseMutex(); }
            Environment.ExitCode = 0;
        }
        catch (Exception ex)
        {
            Console.Out.Write(JsonSerializer.Serialize(new AppleMusicQualityWorkerResponse(null, ex.Message), JsonOptions));
            Environment.ExitCode = 1;
        }
    }

    /// <summary>Only this child process loads UI Automation. A stuck provider cannot hold the app UI thread.</summary>
    private sealed class IsolatedWorker : IAppleMusicQualityWorker
    {
        private readonly string? _executable;
        private readonly string[]? _arguments;
        private readonly TimeSpan _timeout;
        public IsolatedWorker(string? executable = null, string[]? arguments = null, TimeSpan? timeout = null)
            => (_executable, _arguments, _timeout) = (executable, arguments, timeout ?? TimeSpan.FromSeconds(20));
        public async Task<AppleMusicQualitySnapshot> ExecuteAsync(AppleMusicQualityWorkerRequest request, CancellationToken cancellationToken)
        {
            var executable = _executable ?? Environment.ProcessPath ?? throw new InvalidOperationException("Cannot locate the application executable.");
            var start = new ProcessStartInfo(executable)
            {
                UseShellExecute = false, CreateNoWindow = true, RedirectStandardOutput = true,
                RedirectStandardError = true, RedirectStandardInput = true,
            };
            if (_arguments is not null)
                foreach (var argument in _arguments) start.ArgumentList.Add(argument);
            else
            {
                start.ArgumentList.Add(WorkerFlag);
                start.ArgumentList.Add(Convert.ToBase64String(JsonSerializer.SerializeToUtf8Bytes(request, JsonOptions)));
            }
            using var child = Process.Start(start) ?? throw new InvalidOperationException("Could not start quality worker.");
            child.StandardInput.Close();
            using var deadline = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            deadline.CancelAfter(_timeout);
            try
            {
                // Read concurrently, limit memory, and bound provider calls, pipe reads AND process exit.
                var output = ReadBoundedAsync(child.StandardOutput, deadline.Token);
                var error = ReadBoundedAsync(child.StandardError, deadline.Token);
                // WaitAsync is also an outer deadline: correctness must not depend on a pipe
                // implementation honoring cancellation while a provider has hung the worker.
                await Task.WhenAll(output, error, child.WaitForExitAsync(deadline.Token))
                    .WaitAsync(deadline.Token).ConfigureAwait(false);
                var response = JsonSerializer.Deserialize<AppleMusicQualityWorkerResponse>(await output, JsonOptions)
                    ?? throw new InvalidOperationException("Quality worker returned no result.");
                if (child.ExitCode != 0 || response.Error is not null || response.Snapshot is null)
                    throw new InvalidOperationException(response.Error ?? "Quality worker failed. Any recovery journal was retained.");
                return response.Snapshot;
            }
            catch
            {
                // Never synchronously wait for provider teardown, and never remove recovery evidence.
                try { if (!child.HasExited) child.Kill(); } catch { }
                var cleanup = Stopwatch.StartNew();
                while (!child.HasExited && cleanup.Elapsed < TimeSpan.FromSeconds(1))
                    await Task.Delay(10).ConfigureAwait(false);
                if (!child.HasExited)
                    throw new InvalidOperationException("Quality worker termination could not be confirmed. Recovery journal retained; wait and inspect Apple Music before retrying.");
                if (deadline.IsCancellationRequested && !cancellationToken.IsCancellationRequested)
                    throw new InvalidOperationException($"Quality worker exceeded {_timeout.TotalSeconds:g} seconds and was stopped. Settings may have changed; inspect Playback and restore the retained journal.");
                throw;
            }
        }
        private static async Task<string> ReadBoundedAsync(StreamReader reader, CancellationToken cancellationToken)
        {
            var result = new StringBuilder();
            var buffer = new char[2048];
            int count;
            while ((count = await reader.ReadAsync(buffer.AsMemory(), cancellationToken).ConfigureAwait(false)) != 0)
            {
                if (result.Length + count > 16384) throw new InvalidOperationException("Oversized quality worker response.");
                result.Append(buffer, 0, count);
            }
            return result.ToString();
        }
    }

    internal static void ValidateJournaledWrite(AppleMusicQualityWorkerRequest request)
    {
        if (request.Before is null || request.Expected is null || request.Target is null)
            throw new InvalidOperationException("Incomplete quality mutation request.");
        ValidateSnapshot(request.Before);
        ValidateSnapshot(request.Expected);
        ValidateTarget(request.Target.Value);
        if (!request.Before.LosslessEnabled || !request.Expected.LosslessEnabled ||
            !WithTarget(request.Before, request.Target.Value, request.Target == AppleMusicQualityTarget.Streaming ? request.Expected.Streaming : request.Expected.Download)
                .SameQualityState(request.Expected))
            throw new InvalidOperationException("Quality worker can change only one selector while Lossless audio is enabled.");
        // Even a directly invoked internal worker must have a valid, durable recovery record.
        if (request.JournalPath is null || !Path.IsPathFullyQualified(request.JournalPath) ||
            !File.Exists(request.JournalPath) || new FileInfo(request.JournalPath).Length > 16384)
            throw new InvalidOperationException("A valid quality journal is required before a selector write.");
        Recovery recovery;
        using (var file = File.OpenRead(request.JournalPath))
            recovery = JsonSerializer.Deserialize<Recovery>(file, JsonOptions) ?? throw new InvalidOperationException("Missing quality journal.");
        ValidateRecovery(recovery);
        var applying = request.Before.SameQualityState(recovery.Before) && request.Expected.SameQualityState(recovery.Expected);
        var restoring = request.Before.SameSettings(recovery.Expected) && request.Expected.SameSettings(recovery.Before);
        if (request.Target != recovery.Target || (!applying && !restoring))
            throw new InvalidOperationException("Quality mutation does not match its recovery journal.");
    }

    private sealed class PlaybackPage
    {
        private readonly nint _window;
        private readonly int _pid;
        private readonly long _started;
        private readonly AutomationElement _scope;
        public PlaybackPage()
        {
            var matches = new List<nint>();
            EnumWindows((window, _) =>
            {
                var title = new StringBuilder(256);
                GetWindowText(window, title, title.Capacity);
                if (title.ToString() == "Apple Music" && IsWindowVisible(window)) matches.Add(window);
                return true;
            }, 0);
            if (matches.Count != 1) throw new InvalidOperationException("Open a single Apple Music window at Settings > Playback first.");
            _window = matches[0];
            if (IsIconic(_window)) throw new InvalidOperationException("Apple Music must be open and not minimized at Settings > Playback.");
            GetWindowThreadProcessId(_window, out var pid);
            _pid = checked((int)pid);
            using var process = Process.GetProcessById(_pid);
            var path = process.MainModule?.FileName ?? throw new InvalidOperationException("Cannot verify Apple Music process.");
            using var currentProcess = Process.GetCurrentProcess();
            if (process.SessionId <= 0 || process.SessionId != currentProcess.SessionId ||
                !IsTrustedAppleMusicPath(path, Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles)) ||
                (File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0 ||
                (File.GetAttributes(Path.GetDirectoryName(path)!) & FileAttributes.ReparsePoint) != 0 ||
                (File.GetAttributes(Path.GetDirectoryName(Path.GetDirectoryName(path))!) & FileAttributes.ReparsePoint) != 0)
                throw new InvalidOperationException("Unexpected Apple Music window process.");
            _started = process.StartTime.ToUniversalTime().Ticks;
            var root = AutomationElement.FromHandle(_window);
            var scopes = root.FindAll(TreeScope.Descendants, new PropertyCondition(AutomationElement.AutomationIdProperty, "SettingsNavView"));
            if (scopes.Count != 1) throw new InvalidOperationException("Open Apple Music Settings > Playback; the settings scope is missing or ambiguous.");
            _scope = scopes[0];
            VerifyElement(_scope);
        }
        public AppleMusicQualitySnapshot Execute(AppleMusicQualityWorkerRequest request)
        {
            var before = Read();
            if (request.Before is null && request.Expected is null && request.Target is null) return before;
            if (request.Before is null || request.Expected is null || request.Target is null)
                throw new InvalidOperationException("Incomplete quality mutation request.");
            ValidateJournaledWrite(request);
            RequireSame(before, request.Before, "Quality settings or process changed before the write. Journal retained.");
            var name = request.Target == AppleMusicQualityTarget.Streaming ? "Streaming" : "Download";
            var label = request.Target == AppleMusicQualityTarget.Streaming ? request.Expected.Streaming : request.Expected.Download;
            Select(name, label, request.Before);
            var after = Read();
            RequireSame(after, request.Expected, "Both quality selectors and Lossless audio did not match expected read-back. Journal retained.");
            return after;
        }
        private void VerifyProcess()
        {
            if (!IsWindow(_window) || IsIconic(_window)) throw new InvalidOperationException("Apple Music window changed or was minimized.");
            GetWindowThreadProcessId(_window, out var pid);
            using var process = Process.GetProcessById(_pid);
            if (pid != _pid || process.StartTime.ToUniversalTime().Ticks != _started || process.HasExited)
                throw new InvalidOperationException("Apple Music process changed during the operation.");
        }
        private void VerifyElement(AutomationElement element)
        {
            VerifyProcess();
            if (element.Current.ProcessId != _pid) throw new InvalidOperationException("Playback control belongs to another process.");
        }
        private AutomationElement Control(string name, ControlType kind)
        {
            VerifyProcess();
            var matches = _scope.FindAll(TreeScope.Descendants, new AndCondition(
                new PropertyCondition(AutomationElement.NameProperty, name), new PropertyCondition(AutomationElement.ControlTypeProperty, kind)));
            if (matches.Count != 1) throw new InvalidOperationException($"Playback control missing or ambiguous: {name}. Open English Settings > Playback.");
            var control = matches[0];
            VerifyElement(control);
            if (!control.Current.IsEnabled) throw new InvalidOperationException($"Playback control disabled: {name}.");
            return control;
        }
        private string Selected(string name)
        {
            var control = Control(name, ControlType.ComboBox);
            var selected = ((SelectionPattern)control.GetCurrentPattern(SelectionPattern.Pattern)).Current.GetSelection();
            if (selected.Length != 1) throw new InvalidOperationException($"{name} did not expose exactly one selected value.");
            VerifyElement(selected[0]);
            return selected[0].Current.Name;
        }
        private bool LosslessEnabled()
        {
            var toggle = (TogglePattern)Control("Lossless audio", ControlType.Button).GetCurrentPattern(TogglePattern.Pattern);
            return toggle.Current.ToggleState switch
            {
                ToggleState.On => true, ToggleState.Off => false,
                _ => throw new InvalidOperationException("Lossless audio toggle is indeterminate."),
            };
        }
        private AppleMusicQualitySnapshot Read()
        {
            VerifyProcess();
            var snapshot = new AppleMusicQualitySnapshot(_pid, _started, Selected("Streaming"), Selected("Download"), LosslessEnabled());
            ValidateSnapshot(snapshot);
            var processing = new AppleMusicProcessingPreferences(Toggle("Sound check"), Toggle("Sound enhancer"), Toggle("Crossfade songs"), Atmos());
            VerifyProcess();
            return snapshot with { Processing = processing };
        }
        private AppleMusicProcessingToggle Toggle(string name)
        {
            try
            {
                var value = ((TogglePattern)Control(name, ControlType.Button).GetCurrentPattern(TogglePattern.Pattern)).Current.ToggleState;
                return value switch { ToggleState.On => AppleMusicProcessingToggle.On, ToggleState.Off => AppleMusicProcessingToggle.Off, _ => AppleMusicProcessingToggle.Unknown };
            }
            catch { return AppleMusicProcessingToggle.Unknown; }
        }
        private AppleMusicAtmosPreference Atmos()
        {
            try
            {
                return Selected("Dolby Atmos") switch
                {
                    "Off" => AppleMusicAtmosPreference.Off, "Automatic" => AppleMusicAtmosPreference.Automatic,
                    "Always On" => AppleMusicAtmosPreference.AlwaysOn, _ => AppleMusicAtmosPreference.Unknown,
                };
            }
            catch { return AppleMusicAtmosPreference.Unknown; }
        }
        private void Select(string name, string label, AppleMusicQualitySnapshot before)
        {
            var control = Control(name, ControlType.ComboBox);
            var expand = (ExpandCollapsePattern)control.GetCurrentPattern(ExpandCollapsePattern.Pattern);
            expand.Expand();
            try
            {
                Thread.Sleep(150);
                var matches = control.FindAll(TreeScope.Descendants, new AndCondition(
                    new PropertyCondition(AutomationElement.NameProperty, label),
                    new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.ListItem)));
                var visible = matches.Cast<AutomationElement>().Where(item => !item.Current.IsOffscreen).ToArray();
                if (visible.Length != 1) throw new InvalidOperationException($"Requested quality option missing or ambiguous in {name}.");
                VerifyElement(visible[0]);
                RequireSame(Read(), before, "Quality settings changed during selector preflight. Journal retained.");
                VerifyElement(visible[0]);
                ((SelectionItemPattern)visible[0].GetCurrentPattern(SelectionItemPattern.Pattern)).Select();
            }
            finally { try { expand.Collapse(); } catch { } }
            for (var attempt = 0; attempt < 10; attempt++)
            {
                if (Selected(name) == label) return;
                Thread.Sleep(100);
            }
            throw new InvalidOperationException("Quality read-back did not match. Resolve any Apple dialog before restoring the journal.");
        }
        private delegate bool EnumWindowsCallback(nint window, nint parameter);
        [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool EnumWindows(EnumWindowsCallback callback, nint parameter);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetWindowText(nint window, StringBuilder text, int maxCount);
        [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(nint window, out uint processId);
        [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)] private static extern bool IsIconic(nint window);
        [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)] private static extern bool IsWindow(nint window);
        [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)] private static extern bool IsWindowVisible(nint window);
    }
}
