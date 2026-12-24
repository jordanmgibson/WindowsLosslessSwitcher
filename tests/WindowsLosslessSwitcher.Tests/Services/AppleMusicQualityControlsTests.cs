using System.Diagnostics;
using System.Text.Json;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class AppleMusicQualityControlsTests
{
    public static IEnumerable<object[]> SelectorMatrix()
    {
        foreach (var streaming in Enum.GetValues<AppleMusicQualityTier>())
        foreach (var download in Enum.GetValues<AppleMusicQualityTier>())
        foreach (var target in Enum.GetValues<AppleMusicQualityTarget>())
        foreach (var requested in Enum.GetValues<AppleMusicQualityTier>())
        foreach (var enabled in new[] { false, true })
            yield return [streaming, download, target, requested, enabled];
    }

    [Theory]
    [MemberData(nameof(SelectorMatrix))]
    public async Task IndependentSelectors_PreviewApplyAndRestorePreserveTheOtherSelectorAndToggle(
        AppleMusicQualityTier streaming, AppleMusicQualityTier download, AppleMusicQualityTarget target,
        AppleMusicQualityTier requested, bool enabled)
    {
        using var fixture = new Fixture(Snapshot(streaming, download, enabled));
        var original = fixture.Worker.Current;
        if (!enabled)
        {
            await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.PreviewAsync(target, requested));
            Assert.Equal(original, fixture.Worker.Current);
            Assert.Equal(0, fixture.Worker.Writes);
            Assert.False(fixture.Service.HasRecoveryJournal);
            return;
        }
        var preview = await fixture.Service.PreviewAsync(target, requested);
        Assert.Equal(original, fixture.Worker.Current); // Preview never mutates or journals.
        Assert.False(fixture.Service.HasRecoveryJournal);
        var result = await fixture.Service.ApplyAsync(preview);
        Assert.True(result.LosslessEnabled);
        Assert.Equal(target == AppleMusicQualityTarget.Streaming ? AppleMusicQualityControls.Label(requested) : original.Streaming, result.Streaming);
        Assert.Equal(target == AppleMusicQualityTarget.Download ? AppleMusicQualityControls.Label(requested) : original.Download, result.Download);
        Assert.Equal(original.ProcessId, result.ProcessId);
        Assert.Equal(original.ProcessStartedUtcTicks, result.ProcessStartedUtcTicks);
        Assert.Equal(preview.ChangesSettings ? 1 : 0, fixture.Worker.Writes);
        Assert.Equal(preview.ChangesSettings, fixture.Service.HasRecoveryJournal);
        if (preview.ChangesSettings)
        {
            // Successful writes remain reversible across a new service/app instance.
            var freshService = new AppleMusicQualityControls(fixture.Path, fixture.Worker);
            var restored = await freshService.RestoreAsync();
            Assert.True(original.SameQualityState(restored));
            Assert.Equal(2, fixture.Worker.Writes);
            Assert.False(freshService.HasRecoveryJournal);
        }
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.ApplyAsync(preview));
    }

    public static IEnumerable<object[]> InterveningChanges()
    {
        yield return ["streaming"];
        yield return ["download"];
        yield return ["toggle"];
        yield return ["pid"];
        yield return ["start"];
    }

    [Theory]
    [MemberData(nameof(InterveningChanges))]
    public async Task ApplyRefusesChangesAfterPreviewBeforeCreatingJournal(string changed)
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        fixture.Worker.Current = Change(fixture.Worker.Current, changed);
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.ApplyAsync(preview));
        Assert.Equal(0, fixture.Worker.Writes);
        Assert.False(fixture.Service.HasRecoveryJournal);
    }

    [Theory]
    [InlineData("streaming")]
    [InlineData("download")]
    [InlineData("toggle")]
    public async Task RestoreRefusesInterveningSettingsAndRetainsEvidence(string changed)
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        await fixture.Service.ApplyAsync(preview);
        fixture.Worker.Current = Change(Change(fixture.Worker.Current, "start"), changed);
        var journal = File.ReadAllText(fixture.Path);
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.RestoreAsync());
        Assert.Equal(1, fixture.Worker.Writes);
        Assert.Equal(journal, File.ReadAllText(fixture.Path));
    }

    [Theory]
    [InlineData("streaming")]
    [InlineData("download")]
    [InlineData("toggle")]
    public async Task KeepRefusesInterveningSettingsAndRetainsEvidence(string changed)
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        await fixture.Service.ApplyAsync(preview);
        fixture.Worker.Current = Change(Change(fixture.Worker.Current, "start"), changed);
        var journal = File.ReadAllText(fixture.Path);
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.KeepChangesAsync());
        Assert.Equal(1, fixture.Worker.Writes);
        Assert.Equal(journal, File.ReadAllText(fixture.Path));
    }

    [Theory]
    [InlineData(false, false)]
    [InlineData(false, true)]
    [InlineData(true, false)]
    [InlineData(true, true)]
    public async Task RestartBetweenApplyAndRecoveryDoesNotLockOutNextEdit(bool keep, bool reusePid)
    {
        using var fixture = new Fixture();
        var change = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        await fixture.Service.ApplyAsync(change);
        var restarted = fixture.Worker.Current with
        {
            ProcessId = reusePid ? change.Before.ProcessId : change.Before.ProcessId + 1,
            ProcessStartedUtcTicks = change.Before.ProcessStartedUtcTicks + 100,
        };
        fixture.Worker.Current = restarted;
        var reopened = new AppleMusicQualityControls(fixture.Path, fixture.Worker);
        var recovered = keep ? await reopened.KeepChangesAsync() : await reopened.RestoreAsync();
        Assert.Equal((keep ? change.Expected : change.Before).Download, recovered.Download);
        Assert.Equal(change.Before.Streaming, recovered.Streaming);
        Assert.Equal(restarted.ProcessStartedUtcTicks, recovered.ProcessStartedUtcTicks);
        Assert.Equal(restarted.ProcessId, recovered.ProcessId);
        Assert.Equal(keep ? 1 : 2, fixture.Worker.Writes);
        Assert.False(reopened.HasRecoveryJournal);

        var next = await reopened.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.Lossless);
        Assert.Equal(next.Expected.Streaming, (await reopened.ApplyAsync(next)).Streaming);
    }

    [Fact]
    public async Task AlreadyRestoredAfterRestartClearsJournalWithoutAWrite()
    {
        using var fixture = new Fixture();
        var change = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.Lossless);
        await fixture.Service.ApplyAsync(change);
        fixture.Worker.Current = Change(change.Before, "start");
        Assert.Equal(fixture.Worker.Current, await fixture.Service.RestoreAsync());
        Assert.Equal(1, fixture.Worker.Writes);
        Assert.False(fixture.Service.HasRecoveryJournal);
    }

    [Fact]
    public async Task RestartDuringRestoreReadbackKeepsJournal()
    {
        using var fixture = new Fixture();
        var change = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.Lossless);
        await fixture.Service.ApplyAsync(change);
        fixture.Worker.Current = Change(fixture.Worker.Current, "pid");
        fixture.Worker.AfterMutation = snapshot => Change(snapshot, "start");
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.RestoreAsync());
        Assert.True(fixture.Service.HasRecoveryJournal);
    }

    [Fact]
    public async Task PartialJournalWriteIsNeverPublishedOrLeftBlockingNextApply()
    {
        using var fixture = new Fixture();
        Assert.Throws<IOException>(() => AppleMusicQualityControls.PublishJournal(fixture.Path, stream =>
        {
            stream.WriteByte((byte)'{');
            stream.Flush();
            Assert.False(File.Exists(fixture.Path));
            throw new IOException("Simulated disk-full write");
        }));
        Assert.Empty(Directory.GetFiles(System.IO.Path.GetDirectoryName(fixture.Path)!));
        var change = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        await fixture.Service.ApplyAsync(change);
        Assert.Equal(1, fixture.Worker.Writes);
    }

    [Fact]
    public async Task JournalAppearingBeforePublishIsNotOverwrittenAndProviderIsNotMutated()
    {
        using var fixture = new Fixture();
        var change = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.Lossless);
        fixture.Worker.BeforeRead = () => { File.WriteAllText(fixture.Path, "existing evidence"); return Task.CompletedTask; };
        await Assert.ThrowsAsync<IOException>(() => fixture.Service.ApplyAsync(change));
        Assert.Equal("existing evidence", File.ReadAllText(fixture.Path));
        Assert.Empty(Directory.GetFiles(System.IO.Path.GetDirectoryName(fixture.Path)!, "*.tmp"));
        Assert.Equal(0, fixture.Worker.Writes);
    }

    [Fact]
    public async Task KeepVerifiedChangeAllowsSecondSelectorEditAndPreservesTheFirstChange()
    {
        using var fixture = new Fixture();
        var first = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        await fixture.Service.ApplyAsync(first);
        var kept = await fixture.Service.KeepChangesAsync();
        Assert.True(kept.SameQualityState(first.Expected));
        Assert.Equal(1, fixture.Worker.Writes); // Keeping does not write Apple's settings.
        Assert.False(fixture.Service.HasRecoveryJournal);
        var second = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        var after = await fixture.Service.ApplyAsync(second);
        Assert.Equal(first.Expected.Streaming, after.Streaming);
        Assert.Equal(AppleMusicQualityControls.Label(AppleMusicQualityTier.HighQuality), after.Download);
        var restoredSecond = await fixture.Service.RestoreAsync();
        Assert.True(restoredSecond.SameQualityState(first.Expected));
    }

    [Fact]
    public async Task KeepRefusesOriginalStateAndRequiresTheExactVerifiedExpectedState()
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        await fixture.Service.ApplyAsync(preview);
        fixture.Worker.Current = preview.Before;
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.KeepChangesAsync());
        Assert.True(fixture.Service.HasRecoveryJournal);
        Assert.Equal(1, fixture.Worker.Writes);
        await fixture.Service.RestoreAsync();
    }

    [Fact]
    public async Task CancellationDuringKeepVerificationRetainsJournal()
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        await fixture.Service.ApplyAsync(preview);
        using var cancellation = new CancellationTokenSource();
        fixture.Worker.BeforeRead = () => { cancellation.Cancel(); return Task.CompletedTask; };
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => fixture.Service.KeepChangesAsync(cancellation.Token));
        Assert.True(fixture.Service.HasRecoveryJournal);
        Assert.Equal(1, fixture.Worker.Writes);
    }

    [Theory]
    [InlineData("wrong-target")]
    [InlineData("other-selector")]
    [InlineData("toggle")]
    [InlineData("pid")]
    [InlineData("start")]
    public async Task BothRawSelectorReadbacksAndToggleMustMatchAfterWrite(string mode)
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        fixture.Worker.AfterMutation = snapshot => mode switch
        {
            "wrong-target" => snapshot with { Streaming = preview.Before.Streaming },
            "other-selector" => Change(snapshot, "download"),
            _ => Change(snapshot, mode),
        };
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.ApplyAsync(preview));
        Assert.True(fixture.Service.HasRecoveryJournal);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task ProviderFailureBeforeOrAfterMutationRetainsRecoveryAndCanRestore(bool changeFirst)
    {
        using var fixture = new Fixture();
        var original = fixture.Worker.Current;
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        fixture.Worker.FailMutation = true;
        fixture.Worker.ChangeBeforeFailure = changeFirst;
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.ApplyAsync(preview));
        Assert.True(fixture.Service.HasRecoveryJournal);
        fixture.Worker.FailMutation = false;
        var restored = await fixture.Service.RestoreAsync();
        Assert.True(original.SameQualityState(restored));
        Assert.False(fixture.Service.HasRecoveryJournal);
    }

    [Fact]
    public async Task CancellationAfterMutationKeepsJournalForLaterRestore()
    {
        using var fixture = new Fixture();
        using var cancellation = new CancellationTokenSource();
        var original = fixture.Worker.Current;
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        fixture.Worker.AfterMutation = snapshot => { cancellation.Cancel(); return snapshot; };
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => fixture.Service.ApplyAsync(preview, cancellation.Token));
        Assert.True(fixture.Service.HasRecoveryJournal);
        fixture.Worker.AfterMutation = null;
        Assert.True(original.SameQualityState(await fixture.Service.RestoreAsync()));
    }

    [Fact]
    public async Task PreCanceledOperationsDoNotContactProviderOrCreateJournal()
    {
        using var fixture = new Fixture();
        using var cancellation = new CancellationTokenSource();
        cancellation.Cancel();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => fixture.Service.InspectAsync(cancellation.Token));
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HighQuality, cancellation.Token));
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => fixture.Service.RestoreAsync(cancellation.Token));
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => fixture.Service.KeepChangesAsync(cancellation.Token));
        Assert.Equal(0, fixture.Worker.Calls);
        Assert.False(fixture.Service.HasRecoveryJournal);
    }

    [Fact]
    public async Task JournalCannotBeOverwrittenByAnotherPreviewedChange()
    {
        using var fixture = new Fixture();
        var first = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        await fixture.Service.ApplyAsync(first);
        var journal = File.ReadAllText(fixture.Path);
        var second = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.Lossless);
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.ApplyAsync(second));
        Assert.Equal(journal, File.ReadAllText(fixture.Path));
        Assert.Equal(1, fixture.Worker.Writes);
    }

    [Fact]
    public async Task PreviewFromAnotherServiceInstanceCannotAuthorizeWrite()
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        var other = new AppleMusicQualityControls(fixture.Path, fixture.Worker);
        await Assert.ThrowsAsync<InvalidOperationException>(() => other.ApplyAsync(preview));
        Assert.Equal(0, fixture.Worker.Writes);
    }

    [Fact]
    public async Task ConcurrentInstancesAreExcludedBeforeProviderContact()
    {
        using var fixture = new Fixture();
        var entered = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        fixture.Worker.BeforeRead = async () => { entered.SetResult(); await release.Task; };
        var first = fixture.Service.InspectAsync();
        await entered.Task.WaitAsync(TimeSpan.FromSeconds(2));
        var other = new AppleMusicQualityControls(fixture.Path, fixture.Worker);
        try { await Assert.ThrowsAsync<InvalidOperationException>(() => other.InspectAsync()); }
        finally { release.SetResult(); }
        await first;
        Assert.Equal(1, fixture.Worker.Calls);
    }

    [Theory]
    [InlineData("empty")]
    [InlineData("truncated")]
    [InlineData("version")]
    [InlineData("extra-field")]
    [InlineData("target")]
    [InlineData("missing-field")]
    [InlineData("before-null")]
    [InlineData("expected-null")]
    [InlineData("toggle")]
    [InlineData("other-selector")]
    [InlineData("pid")]
    [InlineData("raw-label")]
    [InlineData("no-change")]
    [InlineData("oversized")]
    public async Task DamagedOrUnrecognizedJournalsAreNeverTrustedOrDeleted(string damage)
    {
        using var fixture = new Fixture();
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Download, AppleMusicQualityTier.HighQuality);
        await fixture.Service.ApplyAsync(preview);
        var node = System.Text.Json.Nodes.JsonNode.Parse(File.ReadAllText(fixture.Path))!;
        var bad = damage switch
        {
            "empty" => "",
            "truncated" => "{\"Version\":1",
            "oversized" => new string(' ', 16385),
            _ => MutateJournal(node, damage),
        };
        File.WriteAllText(fixture.Path, bad);
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.RestoreAsync());
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.KeepChangesAsync());
        Assert.Equal(bad, File.ReadAllText(fixture.Path));
        Assert.Equal(1, fixture.Worker.Writes);
    }

    [Fact]
    public async Task UnknownRawSelectorIsAnErrorWithoutInferringItsValueFromLosslessToggle()
    {
        using var fixture = new Fixture(Snapshot() with { Streaming = "Private/localized/unknown" });
        await Assert.ThrowsAsync<InvalidOperationException>(() => fixture.Service.InspectAsync());
        Assert.Equal(0, fixture.Worker.Writes);
    }

    [Fact]
    public async Task ProcessingObservationMayChangeWithoutBlockingAnOtherwiseSafeRestore()
    {
        using var fixture = new Fixture();
        var original = fixture.Worker.Current;
        var preview = await fixture.Service.PreviewAsync(AppleMusicQualityTarget.Streaming, AppleMusicQualityTier.HiResLossless);
        await fixture.Service.ApplyAsync(preview);
        fixture.Worker.Current = fixture.Worker.Current with { Processing = new(AppleMusicProcessingToggle.On) };
        var restored = await fixture.Service.RestoreAsync();
        Assert.True(restored.SameQualityState(original));
        Assert.Equal(AppleMusicProcessingToggle.On, restored.Processing.SoundCheck);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task ActualSubprocessTimeoutAndCancellationTerminateWithoutProviderContact(bool cancel)
    {
        var executable = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System), "WindowsPowerShell", "v1.0", "powershell.exe");
        var worker = AppleMusicQualityControls.CreateIsolatedWorkerForTests(executable,
            ["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 60"], TimeSpan.FromMilliseconds(300));
        using var cancellation = new CancellationTokenSource();
        if (cancel) cancellation.CancelAfter(100);
        var stopwatch = Stopwatch.StartNew();
        if (cancel) await Assert.ThrowsAnyAsync<OperationCanceledException>(() => worker.ExecuteAsync(new(), cancellation.Token));
        else await Assert.ThrowsAsync<InvalidOperationException>(() => worker.ExecuteAsync(new(), cancellation.Token));
        Assert.True(stopwatch.Elapsed < TimeSpan.FromSeconds(5), $"Worker took {stopwatch.Elapsed} to stop.");
    }

    [Theory]
    [InlineData("C:\\Program Files\\WindowsApps\\AppleInc.AppleMusicWin_1.6.0.0_x64__nzyj5cx40ttqa\\AppleMusic.exe", true)]
    [InlineData("C:\\Program Files\\WindowsApps\\AppleInc.AppleMusicWin_1.6.0.0_arm64__nzyj5cx40ttqa\\AppleMusic.exe", true)]
    [InlineData("C:\\Users\\user\\AppleInc.AppleMusicWin_1.6.0.0_x64__nzyj5cx40ttqa\\AppleMusic.exe", false)]
    [InlineData("C:\\Program Files\\WindowsApps\\AppleInc.AppleMusicWin_1.6.0.0_x64__attacker\\AppleMusic.exe", false)]
    [InlineData("C:\\Program Files\\WindowsApps\\AppleInc.AppleMusicWin_1.6.0.0_x64__nzyj5cx40ttqa\\subdir\\AppleMusic.exe", false)]
    [InlineData("C:\\Program Files\\WindowsApps\\AppleInc.AppleMusicWin_1.6.0.0_x64__nzyj5cx40ttqa\\Other.exe", false)]
    [InlineData("C:\\Fake Program Files\\WindowsApps\\AppleInc.AppleMusicWin_1.6.0.0_x64__nzyj5cx40ttqa\\AppleMusic.exe", false)]
    [InlineData("AppleInc.AppleMusicWin_1.6.0.0_x64__nzyj5cx40ttqa\\AppleMusic.exe", false)]
    [InlineData("\\\\server\\Program Files\\WindowsApps\\AppleInc.AppleMusicWin_1.6.0.0_x64__nzyj5cx40ttqa\\AppleMusic.exe", false)]
    public void AppleMusicPathRequiresTheInstalledStorePackageAndPublisher(string path, bool admitted) =>
        Assert.Equal(admitted, AppleMusicQualityControls.IsTrustedAppleMusicPath(path, "C:\\Program Files"));

    private static string MutateJournal(System.Text.Json.Nodes.JsonNode node, string damage)
    {
        switch (damage)
        {
            case "version": node["Version"] = 999; break;
            case "extra-field": node["UnknownField"] = true; break;
            case "target": node["Target"] = 999; break;
            case "missing-field": node.AsObject().Remove("Target"); break;
            case "before-null": node["Before"] = null; break;
            case "expected-null": node["Expected"] = null; break;
            case "toggle": node["Before"]!["LosslessEnabled"] = false; break;
            case "other-selector": node["Expected"]!["Streaming"] = AppleMusicQualityControls.Label(AppleMusicQualityTier.HiResLossless); break;
            case "pid": node["Expected"]!["ProcessId"] = 999; break;
            case "raw-label": node["Before"]!["Streaming"] = "Unknown"; break;
            case "no-change": node["Expected"] = node["Before"]!.DeepClone(); break;
        }
        return node.ToJsonString();
    }
    private static AppleMusicQualitySnapshot Change(AppleMusicQualitySnapshot snapshot, string field) => field switch
    {
        "streaming" => snapshot with { Streaming = AppleMusicQualityControls.Label(AppleMusicQualityTier.Lossless) },
        "download" => snapshot with { Download = AppleMusicQualityControls.Label(AppleMusicQualityTier.HighQuality) },
        "toggle" => snapshot with { LosslessEnabled = false },
        "pid" => snapshot with { ProcessId = snapshot.ProcessId + 1 },
        "start" => snapshot with { ProcessStartedUtcTicks = snapshot.ProcessStartedUtcTicks + 1 },
        _ => throw new ArgumentOutOfRangeException(nameof(field)),
    };
    private static AppleMusicQualitySnapshot Snapshot(AppleMusicQualityTier streaming = AppleMusicQualityTier.HighQuality,
        AppleMusicQualityTier download = AppleMusicQualityTier.HiResLossless, bool enabled = true) =>
        new(123, 638000000000000000, AppleMusicQualityControls.Label(streaming), AppleMusicQualityControls.Label(download), enabled);

    private sealed class Fixture : IDisposable
    {
        private readonly string _directory = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "wls-quality-tests-" + Guid.NewGuid().ToString("N"));
        public Fixture(AppleMusicQualitySnapshot? snapshot = null)
        {
            Directory.CreateDirectory(_directory);
            Path = System.IO.Path.Combine(_directory, "quality.json");
            Worker = new FakeWorker(snapshot ?? Snapshot());
            Service = new AppleMusicQualityControls(Path, Worker);
        }
        public string Path { get; }
        public FakeWorker Worker { get; }
        public AppleMusicQualityControls Service { get; }
        public void Dispose() => Directory.Delete(_directory, true);
    }

    private sealed class FakeWorker(AppleMusicQualitySnapshot snapshot) : IAppleMusicQualityWorker
    {
        public AppleMusicQualitySnapshot Current { get; set; } = snapshot;
        public int Calls { get; private set; }
        public int Writes { get; private set; }
        public bool FailMutation { get; set; }
        public bool ChangeBeforeFailure { get; set; }
        public Func<AppleMusicQualitySnapshot, AppleMusicQualitySnapshot>? AfterMutation { get; set; }
        public Func<Task>? BeforeRead { get; set; }
        public async Task<AppleMusicQualitySnapshot> ExecuteAsync(AppleMusicQualityWorkerRequest request, CancellationToken cancellationToken)
        {
            cancellationToken.ThrowIfCancellationRequested();
            Calls++;
            if (request.Target is null)
            {
                if (BeforeRead is not null) await BeforeRead();
                return Current;
            }
            // Exercise the real worker's journal authorization even when UI Automation isn't running.
            AppleMusicQualityControls.ValidateJournaledWrite(request);
            // Tests assert durable ORIGINAL AND EXPECTED snapshots exist BEFORE the mutation.
            Assert.NotNull(request.JournalPath);
            using (var journal = JsonDocument.Parse(File.ReadAllText(request.JournalPath)))
            {
                Assert.Equal(1, journal.RootElement.GetProperty("Version").GetInt32());
                Assert.True(journal.RootElement.TryGetProperty("Before", out _));
                Assert.True(journal.RootElement.TryGetProperty("Expected", out _));
            }
            Assert.True(Current.SameQualityState(request.Before));
            Writes++;
            if (FailMutation && !ChangeBeforeFailure) throw new InvalidOperationException("Provider failed before write.");
            Current = request.Target == AppleMusicQualityTarget.Streaming
                ? Current with { Streaming = request.Expected!.Streaming }
                : Current with { Download = request.Expected!.Download };
            if (AfterMutation is not null) Current = AfterMutation(Current);
            if (FailMutation) throw new InvalidOperationException("Provider failed after write.");
            return Current;
        }
    }
}
