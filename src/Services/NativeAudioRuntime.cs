using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text.Json;
using System.Threading.Channels;
using WindowsLosslessSwitcher.Abstractions;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

/// <summary>
/// Experimental, explicit-launch native backend. The child observes queues; only this
/// process owns endpoint writes. No catalog/title association is inferred from queue data.
/// </summary>
internal sealed class NativeAudioRuntime : IAsyncDisposable, INativeBoundaryBackend
{
    private readonly CoreAudioEndpointController _audio;
    private readonly SwitchingCoordinator _coordinator;
    private readonly DiagnosticsLogger _logger;
    private readonly NativeBoundarySwitcher _switcher;
    private readonly CancellationTokenSource _stop = new();
    private readonly object _sync = new();
    private readonly Channel<string> _commands = Channel.CreateBounded<string>(64);
    private readonly HashSet<Task> _transactions = [];
    private Process? _child;
    private Task? _run;
    private Scope? _scope;
    private PreparedRoute? _prepared;
    private NativeBoundaryEvent? _held;
    private NativeBoundaryEvent? _lastHeld;
    private NativeBoundaryEvent? _transactionBoundary;
    private NativeEndpointCapture? _original;
    private NativeEndpointCapture? _attempted;
    private NativeBoundaryFormat? _appliedTarget;
    private ulong _generation;
    private ulong _queueEpoch;
    private ulong _controlHeldMs;
    private ulong _controlHeldQpc;
    private int _handling;
    private long _activityGeneration;
    private string? _deferredReason;
    private (ulong Epoch, int Rate)? _displayedSource;
    private ulong _sourceObservedTick;
    private ulong _sourceUiAt;
    private string? _journalPath;

    private sealed record Scope(ulong Nonce, uint Pid, ulong Created);
    private sealed record PreparedRoute(Scope Scope, NativeBoundaryRoute Route,
        IReadOnlyList<EndpointFormatDescriptor> Descriptors, NativeBoundaryFormats Formats,
        int[] AllowedRates, int[] AllowedDepths, string SettingsKey);

    internal NativeAudioRuntime(CoreAudioEndpointController audio, SwitchingCoordinator coordinator, DiagnosticsLogger logger)
    {
        _audio = audio; _coordinator = coordinator; _logger = logger;
        _switcher = new NativeBoundarySwitcher(this, coordinator.NativeWriterGate);
    }

    internal void Start() => _run = Task.Run(RunAsync);

    private async Task RunAsync()
    {
        try
        {
            if (RuntimeInformation.ProcessArchitecture != Architecture.X64)
                throw new NotSupportedException("Native observation currently supports Windows x64 only.");
            // The other application's renderer must never run as a second format writer.
            if (OtherMatcherRunning())
                throw new InvalidOperationException("Stop AppleWrapper's matcher before starting the upstream native backend.");
            var folder = Path.Combine(AppContext.BaseDirectory, "native");
            VerifyBundle(folder);
            _child = Process.Start(new ProcessStartInfo(Path.Combine(folder, "wls-native-broker.exe"))
            {
                UseShellExecute = false, CreateNoWindow = true, WorkingDirectory = folder,
                RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
            }) ?? throw new InvalidOperationException("Native broker could not start.");
            // Each long-running loop is observed; a broken pipe stops the entire broker lifetime.
            var output = NativeBrokerProtocol.ReadLinesAsync(_child.StandardOutput, ReceiveAsync, _stop.Token);
            var errors = NativeBrokerProtocol.ReadLinesAsync(_child.StandardError, line =>
            { _logger.Warn("Native broker: " + line); return Task.CompletedTask; }, _stop.Token);
            var input = SendCommandsAsync();
            var routes = PrepareRoutesAsync();
            await Task.WhenAny(output, errors, input, routes);
            _stop.Cancel();
            _commands.Writer.TryComplete();
            _child.StandardInput.Close(); // EOF withdraws the lease and releases a held start.
            await Task.WhenAll(output, errors, input, routes);
        }
        catch (OperationCanceledException) when (_stop.IsCancellationRequested) { }
        catch (Exception ex) { Report("Native backend unavailable; output unchanged. " + ex.Message); }
        finally
        {
            _stop.Cancel();
            if (_child is not null)
            {
                try { _child.StandardInput.Close(); } catch { }
                try
                {
                    using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(3));
                    await _child.WaitForExitAsync(timeout.Token);
                }
                catch { try { _child.Kill(); } catch { } }
            }
            // Cancellation may arrive inside a synchronous setter. Let that transaction
            // verify/restore under the writer gate before discarding its captured route.
            Task[] pending;
            lock (_sync) pending = _transactions.ToArray();
            try { await Task.WhenAll(pending); }
            catch (Exception ex) { _logger.Warn("Native transaction shutdown: " + ex.GetType().Name); }
            lock (_sync) { _scope = null; _prepared = null; _held = null; }
        }
    }

    internal static void VerifyBundle(string folder)
    {
        using var manifest = JsonDocument.Parse(File.ReadAllText(Path.Combine(folder, "manifest.json")));
        if (manifest.RootElement.GetProperty("protocol").GetInt32() != 13)
            throw new InvalidDataException("Native bundle protocol is unsupported.");
        foreach (var (file, key) in new[] { ("wls-native-broker.exe", "broker_sha256"), ("apple_source_bridge.dll", "observer_sha256") })
        {
            var expected = manifest.RootElement.GetProperty(key).GetString();
            using var stream = File.OpenRead(Path.Combine(folder, file));
            if (!Convert.ToHexString(SHA256.HashData(stream)).Equals(expected, StringComparison.OrdinalIgnoreCase))
                throw new InvalidDataException("Native bundle files do not match their build manifest.");
        }
    }

    private Task ReceiveAsync(string line)
    {
        using var json = JsonDocument.Parse(line);
        var root = json.RootElement;
        var kind = root.GetProperty("event").GetString();
        if (kind == "ready")
        {
            if (root.GetProperty("protocol").GetInt32() != 13) throw new InvalidDataException("Native protocol changed.");
            var scope = new Scope(root.GetProperty("nonce").GetUInt64(), root.GetProperty("agent_pid").GetUInt32(), root.GetProperty("agent_created").GetUInt64());
            if (scope.Nonce == 0 || !NativeEndpointAccess.IsCurrentProcessIdentity(scope.Pid, scope.Created))
                throw new InvalidDataException("Native process lifetime could not be verified.");
            lock (_sync) { _scope = scope; _prepared = null; _held = null; _lastHeld = null;
                _displayedSource = null; _sourceObservedTick = 0; _sourceUiAt = 0;
                _queueEpoch = root.TryGetProperty("queue_epoch", out var epoch) ? epoch.GetUInt64() : 0;
                _controlHeldMs = 0; _controlHeldQpc = 0; }
            Report("Native observer ready; waiting for a verified Apple audio route.");
        }
        else if (kind == "unavailable" || kind == "stopped")
        {
            lock (_sync) { _scope = null; _prepared = null; _held = null; _displayedSource = null; _sourceObservedTick = 0; }
            Report("Native observation unavailable; output unchanged.");
        }
        else if (kind == "frame")
        {
            var f = root.GetProperty("frame");
            PreparedRoute? observedRoute = null;
            int? sourceRate = null;
            lock (_sync)
            {
                if (f.GetProperty("version").GetInt32() != 13 || _scope is not { } s || f.GetProperty("nonce").GetUInt64() != s.Nonce ||
                    f.GetProperty("agent_pid").GetUInt32() != s.Pid || f.GetProperty("agent_created").GetUInt64() != s.Created) return Task.CompletedTask;
                var tick = f.GetProperty("tick_ms").GetUInt64();
                var now = unchecked((ulong)Environment.TickCount64);
                if (tick > now || now - tick > 1500) return Task.CompletedTask;
                var epoch = f.GetProperty("queue_epoch").GetUInt64();
                if (_held is null && epoch != 0)
                {
                    _queueEpoch = epoch;
                    if (_lastHeld is { } last && last.Epoch != epoch) _lastHeld = null;
                }
                if (root.TryGetProperty("control_scope", out var control) && control.ValueKind == JsonValueKind.Object)
                {
                    // Control scope may name the next held queue while metadata still
                    // describes the prior running queue. Never infer it from song titles.
                    _queueEpoch = control.GetProperty("queue_epoch").GetUInt64();
                    _controlHeldMs = control.GetProperty("held_since_ms").GetUInt64();
                    _controlHeldQpc = control.GetProperty("held_since_qpc_us").GetUInt64();
                }
                if (_held is null && epoch != 0 && f.GetProperty("source_hz").ValueKind == JsonValueKind.Number &&
                    f.GetProperty("source_hz").TryGetInt32(out var rate))
                {
                    _sourceObservedTick = tick;
                    if (_displayedSource != (epoch, rate) || now - _sourceUiAt >= 500)
                    {
                        _displayedSource = (epoch, rate); _sourceUiAt = now;
                        sourceRate = rate; observedRoute = _prepared;
                    }
                }
            }
            if (sourceRate is { } hz)
                _coordinator.PublishNativeStatus(new SwitchingStatus($"Native queue: {hz / 1000.0:0.###} kHz",
                    observedRoute?.Route.EndpointId, _coordinator.NativeDisplayTrack, null, null,
                    "Source depth unknown. Queue observation only; a playing stream is not switched mid-song.")
                    { NativeQueueRateHz = hz, NativeQueueConverted = observedRoute is not null &&
                        observedRoute.Formats.Device.RateHz < hz && hz % observedRoute.Formats.Device.RateHz == 0 });
        }
        else if (NativeBrokerProtocol.TryBoundary(root, out var boundary) && boundary is not null)
        {
            PreparedRoute? prepared;
            lock (_sync)
            {
                if (_scope != new Scope(boundary.SessionNonce, boundary.AgentPid, boundary.AgentCreated)) return Task.CompletedTask;
                if (_held == boundary || (_lastHeld == boundary && _held is null)) return Task.CompletedTask;
                _held = boundary; _lastHeld = boundary; _queueEpoch = boundary.Epoch;
                _controlHeldMs = boundary.HeldSinceTickMs; _controlHeldQpc = boundary.HoldId;
                ++_activityGeneration; prepared = _prepared;
            }
            if (prepared is null || Interlocked.CompareExchange(ref _handling, 1, 0) != 0)
            { ReleaseHeldEpoch(boundary, false); return Task.CompletedTask; }
            var task = Task.Run(async () =>
            {
                try
                {
                    _transactionBoundary = boundary;
                    var s = prepared.Scope;
                    var result = await _switcher.SwitchAsync(boundary,
                        new(s.Nonce, s.Pid, s.Created, prepared.Route), _stop.Token);
                    var output = result.Output;
                    _logger.Info($"Native boundary: {result.Status}; source={boundary.SourceRateHz}; epoch={boundary.Epoch}; {result.Note}");
                    _coordinator.PublishNativeStatus(new SwitchingStatus(
                        $"Native queue: {boundary.SourceRateHz / 1000.0:0.###} kHz", prepared.Route.EndpointId,
                        _coordinator.NativeDisplayTrack, null, output is null ? null : new(output.RateHz, output.Depth, output.Channels),
                        result.Note, result.Status == NativeBoundaryStatus.Verified)
                        { NativeQueueRateHz = boundary.SourceRateHz, NativeQueueConverted = result.Converted });
                }
                catch (Exception ex)
                {
                    Report("Native boundary failed; output verification unavailable. " + ex.Message);
                    try { ReleaseHeldEpoch(boundary, false); } catch { /* Native hold retains its independent timeout. */ }
                }
                finally
                {
                    _original = null; _attempted = null; _appliedTarget = null; _transactionBoundary = null;
                    lock (_sync) ++_activityGeneration;
                    Interlocked.Exchange(ref _handling, 0);
                }
            });
            lock (_sync) _transactions.Add(task);
            _ = task.ContinueWith(t => { lock (_sync) _transactions.Remove(t); }, TaskScheduler.Default);
        }
        else if (kind == "error")
        {
            _logger.Warn("Native command rejected: " + root.GetProperty("reason").GetString());
            lock (_sync)
            {
                // Queue admission can race an arm command. Never cache an assumed arm
                // after rejection; revoke confidence and retry from a fresh route read.
                if (_prepared is not null && _scope is { } s)
                {
                    _prepared = null;
                    QueueCommand(new { command = "matched", nonce = s.Nonce, agent_pid = s.Pid,
                        agent_created = s.Created, queue_epoch = _queueEpoch, source_hz = 0 });
                }
            }
        }
        return Task.CompletedTask;
    }

    private async Task SendCommandsAsync()
    {
        await foreach (var command in _commands.Reader.ReadAllAsync(_stop.Token))
        {
            await _child!.StandardInput.WriteLineAsync(command.AsMemory(), _stop.Token);
            await _child.StandardInput.FlushAsync(_stop.Token);
        }
    }

    private string SettingsKey()
    {
        var s = _coordinator.Settings;
        return $"{s.DeviceSelectionMode}|{s.PinnedDeviceId}|{string.Join(',', s.AllowedSampleRates)}|{string.Join(',', s.AllowedBitDepths)}";
    }

    private static bool OtherMatcherRunning()
    {
        var processes = Process.GetProcessesByName("apple-wrapper-probe");
        try { return processes.Any(p => !p.HasExited); }
        catch { return true; }
        finally { foreach (var p in processes) p.Dispose(); }
    }

    private async Task PrepareRoutesAsync()
    {
        while (!_stop.IsCancellationRequested)
        {
            await Task.Delay(500, _stop.Token);
            if (Volatile.Read(ref _handling) != 0) continue;
            Scope? scope;
            long activity;
            lock (_sync) { scope = _scope; activity = _activityGeneration; }
            if (scope is null) continue;
            if (!await _coordinator.NativeWriterGate.WaitAsync(0, _stop.Token)) continue;
            try
            {
                if (File.Exists(Path.Combine(AppDataPaths.RootDirectory, "native-journal", "pending.json")))
                    throw new IOException("An unresolved native recovery journal exists; automatic writes are disabled.");
                if (OtherMatcherRunning()) throw new InvalidOperationException("Another AppleWrapper format matcher is running.");
                var key = SettingsKey();
                var target = DeviceTargetingPolicy.GetCurrentTargetDevice(_coordinator.Settings, _audio);
                var route = NativeEndpointAccess.FindUniqueRenderEndpoint(scope.Pid, scope.Created);
                if (route is null || target?.Id != route) throw new InvalidOperationException("Apple's PID-bound route does not match the selected output.");
                var capture = NativeEndpointAccess.Capture(route);
                _audio.GetSupportedFormats(route); // Prewarm away from the held-start worker.
                var descriptors = _audio.GetNativeCachedDescriptors(route);
                var formats = NativeEndpointAccess.GetSupportedFormats(capture, descriptors);
                if (formats.Count == 0 || capture.Formats.Device.RateHz != capture.Formats.Mix.RateHz)
                    throw new InvalidOperationException("Device and mix formats or cached capabilities are not usable.");
                var settings = _coordinator.Settings;
                var rates = settings.AllowedSampleRates.Count == 0 ? formats.Select(f => f.RateHz).Distinct().ToArray() : settings.AllowedSampleRates.ToArray();
                var depths = settings.AllowedBitDepths.Count == 0 ? formats.Select(f => f.Depth).Distinct().ToArray() : settings.AllowedBitDepths.ToArray();
                lock (_sync)
                {
                    if (_scope != scope || _held is not null || Volatile.Read(ref _handling) != 0 || key != SettingsKey() || activity != _activityGeneration) continue;
                    var previous = _prepared;
                    if (previous is not null && previous.Route.EndpointId == route && previous.SettingsKey == key && previous.Formats == capture.Formats) continue;
                    _prepared = new(scope, new(route, ++_generation), descriptors, capture.Formats, rates, depths, key);
                    QueueCommand(new { command = "matched", nonce = scope.Nonce, agent_pid = scope.Pid, agent_created = scope.Created,
                        queue_epoch = _queueEpoch, source_hz = capture.Formats.Device.RateHz,
                        held_since_ms = _controlHeldMs, held_since_qpc_us = _controlHeldQpc });
                }
                _deferredReason = null;
                Report("Native boundary matching armed. Source depth remains unknown.");
            }
            catch (Exception ex)
            {
                lock (_sync)
                {
                    if (_prepared is not null)
                    {
                        _prepared = null;
                        QueueCommand(new { command = "matched", nonce = scope.Nonce, agent_pid = scope.Pid,
                            agent_created = scope.Created, queue_epoch = _queueEpoch, source_hz = 0,
                            held_since_ms = _controlHeldMs, held_since_qpc_us = _controlHeldQpc });
                    }
                }
                if (_deferredReason != ex.Message)
                {
                    _deferredReason = ex.Message;
                    Report("Native matching deferred; output unchanged. " + ex.Message);
                }
            }
            finally { _coordinator.NativeWriterGate.Release(); }
        }
    }

    private void QueueCommand(object command)
    {
        if (!_commands.Writer.TryWrite(JsonSerializer.Serialize(command)))
            throw new IOException("Native control pipe is unavailable or backlogged; observer will time out unchanged.");
    }

    public NativeBoundarySnapshot CaptureSnapshot(NativeBoundaryExpectation expected)
    {
        PreparedRoute prepared;
        lock (_sync) prepared = _prepared is { } p && p.Route == expected.Route ? p : throw new InvalidOperationException("Route changed.");
        _original = NativeEndpointAccess.Capture(expected.Route.EndpointId);
        _attempted = null;
        _journalPath = null;
        _appliedTarget = null;
        return new(expected.Route, _original.Formats, NativeEndpointAccess.GetSupportedFormats(_original, prepared.Descriptors), prepared.AllowedRates, prepared.AllowedDepths);
    }

    public bool Revalidate(NativeBoundaryEvent boundary, NativeBoundaryExpectation expected)
    {
        if (OtherMatcherRunning()) return false;
        lock (_sync)
        {
            if (_stop.IsCancellationRequested || _scope != new Scope(expected.SessionNonce, expected.AgentPid, expected.AgentCreated) ||
                _prepared is not { } p || p.Route != expected.Route || _held != boundary || p.SettingsKey != SettingsKey()) return false;
        }
        var target = DeviceTargetingPolicy.GetCurrentTargetDevice(_coordinator.Settings, _audio);
        return target?.Id == expected.Route.EndpointId && NativeEndpointAccess.FindUniqueRenderEndpoint(expected.AgentPid, expected.AgentCreated) == expected.Route.EndpointId;
    }

    public void WriteJournal(NativeBoundaryJournal journal)
    {
        var capture = _original ?? throw new InvalidOperationException("Original format headers missing.");
        PreparedRoute prepared;
        lock (_sync) prepared = _prepared ?? throw new InvalidOperationException("Prepared native route missing.");
        _attempted = NativeEndpointAccess.PrepareTarget(capture, journal.Target, prepared.Descriptors);
        var folder = Path.Combine(AppDataPaths.RootDirectory, "native-journal");
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "pending.json");
        // Do not overwrite an unreviewed recovery journal from a previous failed/crashed write.
        if (File.Exists(path)) throw new IOException("An unresolved native recovery journal exists; refusing another format write.");
        using var stream = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.Read, 4096, FileOptions.WriteThrough);
        JsonSerializer.Serialize(stream, new { protocol = 13, transaction = journal, originalHeaders = capture, attemptedHeaders = _attempted });
        stream.Flush(flushToDisk: true);
        _journalPath = path;
    }

    public void ApplyBothFormats(NativeBoundaryExpectation expected, NativeBoundaryFormat target)
    {
        PreparedRoute prepared;
        lock (_sync) prepared = _prepared ?? throw new InvalidOperationException("Prepared route unavailable.");
        if (_transactionBoundary is not { } boundary || !Revalidate(boundary, expected))
            throw new InvalidOperationException("Native route or held start changed before the setter.");
        var original = _original ?? throw new InvalidOperationException("Original format headers unavailable.");
        if (_attempted is null || _attempted.Formats.Device != target)
            throw new InvalidOperationException("Exact attempted headers were not durably journaled.");
        var current = NativeEndpointAccess.Capture(expected.Route.EndpointId);
        if (current.DeviceFormatBase64 != original.DeviceFormatBase64 || current.MixFormatBase64 != original.MixFormatBase64)
            throw new InvalidOperationException("Another writer changed the output after the journal was captured.");
        var now = unchecked((ulong)Environment.TickCount64);
        if (now < boundary.HeldSinceTickMs || now - boundary.HeldSinceTickMs > NativeBoundarySwitcher.MaximumHoldMs - NativeBoundarySwitcher.CompletionReserveMs)
            throw new InvalidOperationException("The native hold budget expired before the setter.");
        _appliedTarget = target;
        NativeEndpointAccess.Apply(expected.Route.EndpointId, _attempted);
    }

    public NativeBoundaryFormats ReadBothFormats(NativeBoundaryExpectation expected)
    {
        var actual = _original is { } capture ? NativeEndpointAccess.Read(expected.Route.EndpointId, capture) : NativeEndpointAccess.Read(expected.Route.EndpointId);
        return actual;
    }

    public bool RestoreBothFormats(NativeBoundaryJournal journal)
    {
        if (_original is null || !NativeEndpointAccess.IsCurrentProcessIdentity(journal.Expected.AgentPid, journal.Expected.AgentCreated)) return false;
        lock (_sync)
            if (_prepared?.Route != journal.Expected.Route || _prepared.SettingsKey != SettingsKey()) return false;
        if (NativeEndpointAccess.FindUniqueRenderEndpoint(journal.Expected.AgentPid, journal.Expected.AgentCreated) != journal.Expected.Route.EndpointId) return false;
        var current = NativeEndpointAccess.Capture(journal.Expected.Route.EndpointId);
        if (_appliedTarget is null)
        {
            // The setter was never entered: leave a third party's new format alone.
            ArchiveJournal("last-aborted.json");
            return true;
        }
        if (_attempted is null || !NativeEndpointAccess.CanRestore(_original, current, _attempted)) return false;
        var restored = NativeEndpointAccess.Restore(journal.Expected.Route.EndpointId, _original);
        if (restored) ArchiveJournal("last-rolled-back.json");
        return restored;
    }

    public void ReleaseHeldEpoch(NativeBoundaryEvent boundary, bool outputVerified)
    {
        bool verified;
        lock (_sync)
        {
            var now = unchecked((ulong)Environment.TickCount64);
            verified = outputVerified && _held == boundary && _transactionBoundary == boundary && !_stop.IsCancellationRequested &&
                now >= boundary.HeldSinceTickMs && now - boundary.HeldSinceTickMs < NativeBoundarySwitcher.MaximumHoldMs;
            QueueCommand(new { command = "release", nonce = boundary.SessionNonce, agent_pid = boundary.AgentPid,
                agent_created = boundary.AgentCreated, queue_epoch = boundary.Epoch, held_since_ms = boundary.HeldSinceTickMs,
                held_since_qpc_us = boundary.HoldId, matched_source_hz = verified ? boundary.SourceRateHz : 0 });
            if (_held == boundary) _held = null;
            if (!verified && _transactionBoundary == boundary) _prepared = null;
        }
        // Keep completed evidence, never erase a pending journal while rollback is unverified.
        if (verified) ArchiveJournal("last-verified.json");
        else if (_transactionBoundary == boundary && _appliedTarget is null) ArchiveJournal("last-aborted.json");
    }

    private void ArchiveJournal(string file)
    {
        if (_journalPath is { } path && File.Exists(path))
            File.Move(path, Path.Combine(Path.GetDirectoryName(path)!, file), overwrite: true);
        _journalPath = null;
    }

    private void Report(string note)
    {
        _logger.Info(note);
        int? source = null;
        var converted = false;
        lock (_sync)
        {
            var now = unchecked((ulong)Environment.TickCount64);
            if (_scope is not null && _held is null && _displayedSource is { } reading &&
                reading.Epoch == _queueEpoch && _sourceObservedTick <= now && now - _sourceObservedTick <= 1500)
            {
                source = reading.Rate;
                converted = _prepared is { } p && p.Formats.Device.RateHz < reading.Rate &&
                    reading.Rate % p.Formats.Device.RateHz == 0;
            }
        }
        _coordinator.PublishNativeStatus(new("Native boundary backend", null, _coordinator.NativeDisplayTrack, null, null, note)
            { NativeQueueRateHz = source, NativeQueueConverted = converted });
    }

    public async ValueTask DisposeAsync()
    {
        _stop.Cancel();
        _commands.Writer.TryComplete();
        if (_run is not null) await _run;
        Task[] pending;
        lock (_sync) pending = _transactions.ToArray();
        await Task.WhenAll(pending);
        _child?.Dispose();
        _stop.Dispose();
    }
}
