using WindowsLosslessSwitcher.Abstractions;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class SwitchingCoordinatorTests
{
    private static readonly AudioDeviceInfo DefaultDevice = new("default-device", "USB DAC", true);
    private static readonly AudioFormatCandidate CurrentFormat = new(44100, 16, 2);
    private static readonly AudioFormatCandidate FallbackFormat = new(48000, 24, 2);
    private static readonly AudioFormatCandidate LosslessFormat = new(96000, 24, 2);
    // Generous enough for the full switch path: sustained stream gate (1.5 s) + pause + modeled
    // post-pause hold (2.2 s) + release-stability window (0.75 s) + settle + restore observation.
    private static readonly TimeSpan DefaultTimeout = TimeSpan.FromSeconds(12);

    // Recovery tests run the real 4 s restore-observation window plus nudge cycles (~13 s worst case).
    private static readonly TimeSpan RecoveryTimeout = TimeSpan.FromSeconds(30);

    [Fact]
    public async Task NativeMode_TrackChangesAndResumeNeverStartCatalogWriterOrTransportRecovery()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat]);
        var resolves = 0;
        var resolver = new DelegateResolver((_, _) =>
        {
            resolves++;
            return Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat));
        });
        var logger = new DiagnosticsLogger(Path.Combine(Path.GetTempPath(), Guid.NewGuid().ToString("N")));
        var coordinator = new SwitchingCoordinator(tracks, transport, new ResolverChain([resolver]), endpoint, logger,
            nativeBoundaryMode: true);
        try
        {
            await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
            for (var i = 0; i < 10; i++)
            {
                tracks.RaiseTrackChanged(CreateTrack($"Native recording {i}"));
                tracks.RaisePlaybackResumed();
            }
            coordinator.GetCurrentTargetDeviceCapabilities(forceRefresh: true);
            Assert.Equal(0, resolves);
            Assert.Equal(0, endpoint.TryApplyFormatCallCount);
            Assert.Empty(endpoint.MuteCalls);
            Assert.Equal(0, transport.GetPlaybackStateCallCount);
            Assert.Equal(0, transport.PauseCallCount);
            Assert.Equal(0, transport.PlayCallCount);
        }
        finally { await coordinator.DisposeAsync(); }
        Assert.True(tracks.Disposed);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task TrackChange_MutesResolutionOnlyForIntroReplay_AndReleasesMuteOnFailure(bool replayIntro)
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat]);
        var resolver = new BlockingResolver(mediaTransportController);
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var failedStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: Failed");

        var settings = CreateSettings();
        settings.RewindAfterFormatSwitch = replayIntro;
        await coordinator.StartAsync(settings, CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        // Replay mode suppresses the preview before resolution; the renderer keeps running.
        await resolver.ResolveStarted.WaitAsync(DefaultTimeout);
        Assert.Equal(replayIntro ? new[] { true } : [], audioEndpointController.MuteCalls);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, resolver.PauseCallCountWhenResolveStarted);

        resolver.Release(null);

        var finalStatus = await failedStatusTask.WaitAsync(DefaultTimeout);
        Assert.Equal("No format resolver returned a result.", finalStatus.FailureReason);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
        Assert.Equal(replayIntro ? new[] { true, false } : [], audioEndpointController.MuteCalls);
    }

    [Fact]
    public async Task IntroRewind_WhenUserPausesAfterResume_DoesNotRunAnotherRecovery()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat]) { MasterPeakValue = 0.01f };
        // The first state read after play models a user pause, after the play command itself
        // succeeded. It must be observed as user intent rather than as a dead renderer.
        transport.PlayInvoked = () => transport.PlaybackStatusSequence.Enqueue(MediaTransportPlaybackStatus.Paused);
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
        var restored = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        tracks.RaiseTrackChanged(CreateTrack());
        await restored.WaitAsync(DefaultTimeout);

        Assert.Equal(1, transport.PlayCallCount);
        Assert.Equal(1, transport.PauseCallCount);
        Assert.Equal([TimeSpan.Zero], transport.SeekPositions);
        Assert.Equal(0, transport.SkipNextCallCount);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task TrackChange_WhenResolvedFormatIsAlreadyActive_DoesNotTouchTransport(bool replayIntro)
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat]);
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.FailureReason == "Target format already active.");

        var settings = CreateSettings();
        settings.RewindAfterFormatSwitch = replayIntro;
        await coordinator.StartAsync(settings, CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.Empty(audioEndpointController.MuteCalls);
        Assert.Equal("Resolver: CatalogManifest", finalStatus.ResolverStatusText);
        Assert.Equal(CurrentFormat, finalStatus.AppliedFormat);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
        Assert.Empty(mediaTransportController.SeekPositions);
    }

    [Fact]
    public async Task TrackChange_WhenResolverReturnsNull_DoesNotTouchTransport()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat]);
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(null));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: Failed");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.Equal("No format resolver returned a result.", finalStatus.FailureReason);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task TrackChange_WhenFormatMustChange_AppliesItLiveWithoutTouchingTransport()
    {
        // The format is applied while the stream actively renders (muted): the media agent
        // rebuilds the invalidated stream on its own, so no pause/resume command is ever sent.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.True(finalStatus.WasFormatChanged);
        Assert.Equal(LosslessFormat, finalStatus.AppliedFormat);
        // Exactly one muted pause/play after the rebuild: it realigns the audio with the
        // timeline so the rebuild duration is not cut off the END of the track.
        Assert.Equal(1, mediaTransportController.PauseCallCount);
        Assert.Equal(1, mediaTransportController.PlayCallCount);
        Assert.Equal([TimeSpan.Zero], mediaTransportController.SeekPositions);
        Assert.Equal(TimeSpan.Zero, mediaTransportController.TimelinePosition);
        // Seek within the track; do not create a skip-previous track transition.
        Assert.Equal(0, mediaTransportController.SkipPreviousCallCount);
        Assert.Equal(1, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task TrackChange_WhenLocalFileResultsInFormatChange_AppliesItLikeCatalogManifest()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat, AudioFormatSource.LocalFile)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.True(finalStatus.WasFormatChanged);
        Assert.Equal(LosslessFormat, finalStatus.AppliedFormat);
        Assert.Equal(1, mediaTransportController.PauseCallCount); // schedule realign
        Assert.Equal(1, mediaTransportController.PlayCallCount);
        Assert.Equal(1, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task TrackChange_WhenUserPausesDuringRebuild_LeavesPlaybackAlone()
    {
        // The user pauses while the rebuilt stream is still coming up: the coordinator must not
        // run recovery (which would override the pause) and must not restart the track.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f, // no audio (paused)
        };
        var applied = false;
        audioEndpointController.ApplyInvoked = () =>
        {
            applied = true;
            mediaTransportController.IsPlaying = false; // user pauses right at the switch
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.True(applied);
        Assert.True(finalStatus.WasFormatChanged);
        Assert.Equal(0, mediaTransportController.PlayCallCount); // the user's pause is respected
        Assert.Empty(mediaTransportController.SeekPositions);
        Assert.Equal(0, mediaTransportController.SkipPreviousCallCount); // no restart while paused
    }

    [Fact]
    public async Task TierFallback_WhenDeviceDiffers_KeepsDeviceAndReportsUndetermined()
    {
        // A quality-tier guess must never cause an artificial rate change (#3/#4).
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, FallbackFormat])
        {
            MasterPeakValue = 0.01f,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(FallbackFormat, AudioFormatSource.TierFallback)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: Rate undetermined");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.False(finalStatus.WasFormatChanged);
        Assert.Equal(CurrentFormat, finalStatus.AppliedFormat);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Contains("undetermined", finalStatus.FailureReason);
    }

    [Fact]
    public async Task TierFallback_WhenTierAlreadyActive_DoesNotTouchTransportOrDevice()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, FallbackFormat, [CurrentFormat, FallbackFormat]);
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(FallbackFormat, AudioFormatSource.TierFallback)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: Rate undetermined");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.Equal("Resolver: Rate undetermined", finalStatus.ResolverStatusText);
        Assert.False(finalStatus.WasFormatChanged);
        Assert.Equal(FallbackFormat, finalStatus.AppliedFormat);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task TrackChange_WhenRestoreObservationFails_RecoversAfterOneNudge()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        // Endpoint stays silent after resume (zombie playback: status Playing, no audio,
        // timeline frozen) until the nudge's play lands, when audio starts flowing.
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
        };
        mediaTransportController.PlayInvoked = () =>
        {
            if (mediaTransportController.PlayCallCount >= 2)
            {
                audioEndpointController.MasterPeakValue = 0.01f;
            }
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        // The initial restore observation runs its full 4 s window before the nudge fires.
        var finalStatus = await finalStatusTask.WaitAsync(RecoveryTimeout);
        Assert.True(finalStatus.WasFormatChanged);
        Assert.Equal(LosslessFormat, finalStatus.AppliedFormat);
        Assert.Equal(2, mediaTransportController.PauseCallCount);
        Assert.Equal(2, mediaTransportController.PlayCallCount);
        Assert.Equal(1, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task TrackChange_WhenRecoveryNudgesExhausted_ReportsUnconfirmedRestart()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        // Endpoint never produces audio again — every nudge fails.
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(RecoveryTimeout);
        Assert.True(finalStatus.WasFormatChanged);
        Assert.Equal(LosslessFormat, finalStatus.AppliedFormat);
        Assert.Equal(2, mediaTransportController.PauseCallCount); // one per nudge
        Assert.Equal(2, mediaTransportController.PlayCallCount); // one per nudge
        Assert.Equal(1, mediaTransportController.ChangePlaybackPositionCallCount); // final-nudge seek escalation
        Assert.Equal(1, mediaTransportController.SkipNextCallCount); // hard wedge → skip-next escalation
        Assert.Equal(1, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task RecoveryNudge_WhenStatusLagsBehindPlay_DoesNotMistakeItForAUserPause()
    {
        // Regression for a live-proven false recovery: right after the nudge's play command,
        // Apple Music's media session still reported Paused for a moment. That read was taken as
        // the user pausing, the dead renderer was declared "recovered", and the track stayed
        // silent with the skip escalation never reached.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        mediaTransportController.PlayInvoked = () =>
        {
            mediaTransportController.PlaybackStatusSequence.Clear();
            mediaTransportController.PlaybackStatusSequence.Enqueue(MediaTransportPlaybackStatus.Paused);
            mediaTransportController.PlaybackStatusSequence.Enqueue(MediaTransportPlaybackStatus.Paused);
            mediaTransportController.PlaybackStatusSequence.Enqueue(MediaTransportPlaybackStatus.Playing);
        };
        // The renderer never produces audio again.
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(RecoveryTimeout);
        Assert.True(finalStatus.WasFormatChanged);
        Assert.Equal(2, mediaTransportController.PlayCallCount); // both nudges ran
        Assert.Equal(1, mediaTransportController.SkipNextCallCount); // escalated, not falsely recovered
    }

    [Fact]
    public async Task OtherAppsAudio_NeverConfirmsDeadPlaybackAsRestored()
    {
        // Regression for a live-proven false positive: another application playing audio on the
        // same device made the endpoint MASTER meter read a peak while Apple Music's renderer
        // was dead, so every recovery "confirmed" restore and the zombie persisted forever.
        // All confirmations must read the media agent's own session peak instead.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.5f,            // another app is loud on the device…
            ProcessSessionPeakOverride = 0f,   // …but Apple Music renders NOTHING
            RenderSessionActiveProvider = () => true,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        // The rebuild observation and every recovery nudge must FAIL to confirm (the agent
        // produces no audio), ending in the skip-next escalation — never a false "restored".
        var finalStatus = await finalStatusTask.WaitAsync(RecoveryTimeout);
        Assert.True(finalStatus.WasFormatChanged);
        Assert.Equal(1, audioEndpointController.TryApplyFormatCallCount);
        Assert.Equal(1, mediaTransportController.SkipNextCallCount); // escalated, not falsely recovered
        Assert.Equal(0, mediaTransportController.SkipPreviousCallCount); // no track restart on unconfirmed audio
    }

    [Fact]
    public async Task TrackChange_WhenPaused_DefersUntilResumeAndThenRestarts()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController
        {
            IsPlaying = false,
        };
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var deferred = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: Deferred until playback");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        await deferred.WaitAsync(DefaultTimeout);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
        Assert.Empty(audioEndpointController.MuteCalls);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.WasFormatChanged);
        mediaTransportController.IsPlaying = true;
        audioEndpointController.MasterPeakValue = 0.01f;
        trackSource.RaisePlaybackResumed();
        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.Equal(LosslessFormat, finalStatus.AppliedFormat);
        Assert.Equal(1, audioEndpointController.TryApplyFormatCallCount);
        Assert.Equal([TimeSpan.Zero], mediaTransportController.SeekPositions);
    }

    [Fact]
    public async Task TrackChange_WhenPausedButPeakLingers_DefersWithoutOverridingPause()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController
        {
            IsPlaying = false,
        };
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            // Buffered peaks can linger after a user pause. Respect transport intent.
            MasterPeakValue = 0.05f,
            RenderSessionActiveProvider = () => true,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: Deferred until playback");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.False(finalStatus.WasFormatChanged);
        Assert.Equal(CurrentFormat, finalStatus.AppliedFormat);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Equal(0, mediaTransportController.SkipPreviousCallCount); // transport not playing — no restart
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task UserPausesDuringResolution_DefersAndDoesNotAutoResume()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
        };
        // The user pauses while resolving. Neither change the dormant stream nor resume it.
        var resolver = new DelegateResolver((_, _) =>
        {
            mediaTransportController.IsPlaying = false;
            return Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat));
        });
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: Deferred until playback");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.False(finalStatus.WasFormatChanged);
        Assert.Equal(CurrentFormat, finalStatus.AppliedFormat);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount); // user's pause is respected
        Assert.False(mediaTransportController.IsPlaying);
    }

    [Fact]
    public async Task NoSwitchStall_WhenInPlaceRetryStartsTheTrack_KeepsItInsteadOfSkipping()
    {
        // A track Apple Music never started, that DOES start on a second attempt: the patient
        // retry must rescue it so the user keeps the song.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var renderActive = false;
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            RenderSessionActiveProvider = () => renderActive,
            MasterPeakValue = 0f,
        };

        // The second play (the patient retry's) is the one that finally loads the track.
        var playCount = 0;
        mediaTransportController.PlayInvoked = () =>
        {
            playCount++;
            if (playCount >= 2)
            {
                renderActive = true;
                audioEndpointController.MasterPeakValue = 0.05f;
                audioEndpointController.ProcessSessionPeakOverride = 0.05f;
            }
        };

        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var recovered = WaitForStatusAsync(
            coordinator,
            status => status.FailureReason?.Contains("stalled and was recovered automatically") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
        trackSource.RaiseTrackChanged(CreateTrack());

        await recovered.WaitAsync(RecoveryTimeout);
        Assert.Equal(0, mediaTransportController.SkipNextCallCount); // the song was kept, not skipped
    }

    [Fact]
    public async Task TrackChange_WhenRenderStreamNeverActivates_SkipsSwitchToAvoidZombie()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            // Transport says playing, but the media agent never starts rendering — the wedged
            // state where applying a format change would zombie playback.
            RenderSessionActiveProvider = () => false,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("Render stream not active") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        // The activation gate runs its full 4 s window, then the health check confirms the
        // stall and runs the recovery nudges (which cannot succeed here — the stream never
        // comes back) before the final status is published.
        var finalStatus = await finalStatusTask.WaitAsync(RecoveryTimeout);
        Assert.False(finalStatus.WasFormatChanged);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount); // never switched into the bad state
        // One no-switch recovery nudge, then the in-place patient retry — both pause/play cycles.
        Assert.Equal(2, mediaTransportController.PauseCallCount);
        Assert.Equal(2, mediaTransportController.PlayCallCount);
        Assert.Equal(1, mediaTransportController.SkipNextCallCount); // still exactly one skip escalation
        Assert.Contains("could not be recovered", finalStatus.FailureReason);
    }

    [Fact]
    public async Task AlreadyActiveTrack_WhenPlayingWithNoRenderStream_RecoversWithNudges()
    {
        // The rapid-skip zombie: Apple Music wedges on its own (no switch involved) — SMTC
        // reports Playing but the media agent never starts a render stream. The no-switch
        // health check must detect the stall and revive playback with the recovery nudges.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
        };
        var streamAlive = false;
        audioEndpointController.RenderSessionActiveProvider = () => streamAlive;
        mediaTransportController.PlayInvoked = () =>
        {
            streamAlive = true; // the nudge play revives the render stream
            audioEndpointController.MasterPeakValue = 0.01f;
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("recovered automatically") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(RecoveryTimeout);
        Assert.Contains("Target format already active.", finalStatus.FailureReason);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount); // no switch was needed
        Assert.Equal(1, mediaTransportController.PauseCallCount); // one nudge revived playback
        Assert.Equal(1, mediaTransportController.PlayCallCount);
        Assert.Equal(0, mediaTransportController.SkipNextCallCount); // no escalation when nudges succeed
        Assert.True(mediaTransportController.IsPlaying);
    }

    [Fact]
    public async Task Watchdog_DetectsMidTrackStall_AndRecovers()
    {
        // A track passes its processing-time health check, then Apple Music wedges LATER,
        // mid-track (proven live: dead 0:00 playback minutes after a clean track change).
        // The continuous watchdog must notice and revive playback with no track change at all.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
        };
        var streamAlive = true;
        audioEndpointController.RenderSessionActiveProvider = () => streamAlive && mediaTransportController.IsPlaying;
        mediaTransportController.PlayInvoked = () =>
        {
            streamAlive = true; // the nudge play revives the render stream
            audioEndpointController.MasterPeakValue = 0.01f;
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var processedTask = WaitForStatusAsync(coordinator, status => status.FailureReason == "Target format already active.");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());
        await processedTask.WaitAsync(DefaultTimeout);
        Assert.Equal(0, mediaTransportController.PauseCallCount); // processed healthy, untouched

        // Mid-track wedge strikes AFTER processing finished.
        var recoveringTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Recovering playback");
        streamAlive = false;

        await recoveringTask.WaitAsync(RecoveryTimeout); // watchdog noticed the stall on its own

        // Give the nudge a moment to complete, then verify playback was revived.
        var deadline = DateTimeOffset.UtcNow + TimeSpan.FromSeconds(10);
        while (DateTimeOffset.UtcNow < deadline && (!streamAlive || !mediaTransportController.IsPlaying))
        {
            await Task.Delay(200);
        }

        Assert.True(streamAlive);
        Assert.True(mediaTransportController.IsPlaying);
        Assert.Equal(1, mediaTransportController.PauseCallCount); // one watchdog nudge
        Assert.Equal(1, mediaTransportController.PlayCallCount);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task RecoverySkipEscalation_AfterAppliedSwitch_FiresOnceThenHonorsCooldown()
    {
        // Two tracks in a row wedged BY an applied switch: the first failed recovery escalates
        // to a skip-next; the second, inside the full cooldown window, must NOT skip again —
        // the wedge is renderer damage, and skipping just moves it forward through the queue.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f, // the switch invalidates the stream and audio never returns
        };
        var resolver = CreateAlternatingFormatResolver();
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var firstFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());
        await firstFailure.WaitAsync(RecoveryTimeout);
        Assert.Equal(1, mediaTransportController.SkipNextCallCount);

        var secondFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));
        await secondFailure.WaitAsync(RecoveryTimeout);

        Assert.Equal(1, mediaTransportController.SkipNextCallCount); // cooldown blocked a second skip
    }

    [Fact]
    public async Task ConsecutiveNoSwitchStalls_RelaxSkipCooldownAndSkipThrough()
    {
        // A cluster of tracks Apple Music itself cannot play (renderer never starts, no switch
        // applied): each stall already costs ~15 s of detection, so holding the full skip
        // cooldown between them would strand the queue in silence. Consecutive no-switch
        // stalls relax the cooldown and the cluster is skipped through quickly.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
            RenderSessionActiveProvider = () => false, // renderer never comes up on any track
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var firstFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not be recovered") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());
        await firstFailure.WaitAsync(RecoveryTimeout);
        Assert.Equal(1, mediaTransportController.SkipNextCallCount);

        var secondFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not be recovered") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));
        await secondFailure.WaitAsync(RecoveryTimeout);

        Assert.Equal(2, mediaTransportController.SkipNextCallCount); // relaxed cooldown let the cluster move on
    }

    [Fact]
    public async Task CascadeOfRecoveryFailures_AfterAppliedSwitches_RestartsAppleMusic_AndRecovers()
    {
        // Three failed recoveries in a short window, each on a track whose SWITCH wedged the
        // renderer = the degraded-renderer cascade, where nudges never work and skipping just
        // moves the wedge forward. The coordinator must restart Apple Music (the only known
        // cure), confirm audio, and reset its cascade tracking.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f, // every applied switch kills the stream's audio for good
        };
        var reviveOnNextPlay = false;
        var processController = new TestAppleMusicProcessController
        {
            RestartInvoked = () => reviveOnNextPlay = true, // a fresh Apple Music renders again
        };
        mediaTransportController.PlayInvoked = () =>
        {
            if (reviveOnNextPlay)
            {
                reviveOnNextPlay = false;
                audioEndpointController.MasterPeakValue = 0.01f;
            }
        };
        var resolver = CreateAlternatingFormatResolver();
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver, processController);
        var firstFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        // Wedge 1: nudges fail -> failure #1 -> below the cascade threshold -> skip-next.
        trackSource.RaiseTrackChanged(CreateTrack());
        await firstFailure.WaitAsync(RecoveryTimeout);
        Assert.Equal(0, processController.RestartCallCount);
        Assert.Equal(1, mediaTransportController.SkipNextCallCount);

        // Wedge 2: failure #2 — still below the threshold; the skip cooldown blocks another skip.
        var secondFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));
        await secondFailure.WaitAsync(RecoveryTimeout);
        Assert.Equal(0, processController.RestartCallCount);

        // Wedge 3: failure #3 within the window -> cascade -> restart -> playback recovers.
        var recovered = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("was restarted to recover playback") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Third Track"));
        await recovered.WaitAsync(RecoveryTimeout);
        Assert.Equal(1, processController.RestartCallCount);

        // Wedge 4: the restart cleared the cascade state and its cooldown is active, so this
        // failure is #1 again -> no second restart.
        audioEndpointController.MasterPeakValue = 0f;
        var fourthFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Fourth Track"));
        await fourthFailure.WaitAsync(RecoveryTimeout);
        Assert.Equal(1, processController.RestartCallCount);
    }

    [Fact]
    public async Task RestartEscalation_WhenDisabledInSettings_NeverRestarts()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f, // every applied switch wedges the renderer for good
        };
        var processController = new TestAppleMusicProcessController();
        var resolver = CreateAlternatingFormatResolver();
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver, processController);
        var firstFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);

        var settings = CreateSettings();
        settings.RestartAppleMusicOnPlaybackFailure = false;
        await coordinator.StartAsync(settings, CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());
        await firstFailure.WaitAsync(RecoveryTimeout);

        var secondFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));
        await secondFailure.WaitAsync(RecoveryTimeout);

        var thirdFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Third Track"));
        await thirdFailure.WaitAsync(RecoveryTimeout);

        Assert.Equal(0, processController.RestartCallCount); // toggle off — never restart, even past the threshold
        Assert.True(mediaTransportController.SkipNextCallCount >= 1); // skip escalations still run, bounded by their cooldown
    }

    [Fact]
    public async Task RestartEscalation_WhenRestartFails_ReportsFailureWithoutSkipping()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f, // every applied switch wedges the renderer for good
        };
        var processController = new TestAppleMusicProcessController { RestartResult = false };
        var resolver = CreateAlternatingFormatResolver();
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver, processController);
        var firstFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());
        await firstFailure.WaitAsync(RecoveryTimeout);

        var secondFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));
        await secondFailure.WaitAsync(RecoveryTimeout);

        var skipsBeforeRestart = mediaTransportController.SkipNextCallCount;
        var thirdFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not confirm audio") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Third Track"));
        await thirdFailure.WaitAsync(RecoveryTimeout);

        Assert.Equal(1, processController.RestartCallCount); // restart attempted on the third failure
        Assert.Equal(skipsBeforeRestart, mediaTransportController.SkipNextCallCount); // no skip stacked on the failed restart
    }

    [Fact]
    public async Task NoSwitchStalls_EscalateToSkipOnly_NeverAppleMusicRestart()
    {
        // Three consecutive stalls WITHOUT an applied switch — tracks Apple Music itself cannot
        // play (2026-07-31 incident: bad local files whose renderer never starts). These are not
        // switch-induced renderer damage, so even with the restart escalation enabled they must
        // never count toward the cascade threshold; each one skips forward instead.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f,
            RenderSessionActiveProvider = () => false, // the renderer never starts on any track
        };
        var processController = new TestAppleMusicProcessController();
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver, processController);
        var firstFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not be recovered") == true);

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None); // restart escalation enabled

        trackSource.RaiseTrackChanged(CreateTrack());
        await firstFailure.WaitAsync(RecoveryTimeout);

        var secondFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not be recovered") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));
        await secondFailure.WaitAsync(RecoveryTimeout);

        var thirdFailure = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("could not be recovered") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Third Track"));
        await thirdFailure.WaitAsync(RecoveryTimeout);

        Assert.Equal(0, processController.RestartCallCount); // three failures, but none switch-induced
        Assert.Equal(3, mediaTransportController.SkipNextCallCount); // every dead track skipped through
    }

    [Fact]
    public async Task SkippedSwitch_WhenRenderStreamNeverActivates_UnmutesImmediatelyNotAfterRecovery()
    {
        // A track Apple Music itself cannot play: the renderer never starts, so the gate skips
        // the format switch and recovery runs. The track-change mute must be released the moment
        // the switch is skipped — holding it through the ~20 s health-check + recovery window
        // would enforce silence even if the track's stream eventually came up.
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var streamAlive = true;
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f,
        };
        audioEndpointController.RenderSessionActiveProvider = () => streamAlive && mediaTransportController.IsPlaying;
        var resolver = CreateAlternatingFormatResolver();
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var firstRestored = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        // First track discovers and mutes its endpoint; the second uses the cached target.
        trackSource.RaiseTrackChanged(CreateTrack());
        await firstRestored.WaitAsync(DefaultTimeout);
        Assert.Equal([true, false], audioEndpointController.MuteCalls);
        audioEndpointController.MuteCalls.Clear();

        // Second track: the renderer never starts, so its switch is skipped.
        streamAlive = false;
        audioEndpointController.MasterPeakValue = 0f;
        bool? mutedWhenRecoveryPaused = null;
        mediaTransportController.PauseInvoked = () => mutedWhenRecoveryPaused ??= audioEndpointController.MasterMute;
        var skipStatus = WaitForStatusAsync(coordinator, status => status.FailureReason?.Contains("Render stream not active") == true);
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));
        await skipStatus.WaitAsync(RecoveryTimeout);

        // Intro replay may mute preparation, but a skipped switch must release it before recovery.
        Assert.Equal([true, false], audioEndpointController.MuteCalls);
        Assert.False(audioEndpointController.MasterMute);
        Assert.Equal(false, mutedWhenRecoveryPaused);
    }

    [Fact]
    public async Task AlreadyActiveTrack_WhenRenderStreamHealthy_DoesNotRunRecovery()
    {
        // Quiet-but-healthy playback keeps an ACTIVE render session, so the health check must
        // exit immediately without touching the transport (no false-positive nudges).
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0f, // silent intro — but the stream is running
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var finalStatusTask = WaitForStatusAsync(coordinator, status => status.FailureReason == "Target format already active.");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());

        var finalStatus = await finalStatusTask.WaitAsync(DefaultTimeout);
        Assert.Equal(0, mediaTransportController.PauseCallCount);
        Assert.Equal(0, mediaTransportController.PlayCallCount);
        Assert.Equal(0, audioEndpointController.TryApplyFormatCallCount);
    }

    [Fact]
    public async Task SecondTrack_MutesDeviceDuringSwitchAndUnmutesBeforeResume()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f, // master peak reads pre-mute, so audio confirms even muted
        };
        // Alternate between formats so both tracks trigger a switch.
        var resolver = new DelegateResolver((track, _) => Task.FromResult<ResolvedAudioFormat?>(
            CreateResolvedFormat(track.Title == "Track" ? LosslessFormat : CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var firstRestoredTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());
        await firstRestoredTask.WaitAsync(DefaultTimeout);

        Assert.Equal([true, false], audioEndpointController.MuteCalls);
        audioEndpointController.MuteCalls.Clear();

        var secondRestoredTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));

        await secondRestoredTask.WaitAsync(DefaultTimeout);
        // Intro replay stays muted through lookup, stream startup, and the device change.
        Assert.Equal([true, false], audioEndpointController.MuteCalls);
        Assert.False(audioEndpointController.MasterMute);
    }

    [Fact]
    public async Task SecondTrack_WhenDeviceMutedByUser_DoesNotTouchMute()
    {
        var trackSource = new TestTrackSource();
        var mediaTransportController = new TestMediaTransportController();
        var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f, // master peak reads pre-mute, so audio confirms even muted
            MasterMute = true,
        };
        var resolver = new DelegateResolver((track, _) => Task.FromResult<ResolvedAudioFormat?>(
            CreateResolvedFormat(track.Title == "Track" ? LosslessFormat : CurrentFormat)));
        await using var coordinator = CreateCoordinator(trackSource, mediaTransportController, audioEndpointController, resolver);
        var firstRestoredTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

        trackSource.RaiseTrackChanged(CreateTrack());
        await firstRestoredTask.WaitAsync(DefaultTimeout);

        var secondRestoredTask = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");
        trackSource.RaiseTrackChanged(CreateTrack("Second Track"));

        await secondRestoredTask.WaitAsync(DefaultTimeout);
        // The user muted the device themselves; the coordinator must never toggle it.
        Assert.Empty(audioEndpointController.MuteCalls);
        Assert.True(audioEndpointController.MasterMute);
    }

    [Fact]
    public async Task TrackChange_WhenFormatCached_VerifiesCacheAndFiresUpdateEventIfStale()
    {
        var track = CreateTrack();
        var directory = CreateTemporaryDirectoryPath();

        try
        {
            var logger = new DiagnosticsLogger(directory);
            var cacheStore = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var cacheKey = FormatCacheKey.Create("us", track);
            var originalFormat = CreateResolvedFormat(CurrentFormat, AudioFormatSource.CatalogManifest, "song-123");
            Assert.True(cacheStore.Store(cacheKey, originalFormat, DateTimeOffset.UtcNow.AddDays(-40)));
            Assert.True(cacheStore.TryGet(cacheKey, out var originalEntry));
            Assert.NotNull(originalEntry);

            var trackSource = new TestTrackSource();
            var mediaTransportController = new TestMediaTransportController();
            var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat]);
            var resolver = new FormatCacheResolver(cacheStore, logger);
            var updatedFormat = CreateResolvedFormat(LosslessFormat, AudioFormatSource.CatalogManifest, "song-123");
            var updatedResolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(updatedFormat));

            await using var coordinator = CreateCoordinator(
                trackSource,
                mediaTransportController,
                audioEndpointController,
                resolver,
                formatCacheStore: cacheStore,
                catalogResolverForCacheVerification: updatedResolver);
            var updateTask = new TaskCompletionSource<FormatCacheUpdateEventArgs>(TaskCreationOptions.RunContinuationsAsynchronously);
            coordinator.FormatCacheUpdated += (_, e) => updateTask.TrySetResult(e);
            var finalStatusTask = WaitForStatusAsync(
                coordinator,
                status => status.ResolverStatusText == "Resolver: CachedCatalog");

            await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
            trackSource.RaiseTrackChanged(track);
            await finalStatusTask.WaitAsync(DefaultTimeout);

            var update = await updateTask.Task.WaitAsync(DefaultTimeout);
            Assert.Equal(CurrentFormat.SampleRateHz, update.PreviousEntry.SampleRateHz);
            Assert.Equal(LosslessFormat.SampleRateHz, update.UpdatedFormat.SampleRateHz);
            Assert.Equal(track.Title, update.Track.Title);
            Assert.True(cacheStore.TryGet(cacheKey, out var updatedEntry));
            Assert.NotNull(updatedEntry);
            Assert.Equal(originalEntry.CachedAtUtc, updatedEntry.CachedAtUtc);
        }
        finally
        {
            DeleteDirectory(directory);
        }
    }

    [Fact]
    public async Task TrackChange_WhenSameStaleCacheKeyReplays_DeduplicatesVerification()
    {
        var track = CreateTrack();
        var directory = CreateTemporaryDirectoryPath();

        try
        {
            var logger = new DiagnosticsLogger(directory);
            var cacheStore = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var cacheKey = FormatCacheKey.Create("us", track);
            Assert.True(cacheStore.Store(
                cacheKey,
                CreateResolvedFormat(CurrentFormat, AudioFormatSource.CatalogManifest, "song-123"),
                DateTimeOffset.UtcNow.AddDays(-40)));

            var verificationStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
            var verificationResult = new TaskCompletionSource<ResolvedAudioFormat?>(TaskCreationOptions.RunContinuationsAsynchronously);
            var verificationCalls = 0;
            var verificationResolver = new DelegateResolver(async (_, cancellationToken) =>
            {
                Interlocked.Increment(ref verificationCalls);
                verificationStarted.TrySetResult();
                return await verificationResult.Task.WaitAsync(cancellationToken);
            });
            var trackSource = new TestTrackSource();
            var mediaTransportController = new TestMediaTransportController();
            var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat]);
            var resolver = new FormatCacheResolver(cacheStore, logger);

            await using var coordinator = CreateCoordinator(
                trackSource,
                mediaTransportController,
                audioEndpointController,
                resolver,
                formatCacheStore: cacheStore,
                catalogResolverForCacheVerification: verificationResolver);
            await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

            var firstStatus = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: CachedCatalog");
            trackSource.RaiseTrackChanged(track);
            await firstStatus.WaitAsync(DefaultTimeout);
            await verificationStarted.Task.WaitAsync(DefaultTimeout);

            var secondStatus = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: CachedCatalog");
            trackSource.RaiseTrackChanged(track);
            await secondStatus.WaitAsync(DefaultTimeout);

            Assert.Equal(1, Volatile.Read(ref verificationCalls));
            verificationResult.SetResult(CreateResolvedFormat(CurrentFormat, AudioFormatSource.CatalogManifest, "song-123"));
        }
        finally
        {
            DeleteDirectory(directory);
        }
    }

    [Fact]
    public async Task TrackChange_WhenCachedEntryIsFresh_SchedulesNoVerification()
    {
        // The refresh-days guard is the only thing standing between a cache hit and a background
        // Apple Music lookup on every playback; a settings-propagation regression here would be
        // invisible without this negative.
        var track = CreateTrack();
        var directory = CreateTemporaryDirectoryPath();

        try
        {
            var logger = new DiagnosticsLogger(directory);
            var cacheStore = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            Assert.True(cacheStore.Store(
                FormatCacheKey.Create("us", track),
                CreateResolvedFormat(CurrentFormat, AudioFormatSource.CatalogManifest, "song-123")));

            var verificationCalls = 0;
            var verificationResolver = new DelegateResolver((_, _) =>
            {
                Interlocked.Increment(ref verificationCalls);
                return Task.FromResult<ResolvedAudioFormat?>(null);
            });
            var trackSource = new TestTrackSource();
            var mediaTransportController = new TestMediaTransportController();
            var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat]);
            var resolver = new FormatCacheResolver(cacheStore, logger);

            await using var coordinator = CreateCoordinator(
                trackSource,
                mediaTransportController,
                audioEndpointController,
                resolver,
                formatCacheStore: cacheStore,
                catalogResolverForCacheVerification: verificationResolver);
            await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

            var status = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: CachedCatalog");
            trackSource.RaiseTrackChanged(track);
            await status.WaitAsync(DefaultTimeout);

            // Verification scheduling happens before the awaited status is published, so a zero
            // count here proves the fresh entry scheduled nothing rather than racing it.
            Assert.Equal(0, Volatile.Read(ref verificationCalls));
        }
        finally
        {
            DeleteDirectory(directory);
        }
    }

    [Fact]
    public async Task DisposeAsync_CancelsAndAwaitsCacheVerification()
    {
        var track = CreateTrack();
        var directory = CreateTemporaryDirectoryPath();
        SwitchingCoordinator? coordinator = null;

        try
        {
            var logger = new DiagnosticsLogger(directory);
            var cacheStore = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            Assert.True(cacheStore.Store(
                FormatCacheKey.Create("us", track),
                CreateResolvedFormat(CurrentFormat, AudioFormatSource.CatalogManifest, "song-123"),
                DateTimeOffset.UtcNow.AddDays(-40)));

            var verificationStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
            var verificationCanceled = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
            var verificationResolver = new DelegateResolver(async (_, cancellationToken) =>
            {
                verificationStarted.TrySetResult();
                try
                {
                    await Task.Delay(Timeout.InfiniteTimeSpan, cancellationToken);
                    return null;
                }
                catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
                {
                    verificationCanceled.TrySetResult();
                    throw;
                }
            });
            var trackSource = new TestTrackSource();
            var mediaTransportController = new TestMediaTransportController();
            var audioEndpointController = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat]);
            coordinator = CreateCoordinator(
                trackSource,
                mediaTransportController,
                audioEndpointController,
                new FormatCacheResolver(cacheStore, logger),
                formatCacheStore: cacheStore,
                catalogResolverForCacheVerification: verificationResolver);
            await coordinator.StartAsync(CreateSettings(), CancellationToken.None);

            var finalStatus = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Resolver: CachedCatalog");
            trackSource.RaiseTrackChanged(track);
            await finalStatus.WaitAsync(DefaultTimeout);
            await verificationStarted.Task.WaitAsync(DefaultTimeout);

            await coordinator.DisposeAsync();
            coordinator = null;

            await verificationCanceled.Task.WaitAsync(DefaultTimeout);
        }
        finally
        {
            if (coordinator is not null)
            {
                await coordinator.DisposeAsync();
            }

            DeleteDirectory(directory);
        }
    }

    [Theory]
    [InlineData(true, true)]
    [InlineData(false, true)]
    [InlineData(true, false)]
    public async Task IntroRewind_RespectsSettingAndSeekRejection_AndUnmutesBeforePlay(bool enabled, bool seekAccepted)
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController { SeekResult = seekAccepted };
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f,
        };
        bool? mutedAtSeek = null;
        bool? mutedAtPlay = null;
        transport.SeekInvoked = () => mutedAtSeek = endpoint.MasterMute;
        transport.PlayInvoked = () => mutedAtPlay = endpoint.MasterMute;
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        var settings = CreateSettings();
        settings.RewindAfterFormatSwitch = enabled;
        await coordinator.StartAsync(settings, CancellationToken.None);
        var restored = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        tracks.RaiseTrackChanged(CreateTrack());
        await restored.WaitAsync(DefaultTimeout);

        Assert.Equal(enabled ? 1 : 0, transport.ChangePlaybackPositionCallCount);
        if (enabled) Assert.True(mutedAtSeek);
        Assert.False(mutedAtPlay);
        Assert.Equal(enabled && seekAccepted ? TimeSpan.Zero : TimeSpan.FromSeconds(12), transport.TimelinePosition);
        Assert.Equal(0, transport.SkipPreviousCallCount);
        Assert.Equal(0, transport.SkipNextCallCount);
        Assert.True(transport.IsPlaying);
    }

    [Fact]
    public async Task IntroRewind_WhenResumeNeedsRecovery_DoesNotSeekTwice()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f,
        };
        transport.PlayInvoked = () => endpoint.MasterPeakValue = transport.PlayCallCount == 1 ? 0f : 0.01f;
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
        var restored = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        tracks.RaiseTrackChanged(CreateTrack());
        await restored.WaitAsync(RecoveryTimeout);

        Assert.Equal(2, transport.PlayCallCount);
        Assert.Equal([TimeSpan.Zero], transport.SeekPositions);
        Assert.False(endpoint.MasterMute);
    }

    [Fact]
    public async Task IntroRewind_WhenSupersededDuringPause_TransfersPauseWithoutSeekingNewTrack()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var paused = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        transport.PauseInvoked = () => paused.TrySetResult();
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f,
        };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
        tracks.RaiseTrackChanged(CreateTrack());
        await paused.Task.WaitAsync(DefaultTimeout);
        var successor = WaitForStatusAsync(coordinator, status => status.Track?.Title == "Successor" && status.FailureReason == "Target format already active.");

        tracks.RaiseTrackChanged(CreateTrack("Successor"));
        await successor.WaitAsync(DefaultTimeout);

        Assert.Empty(transport.SeekPositions);
        Assert.Equal(1, transport.PlayCallCount);
        Assert.True(transport.IsPlaying);
        Assert.False(endpoint.MasterMute);
    }

    [Fact]
    public async Task IntroRewind_WhenDisposedDuringPause_ResumesBeforeDisposingCommandSession()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var paused = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        transport.PauseInvoked = () => paused.TrySetResult();
        bool? sourceDisposedAtPlay = null;
        transport.PlayInvoked = () => sourceDisposedAtPlay = tracks.Disposed;
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat]) { MasterPeakValue = 0.01f };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat)));
        var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
        tracks.RaiseTrackChanged(CreateTrack());
        await paused.Task.WaitAsync(DefaultTimeout);

        await coordinator.DisposeAsync();

        Assert.False(sourceDisposedAtPlay);
        Assert.True(tracks.Disposed);
        Assert.True(transport.IsPlaying);
        Assert.False(endpoint.MasterMute);
        Assert.Empty(transport.SeekPositions);
    }

    [Fact]
    public async Task NativeCorrection_TakesPriorityOverCachedWebResult()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var endpoint = new TestAudioEndpointController(DefaultDevice, LosslessFormat, [FallbackFormat, LosslessFormat]);
        var catalogCalls = 0;
        var resolver = new DelegateResolver((_, _) => { catalogCalls++; return Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(FallbackFormat, AudioFormatSource.CachedCatalog)); });
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        var track = CreateTrack("Dirty Diana") with { Artist = "Michael Jackson", Album = "Number Ones" };
        var settings = CreateSettings();
        settings.TrackFormatCorrections = [TrackFormatCorrection.FromTrack(track, 96000, 24)];
        await coordinator.StartAsync(settings, CancellationToken.None);
        var completed = WaitForStatusAsync(coordinator, status => status.FailureReason == "Target format already active.");

        tracks.RaiseTrackChanged(track);
        var status = await completed.WaitAsync(DefaultTimeout);

        Assert.Equal(0, catalogCalls);
        Assert.Equal(96000, status.RequestedFormat!.SampleRateHz);
        Assert.Equal(AudioFormatSource.UserVerified, status.RequestedFormat.Source);
        Assert.Equal(LosslessFormat, status.AppliedFormat);
    }

    [Fact]
    public async Task SavingNativeCorrection_ReprocessesCurrentTrackWithoutWaitingForTrackChange()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var endpoint = new TestAudioEndpointController(DefaultDevice, FallbackFormat, [FallbackFormat, LosslessFormat]) { MasterPeakValue = 0.01f };
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(FallbackFormat, AudioFormatSource.CachedCatalog)));
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        var settings = CreateSettings();
        var track = CreateTrack("Dirty Diana") with { Artist = "Michael Jackson", Album = "Number Ones" };
        await coordinator.StartAsync(settings, CancellationToken.None);
        var first = WaitForStatusAsync(coordinator, status => status.FailureReason == "Target format already active.");
        tracks.RaiseTrackChanged(track);
        await first.WaitAsync(DefaultTimeout);

        settings.TrackFormatCorrections = [TrackFormatCorrection.FromTrack(track, 96000, 24)];
        coordinator.UpdateSettings(settings);
        var corrected = WaitForStatusAsync(coordinator, status => status.WasFormatChanged && status.RequestedFormat?.Source == AudioFormatSource.UserVerified);
        coordinator.ReprocessTrack(track);
        var final = await corrected.WaitAsync(DefaultTimeout);

        Assert.Equal(LosslessFormat, final.AppliedFormat);
        Assert.Equal(1, endpoint.TryApplyFormatCallCount);
    }

    [Theory]
    [InlineData(DeviceSelectionMode.FollowDefault, true, true, 0)]
    [InlineData(DeviceSelectionMode.FollowDefault, false, false, 0)]
    [InlineData(DeviceSelectionMode.PinnedDevice, true, true, 1)]
    [InlineData(DeviceSelectionMode.PinnedDevice, false, false, 1)]
    public async Task TargetSelection_UsesDefaultFastPathAndPreservesMissingPinnedDevice(
        DeviceSelectionMode mode, bool available, bool selected, int enumerations)
    {
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat])
        {
            DefaultDeviceUnavailable = mode == DeviceSelectionMode.FollowDefault && !available,
        };
        await using var coordinator = CreateCoordinator(new TestTrackSource(), new TestMediaTransportController(),
            endpoint, new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(null)));
        var settings = CreateSettings();
        settings.DeviceSelectionMode = mode;
        settings.PinnedDeviceId = available ? DefaultDevice.Id : "disconnected-device";
        coordinator.UpdateSettings(settings);

        var current = coordinator.GetCurrentTargetDeviceFormat();

        Assert.Equal(selected ? DefaultDevice.Id : null, current.DeviceId);
        Assert.Equal(enumerations, endpoint.GetRenderDevicesCallCount);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task IntroReplay_MutesBeforeLookupAndStreamGate_ThenUnmutesBeforePlay(bool replayIntro)
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat, LosslessFormat])
        {
            MasterPeakValue = 0.01f,
        };
        bool? mutedAtLookup = null;
        bool? mutedBeforeGate = null;
        bool? mutedAtPlay = null;
        var applied = false;
        endpoint.ApplyInvoked = () => applied = true;
        endpoint.RenderSessionActiveProvider = () =>
        {
            if (!applied) mutedBeforeGate = endpoint.MasterMute;
            return true;
        };
        transport.PlayInvoked = () => mutedAtPlay = endpoint.MasterMute;
        var resolver = new DelegateResolver((_, _) =>
        {
            mutedAtLookup = endpoint.MasterMute;
            return Task.FromResult<ResolvedAudioFormat?>(CreateResolvedFormat(LosslessFormat));
        });
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        var settings = CreateSettings();
        settings.RewindAfterFormatSwitch = replayIntro;
        await coordinator.StartAsync(settings, CancellationToken.None);
        var restored = WaitForStatusAsync(coordinator, status => status.ResolverStatusText == "Switching: Playback restored");

        tracks.RaiseTrackChanged(CreateTrack());
        await restored.WaitAsync(DefaultTimeout);

        Assert.False(mutedAtLookup); // synchronous result is inspected before deciding to mute
        Assert.Equal(replayIntro, mutedBeforeGate);
        Assert.False(mutedAtPlay);
        Assert.Equal(replayIntro ? new[] { TimeSpan.Zero } : [], transport.SeekPositions);
        Assert.Equal(0, endpoint.GetRenderDevicesCallCount);
    }

    [Fact]
    public async Task Issue2_ConsecutiveCachedMatchingTracksNeverMuteOrRestart()
    {
        var tracks = new TestTrackSource();
        var transport = new TestMediaTransportController();
        var endpoint = new TestAudioEndpointController(DefaultDevice, CurrentFormat, [CurrentFormat]);
        var resolver = new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(
            CreateResolvedFormat(CurrentFormat, AudioFormatSource.CachedCatalog)));
        await using var coordinator = CreateCoordinator(tracks, transport, endpoint, resolver);
        await coordinator.StartAsync(CreateSettings(), CancellationToken.None);
        foreach (var title in new[] { "First", "Second" })
        {
            var complete = WaitForStatusAsync(coordinator, status => status.Track?.Title == title && status.FailureReason == "Target format already active.");
            tracks.RaiseTrackChanged(CreateTrack(title));
            await complete.WaitAsync(DefaultTimeout);
        }

        Assert.Empty(endpoint.MuteCalls);
        Assert.Equal(0, endpoint.TryApplyFormatCallCount);
        Assert.Equal(0, transport.PauseCallCount);
        Assert.Equal(0, transport.PlayCallCount);
        Assert.Empty(transport.SeekPositions);
    }

    private static SwitchingCoordinator CreateCoordinator(
        TestTrackSource trackSource,
        TestMediaTransportController mediaTransportController,
        TestAudioEndpointController audioEndpointController,
        IFormatResolver resolver,
        TestAppleMusicProcessController? appleMusicProcessController = null,
        FormatCacheStore? formatCacheStore = null,
        IFormatResolver? catalogResolverForCacheVerification = null)
    {
        // Mirror reality by default: the media agent's render session is active while playing,
        // and keeps draining for a moment after a pause before going inactive.
        DateTimeOffset? inactiveSince = null;
        audioEndpointController.RenderSessionActiveProvider ??= () =>
        {
            if (mediaTransportController.IsPlaying)
            {
                inactiveSince = null;
                return true;
            }

            inactiveSince ??= DateTimeOffset.UtcNow;
            return DateTimeOffset.UtcNow - inactiveSince < TimeSpan.FromMilliseconds(2200);
        };
        var logger = new DiagnosticsLogger(Path.Combine(Path.GetTempPath(), Guid.NewGuid().ToString("N")));
        return new SwitchingCoordinator(
            trackSource,
            mediaTransportController,
            new ResolverChain([resolver]),
            audioEndpointController,
            logger,
            appleMusicProcessController,
            formatCacheStore,
            catalogResolverForCacheVerification);
    }

    private static AppSettings CreateSettings(AudioFormatCandidate? originalTargetFormat = null) =>
        new()
        {
            DeviceSelectionMode = DeviceSelectionMode.FollowDefault,
            SwitchBitDepth = true,
            OriginalTarget = originalTargetFormat is null
                ? null
                : new OriginalTargetSnapshot(
                    DefaultDevice.Id,
                    DefaultDevice.FriendlyName,
                    originalTargetFormat.SampleRateHz,
                    originalTargetFormat.BitDepth,
                    originalTargetFormat.Channels,
                    DateTimeOffset.UtcNow),
        };

    // Alternates the resolved format on each call so every consecutive track differs from the
    // device format left by the previous apply — i.e. every track attempts a real switch.
    private static DelegateResolver CreateAlternatingFormatResolver()
    {
        var resolveCount = 0;
        return new DelegateResolver((_, _) => Task.FromResult<ResolvedAudioFormat?>(
            CreateResolvedFormat(resolveCount++ % 2 == 0 ? LosslessFormat : CurrentFormat)));
    }

    private static TrackSnapshot CreateTrack(string title = "Track") =>
        new(
            "AppleMusic",
            null,
            title,
            "Artist",
            "Album",
            "test",
            DateTimeOffset.UtcNow);

    private static string CreateTemporaryDirectoryPath() =>
        Path.Combine(
            Path.GetTempPath(),
            "WindowsLosslessSwitcher.Tests",
            Guid.NewGuid().ToString("N"));

    private static void DeleteDirectory(string directory)
    {
        try
        {
            if (Directory.Exists(directory))
            {
                Directory.Delete(directory, recursive: true);
            }
        }
        catch (IOException)
        {
            // Cleanup failure (file briefly held by a scanner) must not fail a passing test.
        }
        catch (UnauthorizedAccessException)
        {
        }
    }

    private static ResolvedAudioFormat CreateResolvedFormat(
        AudioFormatCandidate format,
        AudioFormatSource source = AudioFormatSource.CatalogManifest,
        string? catalogSongId = null) =>
        new(
            format.SampleRateHz,
            format.BitDepth,
            source == AudioFormatSource.TierFallback ? ResolutionConfidence.Tier : ResolutionConfidence.Exact,
            source,
            $"{source}: {format.DisplayName}")
        {
            CatalogSongId = catalogSongId
        };

    private static Task<SwitchingStatus> WaitForStatusAsync(
        SwitchingCoordinator coordinator,
        Func<SwitchingStatus, bool> predicate)
    {
        var completionSource = new TaskCompletionSource<SwitchingStatus>(TaskCreationOptions.RunContinuationsAsynchronously);
        EventHandler<SwitchingStatus>? handler = null;
        handler = (_, status) =>
        {
            if (!predicate(status))
            {
                return;
            }

            coordinator.StatusChanged -= handler;
            completionSource.TrySetResult(status);
        };

        coordinator.StatusChanged += handler;
        return completionSource.Task;
    }

    private sealed class TestAppleMusicProcessController : IAppleMusicProcessController
    {
        public int RestartCallCount { get; private set; }

        public bool RestartResult { get; set; } = true;

        public Action? RestartInvoked { get; set; }

        public Task<bool> TryRestartAsync(CancellationToken cancellationToken)
        {
            RestartCallCount++;
            RestartInvoked?.Invoke();
            return Task.FromResult(RestartResult);
        }
    }

    private sealed class TestTrackSource : ITrackSource
    {
        public event EventHandler<TrackSnapshot>? TrackChanged;
        public event EventHandler? PlaybackResumed;
        public void RaisePlaybackResumed() => PlaybackResumed?.Invoke(this, EventArgs.Empty);

        public Task StartAsync(CancellationToken cancellationToken) => Task.CompletedTask;

        public bool Disposed { get; private set; }

        public ValueTask DisposeAsync()
        {
            Disposed = true;
            return ValueTask.CompletedTask;
        }

        public void RaiseTrackChanged(TrackSnapshot track) => TrackChanged?.Invoke(this, track);
    }

    private sealed class TestMediaTransportController : IMediaTransportController
    {
        public int PauseCallCount { get; private set; }

        public int PlayCallCount { get; private set; }

        public int TogglePlayPauseCallCount { get; private set; }

        public bool IsPlaying { get; set; } = true;

        public bool CanPause { get; set; } = true;

        public bool CanPlay { get; set; } = true;

        public bool PauseResult { get; set; } = true;

        public bool PlayResult { get; set; } = true;

        public bool TogglePlayPauseResult { get; set; }

        public int PlayFailuresBeforeSuccess { get; set; }

        public Action? PlayInvoked { get; set; }

        public Action? PauseInvoked { get; set; }

        public TimeSpan? TimelinePosition { get; set; } = TimeSpan.FromSeconds(12);

        public Queue<MediaTransportPlaybackStatus> PlaybackStatusSequence { get; } = new();

        public int GetPlaybackStateCallCount { get; private set; }

        public MediaTransportState GetPlaybackState()
        {
            GetPlaybackStateCallCount++;
            var status = PlaybackStatusSequence.Count switch
            {
                0 => IsPlaying ? MediaTransportPlaybackStatus.Playing : MediaTransportPlaybackStatus.Paused,
                1 => PlaybackStatusSequence.Peek(),
                _ => PlaybackStatusSequence.Dequeue(),
            };

            return new(
                status,
                CanPause,
                CanPlay,
                TimelinePosition,
                DateTimeOffset.UtcNow);
        }

        public Task<bool> TryPauseAsync(CancellationToken cancellationToken)
        {
            PauseCallCount++;
            PauseInvoked?.Invoke();
            if (PauseResult)
            {
                IsPlaying = false;
            }

            return Task.FromResult(PauseResult);
        }

        public Task<bool> TryPlayAsync(CancellationToken cancellationToken)
        {
            PlayCallCount++;
            PlayInvoked?.Invoke();
            if (PlayFailuresBeforeSuccess > 0)
            {
                PlayFailuresBeforeSuccess--;
                return Task.FromResult(false);
            }

            if (PlayResult)
            {
                IsPlaying = true;
            }

            return Task.FromResult(PlayResult);
        }


        public Task<bool> TryTogglePlayPauseAsync(CancellationToken cancellationToken)
        {
            TogglePlayPauseCallCount++;
            if (TogglePlayPauseResult)
            {
                IsPlaying = !IsPlaying;
            }

            return Task.FromResult(TogglePlayPauseResult);
        }

        public int ChangePlaybackPositionCallCount { get; private set; }

        public bool SeekResult { get; set; } = true;
        public Action? SeekInvoked { get; set; }
        public List<TimeSpan> SeekPositions { get; } = [];

        public Task<bool> TryChangePlaybackPositionAsync(TimeSpan position, CancellationToken cancellationToken)
        {
            ChangePlaybackPositionCallCount++;
            SeekPositions.Add(position);
            SeekInvoked?.Invoke();
            if (SeekResult) TimelinePosition = position;
            return Task.FromResult(SeekResult);
        }

        public int SkipPreviousCallCount { get; private set; }

        public bool SkipPreviousResult { get; set; } = true;

        public Task<bool> TrySkipPreviousAsync(CancellationToken cancellationToken)
        {
            SkipPreviousCallCount++;
            return Task.FromResult(SkipPreviousResult);
        }

        public int SkipNextCallCount { get; private set; }

        public Task<bool> TrySkipNextAsync(CancellationToken cancellationToken)
        {
            SkipNextCallCount++;
            return Task.FromResult(true);
        }
    }

    private sealed class TestAudioEndpointController : IAudioEndpointController
    {
        private readonly AudioDeviceInfo _defaultDevice;
        private readonly IReadOnlyList<AudioFormatCandidate> _supportedFormats;

        public TestAudioEndpointController(
            AudioDeviceInfo defaultDevice,
            AudioFormatCandidate currentDeviceFormat,
            IReadOnlyList<AudioFormatCandidate> supportedFormats)
        {
            _defaultDevice = defaultDevice;
            CurrentDeviceFormat = currentDeviceFormat;
            CurrentMixFormat = currentDeviceFormat;
            _supportedFormats = supportedFormats;
        }

        public int TryApplyFormatCallCount { get; private set; }

        public AudioFormatCandidate? CurrentDeviceFormat { get; private set; }

        public AudioFormatCandidate? CurrentMixFormat { get; private set; }

        public float? MasterPeakValue { get; set; }

        public Queue<float?> MasterPeakSequence { get; } = new();

        public int GetMasterPeakValueCallCount { get; private set; }

        public bool? MasterMute { get; set; } = false;

        public List<bool> MuteCalls { get; } = new();

        public Func<bool?>? RenderSessionActiveProvider { get; set; }

        public Queue<bool?> RenderSessionActiveSequence { get; } = new();

        public int IsProcessSessionActiveCallCount { get; private set; }

        public int GetRenderDevicesCallCount { get; private set; }

        public bool DefaultDeviceUnavailable { get; set; }

        public IReadOnlyList<AudioDeviceInfo> GetRenderDevices()
        {
            GetRenderDevicesCallCount++;
            return [_defaultDevice];
        }

        public AudioDeviceInfo? GetDefaultRenderDevice() => DefaultDeviceUnavailable ? null : _defaultDevice;

        public AudioFormatCandidate? GetCurrentDeviceFormat(string deviceId) => CurrentDeviceFormat;

        public AudioFormatCandidate? GetCurrentMixFormat(string deviceId) => CurrentMixFormat;

        public IReadOnlyList<AudioFormatCandidate> GetSupportedFormats(string deviceId, bool forceRefresh = false) => _supportedFormats;

        public string? DescribeSupportedFormat(string deviceId, AudioFormatCandidate format) => "shared-mode format";

        public string? GetLastApplyDiagnostics(string deviceId) => null;

        public string? GetLastProbeDiagnostics(string deviceId) => null;

        public float? GetMasterPeakValue(string deviceId)
        {
            GetMasterPeakValueCallCount++;
            return ReadPeak();
        }

        // When set, the per-process session peak diverges from the master peak — models other
        // applications playing audio on the device while Apple Music renders nothing.
        public float? ProcessSessionPeakOverride { get; set; }

        // In these tests the modeled peak IS Apple's audio by default, so the per-process
        // session peak reads the same source. (The production implementations differ: the
        // session peak excludes other applications' audio.)
        public float? GetProcessSessionPeak(string deviceId, string processName)
        {
            GetMasterPeakValueCallCount++;
            return ProcessSessionPeakOverride ?? ReadPeak();
        }

        private float? ReadPeak() =>
            MasterPeakSequence.Count switch
            {
                0 => MasterPeakValue,
                1 => MasterPeakSequence.Peek(),
                _ => MasterPeakSequence.Dequeue(),
            };

        public bool? IsProcessSessionActive(string deviceId, string processName)
        {
            IsProcessSessionActiveCallCount++;
            if (RenderSessionActiveSequence.Count > 0)
            {
                return RenderSessionActiveSequence.Count == 1
                    ? RenderSessionActiveSequence.Peek()
                    : RenderSessionActiveSequence.Dequeue();
            }

            return RenderSessionActiveProvider?.Invoke() ?? false;
        }

        public bool? GetMasterMute(string deviceId) => MasterMute;

        public bool TrySetMasterMute(string deviceId, bool muted)
        {
            MuteCalls.Add(muted);
            MasterMute = muted;
            return true;
        }

        public Action? ApplyInvoked { get; set; }

        public bool TryApplyFormat(
            string deviceId,
            AudioFormatCandidate format,
            out AudioFormatCandidate? verifiedDeviceFormat,
            out string failureReason)
        {
            TryApplyFormatCallCount++;
            ApplyInvoked?.Invoke();
            CurrentDeviceFormat = format;
            CurrentMixFormat = format;
            verifiedDeviceFormat = format;
            failureReason = string.Empty;
            return true;
        }
    }

    private sealed class DelegateResolver(Func<TrackSnapshot, CancellationToken, Task<ResolvedAudioFormat?>> resolveAsync) : IFormatResolver
    {
        public string Name => nameof(DelegateResolver);

        public Task<ResolvedAudioFormat?> ResolveAsync(TrackSnapshot track, CancellationToken cancellationToken) =>
            resolveAsync(track, cancellationToken);
    }

    private sealed class BlockingResolver(TestMediaTransportController mediaTransportController) : IFormatResolver
    {
        private readonly TaskCompletionSource<object?> _resolveStarted = new(TaskCreationOptions.RunContinuationsAsynchronously);
        private readonly TaskCompletionSource<ResolvedAudioFormat?> _resultSource = new(TaskCreationOptions.RunContinuationsAsynchronously);

        public string Name => nameof(BlockingResolver);

        public Task ResolveStarted => _resolveStarted.Task;

        public int PauseCallCountWhenResolveStarted { get; private set; }

        public async Task<ResolvedAudioFormat?> ResolveAsync(TrackSnapshot track, CancellationToken cancellationToken)
        {
            PauseCallCountWhenResolveStarted = mediaTransportController.PauseCallCount;
            _resolveStarted.TrySetResult(null);
            return await _resultSource.Task.WaitAsync(cancellationToken);
        }

        public void Release(ResolvedAudioFormat? result) => _resultSource.TrySetResult(result);
    }
}
