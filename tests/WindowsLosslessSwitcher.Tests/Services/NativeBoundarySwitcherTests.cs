using WindowsLosslessSwitcher.Abstractions;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class NativeBoundarySwitcherTests
{
    private static readonly NativeBoundaryRoute Route = new("endpoint", 1);
    private static readonly NativeBoundaryExpectation Expected = new(11, 22, 33, Route);
    private static NativeBoundaryEvent Event => new(NativeBoundarySwitcher.ProtocolVersion, 11, 22, 33, 1, 96000, 900, HoldId: 1234);
    private static readonly NativeBoundaryFormat Original = new(48000, 24, 2, 3);
    private static readonly NativeBoundaryFormat Target = new(96000, 24, 2, 3);

    public static IEnumerable<object[]> FormatMatrix()
    {
        foreach (var rate in new[] { 8000, 11025, 16000, 22050, 32000, 44100, 48000, 88200, 96000, 192000, 352800, 384000 })
        foreach (var depth in new[] { 16, 24, 32 })
        foreach (var channels in new[] { 1, 2, 6, 8 })
            yield return new object[] { rate, depth, channels };
    }

    [Theory]
    [MemberData(nameof(FormatMatrix))]
    public async Task ExactRateDepthAndChannelMatrix_VerifiesBothFormats(int rate, int depth, int channels)
    {
        var mask = channels switch { 1 => 4u, 2 => 3u, 6 => 63u, _ => 1599u };
        var original = new NativeBoundaryFormat(rate == 48000 ? 44100 : 48000, depth, channels, mask);
        var target = original with { RateHz = rate };
        var backend = new Backend(original, target);
        var result = await Switcher(backend).SwitchAsync(Event with { SourceRateHz = rate }, Expected);
        Assert.Equal(NativeBoundaryStatus.Verified, result.Status);
        Assert.True(result.VerifiedOutput);
        Assert.False(result.Unchanged);
        Assert.False(result.Converted);
        Assert.Equal(target, result.Output);
        Assert.Equal(new NativeBoundaryFormats(target, target), backend.Current);
        Assert.Equal(new[] { "validate", "capture", "validate", "journal", "validate", "apply", "read", "validate", "release" }, backend.Calls);
        Assert.Single(backend.Released);
        Assert.True(Assert.Single(backend.ReleaseVerification));
        Assert.False(result.SourceDepthKnown);
        Assert.Contains("Source depth unknown", result.Note);
        Assert.Contains("Elapsed", result.Note);
    }

    [Theory]
    [InlineData(192000, 96000, true)]
    [InlineData(176400, 88200, true)]
    [InlineData(192000, 48000, true)]
    [InlineData(176400, 44100, true)]
    [InlineData(96000, 48000, true)]
    [InlineData(96000, 44100, false)]
    [InlineData(44100, 48000, false)]
    [InlineData(48000, 96000, false)]
    [InlineData(88200, 48000, false)]
    [InlineData(96001, 48000, false)]
    [InlineData(0, 48000, false)]
    [InlineData(-96000, 48000, false)]
    public void Planner_OnlyExactOrIntegerDivisorNeverUpsamples(int sourceRate, int supportedRate, bool accepted)
    {
        var backend = new Backend(Original, Target with { RateHz = supportedRate });
        var plan = NativeBoundarySwitcher.Plan(Event with { SourceRateHz = sourceRate }, backend.Snapshot);
        Assert.Equal(accepted, plan is not null);
        if (accepted) Assert.Equal(supportedRate, plan!.RateHz);
    }

    [Fact]
    public void Planner_PrefersExactRateBeforeAnyHigherDepthDivisor()
    {
        var backend = new Backend(Original, Target with { Depth = 32 });
        backend.Snapshot = backend.Snapshot with { SupportedFormats = new[] { Original, Target with { Depth = 32 } }, AllowedRates = new[] { 48000, 96000 }, AllowedDepths = new[] { 24, 32 } };
        Assert.Equal(Target with { Depth = 32 }, NativeBoundarySwitcher.Plan(Event, backend.Snapshot));
    }

    [Theory]
    [InlineData("rate-empty")]
    [InlineData("depth-empty")]
    [InlineData("formats-empty")]
    [InlineData("rate-denied")]
    [InlineData("depth-denied")]
    [InlineData("channels")]
    [InlineData("mask")]
    [InlineData("current-layout")]
    [InlineData("device-depth")]
    public async Task StrictCapabilitiesNeverWidenOrReduceCurrentPrecision(string change)
    {
        var backend = new Backend();
        backend.Snapshot = change switch
        {
            "rate-empty" => backend.Snapshot with { AllowedRates = Array.Empty<int>() },
            "depth-empty" => backend.Snapshot with { AllowedDepths = Array.Empty<int>() },
            "formats-empty" => backend.Snapshot with { SupportedFormats = Array.Empty<NativeBoundaryFormat>() },
            "rate-denied" => backend.Snapshot with { AllowedRates = new[] { 44100 } },
            "depth-denied" => backend.Snapshot with { AllowedDepths = new[] { 16 } },
            "channels" => backend.Snapshot with { SupportedFormats = new[] { Target with { Channels = 6 } } },
            "mask" => backend.Snapshot with { SupportedFormats = new[] { Target with { ChannelMask = 63 } } },
            "current-layout" => backend.Snapshot with { Current = new(Original, Original with { ChannelMask = 4 }) },
            "device-depth" => backend.Snapshot with { Current = new(Original with { Depth = 32 }, Original) },
            _ => throw new ArgumentOutOfRangeException(nameof(change))
        };
        var result = await Switcher(backend).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Rejected, result.Status);
        Assert.True(result.Unchanged);
        Assert.DoesNotContain("apply", backend.Calls);
        Assert.Single(backend.Released);
        Assert.False(Assert.Single(backend.ReleaseVerification));
    }

    [Theory]
    [InlineData(false, "identity")]
    [InlineData(false, "deadline")]
    [InlineData(false, "cancel")]
    [InlineData(true, "identity")]
    [InlineData(true, "deadline")]
    [InlineData(true, "cancel")]
    public async Task MatchingReadbackDoesNotAuthorizeReleaseWhenFinalValidationFails(bool mutate, string failure)
    {
        ulong now = 1000;
        using var cancelled = new CancellationTokenSource();
        var backend = mutate ? new Backend() : new Backend(Target, Target);
        backend.OnRead = () =>
        {
            if (failure == "identity") backend.Live = false;
            else if (failure == "deadline") now = 1351;
            else cancelled.Cancel();
        };
        using var gate = new SemaphoreSlim(1, 1);

        var result = await new NativeBoundarySwitcher(backend, gate, () => now)
            .SwitchAsync(Event, Expected, cancelled.Token);

        Assert.False(result.VerifiedOutput);
        Assert.False(Assert.Single(backend.ReleaseVerification));
        Assert.Equal(Event, Assert.Single(backend.Released));
        Assert.Equal(mutate, backend.Calls.Contains("restore"));
        Assert.Equal(1, gate.CurrentCount);
    }

    [Theory]
    [InlineData(null, false, 24, false)]
    [InlineData(16, false, 24, false)]
    [InlineData(32, false, 24, false)]
    [InlineData(16, true, 24, true)]
    [InlineData(24, true, 24, true)]
    [InlineData(32, true, 32, true)]
    public async Task SourceDepthRequiresExplicitEvidenceAndPreservesPrecision(int? sourceDepth, bool evidence, int expectedDepth, bool known)
    {
        var backend = new Backend();
        backend.Snapshot = backend.Snapshot with { Current = new(Original, Original with { Depth = 32 }), SupportedFormats = new[] { Target, Target with { Depth = 32 } }, AllowedDepths = new[] { 24, 32 } };
        backend.Current = backend.Snapshot.Current;
        var result = await Switcher(backend).SwitchAsync(Event with { SourceDepth = sourceDepth, SourceDepthVerified = evidence }, Expected);
        Assert.Equal(expectedDepth, result.Output!.Depth);
        Assert.Equal(known, result.SourceDepthKnown);
    }

    [Theory]
    [InlineData("protocol")]
    [InlineData("nonce-zero")]
    [InlineData("nonce-mismatch")]
    [InlineData("pid-zero")]
    [InlineData("pid-mismatch")]
    [InlineData("created-zero")]
    [InlineData("created-mismatch")]
    [InlineData("epoch-zero")]
    [InlineData("future")]
    [InlineData("stale")]
    [InlineData("reserve")]
    [InlineData("bad-depth")]
    [InlineData("bad-rate")]
    public async Task InvalidEventsAlwaysReleaseExactHoldWithoutWriting(string change)
    {
        var boundary = change switch
        {
            "protocol" => Event with { ProtocolVersion = 11 },
            "nonce-zero" => Event with { SessionNonce = 0 },
            "nonce-mismatch" => Event with { SessionNonce = 12 },
            "pid-zero" => Event with { AgentPid = 0 },
            "pid-mismatch" => Event with { AgentPid = 23 },
            "created-zero" => Event with { AgentCreated = 0 },
            "created-mismatch" => Event with { AgentCreated = 34 },
            "epoch-zero" => Event with { Epoch = 0 },
            "future" => Event with { HeldSinceTickMs = 1001 },
            "stale" => Event with { HeldSinceTickMs = 499 },
            "reserve" => Event with { HeldSinceTickMs = 549 },
            "bad-depth" => Event with { SourceDepth = 20, SourceDepthVerified = true },
            _ => Event with { SourceRateHz = 96001 }
        };
        var backend = new Backend();
        var result = await Switcher(backend).SwitchAsync(boundary, Expected);
        Assert.Equal(NativeBoundaryStatus.Rejected, result.Status);
        Assert.True(result.Unchanged);
        Assert.Equal(new[] { "release" }, backend.Calls);
        Assert.Equal(boundary, Assert.Single(backend.Released));
    }

    [Theory]
    [InlineData("capture")]
    [InlineData("validate")]
    [InlineData("journal")]
    [InlineData("apply")]
    [InlineData("read")]
    public async Task ExceptionsReleaseAndPartialMutationRestoresBothOriginals(string throwAt)
    {
        var backend = new Backend { ThrowAt = throwAt };
        using var gate = new SemaphoreSlim(1, 1);
        var result = await Switcher(backend, gate).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Failed, result.Status);
        Assert.False(result.VerifiedOutput);
        Assert.True(result.Unchanged);
        Assert.Single(backend.Released);
        Assert.Equal(1, gate.CurrentCount);
        Assert.Equal(throwAt is "apply" or "read", backend.Calls.Contains("restore"));
        Assert.Equal(new NativeBoundaryFormats(Original, Original), backend.Current);
    }

    [Fact]
    public async Task FailedReadbackRestoresBothFormats()
    {
        var backend = new Backend { BadReadback = true };
        var result = await Switcher(backend).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Failed, result.Status);
        Assert.True(result.Unchanged);
        Assert.Contains("restore", backend.Calls);
        Assert.Equal(new NativeBoundaryFormats(Original, Original), backend.Current);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task RollbackFailureIsExplicitAndStillReleases(bool throws)
    {
        var backend = new Backend { BadReadback = true, RestoreSucceeds = false, ThrowOnRestore = throws };
        var result = await Switcher(backend).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.RollbackFailed, result.Status);
        Assert.False(result.Unchanged);
        Assert.False(result.VerifiedOutput);
        Assert.Single(backend.Released);
    }

    [Fact]
    public async Task ReleaseFailureStillReturnsWriterAndReportsVerifiedOutputSeparately()
    {
        var backend = new Backend { ThrowAt = "release" };
        using var gate = new SemaphoreSlim(1, 1);
        var result = await Switcher(backend, gate).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.ReleaseFailed, result.Status);
        Assert.True(result.VerifiedOutput);
        Assert.Equal(1, gate.CurrentCount);
    }

    [Fact]
    public async Task AlreadyMatchingOutputVerifiesWithoutJournalOrMutationAndReleases()
    {
        var backend = new Backend(Target, Target);
        var result = await Switcher(backend).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Unchanged, result.Status);
        Assert.True(result.VerifiedOutput);
        Assert.True(result.Unchanged);
        Assert.DoesNotContain("journal", backend.Calls);
        Assert.DoesNotContain("apply", backend.Calls);
        Assert.Single(backend.Released);
        Assert.True(Assert.Single(backend.ReleaseVerification));
    }

    [Fact]
    public async Task IntegerDivisorFallbackIsLabeledConverted()
    {
        var backend = new Backend(Original with { RateHz = 44100 }, Original);
        var result = await Switcher(backend).SwitchAsync(Event, Expected);
        Assert.True(result.VerifiedOutput);
        Assert.True(result.Converted);
        Assert.Contains("explicitly converted", result.Note);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task RouteOrHeldIdentityChangeAfterJournalPreventsMutation(bool snapshotRoute)
    {
        var backend = new Backend();
        if (snapshotRoute) backend.Snapshot = backend.Snapshot with { Route = Route with { Generation = 2 } };
        else backend.OnJournal = () => backend.Live = false;
        var result = await Switcher(backend).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Rejected, result.Status);
        Assert.DoesNotContain("apply", backend.Calls);
        Assert.Single(backend.Released);
    }

    [Fact]
    public async Task DeadlineConsumedByJournalPreventsWrite()
    {
        ulong now = 1000;
        var backend = new Backend { OnJournal = () => now = 1351 };
        var result = await new NativeBoundarySwitcher(backend, new SemaphoreSlim(1, 1), () => now).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Rejected, result.Status);
        Assert.DoesNotContain("apply", backend.Calls);
        Assert.Single(backend.Released);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task CancellationBeforeOrDuringMutationAlwaysReleasesAndRestoresIfNeeded(bool during)
    {
        using var cancelled = new CancellationTokenSource();
        var backend = new Backend();
        if (during) backend.OnApply = cancelled.Cancel;
        else cancelled.Cancel();
        var result = await Switcher(backend).SwitchAsync(Event, Expected, cancelled.Token);
        Assert.Equal(NativeBoundaryStatus.Cancelled, result.Status);
        Assert.True(result.Unchanged);
        Assert.Equal(during, backend.Calls.Contains("restore"));
        Assert.Single(backend.Released);
    }

    [Fact]
    public async Task BusyWriterWaitIsBoundedAndReleasesHeldEpoch()
    {
        using var gate = new SemaphoreSlim(0, 1);
        var backend = new Backend();
        var result = await Switcher(backend, gate).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.WriterBusy, result.Status);
        Assert.True(result.ElapsedMs < 2000);
        Assert.DoesNotContain("apply", backend.Calls);
        Assert.Single(backend.Released);
    }

    [Fact]
    public async Task DeadlineIsRecheckedAfterAcquiringSharedWriter()
    {
        using var gate = new SemaphoreSlim(0, 1);
        ulong now = 1000;
        var backend = new Backend();
        var pending = new NativeBoundarySwitcher(backend, gate, () => now).SwitchAsync(Event, Expected);
        now = 1351;
        gate.Release();
        var result = await pending;
        Assert.Equal(NativeBoundaryStatus.Rejected, result.Status);
        Assert.DoesNotContain("capture", backend.Calls);
        Assert.Single(backend.Released);
    }

    [Fact]
    public async Task NewerArrivalSupersedesPendingOlderHoldEvenIfQueueEpochIsLower()
    {
        using var gate = new SemaphoreSlim(0, 1);
        var backend = new Backend();
        var switcher = Switcher(backend, gate);
        var first = switcher.SwitchAsync(Event with { Epoch = 10, HoldId = 100 }, Expected);
        var second = switcher.SwitchAsync(Event with { Epoch = 2, HoldId = 200 }, Expected);
        gate.Release();
        var results = await Task.WhenAll(first, second);
        Assert.Equal(NativeBoundaryStatus.Rejected, results[0].Status);
        Assert.True(results[1].VerifiedOutput);
        Assert.Equal(2, backend.Released.Count);
        Assert.Equal(1, backend.Calls.Count(c => c == "apply"));
    }

    [Fact]
    public async Task ExactDuplicateHoldIsRejectedButFreshHoldForSameOrLowerEpochIsAccepted()
    {
        var backend = new Backend();
        var switcher = Switcher(backend);
        Assert.True((await switcher.SwitchAsync(Event with { Epoch = 10 }, Expected)).VerifiedOutput);
        Assert.Equal(NativeBoundaryStatus.Rejected, (await switcher.SwitchAsync(Event with { Epoch = 10 }, Expected)).Status);
        Assert.True((await switcher.SwitchAsync(Event with { Epoch = 10, HoldId = 2000 }, Expected)).VerifiedOutput);
        Assert.True((await switcher.SwitchAsync(Event with { Epoch = 2, HoldId = 3000 }, Expected)).VerifiedOutput);
        Assert.Equal(4, backend.Released.Count);
    }

    [Fact]
    public async Task NewSessionMayReuseEpochAndHoldId()
    {
        var backend = new Backend();
        var switcher = Switcher(backend);
        Assert.True((await switcher.SwitchAsync(Event, Expected)).VerifiedOutput);
        Assert.True((await switcher.SwitchAsync(Event with { SessionNonce = 100 }, Expected with { SessionNonce = 100 })).VerifiedOutput);
    }

    [Fact]
    public async Task MixPrecisionIsPreservedIndependentlyOfDevicePrecision()
    {
        var backend = new Backend();
        backend.Current = new(Original, Original with { Depth = 32 });
        backend.Snapshot = backend.Snapshot with { Current = backend.Current };
        var result = await Switcher(backend).SwitchAsync(Event, Expected);
        Assert.True(result.VerifiedOutput);
        Assert.Equal(Target, backend.Current.Device);
        Assert.Equal(Target with { Depth = 32 }, backend.Current.Mix);
    }

    [Fact]
    public async Task VerifiedSourcePrecisionAboveMixPrecisionIsRejected()
    {
        var backend = new Backend(Original, Target with { Depth = 32 });
        var result = await Switcher(backend).SwitchAsync(Event with { SourceDepth = 32, SourceDepthVerified = true }, Expected);
        Assert.Equal(NativeBoundaryStatus.Rejected, result.Status);
        Assert.DoesNotContain("apply", backend.Calls);
        Assert.Single(backend.Released);
    }
    [Fact]
    public async Task ExactFiftyMillisecondReserveIsAccepted()
    {
        var backend = new Backend();
        var result = await Switcher(backend).SwitchAsync(Event with { HeldSinceTickMs = 550 }, Expected);
        Assert.True(result.VerifiedOutput);
        Assert.Single(backend.Released);
    }

    [Fact]
    public async Task DeadlineExpiredDuringSetterRestoresBothOriginalsAndReleases()
    {
        ulong now = 1000;
        var backend = new Backend { OnApply = () => now = 1401 };
        var result = await new NativeBoundarySwitcher(backend, new SemaphoreSlim(1, 1), () => now).SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Failed, result.Status);
        Assert.True(result.Unchanged);
        Assert.Contains("restore", backend.Calls);
        Assert.Single(backend.Released);
    }

    [Fact]
    public async Task CancellationWhileWaitingDoesNotTakeWriterAndStillReleasesExactHold()
    {
        using var gate = new SemaphoreSlim(0, 1);
        using var cancelled = new CancellationTokenSource();
        var backend = new Backend();
        var pending = Switcher(backend, gate).SwitchAsync(Event, Expected, cancelled.Token);
        cancelled.Cancel();
        var result = await pending;
        Assert.Equal(NativeBoundaryStatus.Cancelled, result.Status);
        Assert.Equal(0, gate.CurrentCount);
        Assert.Equal(Event, Assert.Single(backend.Released));
        Assert.DoesNotContain("apply", backend.Calls);
    }

    [Fact]
    public async Task SupersededHoldDuringSetterRestoresBeforeNextWriterApplies()
    {
        var backend = new Backend();
        var switcher = Switcher(backend);
        Task<NativeBoundaryResult>? newer = null;
        backend.OnApply = () =>
        {
            backend.OnApply = null;
            newer = switcher.SwitchAsync(Event with { Epoch = 2, HoldId = 2000 }, Expected);
        };
        var first = await switcher.SwitchAsync(Event, Expected);
        Assert.Equal(NativeBoundaryStatus.Failed, first.Status);
        Assert.True(first.Unchanged);
        Assert.NotNull(newer);
        Assert.True((await newer!).VerifiedOutput);
        Assert.Equal(2, backend.Released.Count);
        Assert.True(backend.Calls.IndexOf("restore") < backend.Calls.LastIndexOf("apply"));
    }
    private static NativeBoundarySwitcher Switcher(Backend backend, SemaphoreSlim? gate = null) => new(backend, gate ?? new SemaphoreSlim(1, 1), () => 1000);

    private sealed class Backend : INativeBoundaryBackend
    {
        public Backend(NativeBoundaryFormat? original = null, NativeBoundaryFormat? target = null)
        {
            original ??= Original;
            target ??= Target;
            Current = new(original, original);
            Snapshot = new(Route, Current, new[] { target }, new[] { target.RateHz }, new[] { target.Depth });
        }
        public NativeBoundarySnapshot Snapshot { get; set; }
        public NativeBoundaryFormats Current { get; set; }
        public List<string> Calls { get; } = new();
        public List<NativeBoundaryEvent> Released { get; } = new();
        public List<bool> ReleaseVerification { get; } = new();
        public string? ThrowAt { get; set; }
        public bool Live { get; set; } = true;
        public bool BadReadback { get; set; }
        public bool RestoreSucceeds { get; set; } = true;
        public bool ThrowOnRestore { get; set; }
        public Action? OnJournal { get; set; }
        public Action? OnApply { get; set; }
        public Action? OnRead { get; set; }
        private void Step(string step)
        {
            Calls.Add(step);
            if (ThrowAt == step) throw new InvalidOperationException(step);
        }
        public NativeBoundarySnapshot CaptureSnapshot(NativeBoundaryExpectation expected) { Step("capture"); return Snapshot; }
        public bool Revalidate(NativeBoundaryEvent boundary, NativeBoundaryExpectation expected) { Step("validate"); return Live; }
        public void WriteJournal(NativeBoundaryJournal journal) { Step("journal"); OnJournal?.Invoke(); }
        public void ApplyBothFormats(NativeBoundaryExpectation expected, NativeBoundaryFormat target)
        {
            Current = new(target, Current.Mix); // Model a partial first setter, including when the second setter throws.
            Step("apply");
            Current = new(target, Current.Mix with { RateHz = target.RateHz });
            OnApply?.Invoke();
        }
        public NativeBoundaryFormats ReadBothFormats(NativeBoundaryExpectation expected)
        {
            Step("read");
            OnRead?.Invoke();
            return BadReadback ? Current with { Mix = Original } : Current;
        }
        public bool RestoreBothFormats(NativeBoundaryJournal journal)
        {
            Step("restore");
            if (ThrowOnRestore) throw new InvalidOperationException("restore");
            if (RestoreSucceeds) Current = journal.Original;
            return RestoreSucceeds;
        }
        public void ReleaseHeldEpoch(NativeBoundaryEvent boundary, bool outputVerified)
        {
            Released.Add(boundary);
            ReleaseVerification.Add(outputVerified);
            Step("release");
        }
    }
}
