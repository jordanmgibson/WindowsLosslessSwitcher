using System.Diagnostics;
using WindowsLosslessSwitcher.Abstractions;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

public sealed class SwitchingCoordinator : IAsyncDisposable
{

    // How often to re-sample playback status and master peak while confirming the pause settled.
    private static readonly TimeSpan PausedConfirmationPollInterval = TimeSpan.FromMilliseconds(50);

    // Master peak at/below this counts as silence (render buffer drained). Mirrors
    // PlaybackRestorePeakThreshold so idle-bus noise / digital silence isn't read as active output.
    private const float PauseSilenceThreshold = 0.001f;

    // Consecutive silent peak reads required before trusting the endpoint is drained. Guards against
    // a single inter-buffer dip being mistaken for a fully drained stream.
    private const int PauseSilenceConsecutiveReads = 3;

    // How often to re-read the device format while waiting for it to stabilize after a switch.
    private static readonly TimeSpan DeviceReadyPollInterval = TimeSpan.FromMilliseconds(50);

    // How often to sample playback state and audio peak when confirming that output has resumed.
    private static readonly TimeSpan PlaybackRestorePollInterval = TimeSpan.FromMilliseconds(100);

    // Total observation window after resume. Keeps the coordinator in the "confirming" state
    // long enough to detect audio output even if there is a brief buffering delay at song start.
    private static readonly TimeSpan PlaybackRestoreObservationWindow = TimeSpan.FromSeconds(4);

    // Minimum timeline advance required to count as confirmed playback progress.
    // 250 ms filters out timer jitter while still catching real forward motion quickly.
    private static readonly TimeSpan TimelineAdvanceThreshold = TimeSpan.FromMilliseconds(250);

    // Require two consecutive device-format reads to agree before declaring the device ready.
    // One read is insufficient because the audio engine briefly reports the old format after a switch.
    private const int DeviceReadyMatchThreshold = 2;

    // Minimum master peak value that confirms audio is flowing. 0.001 (0.1 %) filters out
    // digital silence and idle bus noise while catching any real audio output.
    private const float PlaybackRestorePeakThreshold = 0.001f;

    // Hard ceiling on how long we wait for device-format confirmation before resuming anyway.
    private const int FormatSwitchPauseTimeoutSeconds = 5;

    // Max pause→play "nudge" cycles attempted when playback restore cannot be confirmed after a
    // format switch. The device format change sometimes kills Apple Music's render stream while
    // GSMTC still reports Playing; a pause/play cycle forces it to rebuild the stream.
    private const int MaxPlaybackRecoveryNudges = 2;

    // Gap between the nudge pause and the follow-up play, giving Apple Music time to tear down
    // the dead render stream before recreating it on the new device format.
    private static readonly TimeSpan PlaybackRecoveryNudgeDelay = TimeSpan.FromMilliseconds(400);

    // A healthy rebuilt renderer only needs a brief transport settle. Recovery of a dead
    // renderer retains the longer delay above.
    private static readonly TimeSpan ScheduleRealignSettleDelay = TimeSpan.FromMilliseconds(100);

    // Re-observation window after each recovery nudge. Live testing showed Apple Music can take
    // a little over 2 s to rebuild its render stream after a high-rate (384 kHz) format switch,
    // so this matches the initial observation window rather than cutting recovery short.
    private static readonly TimeSpan PlaybackRecoveryObservationWindow = TimeSpan.FromSeconds(4);

    // How long a Paused status must hold, both continuously and after our own last play
    // command, before restore observation treats it as the user's pause. Apple Music's media
    // session lags a play command by a moment; shorter than every observation window above.
    private static readonly TimeSpan UserPauseConfirmation = TimeSpan.FromMilliseconds(1500);

    // Bounded retry for the resume command. GSMTC occasionally rejects the first play issued
    // right after a device format change; a couple of quick retries recover without visible delay.
    private const int ResumePlayAttemptLimit = 3;

    // Delay between resume attempts.
    private static readonly TimeSpan ResumePlayRetryDelay = TimeSpan.FromMilliseconds(100);

    // Apple Music renders audio through Apple's media agent process, which keeps its WASAPI
    // render stream RUNNING for ~5 s after a pause before stopping it. Changing the device
    // format while that stream is still running invalidates it mid-pump, which is what produced
    // "zombie" playback (SMTC reports Playing, nothing renders, timeline frozen). Waiting for
    // the agent's audio session to go inactive before applying the format removes the cause.
    private const string AppleMediaAgentProcessName = "AMPLibraryAgent";

    // How often to re-check the agent's session state while waiting for the stream to stop.
    private static readonly TimeSpan RenderStreamReleasePollInterval = TimeSpan.FromMilliseconds(200);

    // Window to wait for the new track's render stream to spin up (while playing muted) BEFORE
    // switching. Skipping to a track — particularly a local file Apple Music must download —
    // can leave the stream cold for several seconds; switching into that state zombies, but
    // declaring the track dead too early turns a slow load into a skipped song.
    private static readonly TimeSpan RenderStreamStartupTimeout = TimeSpan.FromSeconds(6);

    // Playback health check for tracks handled WITHOUT a format switch (already-active format,
    // skipped switches). Apple Music can wedge entirely on its own during rapid track skips:
    // SMTC reports Playing while the media agent never starts a render stream. Sustained
    // playing-with-no-stream for this long is the zombie signature — a genuinely quiet track
    // keeps an ACTIVE session, so silent intros do not false-positive. Generous enough to
    // tolerate slow local-file loads (cloud downloads can take many seconds to start
    // rendering); acting too early turns a slow start into a skipped song.
    private static readonly TimeSpan PlaybackHealthZombieThreshold = TimeSpan.FromSeconds(10);

    // How often to sample transport state and the agent's session during the health check.
    // A healthy track exits on the first active reading, so the check adds no latency.
    private static readonly TimeSpan PlaybackHealthPollInterval = TimeSpan.FromMilliseconds(400);

    // Final recovery escalation: when the pause/play nudges cannot revive a hard-wedged renderer
    // (proven live — some wedges survive every nudge), the only reliable cure is a track change,
    // which forces Apple Music to rebuild its playback pipeline. The wedged track produces no
    // audio anyway, so skipping forward beats permanent silence. The cooldown guarantees this
    // can never runaway-skip through a playlist if Apple Music stays wedged.
    private static readonly TimeSpan RecoverySkipCooldown = TimeSpan.FromSeconds(30);

    // Relaxed skip cooldown once CONSECUTIVE tracks stall without an applied switch. That
    // pattern is not renderer damage — it is a run of tracks Apple Music itself cannot play
    // (bad local files: renderer never starts), and each one already costs ~15-20 s of stall
    // detection before its skip can fire, so detection latency alone bounds the skip rate.
    // The full cooldown would strand the queue in silence between dead tracks; this floor
    // only guards against back-to-back command bursts.
    private static readonly TimeSpan ConsecutiveNoSwitchStallSkipCooldown = TimeSpan.FromSeconds(5);

    // A track that never loaded needs Apple Music to redo the load, which takes longer than the
    // mid-stream nudge settle; the observation window matches, since audio arrives late here.
    private static readonly TimeSpan PatientRetrySettleDelay = TimeSpan.FromMilliseconds(1500);
    private static readonly TimeSpan PatientRetryObservationWindow = TimeSpan.FromSeconds(6);

    // The continuous watchdog samples playback at this interval whenever no track is being
    // processed. The per-path health checks only run at track-processing time, but a wedge can
    // strike at ANY moment (proven live: a track passed its processing-time check, then died
    // minutes later and sat silent at 0:00 with nothing watching).
    private static readonly TimeSpan WatchdogPollInterval = TimeSpan.FromSeconds(5);

    // After a watchdog-triggered recovery FAILS, wait this long before the watchdog may trigger
    // recovery again, so a persistent wedge is not hammered with nudges every few seconds.
    private static readonly TimeSpan WatchdogFailureCooldown = TimeSpan.FromSeconds(60);

    // Nudge cycles on the NO-SWITCH wedge paths (health check, watchdog). Live evidence across
    // every observed cascade: a no-switch wedge that survives one nudge survives them all, and
    // each extra nudge adds ~5 s of dead air before the escalation that actually works.
    // Post-switch restores keep MaxPlaybackRecoveryNudges — nudges demonstrably succeed there.
    private const int NoSwitchRecoveryNudgeLimit = 1;

    // Cascade detection. Nudges and the skip-next escalation handle ISOLATED wedges, but once
    // Apple Music's renderer enters its degraded state, consecutive tracks wedge, nudges fail
    // 100% of the time, and skipping just moves the wedge forward through the queue (proven
    // live, 01:51–02:15 cascades). Repeated recovery failures in a short window are that
    // state's signature, and the only cure ever observed is restarting Apple Music.
    private static readonly TimeSpan CascadeFailureWindow = TimeSpan.FromMinutes(3);
    private const int CascadeFailureThreshold = 3;

    // Floor between automatic Apple Music restarts, so the escalation can never loop even if
    // the degradation somehow survives a restart.
    private static readonly TimeSpan AppleMusicRestartCooldown = TimeSpan.FromMinutes(10);

    // After the relaunch: how long to wait for Apple Music's media session to reappear, how
    // often to poll for it, how long to let the app settle before issuing play, and how long
    // to watch for real audio (cold app start + stream spin-up takes longer than a resume).
    private static readonly TimeSpan PostRestartSessionTimeout = TimeSpan.FromSeconds(20);
    private static readonly TimeSpan PostRestartSessionPollInterval = TimeSpan.FromMilliseconds(500);
    private static readonly TimeSpan PostRestartPlayDelay = TimeSpan.FromSeconds(2);
    private static readonly TimeSpan PostRestartRestoreObservationWindow = TimeSpan.FromSeconds(10);

    // The pre-pause gate must see the stream active CONTINUOUSLY for this long before trusting
    // it. Right after a track change the active stream is usually the OLD track's dying stream
    // (it stops within ~1 s); pausing into it and switching is what zombies playback. The new
    // track's stream survives this window, the old one cannot. This replaces the old absolute
    // drain-duration law, which proved agent-instance-specific (an aged agent held its stream
    // ~5 s after pause; a freshly spawned one releases in ~1.1 s — both healthy).
    private static readonly TimeSpan SustainedStreamActiveDuration = TimeSpan.FromMilliseconds(1500);

    // After a live format change the agent's rebuilt stream typically produces audio within
    // ~4 s (verified live for same- and cross-family switches); margin for slow local files.
    private static readonly TimeSpan StreamRebuildTimeout = TimeSpan.FromSeconds(10);
    private static readonly TimeSpan StreamRebuildPollInterval = TimeSpan.FromMilliseconds(150);
    private static readonly TimeSpan FastPlaybackPollInterval = TimeSpan.FromMilliseconds(50);


    private readonly ITrackSource _trackSource;
    private readonly IMediaTransportController _mediaTransportController;
    private readonly ResolverChain _resolverChain;
    private readonly FormatCacheVerificationService? _formatCacheVerificationService;
    private readonly IAudioEndpointController _audioEndpointController;
    private readonly DiagnosticsLogger _logger;
    private readonly IAppleMusicProcessController? _appleMusicProcessController;
    private readonly SemaphoreSlim _switchLock = new(1, 1);
    private readonly bool _nativeBoundaryMode;
    internal SemaphoreSlim NativeWriterGate => _switchLock;
    internal void PublishNativeStatus(SwitchingStatus status) => PublishStatus(status);
    private TrackSnapshot? _nativeDisplayTrack;
    internal TrackSnapshot? NativeDisplayTrack => Volatile.Read(ref _nativeDisplayTrack);
    private readonly object _processingSync = new();
    private readonly object _activeTaskSync = new();
    private readonly object _cacheVerificationSync = new();
    private readonly HashSet<Task> _activeTrackTasks = [];
    private readonly Dictionary<string, Task> _activeCacheVerifications = new(StringComparer.Ordinal);
    private readonly CancellationTokenSource _cacheVerificationLifetimeCts = new();
    private CancellationTokenSource? _currentTrackCts;
    private string? _currentTrackKey;
    private TrackSnapshot? _deferredTrack;
    private long _currentTrackGeneration;
    // Accessed under _switchLock. Never accept a rewind more than once per track generation,
    // even when a successful seek is followed by a failed play/recovery cycle.
    private long _introRewoundGeneration = -1;
    // When our last play command succeeded; restore observation discounts Paused reads right after it.
    private DateTimeOffset _lastCoordinatorPlayUtc = DateTimeOffset.MinValue;
    private bool _cacheVerificationStopping;

    // Device muted by the coordinator to silence pre-switch playback. Ownership transfers to a
    // superseding track's processing; cleared on unmute. Only touched while holding _switchLock
    // (or during disposal after all track tasks have completed).
    private string? _mutedDeviceId;

    // True while playback is paused by the coordinator (not by the user). Lets a superseding
    // track's processing inherit the paused state and guarantee a resume once it finishes.
    private bool _transportPausedByCoordinator;

    // Target device from the previous track processing, used to mute instantly on the next
    // track change before the (slower) device selection runs.
    private string? _lastTargetDeviceId;

    // Last time recovery escalated to a skip-next, enforcing RecoverySkipCooldown.
    private DateTimeOffset _lastRecoverySkipUtc = DateTimeOffset.MinValue;

    // True when the last recovery skip was for a stall with no applied switch. Consecutive
    // no-switch stalls (a cluster of tracks Apple Music cannot play) relax the skip cooldown
    // so the queue moves through the cluster quickly. Cleared when a recovery succeeds or a
    // switch-applied recovery skips. Only touched while holding _switchLock.
    private bool _lastRecoverySkipWasNoSwitchStall;

    // Whether a format switch has been applied since the current track began (track
    // processing or a manual original-format restore). Scopes recovery escalation: stalls
    // after an applied switch count toward the Apple Music restart threshold (switch-induced
    // renderer damage); stalls without one only ever skip forward.
    private bool _currentTrackSwitchApplied;
    private bool _patientRetryUsedForTrack;

    // Continuous playback watchdog (started in StartAsync, stopped on disposal).
    private CancellationTokenSource? _watchdogCts;
    private Task? _watchdogTask;
    private DateTimeOffset _lastWatchdogRecoveryFailureUtc = DateTimeOffset.MinValue;

    // Recent failed recoveries (cascade detection) and the last automatic Apple Music restart.
    // Only touched while holding _switchLock — every recovery path runs under it.
    private readonly List<DateTimeOffset> _recentRecoveryFailures = [];
    private DateTimeOffset _lastAppleMusicRestartUtc = DateTimeOffset.MinValue;

    // After a restart that could not resume playback, Apple Music sits queue-less but its media
    // session can report a phantom Playing-with-no-stream — the exact wedge signature. Recovery
    // is pointless there (verified live: the watchdog re-fired forever); stand down until a real
    // track change proves the user resumed. Cleared in BeginTrackProcessing.
    private bool _suppressWatchdogUntilNextTrack;

    public SwitchingCoordinator(
        ITrackSource trackSource,
        IMediaTransportController mediaTransportController,
        ResolverChain resolverChain,
        IAudioEndpointController audioEndpointController,
        DiagnosticsLogger logger,
        IAppleMusicProcessController? appleMusicProcessController = null,
        FormatCacheStore? formatCacheStore = null,
        IFormatResolver? catalogResolverForCacheVerification = null,
        bool nativeBoundaryMode = false)
    {
        _trackSource = trackSource;
        _nativeBoundaryMode = nativeBoundaryMode;
        _mediaTransportController = mediaTransportController;
        _resolverChain = resolverChain;
        if (formatCacheStore is not null && catalogResolverForCacheVerification is not null)
        {
            _formatCacheVerificationService = new FormatCacheVerificationService(
                formatCacheStore,
                catalogResolverForCacheVerification,
                logger);
        }

        _audioEndpointController = audioEndpointController;
        _logger = logger;
        _appleMusicProcessController = appleMusicProcessController;
    }

    public event EventHandler<SwitchingStatus>? StatusChanged;

    public event EventHandler<FormatCacheUpdateEventArgs>? FormatCacheUpdated;

    public AppSettings Settings { get; private set; } = new();

    public async Task StartAsync(AppSettings settings, CancellationToken cancellationToken)
    {
        Settings = settings;
        PublishStatus(new SwitchingStatus("Resolver: Waiting for Apple Music", null, null, null, null, null));
        _trackSource.TrackChanged += OnTrackChanged;
        _trackSource.PlaybackResumed += OnPlaybackResumed;
        await _trackSource.StartAsync(cancellationToken);

        if (!_nativeBoundaryMode)
        {
            _watchdogCts = new CancellationTokenSource();
            _watchdogTask = Task.Run(() => RunPlaybackWatchdogAsync(_watchdogCts.Token), CancellationToken.None);
        }
    }

    public IReadOnlyList<AudioDeviceInfo> GetRenderDevices() => _audioEndpointController.GetRenderDevices();

    public CurrentTargetDeviceFormatSnapshot GetCurrentTargetDeviceFormat()
    {
        var targetDevice = GetCurrentTargetDevice();
        if (targetDevice is null)
        {
            return new CurrentTargetDeviceFormatSnapshot(null, null, null);
        }

        return new CurrentTargetDeviceFormatSnapshot(
            targetDevice.Id,
            targetDevice.FriendlyName,
            _audioEndpointController.GetCurrentDeviceFormat(targetDevice.Id));
    }

    public async Task<FormatRestoreResult> RestoreOriginalFormatAsync(
        string deviceId,
        string? deviceName,
        AudioFormatCandidate format,
        CancellationToken cancellationToken)
    {
        await _switchLock.WaitAsync(cancellationToken);
        try
        {
            var targetDevice = _audioEndpointController.GetRenderDevices()
                .FirstOrDefault(device => device.Id == deviceId);
            var targetDeviceName = targetDevice?.FriendlyName ?? deviceName ?? "captured device";

            if (targetDevice is null)
            {
                var message = $"Captured device {targetDeviceName} is not currently available.";
                _logger.Warn(message);
                PublishStatus(new SwitchingStatus("Restore original format failed", targetDeviceName, null, null, null, message));
                return new FormatRestoreResult(false, message, null);
            }

            var variant = _audioEndpointController.DescribeSupportedFormat(targetDevice.Id, format) ?? "unknown native format";
            _logger.Info($"Restoring original format {format.DisplayName} on {targetDevice.FriendlyName} using {variant}.");
            PublishStatus(new SwitchingStatus("Restoring original format", targetDevice.FriendlyName, null, null, null, null));

            if (!_audioEndpointController.TryApplyFormat(targetDevice.Id, format, out var verifiedDeviceFormat, out var failure))
            {
                var diagnostics = _audioEndpointController.GetLastApplyDiagnostics(targetDevice.Id);
                var message = $"Failed to restore {format.DisplayName} on {targetDevice.FriendlyName}: {failure}" +
                    (string.IsNullOrWhiteSpace(diagnostics) ? string.Empty : $" | {diagnostics}");
                _logger.Warn(message);
                PublishStatus(new SwitchingStatus("Restore original format failed", targetDevice.FriendlyName, null, null, null, message));
                return new FormatRestoreResult(false, message, null);
            }

            Volatile.Write(ref _currentTrackSwitchApplied, true);
            var restoredFormat = verifiedDeviceFormat ?? format;
            var successMessage = $"Restored {AudioFormatTextFormatter.Format(restoredFormat)} on {targetDevice.FriendlyName}.";
            _logger.Info(successMessage);
            PublishStatus(new SwitchingStatus("Restored original format", targetDevice.FriendlyName, null, null, restoredFormat, null));
            return new FormatRestoreResult(true, successMessage, restoredFormat);
        }
        finally
        {
            _switchLock.Release();
        }
    }

    public CurrentTargetDeviceCapabilitiesSnapshot GetCurrentTargetDeviceCapabilities(bool forceRefresh = false)
    {
        var targetDevice = GetCurrentTargetDevice();
        if (targetDevice is null)
        {
            return new CurrentTargetDeviceCapabilitiesSnapshot(null, []);
        }

        var supportedFormats = _nativeBoundaryMode
            ? _audioEndpointController is CoreAudioEndpointController native
                ? native.GetNativeCachedDescriptors(targetDevice.Id).Select(d => d.Format).Distinct().ToArray()
                : Array.Empty<AudioFormatCandidate>()
            : _audioEndpointController.GetSupportedFormats(targetDevice.Id, forceRefresh);
        var probeDiagnostics = _audioEndpointController.GetLastProbeDiagnostics(targetDevice.Id);
        if (!string.IsNullOrWhiteSpace(probeDiagnostics))
        {
            _logger.Info($"Probed formats on {targetDevice.FriendlyName}: {probeDiagnostics}");
        }

        return new CurrentTargetDeviceCapabilitiesSnapshot(
            targetDevice.FriendlyName,
            supportedFormats,
            probeDiagnostics);
    }

    public void UpdateSettings(AppSettings settings)
    {
        Settings = settings;
    }

    /// <summary>Re-evaluates the current track after a native-format correction is saved.</summary>
    public void ReprocessTrack(TrackSnapshot track) => OnTrackChanged(this, track);

    public async ValueTask DisposeAsync()
    {
        _trackSource.TrackChanged -= OnTrackChanged;
        _trackSource.PlaybackResumed -= OnPlaybackResumed;
        Task[] cacheVerificationTasks;
        lock (_cacheVerificationSync)
        {
            _cacheVerificationStopping = true;
            cacheVerificationTasks = _activeCacheVerifications.Values.ToArray();
        }

        _cacheVerificationLifetimeCts.Cancel();
        _watchdogCts?.Cancel();
        CancelCurrentTrackProcessing();
        await AwaitActiveTrackTasksAsync();
        await AwaitCacheVerificationTasksAsync(cacheVerificationTasks);
        if (_watchdogTask is not null)
        {
            try
            {
                await _watchdogTask;
            }
            catch (OperationCanceledException)
            {
                // Watchdog canceled as part of disposal — expected.
            }
        }

        // Keep the command session alive until owned pauses (including watchdog pauses) have
        // been released. Disposing the source first makes shutdown-time resume impossible.
        if (_transportPausedByCoordinator)
        {
            await ResumePlaybackAfterPauseAsync(null, CancellationToken.None);
        }
        await _trackSource.DisposeAsync();
        _watchdogCts?.Dispose();
        _cacheVerificationLifetimeCts.Dispose();

        // Never exit with the user's device muted by us.
        UnmuteTargetDeviceAfterProcessing();
        _switchLock.Dispose();
    }

    private async Task RunPlaybackWatchdogAsync(CancellationToken cancellationToken)
    {
        var inactiveSince = default(DateTimeOffset?);

        while (!cancellationToken.IsCancellationRequested)
        {
            try
            {
                await Task.Delay(WatchdogPollInterval, cancellationToken);

                // Stay out of the way while a track is being processed: the pipeline's own
                // checks own those windows, and pause/mute states would read as wedges here.
                if (_switchLock.CurrentCount == 0 || HasActiveTrackTasks())
                {
                    inactiveSince = null;
                    continue;
                }

                var deviceId = _lastTargetDeviceId;
                // Fallback if a native playback event was lost during a fast pause/resume.
                if (Volatile.Read(ref _deferredTrack) is not null && _mediaTransportController.GetPlaybackState().IsPlaying)
                {
                    OnPlaybackResumed(this, EventArgs.Empty);
                    inactiveSince = null;
                    continue;
                }
                if (deviceId is null)
                {
                    continue;
                }

                if (DateTimeOffset.UtcNow - _lastWatchdogRecoveryFailureUtc < WatchdogFailureCooldown)
                {
                    continue;
                }

                if (Volatile.Read(ref _suppressWatchdogUntilNextTrack))
                {
                    inactiveSince = null;
                    continue;
                }

                var state = _mediaTransportController.GetPlaybackState();
                if (!state.IsPlaying ||
                    _audioEndpointController.IsProcessSessionActive(deviceId, AppleMediaAgentProcessName) != false)
                {
                    inactiveSince = null;
                    continue;
                }

                inactiveSince ??= DateTimeOffset.UtcNow;
                if (DateTimeOffset.UtcNow - inactiveSince < PlaybackHealthZombieThreshold)
                {
                    continue;
                }

                inactiveSince = null;
                await RunWatchdogRecoveryAsync(deviceId, cancellationToken);
            }
            catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
            {
                return;
            }
            catch (Exception ex)
            {
                _logger.Warn($"Playback watchdog cycle failed: {ex.Message}");
                inactiveSince = null;
            }
        }
    }

    private async Task RunWatchdogRecoveryAsync(string deviceId, CancellationToken watchdogToken)
    {
        // Take the switch lock so the recovery cannot fight a track that arrives mid-recovery;
        // an incoming track supersedes us through the linked current-track token.
        await _switchLock.WaitAsync(watchdogToken);
        try
        {
            var generation = Volatile.Read(ref _currentTrackGeneration);
            var trackKey = _currentTrackKey ?? "unknown";
            var correlation = new DiagnosticsLogger.LogCorrelation(generation, trackKey);

            // Re-verify under the lock — the state may have changed while we waited.
            var state = _mediaTransportController.GetPlaybackState();
            if (!state.IsPlaying ||
                _audioEndpointController.IsProcessSessionActive(deviceId, AppleMediaAgentProcessName) != false)
            {
                return;
            }

            _logger.Warn(
                $"Watchdog: playback reports Playing but the media agent has had no render stream for {PlaybackHealthZombieThreshold.TotalSeconds:0} s (mid-track stall); starting recovery.",
                correlation);

            using var linked = CancellationTokenSource.CreateLinkedTokenSource(
                watchdogToken,
                _currentTrackCts?.Token ?? CancellationToken.None);
            // A mid-track stall on a track whose processing applied a format switch may be
            // switch-induced renderer damage; one with no applied switch is just a track Apple
            // Music cannot play, and must stay off the restart-escalation path.
            var recovered = await TryRecoverPlaybackWithNudgesAsync(
                deviceId, null, generation, null, null, null, correlation, linked.Token,
                NoSwitchRecoveryNudgeLimit, switchApplied: Volatile.Read(ref _currentTrackSwitchApplied), rewindIntro: false);
            if (recovered)
            {
                _logger.Info("Watchdog: playback recovered.", correlation);
            }
            else
            {
                _lastWatchdogRecoveryFailureUtc = DateTimeOffset.UtcNow;
                _logger.Warn("Watchdog: recovery did not restore audio; backing off before the next attempt.", correlation);
            }
        }
        catch (OperationCanceledException)
        {
            // Superseded by a new track or disposal — the newer work owns playback now.
        }
        finally
        {
            _switchLock.Release();
        }
    }

    private bool HasActiveTrackTasks()
    {
        lock (_activeTaskSync)
        {
            return _activeTrackTasks.Count > 0;
        }
    }

    private void OnPlaybackResumed(object? sender, EventArgs args)
    {
        var pending = Interlocked.Exchange(ref _deferredTrack, null);
        if (pending is not null && pending.UniqueKey == _currentTrackKey)
            OnTrackChanged(this, pending);
    }

    private async void OnTrackChanged(object? sender, TrackSnapshot track)
    {
        // Native observations identify a queue, not a GSMTC recording. Do not let a late
        // catalog lookup reverse a newer native decision or start transport recovery while
        // the native observer deliberately holds the next queue before AudioQueueStart.
        if (_nativeBoundaryMode)
        {
            // GSMTC remains a display source, never native format authority.
            Volatile.Write(ref _nativeDisplayTrack, track);
            return;
        }
        var (generation, cancellationToken) = BeginTrackProcessing(track);
        var correlation = CreateCorrelation(generation, track);
        PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Detecting track", null, track, null, null, null));
        var processingTask = ProcessTrackAsync(track, generation, cancellationToken);
        TrackTaskStarted(processingTask);

        try
        {
            await processingTask;
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            _logger.Info("Track change handler observed a superseded track cancellation.", correlation);
        }
        catch (Exception ex)
        {
            _logger.Error("Track change handler failed unexpectedly.", ex, correlation);
            PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Error", null, track, null, null, ex.Message));
        }
        finally
        {
            TrackTaskCompleted(processingTask);
        }
    }

    private async Task ProcessTrackAsync(TrackSnapshot track, long generation, CancellationToken cancellationToken)
    {
        var pausedPlayback = false;
        var resumeAttempted = false;
        var lockAcquired = false;
        string? targetDeviceName = null;
        var stage = TrackProcessingStage.BeforeLockAcquisition;
        var correlation = CreateCorrelation(generation, track);
        var lockWait = Stopwatch.StartNew();

        try
        {
            _logger.Info("Waiting for switch lock.", correlation);
            await _switchLock.WaitAsync(cancellationToken);
            lockAcquired = true;
            _logger.Info($"Acquired switch lock after {lockWait.ElapsedMilliseconds} ms.", correlation);

            cancellationToken.ThrowIfCancellationRequested();
            _logger.Info($"Processing track {track.UniqueKey} detected at {track.DetectedAtUtc:O}.", correlation);

            stage = TrackProcessingStage.TrackChangePause;
            if (_transportPausedByCoordinator)
            {
                pausedPlayback = true;
                _logger.Info("Inheriting coordinator-paused playback from a superseded track.", correlation);
            }

            _logger.Info("Starting target-device selection.", correlation);
            var targetSelectionStopwatch = Stopwatch.StartNew();
            var targetDevice = GetCurrentTargetDevice();
            _logger.Info(
                $"Target-device selection completed after {targetSelectionStopwatch.ElapsedMilliseconds} ms. " +
                $"result={(targetDevice?.FriendlyName ?? "none")}.",
                correlation);

            if (targetDevice is null)
            {
                var failureReason = "No active target device.";
                (resumeAttempted, failureReason) = await ResumeIfNeededAsync(
                    pausedPlayback,
                    resumeAttempted,
                    null,
                    failureReason,
                    CancellationToken.None);
                PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: No target device", null, track, null, null, failureReason));
                return;
            }

            targetDeviceName = targetDevice.FriendlyName;
            _lastTargetDeviceId = targetDevice.Id;
            // Keep pending intro preparation silent through the confirmed restart;
            // otherwise the listener hears the opening twice. Keep an inherited mute on the
            // same endpoint, but release it when the target changes or replay is disabled.
            var protectIntro = Settings.RewindAfterFormatSwitch &&
                (pausedPlayback || _mediaTransportController.GetPlaybackState().IsPlaying);
            if (!protectIntro || !string.Equals(_mutedDeviceId, targetDevice.Id, StringComparison.Ordinal))
            {
                UnmuteTargetDeviceAfterProcessing(correlation);
            }
            PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Resolving format", targetDevice.FriendlyName, track, null, null, null));
            stage = TrackProcessingStage.ResolvingFormat;
            var resolution = ResolveFormatAsync(track, cancellationToken);
            // Cache hits and native corrections complete synchronously: inspect them before
            // muting so a known matching format has no artificial gap (issue #2). Keep pending
            // lookups silent in intro-replay mode, as requested, until their result is known.
            if (protectIntro && !resolution.IsCompletedSuccessfully)
            {
                MuteTargetDeviceForProcessing(targetDevice.Id, correlation);
            }
            var resolved = await resolution;
            if (resolved?.Source == AudioFormatSource.CachedCatalog)
            {
                MaybeScheduleCacheVerification(track, resolved);
            }

            if (resolved is null)
            {
                var failureReason = "No format resolver returned a result.";
                (resumeAttempted, failureReason) = await ResumeIfNeededAsync(
                    pausedPlayback,
                    resumeAttempted,
                    targetDevice.FriendlyName,
                    failureReason,
                    CancellationToken.None);
                PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Failed", targetDevice.FriendlyName, track, resolved, null, failureReason));
                return;
            }

            cancellationToken.ThrowIfCancellationRequested();
            if (resolved.Source == AudioFormatSource.TierFallback || resolved.Confidence != ResolutionConfidence.Exact)
            {
                // A quality preference is a ceiling, not a measurement of this recording.
                // Guessing 44.1/48 kHz caused false rate changes and album oscillation (#3/#4).
                (resumeAttempted, _) = await ResumeIfNeededAsync(pausedPlayback, resumeAttempted,
                    targetDevice.FriendlyName, null, cancellationToken);
                UnmuteTargetDeviceAfterProcessing(correlation);
                var currentFormat = _audioEndpointController.GetCurrentDeviceFormat(targetDevice.Id);
                var health = await VerifyPlaybackHealthAfterNoSwitchAsync(targetDevice.Id,
                    targetDevice.FriendlyName, generation, track, resolved, currentFormat, correlation, cancellationToken);
                resumeAttempted = resumeAttempted || health != PlaybackHealthOutcome.Healthy;
                PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Rate undetermined",
                    targetDevice.FriendlyName, track, resolved, currentFormat,
                    AppendHealthNote("Track rate is undetermined; keeping the current device format. Use a native format correction if needed.", health)));
                return;
            }
            var decision = EvaluateResolvedFormat(targetDevice, resolved);
            if (decision.SelectedFormat is null)
            {
                var failureReason = decision.FailureReason;
                if (!string.IsNullOrWhiteSpace(failureReason))
                {
                    _logger.Warn(failureReason);
                }

                (resumeAttempted, failureReason) = await ResumeIfNeededAsync(
                    pausedPlayback,
                    resumeAttempted,
                    targetDevice.FriendlyName,
                    failureReason,
                    CancellationToken.None);
                UnmuteTargetDeviceAfterProcessing(correlation);
                var skipHealth = await VerifyPlaybackHealthAfterNoSwitchAsync(
                    targetDevice.Id, targetDevice.FriendlyName, generation, track, resolved, decision.CurrentDeviceFormat, correlation, cancellationToken);
                resumeAttempted = resumeAttempted || skipHealth != PlaybackHealthOutcome.Healthy;
                failureReason = AppendHealthNote(failureReason, skipHealth);
                PublishStatusIfCurrent(generation, new SwitchingStatus($"Resolver: {resolved!.Source}", targetDevice.FriendlyName, track, resolved, null, failureReason));
                return;
            }

            if (decision.CurrentDeviceFormat == decision.SelectedFormat)
            {
                var activeFormatNote = "Target format already active.";
                (resumeAttempted, activeFormatNote) = await ResumeIfNeededAsync(
                    pausedPlayback,
                    resumeAttempted,
                    targetDevice.FriendlyName,
                    activeFormatNote,
                    cancellationToken);
                UnmuteTargetDeviceAfterProcessing(correlation);
                var activeHealth = await VerifyPlaybackHealthAfterNoSwitchAsync(
                    targetDevice.Id, targetDevice.FriendlyName, generation, track, resolved, decision.CurrentDeviceFormat, correlation, cancellationToken);
                resumeAttempted = resumeAttempted || activeHealth != PlaybackHealthOutcome.Healthy;
                activeFormatNote = AppendHealthNote(activeFormatNote, activeHealth);
                PublishStatusIfCurrent(generation, new SwitchingStatus($"Resolver: {resolved!.Source}", targetDevice.FriendlyName, track, resolved, decision.CurrentDeviceFormat, activeFormatNote));
                return;
            }

            if (protectIntro)
            {
                MuteTargetDeviceForProcessing(targetDevice.Id, correlation);
            }

            if (pausedPlayback)
            {
                // A successor may inherit our pause. Start its renderer without leaking a
                // preview at the old format while the intro replay is still being prepared.
                var resumed = protectIntro
                    ? await TryPlayWithRetriesAsync(cancellationToken)
                    : await ResumePlaybackAfterPauseAsync(targetDeviceName, cancellationToken);
                resumeAttempted = true;
                pausedPlayback = !resumed;
                if (!resumed) return;
            }

            if (!_mediaTransportController.GetPlaybackState().IsPlaying)
            {
                // A paused Apple stream can still own the old format. Changing it here makes
                // that dormant stream unusable on resume. Re-evaluate on Playing instead.
                Volatile.Write(ref _deferredTrack, track);
                _logger.Info("Playback paused; deferring the format change until playback resumes.", correlation);
                PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Deferred until playback", targetDeviceName,
                    track, resolved, decision.CurrentDeviceFormat, "Format change will apply when playback resumes."));
                return;
            }

            // Live-switch rule, proven decisively: applying the device format while Apple Music's
            // render stream is ACTIVELY RENDERING invalidates the stream, the media agent notices
            // within ~3 s and rebuilds it on its own — audio resumes with no transport command at
            // all (verified for same- and cross-family switches). Pausing first is what zombied:
            // a stream invalidated while dormant is silently reused on resume and never renders.
            // So the only requirement before switching live is a genuinely active stream; if it
            // never comes up, SKIP the switch — a track playing at a slightly-wrong rate is far
            // better than a silent zombie. Paused playback defers the change until resume.
            stage = TrackProcessingStage.PauseBeforeSwitch;
            var liveStream = false;
            if (!pausedPlayback && _mediaTransportController.GetPlaybackState().IsPlaying)
            {
                liveStream = await WaitForRenderStreamActiveAsync(targetDevice.Id, correlation, cancellationToken);
                if (!liveStream)
                {
                    var skipReason = "Render stream not active; skipped format switch to avoid zombie playback.";
                    _logger.Warn(skipReason, correlation);

                    // No switch will happen, so the track-change mute has nothing left to
                    // protect. Release it NOW: the health check + recovery below can hold this
                    // state for ~20 s, and a track whose stream comes up late would render into
                    // enforced silence for that whole window.
                    UnmuteTargetDeviceAfterProcessing(correlation);
                    var gateHealth = await VerifyPlaybackHealthAfterNoSwitchAsync(
                        targetDevice.Id, targetDevice.FriendlyName, generation, track, resolved, decision.CurrentDeviceFormat, correlation, cancellationToken);
                    resumeAttempted = resumeAttempted || gateHealth != PlaybackHealthOutcome.Healthy;
                    var gateNote = AppendHealthNote(skipReason, gateHealth);
                    PublishStatusIfCurrent(generation, new SwitchingStatus($"Resolver: {resolved.Source}", targetDevice.FriendlyName, track, resolved, decision.CurrentDeviceFormat, gateNote));
                    return;
                }
            }
            else
            {
                // Transport reports paused/stopped — but trust the endpoint over GSMTC: audio
                // still flowing means the stream is live (stale transport state at startup), and
                // a live stream takes the live-switch path like any other.
                var (silent, peakReadable, maxPeak) = await SampleEndpointSilenceAsync(targetDevice.Id, cancellationToken);
                liveStream = peakReadable && !silent;
                _logger.Info(
                    liveStream
                        ? $"Playback reported not-playing but the endpoint shows audio flowing (maxPeak={maxPeak:F6}); switching live."
                        : "Playback idle; applying the format directly (the next stream starts on it).",
                    correlation);
            }

            if (!_mediaTransportController.GetPlaybackState().IsPlaying)
            {
                Volatile.Write(ref _deferredTrack, track);
                PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Deferred until playback", targetDeviceName,
                    track, resolved, decision.CurrentDeviceFormat, "Format change will apply when playback resumes."));
                return;
            }

            if (TryCapturePlaybackProbe(targetDevice.Id) is { } applyProbe)
            {
                _logger.Verbose($"Intro-trace: about to apply format; liveStream={liveStream}; {applyProbe}.", correlation);
            }

            var variant = _audioEndpointController.DescribeSupportedFormat(targetDevice.Id, decision.SelectedFormat) ?? "unknown native format";
            _logger.Info(
                $"Applying {decision.SelectedFormat.DisplayName} on {targetDevice.FriendlyName} using {variant}. " +
                $"deviceFormatBefore={(decision.CurrentDeviceFormat?.DisplayName ?? "unknown")}, mixFormatBefore={(decision.CurrentMixFormat?.DisplayName ?? "unknown")}.");
            PublishStatusIfCurrent(generation, new SwitchingStatus("Switching: Applying format", targetDevice.FriendlyName, track, resolved, null, null));

            // Without intro replay, leave lookup/startup audible and mute only the device change.
            if (liveStream) MuteTargetDeviceForProcessing(targetDevice.Id, correlation);
            if (!_audioEndpointController.TryApplyFormat(targetDevice.Id, decision.SelectedFormat, out var verifiedDeviceFormat, out var failure))
            {
                var diagnostics = _audioEndpointController.GetLastApplyDiagnostics(targetDevice.Id);
                _logger.Warn(
                    $"Failed to apply {decision.SelectedFormat.DisplayName} on {targetDevice.FriendlyName}: {failure}" +
                    (string.IsNullOrWhiteSpace(diagnostics) ? string.Empty : $" | {diagnostics}"));
                PublishStatusIfCurrent(generation, new SwitchingStatus($"Resolver: {resolved!.Source}", targetDevice.FriendlyName, track, resolved, null, failure));
                return;
            }

            Volatile.Write(ref _currentTrackSwitchApplied, true);
            var applyDiagnostics = _audioEndpointController.GetLastApplyDiagnostics(targetDevice.Id);
            _logger.Info(
                $"Applied {decision.SelectedFormat.DisplayName} to {targetDevice.FriendlyName} using {resolved!.Source}. " +
                $"deviceFormatAfter={(verifiedDeviceFormat?.DisplayName ?? "unknown")}. " +
                (string.IsNullOrWhiteSpace(applyDiagnostics) ? string.Empty : applyDiagnostics));

            string? completionNote = null;
            if (liveStream)
            {
                PublishStatusIfCurrent(generation, new SwitchingStatus("Switching: Waiting for device", targetDevice.FriendlyName, track, resolved, verifiedDeviceFormat ?? decision.SelectedFormat, null));
                stage = TrackProcessingStage.DeviceReadyWait;
                var waitResult = await WaitForTargetFormatAsync(targetDevice.Id, decision.SelectedFormat, verifiedDeviceFormat, cancellationToken);
                verifiedDeviceFormat = waitResult.VerifiedFormat ?? verifiedDeviceFormat ?? decision.SelectedFormat;
                if (!waitResult.IsReady)
                {
                    completionNote = $"The device switch could not be confirmed twice in a row within {FormatSwitchPauseTimeoutSeconds} seconds.";
                    _logger.Warn($"{targetDevice.FriendlyName} did not report stable {decision.SelectedFormat.DisplayName} before timeout.");
                }

                // The format change invalidated the live stream; the media agent rebuilds it on
                // its own (~3 s). Wait for real audio at the new format.
                stage = TrackProcessingStage.PlaybackRestoreObservation;
                var rebuilt = await ObserveStreamRebuildAsync(targetDevice.Id, generation, targetDevice.FriendlyName, track, resolved, verifiedDeviceFormat, correlation, cancellationToken);
                if (rebuilt)
                {
                    // Realign only after the live renderer is healthy. The optional seek
                    // recovers the muted intro after confirming the same recording can restart safely.
                    rebuilt = await TryRealignScheduleAfterRebuildAsync(targetDevice.Id, generation, correlation, cancellationToken);
                }

                if (!rebuilt)
                {
                    stage = TrackProcessingStage.PlaybackRecovery;
                    rebuilt = await TryRecoverPlaybackWithNudgesAsync(
                        targetDevice.Id, targetDevice.FriendlyName, generation, track, resolved, verifiedDeviceFormat, correlation, cancellationToken);
                }

                if (rebuilt)
                {
                    PublishStatusIfCurrent(generation, new SwitchingStatus("Switching: Playback restored", targetDevice.FriendlyName, track, resolved, verifiedDeviceFormat, completionNote, WasFormatChanged: true));
                    return;
                }

                completionNote = CombineFailureReason(
                    completionNote,
                    "The audio pipeline did not come back after the switch and recovery could not confirm audio.");
            }

            var publishedStatus = new SwitchingStatus(
                $"Resolver: {resolved.Source}",
                targetDevice.FriendlyName,
                track,
                resolved,
                verifiedDeviceFormat ?? decision.SelectedFormat,
                completionNote,
                WasFormatChanged: true);
            PublishStatusIfCurrent(generation, publishedStatus);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            _logger.Info($"Track processing canceled during {DescribeStage(stage)}.", correlation);
            var superseded = Volatile.Read(ref _currentTrackGeneration) != generation;
            if (_transportPausedByCoordinator || (pausedPlayback && !resumeAttempted))
            {
                if (superseded)
                {
                    // The successor inherits the paused/muted state via
                    // _transportPausedByCoordinator and _mutedDeviceId; resuming here would
                    // leak the old format between our resume and the successor's pause.
                    _logger.Info("Leaving playback paused for the superseding track processing to manage.", correlation);
                }
                else
                {
                    await ResumePlaybackAfterPauseAsync(targetDeviceName, CancellationToken.None);
                }
            }
        }
        catch (Exception ex)
        {
            if (_transportPausedByCoordinator || (pausedPlayback && !resumeAttempted))
            {
                await ResumePlaybackAfterPauseAsync(targetDeviceName, CancellationToken.None);
            }

            _logger.Error("Track processing failed.", ex);
            PublishStatusIfCurrent(generation, new SwitchingStatus("Resolver: Error", targetDeviceName, track, null, null, ex.Message));
        }
        finally
        {
            if (lockAcquired)
            {
                // Never leave the device muted unless a superseding track's processing now
                // owns the mute and will release it itself.
                if (Volatile.Read(ref _currentTrackGeneration) == generation)
                {
                    UnmuteTargetDeviceAfterProcessing(correlation);
                }

                _switchLock.Release();
            }
        }
    }

    private async Task<PlaybackHealthOutcome> VerifyPlaybackHealthAfterNoSwitchAsync(
        string deviceId,
        string? targetDeviceName,
        long generation,
        TrackSnapshot track,
        ResolvedAudioFormat resolved,
        AudioFormatCandidate? currentFormat,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        var inactiveSince = default(DateTimeOffset?);

        while (true)
        {
            cancellationToken.ThrowIfCancellationRequested();

            var state = _mediaTransportController.GetPlaybackState();
            if (!state.IsPlaying)
            {
                // Paused/stopped is a user state, not a stall.
                return PlaybackHealthOutcome.Healthy;
            }

            var active = _audioEndpointController.IsProcessSessionActive(deviceId, AppleMediaAgentProcessName);
            if (active != false)
            {
                // Stream running (or state unreadable — assume the best): playback is healthy.
                return PlaybackHealthOutcome.Healthy;
            }

            inactiveSince ??= DateTimeOffset.UtcNow;
            if (DateTimeOffset.UtcNow - inactiveSince >= PlaybackHealthZombieThreshold)
            {
                _logger.Warn(
                    $"Playback reports Playing but the media agent has had no render stream for {PlaybackHealthZombieThreshold.TotalSeconds:0} s (stalled without a format switch); starting recovery.",
                    correlation);
                var recovered = await TryRecoverPlaybackWithNudgesAsync(
                    deviceId, targetDeviceName, generation, track, resolved, currentFormat, correlation, cancellationToken,
                    NoSwitchRecoveryNudgeLimit, switchApplied: false);
                return recovered ? PlaybackHealthOutcome.Recovered : PlaybackHealthOutcome.RecoveryFailed;
            }

            await Task.Delay(PlaybackHealthPollInterval, cancellationToken);
        }
    }

    private static string? AppendHealthNote(string? note, PlaybackHealthOutcome outcome) =>
        outcome switch
        {
            PlaybackHealthOutcome.Recovered => CombineFailureReason(note, "Playback stalled and was recovered automatically."),
            PlaybackHealthOutcome.RecoveryFailed => CombineFailureReason(note, "Playback stalled and could not be recovered automatically."),
            _ => note,
        };

    


    // Diagnostic snapshot of "where the timeline is" vs "is the agent actually outputting audio",
    // tagged "Intro-trace" so a log can be followed step-by-step through the switch/rebuild/realign.
    // The lost-intro symptom reproduces only on some machines, so this captures whether (and where)
    // the timeline position jumps forward of the audio across the rebuild + schedule realign.
    // Returns null (and does no work) when verbose diagnostics are off: the peak probe enumerates
    // audio sessions over COM, which must not tax the switch path for an unwanted log line. Pass an
    // already-read transport state where one exists so the logged value is the value the caller
    // decided on, not a second read that may differ.
    private string? TryCapturePlaybackProbe(string? deviceId, MediaTransportState? state = null)
    {
        if (!_logger.VerboseEnabled)
        {
            return null;
        }

        var timeline = (state ?? _mediaTransportController.GetPlaybackState()).TimelinePosition;
        var peak = string.IsNullOrEmpty(deviceId)
            ? null
            : _audioEndpointController.GetProcessSessionPeak(deviceId, AppleMediaAgentProcessName);
        return $"timeline={(timeline?.ToString() ?? "n/a")}, agentPeak={(peak?.ToString("F6") ?? "n/a")}";
    }

    
    
    private async Task<bool> WaitForRenderStreamActiveAsync(
        string deviceId,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        var stopwatch = Stopwatch.StartNew();
        var activeSince = default(TimeSpan?);

        while (stopwatch.Elapsed < RenderStreamStartupTimeout + SustainedStreamActiveDuration)
        {
            cancellationToken.ThrowIfCancellationRequested();

            var active = _audioEndpointController.IsProcessSessionActive(deviceId, AppleMediaAgentProcessName);
            if (active == true)
            {
                activeSince ??= stopwatch.Elapsed;
                if (stopwatch.Elapsed - activeSince >= SustainedStreamActiveDuration)
                {
                    // Sustained activity proves this is the NEW track's stream: the old track's
                    // dying stream stops within ~1 s of the track change and cannot pass this.
                    _logger.Info($"Render stream active and sustained after {stopwatch.ElapsedMilliseconds} ms; proceeding to live switch.", correlation);
                    return true;
                }
            }
            else if (active is null)
            {
                // Session state unreadable — fall through and let the rest of the pipeline cope.
                return false;
            }
            else
            {
                activeSince = null;
            }

            await Task.Delay(RenderStreamReleasePollInterval, cancellationToken);
        }

        _logger.Warn(
            $"Render stream did not sustain activity within {(RenderStreamStartupTimeout + SustainedStreamActiveDuration).TotalSeconds:0.#} s; skipping the live switch.",
            correlation);
        return false;
    }

    
    private void MuteTargetDeviceForProcessing(string? deviceId, DiagnosticsLogger.LogCorrelation correlation)
    {
        if (deviceId is null || _mutedDeviceId is not null)
        {
            return;
        }

        // Respect a user-set mute (or an unreadable state): never toggle what we did not set.
        var existingMute = _audioEndpointController.GetMasterMute(deviceId);
        if (existingMute != false)
        {
            return;
        }

        if (_audioEndpointController.TrySetMasterMute(deviceId, true))
        {
            _mutedDeviceId = deviceId;
            _logger.Info("Muted target device to silence pre-switch playback.", correlation);
        }
        else
        {
            _logger.Warn("Could not mute target device; pre-switch playback may be briefly audible.", correlation);
        }
    }

    private void UnmuteTargetDeviceAfterProcessing(DiagnosticsLogger.LogCorrelation? correlation = null)
    {
        if (_mutedDeviceId is null)
        {
            return;
        }

        if (_audioEndpointController.TrySetMasterMute(_mutedDeviceId, false))
        {
            LogWithOptionalCorrelation(warn: false, "Unmuted target device after switch processing.", correlation);
            _mutedDeviceId = null;
        }
        else
        {
            LogWithOptionalCorrelation(warn: true, "Could not unmute target device; will retry on the next opportunity.", correlation);
        }
    }

    private void LogWithOptionalCorrelation(bool warn, string message, DiagnosticsLogger.LogCorrelation? correlation)
    {
        if (correlation is { } resolvedCorrelation)
        {
            if (warn)
            {
                _logger.Warn(message, resolvedCorrelation);
            }
            else
            {
                _logger.Info(message, resolvedCorrelation);
            }
        }
        else if (warn)
        {
            _logger.Warn(message);
        }
        else
        {
            _logger.Info(message);
        }
    }

    
    private async Task<(bool Silent, bool PeakReadable, float MaxPeak)> SampleEndpointSilenceAsync(string deviceId, CancellationToken cancellationToken)
    {
        var maxPeak = 0f;
        var peakReadable = true;
        var silent = true;
        for (var read = 0; read < PauseSilenceConsecutiveReads; read++)
        {
            cancellationToken.ThrowIfCancellationRequested();
            // The agent's own session peak, NOT the endpoint master meter: other applications'
            // audio on the same device would otherwise read as Apple Music playing.
            var peak = _audioEndpointController.GetProcessSessionPeak(deviceId, AppleMediaAgentProcessName);
            if (peak is null)
            {
                peakReadable = false;
                break;
            }

            if (peak.Value > maxPeak)
            {
                maxPeak = peak.Value;
            }

            if (peak.Value > PauseSilenceThreshold)
            {
                silent = false;
                break;
            }

            if (read < PauseSilenceConsecutiveReads - 1)
            {
                await Task.Delay(PausedConfirmationPollInterval, cancellationToken);
            }
        }

        return (silent, peakReadable, maxPeak);
    }

    private async Task<DeviceReadyWaitResult> WaitForTargetFormatAsync(
        string deviceId,
        AudioFormatCandidate targetFormat,
        AudioFormatCandidate? initialFormat,
        CancellationToken cancellationToken)
    {
        var stopwatch = Stopwatch.StartNew();
        var consecutiveMatches = initialFormat == targetFormat ? 1 : 0;
        var lastObservedFormat = initialFormat;

        while (stopwatch.Elapsed < TimeSpan.FromSeconds(FormatSwitchPauseTimeoutSeconds))
        {
            cancellationToken.ThrowIfCancellationRequested();
            await Task.Delay(DeviceReadyPollInterval, cancellationToken);

            var currentFormat = _audioEndpointController.GetCurrentDeviceFormat(deviceId);
            lastObservedFormat = currentFormat ?? lastObservedFormat;

            if (currentFormat == targetFormat)
            {
                consecutiveMatches++;
                if (consecutiveMatches >= DeviceReadyMatchThreshold)
                {
                    return new DeviceReadyWaitResult(true, currentFormat);
                }
            }
            else
            {
                consecutiveMatches = 0;
            }
        }

        return new DeviceReadyWaitResult(false, lastObservedFormat);
    }

    private async Task<bool> ResumePlaybackAfterPauseAsync(string? targetDeviceName, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        // Unmute before issuing play so resumed audio is audible immediately and the
        // restore-observation peak meter sees real output.
        UnmuteTargetDeviceAfterProcessing();
        return await TryPlayWithRetriesAsync(targetDeviceName, cancellationToken);
    }

    // Play with bounded retries, WITHOUT unmuting — used mid-pipeline (e.g. the drain retry after
    // a mid-transition pause) where playback must continue silently while the switch is pending.
    private async Task<bool> TryPlayWithRetriesAsync(CancellationToken cancellationToken) =>
        await TryPlayWithRetriesAsync(null, cancellationToken);

    private async Task<bool> TryPlayWithRetriesAsync(string? targetDeviceName, CancellationToken cancellationToken)
    {
        try
        {
            // Resume without seeking. Seeking back to the captured position reset Apple Music's
            // timeline to the start for tracks paused near 0:00 (local files just begun), which made
            // the duration display as "0 seconds" until the next manual pause/play. Any drift from the
            // brief pause is negligible, so we simply resume at the current position.
            for (var attempt = 1; attempt <= ResumePlayAttemptLimit; attempt++)
            {
                cancellationToken.ThrowIfCancellationRequested();
                var resumed = await _mediaTransportController.TryPlayAsync(cancellationToken);
                if (resumed)
                {
                    _transportPausedByCoordinator = false;
                    _lastCoordinatorPlayUtc = DateTimeOffset.UtcNow;
                    return true;
                }

                var currentState = _mediaTransportController.GetPlaybackState();
                if (currentState.IsPlaying)
                {
                    _logger.Info($"Apple Music is already playing for {targetDeviceName ?? "unknown device"}; no resume needed.");
                    _transportPausedByCoordinator = false;
                    return true;
                }

                if (attempt < ResumePlayAttemptLimit)
                {
                    _logger.Warn($"Apple Music resume attempt {attempt}/{ResumePlayAttemptLimit} failed; retrying in {ResumePlayRetryDelay.TotalMilliseconds:0} ms.");
                    await Task.Delay(ResumePlayRetryDelay, cancellationToken);
                }
            }

            _logger.Warn($"Apple Music playback could not be resumed automatically for {targetDeviceName ?? "unknown device"} after {ResumePlayAttemptLimit} attempts.");
            return false;
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            throw;
        }
        catch (Exception ex)
        {
            _logger.Warn($"Unexpected error while resuming Apple Music playback: {ex.Message}");
            return false;
        }
    }

    private async Task<bool> ObserveStreamRebuildAsync(
        string deviceId,
        long generation,
        string? targetDeviceName,
        TrackSnapshot track,
        ResolvedAudioFormat resolved,
        AudioFormatCandidate? verifiedDeviceFormat,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        PublishStatusIfCurrent(generation, new SwitchingStatus("Switching: Rebuilding audio pipeline", targetDeviceName, track, resolved, verifiedDeviceFormat, null));
        var stopwatch = Stopwatch.StartNew();

        while (stopwatch.Elapsed < StreamRebuildTimeout)
        {
            cancellationToken.ThrowIfCancellationRequested();

            var state = _mediaTransportController.GetPlaybackState();
            if (state.PlaybackStatus == MediaTransportPlaybackStatus.Paused)
            {
                // The user paused mid-rebuild — their call. Recovery would override it.
                _logger.Info("Playback was paused during the stream rebuild; leaving it to the user.", correlation);
                return true;
            }

            var session = _audioEndpointController.GetProcessSessionSnapshot(deviceId, AppleMediaAgentProcessName);
            // The agent's own session peak, NOT the endpoint master meter: other applications'
            // audio on the same device would otherwise confirm a rebuild that never happened.
            var peak = session.Peak ?? 0f;
            if (session.IsActive == true && peak > PlaybackRestorePeakThreshold)
            {
                _logger.Info($"Render stream rebuilt with audio {stopwatch.ElapsedMilliseconds} ms after the live format change; timeline={(state.TimelinePosition?.ToString() ?? "n/a")}, agentPeak={peak:F6}.", correlation);
                return true;
            }

            await Task.Delay(stopwatch.Elapsed < TimeSpan.FromSeconds(1)
                ? FastPlaybackPollInterval : StreamRebuildPollInterval, cancellationToken);
        }

        _logger.Warn($"Render stream did not rebuild within {StreamRebuildTimeout.TotalSeconds:0} s of the live format change.", correlation);
        return false;
    }


    private async Task<bool> TryRealignScheduleAfterRebuildAsync(
        string deviceId,
        long generation,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        var state = _mediaTransportController.GetPlaybackState();
        if (TryCapturePlaybackProbe(deviceId, state) is { } startProbe)
        {
            _logger.Verbose($"Intro-trace: realign start; {startProbe}.", correlation);
        }

        if (!state.IsPlaying)
        {
            // The user paused meanwhile — never play over them. Their next resume realigns
            // the schedule on its own.
            return true;
        }

        // Apple's Previous command restarts only after a few seconds. Keep the rebuilt stream
        // running (muted) until a safe position, then pause and restart the same recording.
        if (Settings.RewindAfterFormatSwitch && _mediaTransportController.MinimumRestartPosition > TimeSpan.Zero)
        {
            var ready = Stopwatch.StartNew();
            while (state.IsPlaying && state.TimelinePosition is { } position &&
                   position < _mediaTransportController.MinimumRestartPosition && ready.Elapsed < TimeSpan.FromSeconds(6))
            {
                await Task.Delay(FastPlaybackPollInterval, cancellationToken);
                state = _mediaTransportController.GetPlaybackState();
            }
            if (!state.IsPlaying) return true;
        }

        // Captured before the pause: the probe enumerates COM audio sessions and must not sit
        // inside the pause->delay->play window whose duration is exactly what this trace measures.
        var pauseProbe = TryCapturePlaybackProbe(deviceId, state);

        // Mark the pause as ours so a track arriving mid-realign inherits and resumes it.
        _transportPausedByCoordinator = await _mediaTransportController.TryPauseAsync(cancellationToken);
        if (!_transportPausedByCoordinator)
        {
            _logger.Info("Schedule realign pause was rejected; the end of the track may be cut short by the rebuild duration.", correlation);
            return true; // playback itself is healthy — keep it
        }

        if (pauseProbe is not null)
        {
            _logger.Verbose($"Intro-trace: realign pausing; probed before the pause: {pauseProbe}.", correlation);
        }

        await Task.Delay(ScheduleRealignSettleDelay, cancellationToken);
        await TryRewindIntroAsync(generation, correlation, cancellationToken);
        // Unmute BEFORE play. Waiting for a post-play peak while muted consumes the intro
        // again, particularly with a slow/quiet opening.
        var resumed = await ResumePlaybackAfterPauseAsync(null, cancellationToken);
        if (!resumed)
        {
            _logger.Warn("Schedule realign play failed; running recovery.", correlation);
            return false;
        }

        if (TryCapturePlaybackProbe(deviceId) is { } resumeProbe)
        {
            _logger.Verbose($"Intro-trace: realign resumed; {resumeProbe}.", correlation);
        }

        var restored = await ObservePlaybackRestoredAsync(deviceId, PlaybackRestoreObservationWindow, cancellationToken);
        _logger.Info(
            restored
                ? "Schedule realigned after the rebuild; playback resumed audibly."
                : "Schedule realign could not confirm audio; running recovery.",
            correlation);
        return restored;
    }

    private async Task<bool> ObservePlaybackRestoredAsync(string deviceId, TimeSpan observationWindow, CancellationToken cancellationToken)
    {
        var stopwatch = Stopwatch.StartNew();
        var baselinePosition = default(TimeSpan?);
        var sawPeak = false;
        var maxPeakValue = 0f;
        var lastPlaybackStatus = MediaTransportPlaybackStatus.Unknown;
        var lastTimelinePosition = default(TimeSpan?);
        var pausedSince = default(TimeSpan?);
        var pausedPosition = default(TimeSpan?);

        while (stopwatch.Elapsed < observationWindow)
        {
            cancellationToken.ThrowIfCancellationRequested();

            var playbackState = _mediaTransportController.GetPlaybackState();
            lastPlaybackStatus = playbackState.PlaybackStatus;
            lastTimelinePosition = playbackState.TimelinePosition;

            // A user pause must not be escalated, but one Paused read is not a user pause: Apple
            // Music's media session keeps reporting Paused for a moment after our own play command
            // (live-verified), and accepting that read declared dead renderers "recovered" and
            // left the track silent with no skip. Only a pause that holds, with the timeline
            // standing still, well after our last play is the user's.
            var stoppedByUser = !_transportPausedByCoordinator && playbackState.PlaybackStatus is
                MediaTransportPlaybackStatus.Paused or MediaTransportPlaybackStatus.Stopped or MediaTransportPlaybackStatus.Closed;
            if (stoppedByUser &&
                pausedSince is not null && pausedPosition is not null && playbackState.TimelinePosition is not null &&
                playbackState.TimelinePosition.Value - pausedPosition.Value >= TimelineAdvanceThreshold)
            {
                // The timeline moved, so the Paused status is stale rather than a real pause.
                stoppedByUser = false;
            }

            if (stoppedByUser)
            {
                pausedSince ??= stopwatch.Elapsed;
                pausedPosition ??= playbackState.TimelinePosition;
                if (stopwatch.Elapsed - pausedSince.Value >= UserPauseConfirmation &&
                    DateTimeOffset.UtcNow - _lastCoordinatorPlayUtc >= UserPauseConfirmation)
                {
                    _logger.Info("Playback was paused or stopped during restore observation; leaving it to the user.");
                    return true;
                }
            }
            else
            {
                pausedSince = null;
                pausedPosition = null;
            }

            if (baselinePosition is null && playbackState.TimelinePosition is not null)
            {
                baselinePosition = playbackState.TimelinePosition;
            }

            // The agent's own session peak, NOT the endpoint master meter: other applications'
            // audio on the same device falsely confirmed dead playback as restored (proven live,
            // with the timeline frozen at 0:00 while another app made the master meter move).
            var peakValue = _audioEndpointController.GetProcessSessionPeak(deviceId, AppleMediaAgentProcessName);
            var currentPeak = peakValue ?? 0f;
            if (currentPeak > maxPeakValue)
            {
                maxPeakValue = currentPeak;
            }

            if (currentPeak > PlaybackRestorePeakThreshold)
            {
                sawPeak = true;
            }

            var timelineAdvanced = baselinePosition is not null &&
                                   playbackState.TimelinePosition is not null &&
                                   playbackState.TimelinePosition.Value - baselinePosition.Value >= TimelineAdvanceThreshold;

            // Only a real audio peak proves playback restored. Apple Music advances its timeline
            // even when the render stream is dead (verified live: position moving, endpoint
            // unmuted, meter flat zero), so timeline advance alone must never confirm restore.
            if (playbackState.IsPlaying && sawPeak)
            {
                _logger.Info(
                    $"Playback restore confirmed: isPlaying={playbackState.IsPlaying}, sawPeak={sawPeak} (maxPeak={maxPeakValue:F6}), " +
                    $"timelineAdvanced={timelineAdvanced}, baseline={baselinePosition}, current={playbackState.TimelinePosition}.");
                return true;
            }

            await Task.Delay(stopwatch.Elapsed < TimeSpan.FromSeconds(1)
                ? FastPlaybackPollInterval : PlaybackRestorePollInterval, cancellationToken);
        }

        _logger.Warn(
            $"Playback restore observation timed out after {observationWindow.TotalSeconds:0.#}s: " +
            $"lastStatus={lastPlaybackStatus}, sawPeak={sawPeak} (maxPeak={maxPeakValue:F6}), " +
            $"baselinePosition={baselinePosition}, lastTimelinePosition={lastTimelinePosition}.");
        return false;
    }

    private async Task TryRewindIntroAsync(
        long generation,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        if (!Settings.RewindAfterFormatSwitch ||
            generation != Volatile.Read(ref _currentTrackGeneration) ||
            _introRewoundGeneration == generation)
        {
            return;
        }

        var accepted = await _mediaTransportController.TryRestartCurrentTrackAsync(_currentTrackKey ?? string.Empty, cancellationToken);
        if (accepted)
        {
            _introRewoundGeneration = generation;
        }
        _logger.Info(accepted
            ? "Confirmed restart at 0:00 after the format switch; unmuting before playback."
            : "Could not confirm a safe intro restart; resuming at the current position.", correlation);
        cancellationToken.ThrowIfCancellationRequested();
    }

    private async Task<bool> TryRecoverPlaybackWithNudgesAsync(
        string deviceId,
        string? targetDeviceName,
        long generation,
        TrackSnapshot? track,
        ResolvedAudioFormat? resolved,
        AudioFormatCandidate? verifiedDeviceFormat,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken,
        int maxNudges = MaxPlaybackRecoveryNudges,
        bool switchApplied = true,
        bool rewindIntro = true)
    {
        for (var nudge = 1; nudge <= maxNudges; nudge++)
        {
            if (cancellationToken.IsCancellationRequested)
            {
                _logger.Info("Playback recovery abandoned because a newer track superseded this one.", correlation);
                return false;
            }

            _logger.Warn($"Playback restore unconfirmed; starting recovery nudge {nudge}/{maxNudges} (pause→play cycle).", correlation);
            PublishStatusIfCurrent(generation, new SwitchingStatus("Switching: Recovering playback", targetDeviceName, track, resolved, verifiedDeviceFormat, null));

            // A failed pause here is expected when GSMTC has already fallen back to Paused
            // (IsPauseEnabled goes false); the follow-up play is still worth attempting.
            var paused = await _mediaTransportController.TryPauseAsync(cancellationToken);
            _transportPausedByCoordinator |= paused;
            if (!paused)
            {
                _logger.Info($"Recovery nudge {nudge}/{maxNudges}: pause command was rejected; continuing with play.", correlation);
            }

            await Task.Delay(PlaybackRecoveryNudgeDelay, cancellationToken);

            if (paused && switchApplied && rewindIntro && Settings.RewindAfterFormatSwitch)
            {
                await TryRewindIntroAsync(generation, correlation, cancellationToken);
            }

            if (nudge == maxNudges)
            {
                // Final escalation: plain pause/play cycles sometimes cannot revive a render
                // stream killed by the device format change, but a timeline operation forces
                // Apple Music to rebuild its playback pipeline (a track change always recovers
                // it; a seek is the closest non-destructive equivalent). The timeline is frozen
                // in this state, so seeking to the current position loses nothing.
                // A post-switch intro rewind already supplied the timeline operation. Avoid
                // issuing a second seek (which can buffer the track again).
                var seekPosition = _mediaTransportController.GetPlaybackState().TimelinePosition ?? TimeSpan.Zero;
                if (_introRewoundGeneration != generation || !rewindIntro)
                {
                    var seeked = await _mediaTransportController.TryChangePlaybackPositionAsync(seekPosition, cancellationToken);
                    _logger.Info(
                        seeked
                            ? $"Recovery nudge {nudge}/{maxNudges}: seeked to {seekPosition} to force a playback pipeline rebuild."
                            : $"Recovery nudge {nudge}/{maxNudges}: seek to {seekPosition} was rejected; continuing with play.",
                        correlation);
                }
            }

            var resumed = await ResumePlaybackAfterPauseAsync(targetDeviceName, cancellationToken);
            if (!resumed)
            {
                _logger.Warn($"Recovery nudge {nudge}/{maxNudges}: play command failed.", correlation);
                continue;
            }

            if (await ObservePlaybackRestoredAsync(deviceId, PlaybackRecoveryObservationWindow, cancellationToken))
            {
                _logger.Info($"Playback recovered after nudge {nudge}/{maxNudges}.", correlation);
                _recentRecoveryFailures.Clear();
                _lastRecoverySkipWasNoSwitchStall = false;
                return true;
            }
        }

        _logger.Warn($"Playback recovery gave up after {maxNudges} nudge(s).", correlation);

        if (cancellationToken.IsCancellationRequested)
        {
            return false;
        }

        if (!switchApplied)
        {
            // No format switch was applied, so this is not switch-induced renderer damage —
            // Apple Music simply never started the track. Before giving the song up, try once
            // more in place with a longer settle than the nudge loop uses: some of these
            // recover on a second attempt, and skipping costs the user the song outright.
            if (await TryPatientRetryAsync(deviceId, correlation, cancellationToken))
            {
                return true;
            }

            // Still nothing. Restarting Apple Music would not help and must not be primed
            // either: these stalls never count toward the cascade threshold. Skip forward only,
            // and once a cluster is underway relax the cooldown so consecutive dead tracks are
            // skipped through quickly instead of stranding the queue in silence.
            var cooldown = _lastRecoverySkipWasNoSwitchStall
                ? ConsecutiveNoSwitchStallSkipCooldown
                : RecoverySkipCooldown;
            await TryEscalateSkipNextAsync(cooldown, isNoSwitchStall: true, correlation, cancellationToken);
            return false;
        }

        // Repeated failed recoveries in a short window mean the renderer itself is degraded —
        // skipping would just move the wedge to the next track (proven live). Restart Apple
        // Music instead: the only cure ever observed for that state.
        RecordRecoveryFailure();
        if (ShouldEscalateToAppleMusicRestart())
        {
            var restarted = await TryRestartAppleMusicEscalationAsync(
                deviceId, targetDeviceName, generation, track, resolved, verifiedDeviceFormat, correlation, cancellationToken);
            if (restarted)
            {
                _recentRecoveryFailures.Clear();
                _lastRecoverySkipWasNoSwitchStall = false;
                return true;
            }

            // The restart ran (or failed); skipping on top of it would not help.
            return false;
        }

        // Hard-wedged renderer: nudges cannot revive it, but a track change always rebuilds
        // Apple Music's playback pipeline. Skip forward (bounded by a cooldown so a persistent
        // wedge can never runaway-skip through the queue). The resulting track change supersedes
        // this processing and the next track is handled — and health-checked — normally.
        await TryEscalateSkipNextAsync(RecoverySkipCooldown, isNoSwitchStall: false, correlation, cancellationToken);
        return false;
    }

    /// <summary>
    /// Last chance for a track Apple Music never started: one pause / longer settle / play cycle.
    /// The nudge loop's 400 ms settle is tuned for reviving a wedged renderer mid-stream; a track
    /// that never loaded needs Apple Music to redo the load, which takes longer. Runs at most once
    /// per track (a cluster of unplayable tracks must not each pay the extra wait twice) and is
    /// deliberately seek-free — see the skip-previous warning on the restart path.
    /// </summary>
    private async Task<bool> TryPatientRetryAsync(
        string deviceId,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        if (Volatile.Read(ref _patientRetryUsedForTrack))
        {
            return false;
        }

        Volatile.Write(ref _patientRetryUsedForTrack, true);
        _logger.Info("Track never started; retrying it in place before skipping.", correlation);

        await _mediaTransportController.TryPauseAsync(cancellationToken);
        await Task.Delay(PatientRetrySettleDelay, cancellationToken);
        if (!await ResumePlaybackAfterPauseAsync(deviceId, cancellationToken))
        {
            return false;
        }

        if (!await ObservePlaybackRestoredAsync(deviceId, PatientRetryObservationWindow, cancellationToken))
        {
            _logger.Warn("In-place retry did not start the track either.", correlation);
            return false;
        }

        _logger.Info("In-place retry started the track; keeping it instead of skipping.", correlation);
        _recentRecoveryFailures.Clear();
        _lastRecoverySkipWasNoSwitchStall = false;
        return true;
    }

    private async Task TryEscalateSkipNextAsync(
        TimeSpan cooldown,
        bool isNoSwitchStall,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        if (DateTimeOffset.UtcNow - _lastRecoverySkipUtc < cooldown)
        {
            _logger.Warn("Skipping the skip-next escalation: a recovery skip already fired within the cooldown window.", correlation);
            return;
        }

        _lastRecoverySkipUtc = DateTimeOffset.UtcNow;
        _lastRecoverySkipWasNoSwitchStall = isNoSwitchStall;
        var skipped = await _mediaTransportController.TrySkipNextAsync(cancellationToken);
        _logger.Warn(
            skipped
                ? "Recovery escalated: skipped to the next track to force Apple Music to rebuild its playback pipeline."
                : "Recovery escalation failed: the skip-next command was rejected.",
            correlation);
    }

    private void RecordRecoveryFailure()
    {
        var cutoff = DateTimeOffset.UtcNow - CascadeFailureWindow;
        _recentRecoveryFailures.RemoveAll(timestamp => timestamp < cutoff);
        _recentRecoveryFailures.Add(DateTimeOffset.UtcNow);
    }

    private bool ShouldEscalateToAppleMusicRestart()
    {
        if (_appleMusicProcessController is null || !Settings.RestartAppleMusicOnPlaybackFailure)
        {
            return false;
        }

        if (DateTimeOffset.UtcNow - _lastAppleMusicRestartUtc < AppleMusicRestartCooldown)
        {
            return false;
        }

        return _recentRecoveryFailures.Count >= CascadeFailureThreshold;
    }

    private async Task<bool> TryRestartAppleMusicEscalationAsync(
        string deviceId,
        string? targetDeviceName,
        long generation,
        TrackSnapshot? track,
        ResolvedAudioFormat? resolved,
        AudioFormatCandidate? verifiedDeviceFormat,
        DiagnosticsLogger.LogCorrelation correlation,
        CancellationToken cancellationToken)
    {
        _lastAppleMusicRestartUtc = DateTimeOffset.UtcNow;
        _logger.Warn(
            $"Recovery escalated: {_recentRecoveryFailures.Count} failed recoveries within {CascadeFailureWindow.TotalMinutes:0} minutes — restarting Apple Music to rebuild its degraded renderer.",
            correlation);
        PublishStatusIfCurrent(generation, new SwitchingStatus(
            "Switching: Restarting Apple Music", targetDeviceName, track, resolved, verifiedDeviceFormat,
            "Playback wedged repeatedly; restarting Apple Music to recover."));

        // Our pause bookkeeping is void once the process dies.
        _transportPausedByCoordinator = false;

        var restarted = await _appleMusicProcessController!.TryRestartAsync(cancellationToken);
        if (!restarted)
        {
            _logger.Warn("Apple Music restart escalation failed: the app could not be restarted.", correlation);
            return false;
        }

        var sessionDeadline = DateTimeOffset.UtcNow + PostRestartSessionTimeout;
        while (_mediaTransportController.GetPlaybackState().PlaybackStatus == MediaTransportPlaybackStatus.Unknown)
        {
            if (DateTimeOffset.UtcNow >= sessionDeadline)
            {
                _logger.Warn("Apple Music restarted but its media session did not reappear; leaving playback to the user.", correlation);
                PublishRestartedButNotResumed(generation, targetDeviceName, track, resolved, verifiedDeviceFormat);
                return false;
            }

            await Task.Delay(PostRestartSessionPollInterval, cancellationToken);
        }

        await Task.Delay(PostRestartPlayDelay, cancellationToken);

        var resumed = await ResumePlaybackAfterPauseAsync(targetDeviceName, cancellationToken);
        var restored = resumed && await ObservePlaybackRestoredAsync(deviceId, PostRestartRestoreObservationWindow, cancellationToken);
        if (restored)
        {
            _logger.Info("Apple Music restarted and playback recovered.", correlation);
            PublishStatusIfCurrent(generation, new SwitchingStatus(
                "Switching: Playback restored", targetDeviceName, track, resolved, verifiedDeviceFormat,
                "Apple Music was restarted to recover playback."));
        }
        else
        {
            // Apple Music does not restore its play queue across restarts (platform limitation,
            // verified live), so a healthy-but-silent outcome is the expected common case here.
            // The renderer is fixed; the user just has to start the music again.
            _logger.Warn("Apple Music restarted with a healthy renderer, but it cannot restore its play queue; the user must press Play.", correlation);
            PublishRestartedButNotResumed(generation, targetDeviceName, track, resolved, verifiedDeviceFormat);
        }

        return restored;
    }

    private void PublishRestartedButNotResumed(
        long generation,
        string? targetDeviceName,
        TrackSnapshot? track,
        ResolvedAudioFormat? resolved,
        AudioFormatCandidate? verifiedDeviceFormat)
    {
        Volatile.Write(ref _suppressWatchdogUntilNextTrack, true);
        PublishStatusIfCurrent(generation, new SwitchingStatus(
            "Switching: Apple Music restarted", targetDeviceName, track, resolved, verifiedDeviceFormat,
            "Apple Music was restarted after repeated playback failures. Press Play in Apple Music to resume your music."));
    }

    private void PublishStatus(SwitchingStatus status) => StatusChanged?.Invoke(this, status);

    private (long Generation, CancellationToken CancellationToken) BeginTrackProcessing(TrackSnapshot track)
    {
        lock (_processingSync)
        {
            var supersededGeneration = _currentTrackGeneration;
            var supersededTrackKey = _currentTrackKey;

            _currentTrackGeneration++;
            var generation = _currentTrackGeneration;
            _currentTrackCts?.Cancel();
            _currentTrackCts?.Dispose();
            if (!string.IsNullOrWhiteSpace(supersededTrackKey))
            {
                _logger.Info(
                    $"Canceling superseded track processing because {track.UniqueKey} arrived next.",
                    new DiagnosticsLogger.LogCorrelation(supersededGeneration, supersededTrackKey));
            }

            _currentTrackCts = new CancellationTokenSource();
            _currentTrackKey = track.UniqueKey;
            Volatile.Write(ref _deferredTrack, null);
            Volatile.Write(ref _suppressWatchdogUntilNextTrack, false);
            Volatile.Write(ref _currentTrackSwitchApplied, false);
            Volatile.Write(ref _patientRetryUsedForTrack, false);
            _logger.Info(
                string.IsNullOrWhiteSpace(supersededTrackKey)
                    ? "Starting track processing."
                    : $"Starting track processing. Supersedes {supersededTrackKey}.",
                new DiagnosticsLogger.LogCorrelation(generation, track.UniqueKey));
            return (generation, _currentTrackCts.Token);
        }
    }

    private void CancelCurrentTrackProcessing()
    {
        lock (_processingSync)
        {
            _currentTrackCts?.Cancel();
            _currentTrackCts?.Dispose();
            _currentTrackCts = null;
            _currentTrackKey = null;
        }
    }

    private void TrackTaskStarted(Task task)
    {
        lock (_activeTaskSync)
        {
            _activeTrackTasks.Add(task);
        }
    }

    private void TrackTaskCompleted(Task task)
    {
        lock (_activeTaskSync)
        {
            _activeTrackTasks.Remove(task);
        }
    }

    private async Task AwaitActiveTrackTasksAsync()
    {
        Task[] tasks;
        lock (_activeTaskSync)
        {
            tasks = _activeTrackTasks.ToArray();
        }

        if (tasks.Length == 0)
        {
            return;
        }

        try
        {
            await Task.WhenAll(tasks);
        }
        catch (OperationCanceledException)
        {
            // Tasks are canceled as part of disposal — expected.
        }
        catch (Exception)
        {
            // Background task failures do not propagate through DisposeAsync; the app is shutting down.
        }
    }

    private void PublishStatusIfCurrent(long generation, SwitchingStatus status)
    {
        if (generation != Volatile.Read(ref _currentTrackGeneration))
        {
            return;
        }

        PublishStatus(status);
    }

    private Task<ResolvedAudioFormat?> ResolveFormatAsync(TrackSnapshot track, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        var correction = TrackFormatCorrection.Resolve(Settings.TrackFormatCorrections, track);
        if (correction is not null)
        {
            _logger.Info($"Using user-verified native format for '{track.Title}': {correction.BitDepth}/{correction.SampleRateHz}; bypassing the web catalog/cache.");
            return Task.FromResult<ResolvedAudioFormat?>(correction);
        }
        return _resolverChain.ResolveAsync(track, cancellationToken);
    }

    private void MaybeScheduleCacheVerification(TrackSnapshot track, ResolvedAudioFormat resolved)
    {
        var entry = resolved.CachedCatalogEntry;
        if (_formatCacheVerificationService is null ||
            entry is null ||
            !FormatCacheVerificationService.IsVerificationDue(entry, Settings.FormatCacheRefreshDays))
        {
            return;
        }

        Task task;
        lock (_cacheVerificationSync)
        {
            if (_cacheVerificationStopping || _activeCacheVerifications.ContainsKey(entry.UniqueKey))
            {
                return;
            }

            task = PublishCacheVerificationResultAsync(
                _formatCacheVerificationService,
                track,
                entry,
                _cacheVerificationLifetimeCts.Token);
            _activeCacheVerifications.Add(entry.UniqueKey, task);
        }

        _ = task.ContinueWith(
            _ => CacheVerificationCompleted(entry.UniqueKey, task),
            CancellationToken.None,
            TaskContinuationOptions.ExecuteSynchronously,
            TaskScheduler.Default);
    }

    private async Task PublishCacheVerificationResultAsync(
        FormatCacheVerificationService verificationService,
        TrackSnapshot track,
        FormatCacheEntry entry,
        CancellationToken cancellationToken)
    {
        try
        {
            var update = await verificationService.VerifyAsync(track, entry, cancellationToken);
            if (update is not null && !cancellationToken.IsCancellationRequested)
            {
                FormatCacheUpdated?.Invoke(this, update);
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            // Coordinator disposal cancels outstanding cache verification.
        }
        catch (Exception ex)
        {
            _logger.Warn($"Format cache verification task failed for {track.UniqueKey}: {ex.Message}");
        }
    }

    private void CacheVerificationCompleted(string uniqueKey, Task task)
    {
        lock (_cacheVerificationSync)
        {
            if (_activeCacheVerifications.TryGetValue(uniqueKey, out var current) &&
                ReferenceEquals(current, task))
            {
                _activeCacheVerifications.Remove(uniqueKey);
            }
        }
    }

    private static async Task AwaitCacheVerificationTasksAsync(Task[] tasks)
    {
        if (tasks.Length == 0)
        {
            return;
        }

        try
        {
            await Task.WhenAll(tasks);
        }
        catch
        {
            // Each owned task observes and logs its own failure before completing.
        }
    }

    private AudioDeviceInfo? GetCurrentTargetDevice()
        => DeviceTargetingPolicy.GetCurrentTargetDevice(Settings, _audioEndpointController);

    private ResolvedTrackDecision EvaluateResolvedFormat(AudioDeviceInfo targetDevice, ResolvedAudioFormat resolved)
    {
        var currentDeviceFormat = _audioEndpointController.GetCurrentDeviceFormat(targetDevice.Id);
        var currentMixFormat = _audioEndpointController.GetCurrentMixFormat(targetDevice.Id);
        var supportedFormats = _audioEndpointController.GetSupportedFormats(targetDevice.Id);
        var supportedFormatDescriptions = supportedFormats
            .Select(format =>
            {
                var description = _audioEndpointController.DescribeSupportedFormat(targetDevice.Id, format);
                return description is null ? format.DisplayName : $"{format.DisplayName} [{description}]";
            })
            .ToList();
        _logger.Info(
            $"Target device {targetDevice.FriendlyName}: requested={resolved.BitDepth}/{resolved.SampleRateHz}, " +
            $"deviceFormat={(currentDeviceFormat?.DisplayName ?? "unknown")}, mixFormat={(currentMixFormat?.DisplayName ?? "unknown")}, " +
            $"supported={(supportedFormatDescriptions.Count == 0 ? "none" : string.Join(", ", supportedFormatDescriptions))}.");

        // Only measured/catalog-resolved formats reach selection. Undetermined quality-tier
        // markers are handled earlier and never force the endpoint to a guessed rate.
        var selectedFormat = FormatSelectionPolicy.SelectBest(
            resolved,
            currentDeviceFormat,
            supportedFormats,
            Settings.SwitchBitDepth,
            Settings.DefaultBitDepth,
            Settings.PreferClosestSampleRateMultiple,
            Settings.AllowedSampleRates,
            Settings.AllowedBitDepths);

        if (selectedFormat is not null)
        {
            return new ResolvedTrackDecision(currentDeviceFormat, currentMixFormat, selectedFormat, null);
        }

        var failureReason = $"No supported shared-mode formats were detected for the requested format {resolved.BitDepth}/{resolved.SampleRateHz / 1000.0:0.###}.";
        return new ResolvedTrackDecision(currentDeviceFormat, currentMixFormat, null, failureReason);
    }

    private async Task<(bool ResumeAttempted, string? FailureReason)> ResumeIfNeededAsync(
        bool pausedPlayback,
        bool resumeAttempted,
        string? targetDeviceName,
        string? failureReason,
        CancellationToken cancellationToken)
    {
        if (!pausedPlayback || resumeAttempted)
        {
            return (resumeAttempted, failureReason);
        }

        var resumed = await ResumePlaybackAfterPauseAsync(targetDeviceName, cancellationToken);
        if (!resumed)
        {
            failureReason = CombineFailureReason(failureReason, "Apple Music could not be resumed automatically.");
        }

        return (true, failureReason);
    }

    private static string CombineFailureReason(string? existing, string addition)
    {
        if (string.IsNullOrWhiteSpace(existing))
        {
            return addition;
        }

        return $"{existing} {addition}";
    }

    
    
    private static DiagnosticsLogger.LogCorrelation CreateCorrelation(long generation, TrackSnapshot track) =>
        new(generation, track.UniqueKey);

    private static string DescribeStage(TrackProcessingStage stage) =>
        stage switch
        {
            TrackProcessingStage.BeforeLockAcquisition => "lock acquisition",
            TrackProcessingStage.TrackChangePause => "track-change pause",
            TrackProcessingStage.ResolvingFormat => "format resolution",
            TrackProcessingStage.PauseBeforeSwitch => "pause settle delay",
            TrackProcessingStage.DeviceReadyWait => "device-ready wait",
            TrackProcessingStage.ResumeAfterSwitch => "playback resume",
            TrackProcessingStage.PlaybackRestoreObservation => "playback restore observation",
            TrackProcessingStage.PlaybackRecovery => "playback recovery",
            _ => "track processing",
        };

    private enum TrackProcessingStage
    {
        BeforeLockAcquisition,
        TrackChangePause,
        ResolvingFormat,
        PauseBeforeSwitch,
        DeviceReadyWait,
        ResumeAfterSwitch,
        PlaybackRestoreObservation,
        PlaybackRecovery,
    }

    private enum PlaybackHealthOutcome
    {
        // Playback is rendering (or not playing at all) — nothing to do.
        Healthy,

        // The zombie signature was detected and the recovery nudges revived playback.
        Recovered,

        // The zombie signature was detected but recovery did not restore audio.
        RecoveryFailed,
    }




    private sealed record DeviceReadyWaitResult(bool IsReady, AudioFormatCandidate? VerifiedFormat);

    private sealed record ResolvedTrackDecision(
        AudioFormatCandidate? CurrentDeviceFormat,
        AudioFormatCandidate? CurrentMixFormat,
        AudioFormatCandidate? SelectedFormat,
        string? FailureReason);
}

public sealed record FormatRestoreResult(bool Succeeded, string Message, AudioFormatCandidate? VerifiedFormat);
